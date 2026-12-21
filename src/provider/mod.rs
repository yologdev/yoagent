pub mod anthropic;
pub mod azure_openai;
pub mod bedrock;
mod eventstream;
pub mod google;
pub mod google_vertex;
mod limits;
pub mod mock;
pub mod model;
pub mod openai_compat;
pub mod openai_responses;
pub mod prices;
pub mod registry;
mod responses_request;
mod responses_stream;
mod sigv4;
mod sse;
pub mod tool_args;
pub mod traits;
pub mod turn_hook;

pub use anthropic::AnthropicProvider;
pub use azure_openai::AzureOpenAiProvider;
pub use bedrock::BedrockProvider;
pub use google::GoogleProvider;
pub use google_vertex::GoogleVertexProvider;
pub use limits::ModelLimits;
pub use mock::MockProvider;
pub use model::{
    AnthropicCompat, ApiProtocol, ContextTier, CostConfig, GoogleCompat, ModelConfig, OpenAiCompat,
    ReasoningEffortCeiling,
};
pub use openai_compat::OpenAiCompatProvider;
pub use openai_responses::OpenAiResponsesProvider;
#[cfg(feature = "native")]
pub use prices::LivePrices;
pub use prices::{
    CacheOptions, CacheProblem, CachedPrices, FetchOptions, FetchReport, PriceChange, PriceEntry,
    PriceError, PriceOrigin, PriceSource, PriceTable, SkippedModel, DEFAULT_FETCH_TIMEOUT,
    PRICED_PROVIDERS, PRICES_ENV_VAR, PRICE_SCHEMA_VERSION,
};
pub(crate) use registry::resolve_api_key_or_warn;
pub use registry::{api_key_variables, resolve_api_key, ProviderRegistry};
pub use tool_args::{parse_tool_arguments, unparsed_tool_arguments, UNPARSED_ARGUMENTS_KEY};
pub use traits::*;
pub use turn_hook::TurnHookProvider;

/// Add a [`ModelConfig::extra_body`](model::ModelConfig::extra_body) to a
/// request body: every entry except those under a `reserved` key.
///
/// `reserved` is the fixed list of top-level fields that provider's builder
/// can write, whether or not it wrote them for this request: a field it left
/// out on purpose (`temperature` for a model that refuses it, `thinking`
/// beside a forced tool) must not come back through here. A refused entry is
/// logged once per provider and key.
pub(crate) fn merge_extra_body(
    model_config: Option<&model::ModelConfig>,
    body: &mut serde_json::Value,
    api: &'static str,
    reserved: &[&str],
) {
    let extra = match model_config.map(|config| &config.extra_body) {
        Some(extra) if !extra.is_empty() => extra,
        _ => return,
    };
    let Some(fields) = body.as_object_mut() else {
        return;
    };
    for (key, value) in extra {
        if reserved.contains(&key.as_str()) {
            if first_extra_body_warning(api, key) {
                tracing::warn!(
                    api,
                    key = key.as_str(),
                    "ModelConfig::extra_body: `{key}` is a field the {api} provider writes itself; \
                     the entry is not sent"
                );
            }
            continue;
        }
        fields.insert(key.clone(), value.clone());
    }
}

/// Say, once per provider, that it does not send
/// [`ModelConfig::extra_body`](model::ModelConfig::extra_body): a setting
/// the caller made is being left out.
pub(crate) fn warn_extra_body_ignored(
    model_config: Option<&model::ModelConfig>,
    api: &'static str,
) {
    if model_config.is_some_and(|config| !config.extra_body.is_empty())
        && first_extra_body_warning(api, "")
    {
        tracing::warn!(
            api,
            "ModelConfig::extra_body is not sent by the {api} provider; its entries are ignored"
        );
    }
}

fn first_extra_body_warning(api: &str, key: &str) -> bool {
    use std::collections::HashSet;
    use std::sync::{Mutex, OnceLock};
    static WARNED: OnceLock<Mutex<HashSet<(String, String)>>> = OnceLock::new();
    WARNED
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert((api.to_owned(), key.to_owned()))
}

/// The text of a tool result as one string: every non-empty text block, in
/// order, joined with `"\n"`; images and other blocks are left out (each
/// provider sends images its own way).
///
/// Providers that send a text-only tool result as a single string must send
/// all of it: a tool may answer in several blocks (MCP servers do — ESLint's
/// sends an intro line, the findings and a closing note), and taking only the
/// first block showed the model the intro and nothing else.
pub(crate) fn tool_result_text(content: &[crate::types::Content]) -> String {
    let texts: Vec<&str> = content
        .iter()
        .filter_map(|c| match c {
            crate::types::Content::Text { text } if !text.is_empty() => Some(text.as_str()),
            _ => None,
        })
        .collect();
    texts.join("\n")
}

/// Merge each message into the one before it when both have the same `role`,
/// appending its `key` array (`"content"` on Bedrock, `"parts"` on Gemini).
///
/// Bedrock's Converse and Gemini require user and assistant/model turns to
/// alternate, and a turn's tool results to arrive together, in one message.
/// The loop keeps one `Message::ToolResult` per call (and may put a steering
/// message, a stop marker or a compaction summary right after them), so these
/// builders produce one wire message per result. Merging keeps every block in
/// order: the results first, in call order, then whatever followed them.
///
/// A message whose `key` array is empty is dropped first, of either role:
/// both APIs reject an empty message, and a turn that errored, was refused or
/// was cancelled with no content (the loop's error message is one empty text
/// block, which the builders filter), or whose only content is thinking the
/// provider does not replay, would otherwise be one. Its neighbours then
/// merge, so the roles still alternate (#369). A first message dropped this
/// way can leave an assistant turn first, which Bedrock rejects — as it
/// rejected the empty message before.
pub(crate) fn merge_same_role(
    messages: Vec<serde_json::Value>,
    key: &str,
) -> Vec<serde_json::Value> {
    let mut merged: Vec<serde_json::Value> = Vec::with_capacity(messages.len());
    for message in messages {
        if message
            .get(key)
            .and_then(serde_json::Value::as_array)
            .is_some_and(Vec::is_empty)
        {
            continue;
        }
        if let Some(last) = merged.last_mut() {
            if last.get("role") == message.get("role") {
                let from = message.get(key).and_then(serde_json::Value::as_array);
                if let (Some(into), Some(from)) = (
                    last.get_mut(key).and_then(serde_json::Value::as_array_mut),
                    from,
                ) {
                    into.extend(from.iter().cloned());
                    continue;
                }
            }
        }
        merged.push(message);
    }
    merged
}

/// A conversation with a parallel tool call: the user's request, an assistant
/// turn calling two tools, both results, then a steering message — four user
/// role messages in a row once results are user turns on the wire.
#[cfg(test)]
pub(crate) fn parallel_tool_conversation() -> Vec<crate::types::Message> {
    use crate::types::{Content, Message, StopReason, Usage};
    let result = |id: &str, name: &str, text: &str| Message::ToolResult {
        tool_call_id: id.into(),
        tool_name: name.into(),
        content: vec![Content::Text { text: text.into() }],
        is_error: false,
        timestamp: 0,
    };
    vec![
        Message::user("look at both files"),
        Message::assistant(
            vec![
                Content::tool_call("call-a", "read_file", serde_json::json!({"path": "a.rs"})),
                Content::tool_call("call-b", "read_file", serde_json::json!({"path": "b.rs"})),
            ],
            StopReason::ToolUse,
            "m",
            "p",
            Usage::default(),
        ),
        result("call-a", "read_file", "fn a() {}"),
        result("call-b", "read_file", "fn b() {}"),
        Message::user("also check c.rs"),
    ]
}

#[cfg(test)]
mod merge_same_role_tests {
    use super::merge_same_role;
    use serde_json::json;

    /// An empty message is dropped, first, in the middle or last, and its
    /// neighbours merge: an assistant turn that errored with no content
    /// between two user turns leaves one user message (#369).
    #[test]
    fn empty_messages_are_dropped_and_their_neighbours_merge() {
        let merged = merge_same_role(
            vec![
                json!({"role": "user", "parts": []}),
                json!({"role": "user", "parts": [{"text": "1"}]}),
                json!({"role": "model", "parts": []}),
                json!({"role": "user", "parts": [{"text": "2"}]}),
                json!({"role": "model", "parts": [{"text": "3"}]}),
                json!({"role": "model", "parts": []}),
            ],
            "parts",
        );
        assert_eq!(
            merged,
            vec![
                json!({"role": "user", "parts": [{"text": "1"}, {"text": "2"}]}),
                json!({"role": "model", "parts": [{"text": "3"}]}),
            ]
        );
    }

    /// An empty user message is dropped too, and the model turns around it
    /// then merge (#369).
    #[test]
    fn an_empty_user_message_is_dropped() {
        let merged = merge_same_role(
            vec![
                json!({"role": "user", "content": [{"text": "a"}]}),
                json!({"role": "assistant", "content": [{"text": "x"}]}),
                json!({"role": "user", "content": []}),
                json!({"role": "assistant", "content": [{"text": "y"}]}),
            ],
            "content",
        );
        assert_eq!(
            merged,
            vec![
                json!({"role": "user", "content": [{"text": "a"}]}),
                json!({"role": "assistant", "content": [{"text": "x"}, {"text": "y"}]}),
            ]
        );
    }

    #[test]
    fn adjacent_same_role_messages_become_one_in_order() {
        let merged = merge_same_role(
            vec![
                json!({"role": "user", "content": [{"text": "1"}]}),
                json!({"role": "assistant", "content": [{"text": "2"}]}),
                json!({"role": "user", "content": []}),
                json!({"role": "user", "content": [{"text": "3"}]}),
                json!({"role": "user", "content": [{"text": "4"}, {"text": "5"}]}),
                json!({"role": "user", "content": []}),
                json!({"role": "assistant", "content": [{"text": "6"}]}),
                json!({"role": "assistant", "content": [{"text": "7"}]}),
                // Without the key: kept as it is, never given a `null` one.
                json!({"role": "user"}),
                json!({"role": "user", "content": [{"text": "8"}]}),
            ],
            "content",
        );
        assert_eq!(
            merged,
            vec![
                json!({"role": "user", "content": [{"text": "1"}]}),
                json!({"role": "assistant", "content": [{"text": "2"}]}),
                json!({"role": "user", "content": [{"text": "3"}, {"text": "4"}, {"text": "5"}]}),
                json!({"role": "assistant", "content": [{"text": "6"}, {"text": "7"}]}),
                json!({"role": "user"}),
                json!({"role": "user", "content": [{"text": "8"}]}),
            ]
        );
    }
}

/// An error and its causes, each after a `: `.
pub(crate) fn with_causes(e: &(dyn std::error::Error + 'static)) -> String {
    std::iter::successors(Some(e), |c| c.source())
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(": ")
}

/// Why the HTTP client could not be built, with its causes and what usually
/// fixes it. On Linux and other non-Apple Unix, TLS loads its CA roots when
/// the client is built (rustls-platform-verifier, through
/// rustls-native-certs): `SSL_CERT_FILE` / `SSL_CERT_DIR` naming nothing
/// that loads, or a host with no CA bundle at all, fails there.
pub(crate) fn client_build_error_text(e: &reqwest::Error) -> String {
    format!(
        "cannot build the HTTP client ({}). Usually the CA certificates: SSL_CERT_FILE / \
         SSL_CERT_DIR, if set, must name PEM certificates (a file, or directories of them) \
         that load; if neither is set, install the system's CA bundle (e.g. \
         ca-certificates), point SSL_CERT_FILE at one, or have the program add its own \
         with yoagent::tls::add_root_certificates.",
        with_causes(e)
    )
}

/// The HTTP client for one provider request. `reqwest::Client::new()`
/// panics when the client cannot be built (a CA bundle that loads no
/// certificates), which took down the task running the agent; this is an
/// error instead, not retried.
///
/// Redirects are followed only within the request's own origin
/// ([`same_origin_redirects`]). reqwest's default follows any redirect and,
/// on a cross-origin hop, strips only `Authorization`, `Cookie` and
/// `Proxy-Authorization`. Another host received every other header — the
/// key in Anthropic's `x-api-key`, Azure's `api-key`, Gemini's
/// `x-goog-api-key`, Bedrock's `x-amz-security-token`, any in
/// `ModelConfig::headers` — and, on a 307/308, the prompt too
/// (yoyo-evolve#1181). wasm32 has no redirect policy; the host's `fetch`
/// follows redirects itself.
pub(crate) fn http_client() -> Result<reqwest::Client, ProviderError> {
    let builder = crate::tls::with_added_roots(reqwest::Client::builder());
    #[cfg(not(target_arch = "wasm32"))]
    let builder = builder.redirect(same_origin_redirects(
        "refused, so the request and its key do not go there",
    ));
    builder
        .build()
        .map_err(|e| ProviderError::Other(client_build_error_text(&e)))
}

/// A redirect policy following redirects only to the first URL's origin
/// (scheme, host and port: `https` to `http` is another origin), up to 10.
/// Any other is an error naming the target's origin, then `refused`
/// (what refusing it protects). Shared by the providers, the decision
/// backends and the MCP HTTP transport's default.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn same_origin_redirects(refused: &'static str) -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(move |attempt| {
        if attempt.previous().len() > 10 {
            return attempt.error(RedirectRefused("more than 10 redirects".into()));
        }
        let Some(origin) = attempt.previous().first().map(|from| from.origin()) else {
            return attempt.follow();
        };
        if attempt.url().origin() == origin {
            attempt.follow()
        } else {
            let to = attempt.url().origin().ascii_serialization();
            let from = origin.ascii_serialization();
            attempt.error(RedirectRefused(format!(
                "the server redirected to {to}, outside {from}; {refused}"
            )))
        }
    })
}

/// Why a redirect was not followed (the source of reqwest's redirect error).
#[cfg(not(target_arch = "wasm32"))]
#[derive(Debug)]
pub(crate) struct RedirectRefused(pub(crate) String);

#[cfg(not(target_arch = "wasm32"))]
impl std::fmt::Display for RedirectRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl std::error::Error for RedirectRefused {}

/// A provider request's `send()` failure. A request reqwest could not build
/// (a malformed URL) or a redirect refused by [`same_origin_redirects`] is
/// [`ProviderError::Other`]: retrying cannot fix it, and a refused redirect
/// retried would knock on the same door again. Anything else is
/// [`ProviderError::Network`], retried. The text names the request's
/// origin but leaves out the rest of its URL, which may carry a key
/// (Gemini's once did).
pub(crate) fn send_error(provider: &str, e: reqwest::Error) -> ProviderError {
    // The origin names the host that failed; the rest of the URL is left out.
    let at = e
        .url()
        .map(|u| format!(" ({})", u.origin().ascii_serialization()))
        .unwrap_or_default();
    let e = e.without_url();
    if e.is_builder() {
        ProviderError::Other(format!("could not build the {provider} request{at}: {e}"))
    } else if e.is_redirect() {
        ProviderError::Other(format!("{provider}: {}", with_causes(&e)))
    } else {
        // With its causes: "error sending request" alone would not say
        // whether DNS, the connection or TLS failed.
        ProviderError::Network(format!("{provider}{at}: {}", with_causes(&e)))
    }
}

/// What a model without image input is sent in place of an image.
pub(crate) const IMAGE_NOT_SENT: &str =
    "[An image was here; this model takes no image input, so it was not sent.]";

/// Replace every image in `messages` with [`IMAGE_NOT_SENT`], for a model
/// without image input ([`ModelConfig::image_input`] off): it would refuse
/// the request, and every later one too, since the image stays in the
/// history.
pub(crate) fn images_as_text(messages: &mut [crate::types::Message]) {
    use crate::types::{Content, Message};
    let mut replaced = 0;
    for message in messages.iter_mut() {
        let content = match message {
            Message::User { content, .. }
            | Message::Assistant { content, .. }
            | Message::ToolResult { content, .. } => content,
        };
        for block in content.iter_mut() {
            if matches!(block, Content::Image { .. }) {
                *block = Content::Text {
                    text: IMAGE_NOT_SENT.into(),
                };
                replaced += 1;
            }
        }
    }
    if replaced > 0 {
        tracing::debug!(
            images = replaced,
            "images sent as a note: the model config has image_input off"
        );
    }
}

#[cfg(test)]
mod images_as_text_tests {
    use super::{images_as_text, IMAGE_NOT_SENT};
    use crate::types::{Content, Message, StopReason, Usage};

    #[test]
    fn every_image_becomes_the_note_and_text_stays() {
        let image = || Content::Image {
            data: "AAAA".into(),
            mime_type: "image/png".into(),
        };
        let mut messages = vec![
            Message::User {
                content: vec![
                    Content::Text {
                        text: "look".into(),
                    },
                    image(),
                ],
                timestamp: 0,
            },
            Message::assistant(vec![image()], StopReason::Stop, "m", "p", Usage::default()),
            Message::ToolResult {
                tool_call_id: "c".into(),
                tool_name: "t".into(),
                content: vec![image()],
                is_error: false,
                timestamp: 0,
            },
        ];
        images_as_text(&mut messages);
        let texts: Vec<String> = messages
            .iter()
            .flat_map(|m| match m {
                Message::User { content, .. }
                | Message::Assistant { content, .. }
                | Message::ToolResult { content, .. } => content.iter(),
            })
            .map(|c| match c {
                Content::Text { text } => text.clone(),
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(
            texts,
            ["look", IMAGE_NOT_SENT, IMAGE_NOT_SENT, IMAGE_NOT_SENT]
        );
    }
}

#[cfg(test)]
mod tool_result_text_tests {
    use super::tool_result_text;
    use crate::types::Content;

    #[test]
    fn joins_every_text_block_in_order_and_skips_images() {
        let content = vec![
            Content::Text {
                text: "intro".into(),
            },
            Content::Image {
                data: "AAAA".into(),
                mime_type: "image/png".into(),
            },
            Content::Text { text: "".into() },
            Content::Text {
                text: "findings".into(),
            },
        ];
        assert_eq!(tool_result_text(&content), "intro\nfindings");
        assert_eq!(tool_result_text(&[]), "");
        // An empty first block no longer hides the text after it.
        let empty_first = vec![
            Content::Text { text: "".into() },
            Content::Text { text: "x".into() },
        ];
        assert_eq!(tool_result_text(&empty_first), "x");
        // A single block is sent exactly as before.
        assert_eq!(
            tool_result_text(&[Content::Text {
                text: "only\n".into()
            }]),
            "only\n"
        );
    }
}
