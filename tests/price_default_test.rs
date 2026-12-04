//! yoagent bundles no prices: nothing is priced until the process installs
//! a table. Limits are bundled and apply either way.
//!
//! Its own test binary with a single test: it asserts on the process-wide
//! price table before anything installs a layer.

use yoagent::extension::Budget;
use yoagent::provider::mock::MockResponse;
use yoagent::provider::prices::global;
use yoagent::provider::{MockProvider, ModelConfig, ModelLimits, PriceTable};
use yoagent::types::Usage;
use yoagent::Agent;

/// The test fixture: plausible rates, not shipped as data.
fn fixture() -> PriceTable {
    PriceTable::from_json_str(include_str!("fixtures/prices.json")).unwrap()
}

fn usage() -> Usage {
    Usage {
        input: 1_000_000,
        output: 500_000,
        cache_read: 0,
        cache_write: 0,
        total_tokens: 1_500_000,
    }
}

#[tokio::test]
async fn nothing_is_priced_until_the_process_installs_a_table() {
    // A developer's YOAGENT_PRICES would be a table of its own.
    global::clear_override();

    assert!(!global::pricing_enabled());
    assert!(global::resolved().is_empty());
    // Every preset and every generic constructor: no cost anywhere.
    for config in ModelConfig::presets() {
        assert!(config.cost.is_none(), "{} is priced", config.id);
    }
    for config in [
        ModelConfig::anthropic("claude-opus-5", "Opus"),
        ModelConfig::deepseek("deepseek-v4-pro", "DeepSeek"),
        ModelConfig::meta("muse-spark-1.3", "Muse"),
    ] {
        assert!(config.cost.is_none(), "{} is priced", config.id);
        assert!(config.reprice().cost.is_none());
    }
    assert!(Budget::for_model(1.0, &ModelConfig::claude_sonnet_5()).is_none());
    // Limits are not prices: the bundled ones apply with nothing installed.
    let unpriced = ModelConfig::anthropic("claude-opus-4-6", "x");
    assert!(unpriced.cost.is_none());
    assert_eq!(
        (unpriced.context_window, unpriced.max_tokens),
        (1_000_000, 64_000)
    );
    let limits = ModelLimits::of("anthropic", "claude-opus-4-6").unwrap();
    assert_eq!(
        (limits.context_window, limits.max_output),
        (1_000_000, 128_000)
    );

    // A run on a default-built preset reports its spend as unpriced.
    let early = ModelConfig::claude_sonnet_5();
    let provider = MockProvider::new(vec![MockResponse::TextWithUsage("ok".into(), usage())]);
    let mut agent = Agent::from_provider(provider, early.clone());
    let mut rx = agent.prompt("hi").await;
    while rx.recv().await.is_some() {}
    agent.finish().await;
    assert_eq!(agent.session_cost_usd(), None);
    assert_eq!(agent.total_cost_usd(), None);

    // A table the process installs prices configs built afterwards, and
    // says what changed: every entry, from unpriced.
    let table = fixture();
    let changes = global::install_fetched(table.clone());
    assert_eq!(changes.len(), table.len());
    assert!(changes.iter().all(|c| c.before.is_none()));
    assert!(global::pricing_enabled());
    assert_eq!(global::resolved(), table);
    assert_eq!(
        ModelConfig::claude_sonnet_5().cost,
        table.cost("anthropic", "claude-sonnet-5")
    );
    assert!(Budget::for_model(1.0, &ModelConfig::claude_sonnet_5()).is_some());

    // A config built before the install keeps `None` until repriced.
    assert!(early.cost.is_none());
    assert_eq!(
        early.reprice().cost,
        table.cost("anthropic", "claude-sonnet-5")
    );

    // And off again: there is no layer underneath.
    global::clear_fetched();
    assert!(!global::pricing_enabled());
    assert!(ModelConfig::claude_sonnet_5().cost.is_none());
}
