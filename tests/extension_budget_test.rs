//! `extension::Budget`: a dollar limit per run, across runs, and across a
//! delegation tree.

use std::sync::Arc;
use tokio::sync::mpsc;
use yoagent::extension::Budget;
use yoagent::provider::mock::{MockResponse, MockToolCall};
use yoagent::provider::{CostConfig, MockProvider, ModelConfig};
use yoagent::*;

/// $1 per million input tokens, nothing for output.
fn dollar_per_million() -> CostConfig {
    CostConfig::new(1.0, 0.0)
}

/// A turn that costs `cents` (input tokens at $1 per million).
fn usage(cents: u64) -> Usage {
    Usage {
        input: cents * 10_000,
        ..Default::default()
    }
}

fn tool_call(cents: u64) -> MockResponse {
    MockResponse::ToolCallsWithUsage(
        vec![MockToolCall {
            name: "noop".into(),
            arguments: serde_json::json!({}),
            provider_metadata: None,
        }],
        usage(cents),
    )
}

fn answer(cents: u64) -> MockResponse {
    MockResponse::TextWithUsage("done".into(), usage(cents))
}

struct Noop;

#[async_trait::async_trait]
impl AgentTool for Noop {
    fn name(&self) -> &str {
        "noop"
    }
    fn label(&self) -> &str {
        "noop"
    }
    fn description(&self) -> &str {
        "does nothing"
    }
    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({"type": "object", "properties": {}})
    }
    async fn execute(&self, _: serde_json::Value, _: ToolContext) -> Result<ToolResult, ToolError> {
        Ok(ToolResult {
            content: vec![Content::Text { text: "ok".into() }],
            details: serde_json::Value::Null,
        })
    }
}

async fn run(agent: &mut Agent, prompt: &str) -> Vec<AgentMessage> {
    let (tx, mut rx) = mpsc::unbounded_channel();
    agent.prompt_with_sender(prompt, tx).await;
    let mut last = Vec::new();
    while let Ok(event) = rx.try_recv() {
        if let AgentEvent::AgentEnd { messages, .. } = event {
            last = messages;
        }
    }
    last
}

fn stopped_on_budget(messages: &[AgentMessage]) -> bool {
    matches!(messages.last(), Some(AgentMessage::Llm(Message::User { content, .. }))
        if matches!(content.first(), Some(Content::Text { text }) if text.starts_with("[Agent stopped: budget of $0.10 spent")))
}

#[tokio::test]
async fn a_run_stops_once_its_spend_reaches_the_limit() {
    // Three 4-cent turns with a 10-cent limit: after two (8 cents) the
    // third request is still sent (8 < 10), after it (12) the run stops.
    let provider = MockProvider::new(vec![tool_call(4), tool_call(4), tool_call(4), answer(4)]);
    let mut agent = Agent::from_provider(provider, ModelConfig::mock())
        .with_tools(vec![Box::new(Noop)])
        .with_extension(Budget::usd(0.10, dollar_per_million()));
    let messages = run(&mut agent, "go").await;
    let turns = messages
        .iter()
        .filter(|m| matches!(m, AgentMessage::Llm(Message::Assistant { .. })))
        .count();
    assert_eq!(turns, 3);
    assert!(stopped_on_budget(&messages), "{:?}", messages.last());
}

#[tokio::test]
async fn a_per_run_budget_starts_over_each_run_and_across_runs_does_not() {
    // Each run costs 8 cents; the limit is 10.
    let script = || vec![tool_call(8), answer(0), tool_call(8), answer(0)];

    let mut per_run = Agent::from_provider(MockProvider::new(script()), ModelConfig::mock())
        .with_tools(vec![Box::new(Noop)])
        .with_extension(Budget::usd(0.10, dollar_per_million()));
    assert!(!stopped_on_budget(&run(&mut per_run, "one").await));
    assert!(!stopped_on_budget(&run(&mut per_run, "two").await));

    let mut across = Agent::from_provider(MockProvider::new(script()), ModelConfig::mock())
        .with_tools(vec![Box::new(Noop)])
        .with_extension(Budget::usd(0.10, dollar_per_million()).across_runs());
    assert!(!stopped_on_budget(&run(&mut across, "one").await));
    // 8 cents spent before; after this run's first turn the total is 16.
    assert!(stopped_on_budget(&run(&mut across, "two").await));
}

#[tokio::test]
async fn a_tree_budget_counts_a_sub_agent_s_spend() {
    // Parent 6, then the child at 3 per turn, limit 10. Shared: 6 + 3 + 3 =
    // 12 after the child's second turn, so its third request is never sent.
    // Not shared, the child alone would run all four of its turns.
    let child_requests = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    struct Counted(MockProvider, Arc<std::sync::atomic::AtomicUsize>);
    #[async_trait::async_trait]
    impl yoagent::provider::StreamProvider for Counted {
        async fn stream(
            &self,
            config: yoagent::provider::StreamConfig,
            tx: mpsc::UnboundedSender<yoagent::provider::StreamEvent>,
            cancel: tokio_util::sync::CancellationToken,
        ) -> Result<Message, yoagent::provider::ProviderError> {
            self.1.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.0.stream(config, tx, cancel).await
        }
    }
    let child = SubAgentTool::from_provider(
        "child",
        Arc::new(Counted(
            MockProvider::new(vec![tool_call(3), tool_call(3), tool_call(3), answer(3)]),
            child_requests.clone(),
        )),
        ModelConfig::mock(),
    )
    .with_tools(vec![Arc::new(Noop)]);
    let parent = MockProvider::new(vec![
        MockResponse::ToolCallsWithUsage(
            vec![MockToolCall {
                name: "child".into(),
                arguments: serde_json::json!({"task": "work"}),
                provider_metadata: None,
            }],
            usage(6),
        ),
        answer(1),
    ]);
    let budget = Budget::usd(0.10, dollar_per_million()).across_runs();
    let mut agent = Agent::from_provider(parent, ModelConfig::mock())
        .with_tools(vec![Box::new(child)])
        .with_tree_extension(budget);
    let messages = run(&mut agent, "go").await;
    assert_eq!(
        child_requests.load(std::sync::atomic::Ordering::SeqCst),
        2,
        "the child stopped on the shared total"
    );
    assert!(stopped_on_budget(&messages), "{:?}", messages.last());
}

#[test]
fn spent_usd_is_the_across_runs_total() {
    assert_eq!(Budget::usd(1.0, dollar_per_million()).spent_usd(), None);
    assert_eq!(
        Budget::usd(1.0, dollar_per_million())
            .across_runs()
            .spent_usd(),
        Some(0.0)
    );
}

#[test]
fn an_unpriced_model_gets_no_budget() {
    assert!(Budget::for_model(1.0, &ModelConfig::mock()).is_none());
    // A preset is priced once the process installs a table that lists it.
    yoagent::provider::prices::global::clear_override();
    assert!(Budget::for_model(1.0, &ModelConfig::claude_sonnet_5()).is_none());
    let _ = yoagent::provider::prices::global::install_fetched(
        yoagent::provider::PriceTable::from_json_str(include_str!("fixtures/prices.json")).unwrap(),
    );
    let priced = ModelConfig::claude_sonnet_5();
    assert!(Budget::for_model(1.0, &priced).is_some());
}

#[tokio::test]
async fn an_installed_budget_can_be_read_through_an_arc() {
    let budget = Arc::new(Budget::usd(1.0, dollar_per_million()).across_runs());
    let provider = MockProvider::new(vec![tool_call(3), answer(5)]);
    let mut agent = Agent::from_provider(provider, ModelConfig::mock())
        .with_tools(vec![Box::new(Noop)])
        .with_extension(budget.clone());
    let _ = run(&mut agent, "go").await;
    let spent = budget.spent_usd().unwrap();
    assert!((spent - 0.08).abs() < 1e-9, "{spent}");
}

#[tokio::test]
async fn a_per_run_budget_counts_a_sub_agent_s_reported_spend() {
    // Installed on the parent only: the child (12 cents) reports its spend,
    // which counts toward the parent's 10-cent run.
    let child = SubAgentTool::from_provider(
        "child",
        Arc::new(MockProvider::new(vec![
            tool_call(6),
            tool_call(6),
            answer(0),
        ])),
        ModelConfig::mock(),
    )
    .with_tools(vec![Arc::new(Noop)]);
    let parent = MockProvider::new(vec![
        MockResponse::ToolCallsWithUsage(
            vec![MockToolCall {
                name: "child".into(),
                arguments: serde_json::json!({"task": "work"}),
                provider_metadata: None,
            }],
            usage(0),
        ),
        answer(1),
    ]);
    let mut agent = Agent::from_provider(parent, ModelConfig::mock())
        .with_tools(vec![Box::new(child)])
        .with_extension(Budget::usd(0.10, dollar_per_million()));
    let messages = run(&mut agent, "go").await;
    assert!(stopped_on_budget(&messages), "{:?}", messages.last());
}

#[tokio::test]
async fn spend_exactly_at_the_limit_stops() {
    let provider = MockProvider::new(vec![tool_call(5), tool_call(5), answer(0)]);
    let mut agent = Agent::from_provider(provider, ModelConfig::mock())
        .with_tools(vec![Box::new(Noop)])
        .with_extension(Budget::usd(0.10, dollar_per_million()));
    let messages = run(&mut agent, "go").await;
    assert!(stopped_on_budget(&messages), "{:?}", messages.last());
}

#[tokio::test]
async fn a_named_budget_says_its_name_when_it_stops() {
    let provider = MockProvider::new(vec![tool_call(20), answer(0)]);
    let mut agent = Agent::from_provider(provider, ModelConfig::mock())
        .with_tools(vec![Box::new(Noop)])
        .with_extension(Budget::usd(0.10, dollar_per_million()).with_name("session cap"));
    let messages = run(&mut agent, "go").await;
    let last = format!("{:?}", messages.last());
    assert!(
        last.contains("[Agent stopped: session cap of $0.10 spent"),
        "{last}"
    );
}

#[test]
#[should_panic(expected = "the limit must be zero or more")]
fn a_negative_limit_is_refused() {
    let _ = Budget::usd(-1.0, dollar_per_million());
}

#[test]
#[should_panic(expected = "the limit must be zero or more")]
fn a_nan_limit_is_refused() {
    let _ = Budget::usd(f64::NAN, dollar_per_million());
}

#[tokio::test]
async fn a_shared_budget_counts_each_agent_s_sub_agents_correctly() {
    // One across-runs budget: a tree extension on X (its child's messages
    // are counted in the child run) and a plain extension on Y (its child
    // runs without the budget, so the child's reported spend counts).
    let budget = Arc::new(Budget::usd(10.0, dollar_per_million()).across_runs());
    let child = |cents| {
        SubAgentTool::from_provider(
            "child",
            Arc::new(MockProvider::new(vec![tool_call(cents), answer(0)])),
            ModelConfig::mock(),
        )
        .with_tools(vec![Arc::new(Noop)])
    };
    let parent = || {
        MockProvider::new(vec![
            MockResponse::ToolCallsWithUsage(
                vec![MockToolCall {
                    name: "child".into(),
                    arguments: serde_json::json!({"task": "work"}),
                    provider_metadata: None,
                }],
                usage(0),
            ),
            answer(0),
        ])
    };
    let mut x = Agent::from_provider(parent(), ModelConfig::mock())
        .with_tools(vec![Box::new(child(6))])
        .with_tree_extension(budget.clone());
    let mut y = Agent::from_provider(parent(), ModelConfig::mock())
        .with_tools(vec![Box::new(child(5))])
        .with_extension(budget.clone());
    let _ = run(&mut x, "go").await;
    let _ = run(&mut y, "go").await;
    let spent = budget.spent_usd().unwrap();
    assert!(
        (spent - 0.11).abs() < 1e-9,
        "6 cents counted once + 5 cents: {spent}"
    );
}

/// An extension that keeps the run's `SpendHandle`, and a `bill` tool that
/// records a model call through it from another task — as a host service
/// handling a plugin's model call would.
#[derive(Clone, Default)]
struct Metered {
    handle: Arc<std::sync::Mutex<Option<yoagent::extension::SpendHandle>>>,
}

struct MeteredHooks;

#[async_trait::async_trait]
impl yoagent::extension::RunHooks for MeteredHooks {}

#[async_trait::async_trait]
impl yoagent::extension::Extension for Metered {
    fn name(&self) -> &str {
        "metered"
    }
    async fn start_run(
        &self,
        run: &yoagent::extension::RunContext<'_>,
    ) -> Result<Box<dyn yoagent::extension::RunHooks>, yoagent::extension::ExtensionError> {
        *self.handle.lock().unwrap() = run.spend_handle();
        Ok(Box::new(MeteredHooks))
    }
}

/// Records `cents` at `cost` through the metered handle, on a spawned task.
struct Bill {
    metered: Metered,
    cents: u64,
    cost: Option<CostConfig>,
}

#[async_trait::async_trait]
impl AgentTool for Bill {
    fn name(&self) -> &str {
        "bill"
    }
    fn label(&self) -> &str {
        "bill"
    }
    fn description(&self) -> &str {
        "records a model call"
    }
    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({"type": "object", "properties": {}})
    }
    async fn execute(&self, _: serde_json::Value, _: ToolContext) -> Result<ToolResult, ToolError> {
        let handle = self
            .metered
            .handle
            .lock()
            .unwrap()
            .clone()
            .expect("a handle in a loop");
        let (cents, cost) = (self.cents, self.cost.clone());
        tokio::spawn(async move { handle.add_priced(&usage(cents), cost.as_ref()) })
            .await
            .unwrap();
        Ok(ToolResult {
            content: vec![Content::Text {
                text: "billed".into(),
            }],
            details: serde_json::Value::Null,
        })
    }
}

fn bill_call() -> MockResponse {
    MockResponse::ToolCalls(vec![MockToolCall {
        name: "bill".into(),
        arguments: serde_json::json!({}),
        provider_metadata: None,
    }])
}

/// Spend an extension records through its `SpendHandle` counts against the
/// budget at the next request, and lands in the run's stats
/// (`extensions`, `total_usage`, `total_cost_usd`) and the agent's totals.
#[tokio::test]
async fn spend_recorded_through_a_handle_counts_in_the_budget_and_the_stats() {
    // The turns are free; each bill is 6 cents against a 10-cent limit: the
    // second bill reaches it, so the third request is never sent.
    let metered = Metered::default();
    let provider = MockProvider::new(vec![bill_call(), bill_call(), bill_call(), answer(0)]);
    let mut config = ModelConfig::mock();
    config.cost = Some(dollar_per_million());
    let mut agent = Agent::from_provider(provider, config)
        .with_tools(vec![Box::new(Bill {
            metered: metered.clone(),
            cents: 6,
            cost: Some(dollar_per_million()),
        })])
        .with_extension(metered.clone())
        .with_extension(Budget::usd(0.10, dollar_per_million()));
    let (tx, mut rx) = mpsc::unbounded_channel();
    agent.prompt_with_sender("go", tx).await;
    let mut end = None;
    while let Ok(event) = rx.try_recv() {
        if let AgentEvent::AgentEnd {
            messages, stats, ..
        } = event
        {
            end = Some((messages, stats));
        }
    }
    let (messages, stats) = end.expect("an AgentEnd");
    assert!(stopped_on_budget(&messages), "{:?}", messages.last());
    assert_eq!(stats.extensions.requests, 2);
    assert_eq!(stats.extensions.usage.input, 120_000);
    assert!((stats.extensions.cost_usd.unwrap() - 0.12).abs() < 1e-9);
    assert_eq!(stats.total_usage().input, 120_000);
    assert!((stats.total_cost_usd().unwrap() - 0.12).abs() < 1e-9);
    assert_eq!(agent.extension_spend().requests, 2);

    // After the run ended the handle counts nothing more.
    let late = metered.handle.lock().unwrap().clone().unwrap();
    late.add_priced(&usage(50), Some(&dollar_per_million()));
    assert_eq!(agent.extension_spend().requests, 2);
}

/// An unpriced call recorded through the handle makes the run's total
/// unknown, as an unpriced turn does.
#[tokio::test]
async fn an_unpriced_call_through_a_handle_makes_the_total_unknown() {
    let metered = Metered::default();
    let provider = MockProvider::new(vec![bill_call(), answer(0)]);
    let mut config = ModelConfig::mock();
    config.cost = Some(dollar_per_million());
    let mut agent = Agent::from_provider(provider, config)
        .with_tools(vec![Box::new(Bill {
            metered: metered.clone(),
            cents: 1,
            cost: None,
        })])
        .with_extension(metered);
    run(&mut agent, "go").await;
    assert!(agent.extension_spend().is_unpriced());
    assert_eq!(agent.total_cost_usd(), None);
}
