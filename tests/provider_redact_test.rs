//! A credential a request carries never reaches an error or a log through
//! server text (#487): a gateway may echo the `Authorization` header, the
//! key, or the URL in an error body.
//!
//! Each provider is pointed at a mock server whose answer quotes the
//! request's own credentials, and the returned error and everything logged
//! are searched for them.
//!
//! Its own binary: it installs a process-wide log subscriber, so every line
//! any test logs is captured (a thread-local one misses lines whose callsite
//! another thread registered first).

use std::io;
use std::sync::{Arc, Mutex, OnceLock};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use wiremock::{Mock, MockServer, ResponseTemplate};
use yoagent::provider::{
    AnthropicProvider, ApiProtocol, AzureOpenAiProvider, BedrockProvider, GoogleProvider,
    GoogleVertexProvider, ModelConfig, OpenAiCompat, OpenAiCompatProvider, OpenAiResponsesProvider,
    ProviderError, StreamConfig, StreamProvider,
};
use yoagent::types::*;

/// Everything logged by this process so far.
fn logs() -> String {
    static LOG: OnceLock<Arc<Mutex<Vec<u8>>>> = OnceLock::new();
    struct Sink(Arc<Mutex<Vec<u8>>>);
    impl io::Write for Sink {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let log = LOG.get_or_init(|| {
        let log = Arc::new(Mutex::new(Vec::new()));
        let sink = log.clone();
        tracing_subscriber::fmt()
            .with_ansi(false)
            .with_max_level(tracing::Level::TRACE)
            .with_writer(move || Sink(sink.clone()))
            .init();
        log
    });
    let bytes = log.lock().unwrap().clone();
    String::from_utf8_lossy(&bytes).into_owned()
}

const ALL: [ApiProtocol; 7] = [
    ApiProtocol::AnthropicMessages,
    ApiProtocol::OpenAiCompletions,
    ApiProtocol::OpenAiResponses,
    ApiProtocol::AzureOpenAiResponses,
    ApiProtocol::GoogleGenerativeAi,
    ApiProtocol::GoogleVertex,
    ApiProtocol::BedrockConverseStream,
];

fn provider(api: ApiProtocol) -> &'static dyn StreamProvider {
    match api {
        ApiProtocol::AnthropicMessages => &AnthropicProvider,
        ApiProtocol::OpenAiCompletions => &OpenAiCompatProvider,
        ApiProtocol::OpenAiResponses => &OpenAiResponsesProvider,
        ApiProtocol::AzureOpenAiResponses => &AzureOpenAiProvider,
        ApiProtocol::GoogleGenerativeAi => &GoogleProvider,
        ApiProtocol::GoogleVertex => &GoogleVertexProvider,
        ApiProtocol::BedrockConverseStream => &BedrockProvider,
        other => panic!("no provider for {other:?}"),
    }
}

fn config(api: ApiProtocol, base: &str) -> ModelConfig {
    let base = match api {
        ApiProtocol::AzureOpenAiResponses => format!("{base}/openai/v1"),
        _ => base.to_owned(),
    };
    let mut config = ModelConfig::custom(api, "gateway", base, "some-model", "Some model");
    if api == ApiProtocol::OpenAiCompletions {
        config.compat = Some(OpenAiCompat::default());
    }
    config
}

/// A key each provider accepts as given (Bedrock checks the shape of an API
/// key), unique per `tag` so a leak names its test.
fn key_for(api: ApiProtocol, tag: &str) -> String {
    match api {
        ApiProtocol::BedrockConverseStream => format!("bedrock-api-key-c2VjcmV0{tag}"),
        _ => format!("sk-secret-{tag}"),
    }
}

/// Send one request to a server that answers `status` with `body`.
async fn ask(
    api: ApiProtocol,
    key: &str,
    headers: &[(&str, &str)],
    status: u16,
    content_type: &str,
    body: String,
) -> Result<Message, ProviderError> {
    let server = MockServer::start().await;
    Mock::given(wiremock::matchers::any())
        .respond_with(ResponseTemplate::new(status).set_body_raw(body, content_type))
        .mount(&server)
        .await;
    let mut config = config(api, &server.uri());
    for (name, value) in headers {
        config.headers.insert((*name).into(), (*value).into());
    }
    let mut stream = StreamConfig::new(config.id.clone(), key);
    stream.messages = vec![Message::user("hi")];
    stream.model_config = Some(config);
    let (tx, _rx) = mpsc::unbounded_channel();
    provider(api)
        .stream(stream, tx, CancellationToken::new())
        .await
}

fn error_text(result: Result<Message, ProviderError>) -> String {
    match result {
        Err(e) => e.to_string(),
        Ok(Message::Assistant { error_message, .. }) => {
            error_message.expect("the turn reports an error")
        }
        Ok(other) => panic!("{other:?}"),
    }
}

/// Every provider, every non-2xx class (auth, rate limit — which logs the
/// body — and a plain API error): the key and a credential header's value,
/// echoed in the body, are in neither the error nor the logs.
#[tokio::test]
async fn an_echoed_key_is_not_in_the_error_or_the_logs() {
    logs();
    for api in ALL {
        for status in [401, 429, 400, 500] {
            let tag = format!("{api:?}{status}").replace(['(', ')'], "");
            let key = key_for(api, &tag);
            let header = format!("hdr-secret-{tag}");
            let body = format!(
                r#"{{"error": {{"message": "refused: Authorization: Bearer {key}; x-extra-token: {header}"}}}}"#
            );
            let result = ask(
                api,
                &key,
                &[("x-extra-token", &header), ("x-trace", "trace-visible-1")],
                status,
                "application/json",
                body,
            )
            .await;
            let err = result.expect_err("a non-2xx answer is an error");
            let text = err.to_string();
            assert!(!text.contains(&key), "{api:?} {status}: {text}");
            assert!(!text.contains(&header), "{api:?} {status}: {text}");
            if !matches!(err, ProviderError::RateLimited { .. }) {
                assert!(text.contains("[redacted]"), "{api:?} {status}: {text}");
            }
            let logged = logs();
            assert!(!logged.contains(&key), "{api:?} {status}: key in the logs");
            assert!(
                !logged.contains(&header),
                "{api:?} {status}: header in the logs"
            );
        }
    }
    // The rate-limit path logs the body it does not return: redacted there.
    assert!(logs().contains("[redacted]"));
}

/// An error sent inside a 200 stream is treated the same.
#[tokio::test]
async fn an_echoed_key_in_a_stream_error_is_redacted() {
    logs();
    type Body = fn(&str) -> String;
    let cases: [(ApiProtocol, Body); 4] = [
        (ApiProtocol::AnthropicMessages, |key| {
            format!(
                "event: error\ndata: {{\"type\":\"error\",\"error\":{{\"type\":\"api_error\",\"message\":\"bad {key}\"}}}}\n\n"
            )
        }),
        (ApiProtocol::OpenAiCompletions, |key| {
            format!(
                "data: {{\"error\":{{\"message\":\"bad {key}\",\"type\":\"server_error\"}}}}\n\n"
            )
        }),
        (ApiProtocol::OpenAiResponses, |key| {
            format!(
                "event: error\ndata: {{\"type\":\"error\",\"code\":\"server_error\",\"message\":\"bad {key}\"}}\n\n"
            )
        }),
        (ApiProtocol::GoogleGenerativeAi, |key| {
            format!(
                "data: {{\"error\":{{\"code\":500,\"message\":\"bad {key}\",\"status\":\"INTERNAL\"}}}}\n\n"
            )
        }),
    ];
    for (api, body) in cases {
        let key = key_for(api, &format!("stream{api:?}"));
        let result = ask(api, &key, &[], 200, "text/event-stream", body(&key)).await;
        let text = error_text(result);
        assert!(!text.contains(&key), "{api:?}: {text}");
        assert!(text.contains("[redacted]"), "{api:?}: {text}");
        assert!(!logs().contains(&key), "{api:?}: key in the logs");
    }
}

/// A malformed event that quotes the key (in the payload, or in the parser's
/// own message about it) is logged without it.
#[tokio::test]
async fn a_malformed_event_quoting_the_key_is_logged_without_it() {
    logs();
    let key = key_for(ApiProtocol::AnthropicMessages, "malformed");
    let body = format!(
        "event: content_block_start\ndata: {{\"type\":\"content_block_start\",\"index\":\"{key}\"}}\n\n\
         event: message_stop\ndata: {{\"type\":\"message_stop\"}}\n\n"
    );
    let _ = ask(
        ApiProtocol::AnthropicMessages,
        &key,
        &[],
        200,
        "text/event-stream",
        body,
    )
    .await;
    let logged = logs();
    assert!(!logged.contains(&key), "key in the logs");
    assert!(
        logged.contains("content_block_start does not parse"),
        "{logged}"
    );
}

/// Only configured values of eight characters or more are replaced: a
/// placeholder key and ordinary words about bearer auth stay as written.
#[tokio::test]
async fn short_keys_and_ordinary_words_are_left_alone() {
    logs();
    let said = "Incorrect API key provided. You can find your key in the test console; \
                pass it using Bearer auth (i.e. Authorization: Bearer YOUR_KEY). \
                max_tokens is too large for the latest model";
    for key in ["test", "x", "EMPTY", ""] {
        for api in [
            ApiProtocol::OpenAiCompletions,
            ApiProtocol::AnthropicMessages,
        ] {
            let body = format!(r#"{{"error": {{"message": "{said}"}}}}"#);
            let result = ask(api, key, &[], 401, "application/json", body).await;
            let text = result.expect_err("401").to_string();
            assert!(text.contains(said), "{api:?} key {key:?}: {text}");
            assert!(!text.contains("[redacted]"), "{api:?} key {key:?}: {text}");
        }
    }
}

/// A provider URL's path and a gateway's routing headers are ordinary
/// words: an error that quotes them stays readable, while a key in the
/// query is replaced.
#[tokio::test]
async fn url_paths_and_routing_headers_stay_readable() {
    logs();
    let api = ApiProtocol::OpenAiCompletions;
    let said = "The deployment my-deployment-name under /openai/deployments was not found \
                for provider anthropic (trace trace-visible-1, api-version 2024-10-21); \
                key query-key-12345678";
    let server = MockServer::start().await;
    Mock::given(wiremock::matchers::any())
        .respond_with(ResponseTemplate::new(404).set_body_raw(
            format!(r#"{{"error": {{"message": "{said}"}}}}"#),
            "application/json",
        ))
        .mount(&server)
        .await;
    let mut config = config(api, &server.uri());
    config.base_url = format!(
        "{}/openai/deployments/my-deployment-name?api-version=2024-10-21&api_key=query-key-12345678",
        server.uri()
    );
    config
        .headers
        .insert("x-portkey-provider".into(), "anthropic".into());
    config
        .headers
        .insert("x-trace".into(), "trace-visible-1".into());
    let mut stream = StreamConfig::new(config.id.clone(), key_for(api, "paths"));
    stream.messages = vec![Message::user("hi")];
    stream.model_config = Some(config);
    let (tx, _rx) = mpsc::unbounded_channel();
    let text = provider(api)
        .stream(stream, tx, CancellationToken::new())
        .await
        .expect_err("404")
        .to_string();
    let kept = said.replace("query-key-12345678", "[redacted]");
    assert!(text.contains(&kept), "{text}");
    assert!(
        !logs().contains("query-key-12345678"),
        "the query key is in the logs"
    );
}

/// One secret that begins another: the longer goes first, so no tail of it
/// is left behind.
#[tokio::test]
async fn a_secret_that_begins_another_leaves_nothing_behind() {
    logs();
    let key = "sk-overlap-12345678";
    let header = "sk-overlap-12345678-and-a-longer-tail";
    let body = format!(r#"{{"error": {{"message": "got {header} and {key}"}}}}"#);
    let result = ask(
        ApiProtocol::OpenAiCompletions,
        key,
        &[("x-api-key", header)],
        400,
        "application/json",
        body,
    )
    .await;
    let text = result.expect_err("400").to_string();
    assert!(text.contains("got [redacted] and [redacted]"), "{text}");
}

/// Redaction does not change how an error is classified.
#[tokio::test]
async fn redaction_does_not_change_the_classification() {
    logs();
    let api = ApiProtocol::OpenAiCompletions;
    let key = key_for(api, "classify");
    let said = |text: &str| format!(r#"{{"error": {{"message": "{text} (key {key})"}}}}"#);

    let overflow = ask(
        api,
        &key,
        &[],
        400,
        "application/json",
        said("This model's maximum context length is 8192 tokens"),
    )
    .await
    .expect_err("400");
    assert!(
        matches!(overflow, ProviderError::ContextOverflow { .. }),
        "{overflow:?}"
    );
    assert!(!overflow.to_string().contains(&key), "{overflow}");

    let limited = ask(api, &key, &[], 429, "application/json", said("slow down"))
        .await
        .expect_err("429");
    assert!(
        matches!(limited, ProviderError::RateLimited { .. }),
        "{limited:?}"
    );

    let auth = ask(api, &key, &[], 401, "application/json", said("bad key"))
        .await
        .expect_err("401");
    assert!(matches!(auth, ProviderError::Auth(_)), "{auth:?}");
    assert!(!auth.to_string().contains(&key), "{auth}");
}
