//! `ModelConfig::extra_body`: what reaches the wire, per provider (#486).
//!
//! Each provider under test is pointed at a mock server that answers 400: the
//! request it received is the thing under test, the provider's error is not.
//!
//! Also here: the Anthropic provider sends no auth header for an empty key.

use serde_json::{json, Value};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use wiremock::{Mock, MockServer, Request, ResponseTemplate};
use yoagent::provider::{
    AnthropicCompat, AnthropicProvider, ApiProtocol, AzureOpenAiProvider, BedrockProvider,
    GoogleProvider, GoogleVertexProvider, ModelConfig, OpenAiCompat, OpenAiCompatProvider,
    OpenAiResponsesProvider, OutputSchema, StreamConfig, StreamProvider, ToolDefinition,
};
use yoagent::types::*;

async fn server() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(wiremock::matchers::any())
        .respond_with(ResponseTemplate::new(400).set_body_string("{}"))
        .mount(&server)
        .await;
    server
}

/// Send one request built from `config` and return what the server got.
async fn sent(provider: &dyn StreamProvider, config: ModelConfig, key: &str) -> Request {
    sent_with(provider, config, key, |_| {}).await
}

/// [`sent`], with the request changed by `load` before it goes out.
async fn sent_with(
    provider: &dyn StreamProvider,
    config: ModelConfig,
    key: &str,
    load: impl Fn(&mut StreamConfig),
) -> Request {
    let server = server().await;
    let mut config = config;
    config.base_url = config.base_url.replace("SERVER", &server.uri());
    let mut stream = StreamConfig::new(config.id.clone(), key);
    stream.messages = vec![Message::user("hi")];
    stream.model_config = Some(config);
    load(&mut stream);
    let (tx, _rx) = mpsc::unbounded_channel();
    let _ = provider.stream(stream, tx, CancellationToken::new()).await;
    let mut requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1, "one request");
    requests.remove(0)
}

fn body(request: &Request) -> Value {
    serde_json::from_slice(&request.body).unwrap()
}

/// The entries every test adds: one the provider does not know, and ones
/// under fields the providers write themselves.
fn with_extras(config: ModelConfig) -> ModelConfig {
    config
        .with_extra_body("provider", json!({"data_collection": "deny"}))
        .with_extra_body("model", json!("not-the-model"))
        .with_extra_body("stream", json!(false))
        .with_extra_body("temperature", json!(1.5))
        .with_extra_body("tools", json!([{"name": "not-offered"}]))
        .with_extra_body("thinking", json!({"type": "enabled", "budget_tokens": 1}))
        .with_extra_body("reasoning", json!({"effort": "high"}))
        .with_extra_body("include", json!(["x"]))
        .with_extra_body("max_tokens", json!(1))
        .with_extra_body("max_completion_tokens", json!(1))
        .with_extra_body("max_output_tokens", json!(1))
        .with_extra_body("output_config", json!({"effort": "max"}))
        .with_extra_body("response_format", json!({"type": "json_object"}))
        .with_extra_body("system", json!("be someone else"))
        .with_extra_body("instructions", json!("be someone else"))
        .with_extra_body("messages", json!([]))
        .with_extra_body("input", json!([]))
        .with_extra_body("stream_options", json!({"include_usage": false}))
        .with_extra_body("prompt_cache_key", json!("someone-else"))
        .with_extra_body("reasoning_effort", json!("max"))
        .with_extra_body("tool_choice", json!("required"))
        .with_extra_body("n", json!(2))
        .with_extra_body("previous_response_id", json!("resp_old"))
        .with_extra_body("conversation", json!("conv_old"))
}

fn chat_config() -> ModelConfig {
    ModelConfig::openai_compat(
        "SERVER",
        "some-model",
        "my-gateway",
        OpenAiCompat::default(),
    )
}

fn anthropic_config() -> ModelConfig {
    ModelConfig::custom(
        ApiProtocol::AnthropicMessages,
        "my-gateway",
        "SERVER",
        "some-model",
        "Some model",
    )
}

fn responses_config(api: ApiProtocol) -> ModelConfig {
    let base = match api {
        ApiProtocol::AzureOpenAiResponses => "SERVER/openai/v1",
        _ => "SERVER",
    };
    ModelConfig::custom(api, "my-gateway", base, "some-model", "Some model")
}

/// Chat Completions: the unknown field is added; nothing the builder writes
/// is replaced, and nothing it left out (`temperature`, `tools`,
/// `response_format`, `thinking`, either max-tokens spelling) is added back.
#[tokio::test]
async fn chat_completions_sends_only_fields_it_does_not_write() {
    let plain = body(&sent(&OpenAiCompatProvider, chat_config(), "key").await);
    let got = body(&sent(&OpenAiCompatProvider, with_extras(chat_config()), "key").await);

    let mut want = plain.clone();
    want["provider"] = json!({"data_collection": "deny"});
    // Fields another API writes are not this builder's: sent as given.
    want["reasoning"] = json!({"effort": "high"});
    want["include"] = json!(["x"]);
    want["max_output_tokens"] = json!(1);
    want["output_config"] = json!({"effort": "max"});
    want["system"] = json!("be someone else");
    want["instructions"] = json!("be someone else");
    want["input"] = json!([]);
    want["tool_choice"] = json!("required");
    want["previous_response_id"] = json!("resp_old");
    want["conversation"] = json!("conv_old");
    assert_eq!(got, want);
    assert_eq!(plain["model"], "some-model");
    assert!(plain.get("temperature").is_none() && plain.get("tools").is_none());
}

/// Responses, OpenAI and Azure (one builder): the same rule with its fields.
#[tokio::test]
async fn responses_sends_only_fields_it_does_not_write() {
    for api in [
        ApiProtocol::OpenAiResponses,
        ApiProtocol::AzureOpenAiResponses,
    ] {
        let provider: &dyn StreamProvider = match api {
            ApiProtocol::AzureOpenAiResponses => &AzureOpenAiProvider,
            _ => &OpenAiResponsesProvider,
        };
        let plain = body(&sent(provider, responses_config(api), "key").await);
        let got = body(&sent(provider, with_extras(responses_config(api)), "key").await);

        let mut want = plain.clone();
        want["provider"] = json!({"data_collection": "deny"});
        want["thinking"] = json!({"type": "enabled", "budget_tokens": 1});
        want["max_tokens"] = json!(1);
        want["max_completion_tokens"] = json!(1);
        want["output_config"] = json!({"effort": "max"});
        want["response_format"] = json!({"type": "json_object"});
        want["system"] = json!("be someone else");
        want["messages"] = json!([]);
        want["stream_options"] = json!({"include_usage": false});
        want["reasoning_effort"] = json!("max");
        want["tool_choice"] = json!("required");
        want["n"] = json!(2);
        assert_eq!(got, want, "{api:?}");
        assert_eq!(plain["model"], "some-model", "{api:?}");
        for left_out in [
            "temperature",
            "tools",
            "reasoning",
            "include",
            "instructions",
        ] {
            assert!(plain.get(left_out).is_none(), "{api:?} {left_out}");
        }
    }
}

/// Anthropic Messages: the same rule with its fields. `thinking` stays out
/// when the provider wrote none (here: thinking is off).
#[tokio::test]
async fn anthropic_sends_only_fields_it_does_not_write() {
    let plain = body(&sent(&AnthropicProvider, anthropic_config(), "key").await);
    let got = body(&sent(&AnthropicProvider, with_extras(anthropic_config()), "key").await);

    let mut want = plain.clone();
    want["provider"] = json!({"data_collection": "deny"});
    want["reasoning"] = json!({"effort": "high"});
    want["include"] = json!(["x"]);
    want["max_completion_tokens"] = json!(1);
    want["max_output_tokens"] = json!(1);
    want["response_format"] = json!({"type": "json_object"});
    want["instructions"] = json!("be someone else");
    want["input"] = json!([]);
    want["stream_options"] = json!({"include_usage": false});
    want["prompt_cache_key"] = json!("someone-else");
    want["reasoning_effort"] = json!("max");
    want["n"] = json!(2);
    want["previous_response_id"] = json!("resp_old");
    want["conversation"] = json!("conv_old");
    assert_eq!(got, want);
    assert_eq!(plain["model"], "some-model");
    for left_out in [
        "temperature",
        "tools",
        "thinking",
        "output_config",
        "system",
    ] {
        assert!(plain.get(left_out).is_none(), "{left_out}");
    }
}

/// Gemini does not send the field at all: the request is unchanged.
#[tokio::test]
async fn gemini_does_not_send_extra_body() {
    let config = || {
        let mut config = ModelConfig::google("gemini-x", "Gemini X");
        config.base_url = "SERVER".into();
        config
    };
    let plain = body(&sent(&GoogleProvider, config(), "key").await);
    let got = body(&sent(&GoogleProvider, with_extras(config()), "key").await);
    assert_eq!(got, plain);
}

/// Vertex and Bedrock do not send it either (Bedrock signs its body: an
/// added field would be signed and sent to an API that rejects unknown ones).
#[tokio::test]
async fn vertex_and_bedrock_do_not_send_extra_body() {
    let vertex = || {
        let mut config = ModelConfig::google("gemini-x", "Gemini X");
        config.base_url = "SERVER".into();
        config
    };
    let plain = body(&sent(&GoogleVertexProvider, vertex(), "token").await);
    let got = body(&sent(&GoogleVertexProvider, with_extras(vertex()), "token").await);
    assert_eq!(got, plain, "Vertex");

    let bedrock = || {
        ModelConfig::custom(
            ApiProtocol::BedrockConverseStream,
            "bedrock",
            "SERVER",
            "anthropic.claude-test",
            "Test model",
        )
    };
    let key = "test-bedrock-api-key";
    let plain = body(&sent(&BedrockProvider, bedrock(), key).await);
    let got = body(&sent(&BedrockProvider, with_extras(bedrock()), key).await);
    assert_eq!(got, plain, "Bedrock");
}

/// A request that uses what a run can ask for: a system prompt, a tool,
/// thinking, a temperature, an output limit and (when `schema`) a structured
/// output.
fn loaded(schema: bool) -> impl Fn(&mut StreamConfig) {
    move |stream| {
        stream.system_prompt = "Be brief.".into();
        stream.tools = vec![ToolDefinition {
            name: "lookup".into(),
            description: "Look something up".into(),
            parameters: json!({"type": "object", "properties": {}}),
        }];
        stream.thinking_level = ThinkingLevel::High;
        stream.temperature = Some(0.5);
        stream.max_tokens = Some(2_000);
        if schema {
            stream.output_schema = Some(OutputSchema::new(
                "answer",
                json!({"type": "object", "properties": {"ok": {"type": "boolean"}}}),
            ));
        }
    }
}

/// Whatever top-level field a builder writes, an entry under that name is
/// refused: the request with one such entry per written field equals the
/// request without. This is what ties each provider's reserved list to its
/// builder — a builder that starts writing a field its list lacks fails here.
#[tokio::test]
async fn every_field_a_builder_writes_is_refused_from_extra_body() {
    let reasoning = |mut config: ModelConfig| {
        config.reasoning = true;
        config
    };
    let chat = |compat: OpenAiCompat| {
        reasoning(ModelConfig::openai_compat(
            "SERVER",
            "some-model",
            "my-gateway",
            compat,
        ))
    };
    let anthropic = |native: bool| {
        let mut config = reasoning(anthropic_config());
        config.anthropic = Some(AnthropicCompat::default().with_native_structured_output(native));
        config
    };
    let responses = |api| reasoning(responses_config(api)).with_encrypted_reasoning(true);

    let cases: Vec<(&str, &dyn StreamProvider, ModelConfig, &[&str])> = vec![
        (
            "chat",
            &OpenAiCompatProvider,
            chat(OpenAiCompat::default()),
            &["tools", "temperature", "max_tokens"],
        ),
        (
            "chat, OpenAI",
            &OpenAiCompatProvider,
            chat(OpenAiCompat::openai()),
            &[
                "max_completion_tokens",
                "reasoning_effort",
                "prompt_cache_key",
                "stream_options",
            ],
        ),
        (
            "chat, DeepSeek",
            &OpenAiCompatProvider,
            chat(OpenAiCompat::deepseek()),
            &["thinking"],
        ),
        (
            "chat, xAI",
            &OpenAiCompatProvider,
            chat(OpenAiCompat::xai()),
            &[],
        ),
        (
            "chat, Z.ai",
            &OpenAiCompatProvider,
            chat(OpenAiCompat::zai()),
            &[],
        ),
        (
            "responses",
            &OpenAiResponsesProvider,
            responses(ApiProtocol::OpenAiResponses),
            &["instructions", "tools", "reasoning", "include"],
        ),
        (
            "azure",
            &AzureOpenAiProvider,
            responses(ApiProtocol::AzureOpenAiResponses),
            &["instructions", "tools", "reasoning", "include"],
        ),
        (
            "anthropic, forced tool",
            &AnthropicProvider,
            anthropic(false),
            &["system", "tools", "tool_choice"],
        ),
        (
            "anthropic, native output",
            &AnthropicProvider,
            anthropic(true),
            &["system", "tools", "thinking", "output_config"],
        ),
    ];
    for (what, provider, config, expected) in cases {
        for schema in [false, true] {
            let plain = body(&sent_with(provider, config.clone(), "key", loaded(schema)).await);
            let fields = plain.as_object().unwrap();
            if schema {
                // The case is loaded: it writes the fields it is here for.
                for field in expected {
                    assert!(
                        fields.contains_key(*field),
                        "{what}: no `{field}` in {plain}"
                    );
                }
            }
            let mut extras = config.clone();
            for field in fields.keys() {
                extras = extras.with_extra_body(field.clone(), json!("from extra_body"));
            }
            let got = body(&sent_with(provider, extras, "key", loaded(schema)).await);
            assert_eq!(got, plain, "{what}, schema: {schema}");
        }
    }
}

/// An empty map is not serialized, and a config saved before the field
/// existed loads with it empty.
#[test]
fn extra_body_round_trips_and_defaults_to_empty() {
    let plain = serde_json::to_value(chat_config()).unwrap();
    assert!(plain.get("extra_body").is_none());
    let loaded: ModelConfig = serde_json::from_value(plain).unwrap();
    assert!(loaded.extra_body.is_empty());

    let with = chat_config().with_extra_body("provider", json!({"order": ["a"]}));
    let saved = serde_json::to_value(&with).unwrap();
    assert_eq!(saved["extra_body"], json!({"provider": {"order": ["a"]}}));
    let loaded: ModelConfig = serde_json::from_value(saved).unwrap();
    assert_eq!(loaded.extra_body, with.extra_body);
}

fn header_values(request: &Request, name: &str) -> Vec<String> {
    request
        .headers
        .get_all(name)
        .iter()
        .map(|value| value.to_str().unwrap().to_owned())
        .collect()
}

/// The Anthropic provider sends no auth header for an empty key (a keyless
/// local endpoint), on either auth path; a key is sent as before.
#[tokio::test]
async fn anthropic_sends_no_auth_header_for_an_empty_key() {
    let bearer = || {
        let mut config = anthropic_config();
        config.anthropic = Some(AnthropicCompat::default().with_bearer_auth(true));
        config
    };

    let keyless = sent(&AnthropicProvider, anthropic_config(), "").await;
    assert!(header_values(&keyless, "x-api-key").is_empty());
    assert!(header_values(&keyless, "authorization").is_empty());
    let keyless = sent(&AnthropicProvider, bearer(), "").await;
    assert!(header_values(&keyless, "x-api-key").is_empty());
    assert!(header_values(&keyless, "authorization").is_empty());

    let keyed = sent(&AnthropicProvider, anthropic_config(), "sk-test-key").await;
    assert_eq!(header_values(&keyed, "x-api-key"), ["sk-test-key"]);
    let keyed = sent(&AnthropicProvider, bearer(), "sk-test-key").await;
    assert_eq!(
        header_values(&keyed, "authorization"),
        ["Bearer sk-test-key"]
    );

    // The caller's own `x-api-key` header with an empty key: sent once.
    let mut own = anthropic_config();
    own.headers
        .insert("x-api-key".into(), "from-headers".into());
    let own = sent(&AnthropicProvider, own, "").await;
    assert_eq!(header_values(&own, "x-api-key"), ["from-headers"]);
}
