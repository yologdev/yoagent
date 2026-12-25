//! A reasoning effort clamped to a model's declared ceiling is never silent:
//! one `WARN` per model and clamp, naming the model and the setting behind
//! the clamp, however many requests repeat it (#198: replacing
//! `warn_effort_clamp` with `()` went unnoticed). Both families: the OpenAI
//! ceiling and Anthropic's per-model effort flags (#498).
//!
//! Its own test binary: it installs the process's global subscriber, once —
//! a scoped one races other tests that hit the same `warn!` callsite.

use std::sync::{Arc, Mutex};

use serde_json::{json, Value};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing_subscriber::layer::SubscriberExt;
use wiremock::matchers::method;
use wiremock::{Mock, MockServer, ResponseTemplate};
use yoagent::provider::model::ReasoningEffortCeiling;
use yoagent::provider::{
    AnthropicProvider, ApiProtocol, AzureOpenAiProvider, ModelConfig, OpenAiCompatProvider,
    OpenAiResponsesProvider, StreamConfig, StreamProvider,
};
use yoagent::types::*;

/// The `model` field and the message of every `WARN` event that names a
/// model, process-wide.
#[derive(Clone, Default)]
struct Warns(Arc<Mutex<Vec<(String, String)>>>);

impl Warns {
    /// The warnings naming `model`: their messages.
    fn about(&self, model: &str) -> Vec<String> {
        let warns = self.0.lock().unwrap();
        warns
            .iter()
            .filter(|(m, _)| m == model)
            .map(|(_, text)| text.clone())
            .collect()
    }
}

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Warns {
    fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        if *event.metadata().level() != tracing::Level::WARN {
            return;
        }
        #[derive(Default)]
        struct Fields {
            model: Option<String>,
            message: String,
        }
        impl tracing::field::Visit for Fields {
            fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
                if field.name() == "model" {
                    self.model = Some(value.to_string());
                }
            }
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                if field.name() == "message" {
                    self.message = format!("{value:?}");
                }
            }
        }
        let mut fields = Fields::default();
        event.record(&mut fields);
        if let Some(model) = fields.model {
            self.0.lock().unwrap().push((model, fields.message));
        }
    }
}

fn chat_sse() -> String {
    [
        json!({"choices": [{"index": 0, "delta": {"content": "ok"}, "finish_reason": null}]}),
        json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]}),
    ]
    .iter()
    .map(|e| format!("data: {e}\n\n"))
    .chain(std::iter::once("data: [DONE]\n\n".to_string()))
    .collect()
}

/// One Chat Completions request at `level`; the `reasoning_effort` it sent.
async fn send(server: &MockServer, mc: &ModelConfig, level: ThinkingLevel) -> Value {
    let mut config = StreamConfig::new(mc.id.clone(), "test-key");
    config.messages = vec![Message::user("hi")];
    config.thinking_level = level;
    config.model_config = Some(mc.clone());
    let (tx, _rx) = mpsc::unbounded_channel();
    OpenAiCompatProvider
        .stream(config, tx, CancellationToken::new())
        .await
        .expect("the request succeeds");
    let requests = server.received_requests().await.unwrap();
    let body: Value = serde_json::from_slice(&requests.last().unwrap().body).unwrap();
    body["reasoning_effort"].clone()
}

fn responses_sse() -> String {
    let events = [
        json!({"type": "response.created", "response": {"id": "r", "status": "in_progress", "output": []}}),
        json!({"type": "response.output_text.delta", "output_index": 0, "delta": "ok"}),
        json!({"type": "response.completed", "response": {"id": "r", "status": "completed",
               "usage": {"input_tokens": 3, "output_tokens": 1}}}),
    ];
    events
        .iter()
        .map(|e| format!("event: {}\ndata: {e}\n\n", e["type"].as_str().unwrap()))
        .collect()
}

/// One Responses (or Azure) request at `level`; the `reasoning.effort` it
/// sent.
async fn send_responses(server: &MockServer, mc: &ModelConfig, level: ThinkingLevel) -> Value {
    let mut config = StreamConfig::new(mc.id.clone(), "test-key");
    config.messages = vec![Message::user("hi")];
    config.thinking_level = level;
    config.model_config = Some(mc.clone());
    let (tx, _rx) = mpsc::unbounded_channel();
    let cancel = CancellationToken::new();
    let result = if mc.api == ApiProtocol::AzureOpenAiResponses {
        AzureOpenAiProvider.stream(config, tx, cancel).await
    } else {
        OpenAiResponsesProvider.stream(config, tx, cancel).await
    };
    result.expect("the request succeeds");
    let requests = server.received_requests().await.unwrap();
    let body: Value = serde_json::from_slice(&requests.last().unwrap().body).unwrap();
    body["reasoning"]["effort"].clone()
}

fn messages_sse() -> String {
    "event: message_start\n\
     data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":10,\"cache_read_input_tokens\":0,\"cache_creation_input_tokens\":0}}}\n\n\
     event: message_delta\n\
     data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":0}}\n\n\
     event: message_stop\n\
     data: {\"type\":\"message_stop\"}\n\n"
        .to_string()
}

/// One Anthropic Messages request at `level`; the `output_config.effort` it
/// sent.
async fn send_messages(server: &MockServer, mc: &ModelConfig, level: ThinkingLevel) -> Value {
    let mut config = StreamConfig::new(mc.id.clone(), "test-key");
    config.messages = vec![Message::user("hi")];
    config.thinking_level = level;
    config.model_config = Some(mc.clone());
    let (tx, _rx) = mpsc::unbounded_channel();
    AnthropicProvider
        .stream(config, tx, CancellationToken::new())
        .await
        .expect("the request succeeds");
    let requests = server.received_requests().await.unwrap();
    let body: Value = serde_json::from_slice(&requests.last().unwrap().body).unwrap();
    body["output_config"]["effort"].clone()
}

#[tokio::test]
async fn a_clamped_effort_warns_once_naming_the_model() {
    let warns = Warns::default();
    tracing::subscriber::set_global_default(tracing_subscriber::registry().with(warns.clone()))
        .expect("the only subscriber in this binary");

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(chat_sse(), "text/event-stream"))
        .mount(&server)
        .await;
    let mut mc = ModelConfig::openai("clamp-log-test-model", "Clamp");
    mc.base_url = server.uri();
    mc.reasoning = true;
    mc.compat
        .as_mut()
        .expect("openai compat")
        .max_reasoning_effort = ReasoningEffortCeiling::High;

    for _ in 0..3 {
        assert_eq!(send(&server, &mc, ThinkingLevel::XHigh).await, "high");
    }
    assert_eq!(send(&server, &mc, ThinkingLevel::High).await, "high");
    let openai = warns.about("clamp-log-test-model");
    assert_eq!(
        openai.len(),
        1,
        "three clamped requests warn once, naming the model; an unclamped one not at all: {openai:?}"
    );
    assert!(
        openai[0].contains("OpenAiCompat::max_reasoning_effort"),
        "names the setting: {}",
        openai[0]
    );

    // The DeepSeek-style ladder sends `XHigh` as `high` too, but that is the
    // provider's own mapping, not this config's ceiling: no warning, whatever
    // the ceiling says (#502 made this one condition in the Chat Completions
    // wrapper).
    for (id, ceiling) in [
        ("clamp-log-deepseek-default", None),
        (
            "clamp-log-deepseek-high",
            Some(ReasoningEffortCeiling::High),
        ),
    ] {
        let mut deepseek = ModelConfig::deepseek(id, "DeepSeek");
        deepseek.base_url = server.uri();
        if let Some(ceiling) = ceiling {
            deepseek
                .compat
                .as_mut()
                .expect("deepseek compat")
                .max_reasoning_effort = ceiling;
        }
        assert_eq!(send(&server, &deepseek, ThinkingLevel::XHigh).await, "high");
        assert_eq!(send(&server, &deepseek, ThinkingLevel::Max).await, "max");
        assert!(warns.about(id).is_empty(), "{:?}", warns.about(id));
    }

    // The Responses and Azure builders warn through their own wrapper (#502
    // split it from Chat Completions'): the same promise there.
    let responses = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(responses_sse(), "text/event-stream"))
        .mount(&responses)
        .await;
    let mut openai = ModelConfig::openai_responses("clamp-log-responses-model", "Clamp");
    openai.base_url = responses.uri();
    let mut azure = ModelConfig::custom(
        ApiProtocol::AzureOpenAiResponses,
        "azure",
        responses.uri(),
        "clamp-log-azure-model",
        "Clamp",
    );
    azure.compat = openai.compat.clone();
    for mc in [&openai, &azure] {
        for _ in 0..3 {
            assert_eq!(
                send_responses(&responses, mc, ThinkingLevel::XHigh).await,
                "high",
                "{}",
                mc.id
            );
        }
        assert_eq!(
            send_responses(&responses, mc, ThinkingLevel::High).await,
            "high"
        );
        let about = warns.about(&mc.id);
        assert_eq!(about.len(), 1, "{}: {about:?}", mc.id);
        assert!(
            about[0].contains("OpenAiCompat::max_reasoning_effort"),
            "{}",
            about[0]
        );
    }

    // Anthropic's effort flags (#498): the same promise on the Messages
    // path. The id is one the OpenAI path never saw, and — below — one it
    // did, since each family keeps its own record.
    let anthropic = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(messages_sse(), "text/event-stream"))
        .mount(&anthropic)
        .await;
    let at = |id: &str| {
        let mut mc = ModelConfig::anthropic(id, "Clamp");
        mc.base_url = anthropic.uri();
        mc
    };
    let opus_4_6 = at("claude-opus-4-6");
    for _ in 0..3 {
        assert_eq!(
            send_messages(&anthropic, &opus_4_6, ThinkingLevel::XHigh).await,
            "high"
        );
    }
    // Levels the model takes do not warn.
    assert_eq!(
        send_messages(&anthropic, &opus_4_6, ThinkingLevel::Max).await,
        "max"
    );
    assert_eq!(
        send_messages(&anthropic, &opus_4_6, ThinkingLevel::High).await,
        "high"
    );
    let about = warns.about("claude-opus-4-6");
    assert_eq!(about.len(), 1, "one warning for three clamps: {about:?}");
    assert!(
        about[0].contains("AnthropicCompat::supports_xhigh_effort is off")
            && about[0].contains("ThinkingLevel::Max"),
        "names the flag and the level the model does take: {}",
        about[0]
    );

    // A model that takes the level: nothing.
    let opus_4_7 = at("claude-opus-4-7");
    assert_eq!(
        send_messages(&anthropic, &opus_4_7, ThinkingLevel::XHigh).await,
        "xhigh"
    );
    assert!(warns.about("claude-opus-4-7").is_empty());

    // The id the OpenAI path already warned about, clamped the same way on
    // this protocol: its own warning, naming this protocol's setting.
    let mut shared = at("clamp-log-test-model");
    shared.anthropic = Some(
        yoagent::provider::AnthropicCompat::default()
            .with_xhigh_effort(false)
            .with_max_effort(false),
    );
    assert_eq!(
        send_messages(&anthropic, &shared, ThinkingLevel::XHigh).await,
        "high"
    );
    let both = warns.about("clamp-log-test-model");
    assert_eq!(both.len(), 2, "{both:?}");
    assert!(both[1].contains("AnthropicCompat::supports_xhigh_effort is off"));
    assert!(!both[1].contains("ThinkingLevel::Max"), "{}", both[1]);
}
