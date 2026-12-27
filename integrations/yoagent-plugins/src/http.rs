//! The HTTP carrier: a plugin at a URL (`PROTOCOL.md`, "HTTP").
//!
//! Every message is a `POST`. A request's reply is the response body, or
//! the last line of a streamed one whose earlier lines are the plugin's own
//! requests and notifications. The client is yoagent's
//! ([`yoagent::http::client`]): the certificates the host added are
//! trusted, and a redirect is followed only within the URL's origin.
//!
//! On wasm32 the host's `fetch` carries the requests: it does TLS and
//! follows redirects by its own rules.

use std::future::Future;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;

use futures_util::{Stream, StreamExt};
use serde_json::{json, Value};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use yoagent::http::reqwest::header::{HeaderMap, HeaderName, HeaderValue, ACCEPT, CONTENT_TYPE};
use yoagent::http::reqwest::{self, StatusCode};
use yoagent::http::Secrets;
use yoagent::rt::timeout;

use crate::carrier::{Carrier, CarrierError, FromPlugin};
use crate::plugin::{Plugin, PluginError, PluginOptions};

/// The header a plugin's server names a session with.
const SESSION: &str = "yoagent-plugin-session";

/// The longest session id taken.
const MAX_SESSION_CHARS: usize = 256;

/// Events waiting to be posted; past this, new ones are dropped.
const MAX_QUEUED_EVENTS: usize = 1024;

/// Host calls a plugin may have open at once.
const MAX_OPEN_HOST_CALLS: usize = 64;

/// The largest reply, or line of a streamed one, that is held.
const MAX_MESSAGE_BYTES: usize = 16 * 1024 * 1024;

/// How long a message nothing waits for (a notification, the reply to a
/// host call, the closing `DELETE`) may take to be delivered.
const SIDE_POST_LIMIT: Duration = Duration::from_secs(30);

/// What `deliver` calls the answer to a plugin's own request.
const HOST_CALL_ANSWER: &str = "the answer to a host call";

/// Headers a host may not set: the carrier's own.
const RESERVED: [&str; 7] = [
    "accept",
    "content-type",
    "content-length",
    "transfer-encoding",
    "connection",
    "host",
    SESSION,
];

/// How to reach a plugin at a URL: the headers to send (its credentials)
/// and, if the host has its own, the client.
#[derive(Default, Clone)]
pub struct HttpOptions {
    headers: HeaderMap,
    client: Option<reqwest::Client>,
}

impl HttpOptions {
    /// No headers, and yoagent's client ([`yoagent::http::client`]).
    pub fn new() -> Self {
        Self::default()
    }

    /// Send `name: value` with every request (a credential, a routing
    /// header). Setting a name again replaces its value.
    ///
    /// Every value is treated as a secret: it is marked sensitive, and
    /// replaced with `[redacted]` wherever the server's text quotes it
    /// (values of eight characters or more). Refused: a name or value HTTP
    /// does not allow, and the carrier's own headers (`content-type`,
    /// `accept`, `yoagent-plugin-session`, …). The error never quotes the
    /// value.
    pub fn header(mut self, name: &str, value: &str) -> Result<Self, PluginError> {
        let refuse = |why: &str| PluginError::Spawn(format!("header `{name}`: {why}"));
        let header =
            HeaderName::from_bytes(name.as_bytes()).map_err(|_| refuse("not a header name"))?;
        if RESERVED.contains(&header.as_str()) {
            return Err(refuse("set by the carrier itself"));
        }
        let mut value = HeaderValue::from_str(value)
            .ok()
            .filter(|value| value.to_str().is_ok())
            .ok_or_else(|| refuse("its value is not visible ASCII"))?;
        value.set_sensitive(true);
        self.headers.insert(header, value);
        Ok(self)
    }

    /// Use `client` instead of yoagent's. Its trust and redirect rules are
    /// then the host's own: a client that follows redirects to other hosts
    /// sends the headers above there too.
    pub fn client(mut self, client: reqwest::Client) -> Self {
        self.client = Some(client);
        self
    }
}

/// Never prints header values.
impl std::fmt::Debug for HttpOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let names: Vec<&str> = self.headers.keys().map(HeaderName::as_str).collect();
        f.debug_struct("HttpOptions")
            .field("headers", &names)
            .field("own_client", &self.client.is_some())
            .finish()
    }
}

pub(crate) struct HttpCarrier {
    url: reqwest::Url,
    /// Scheme, host and port: all of the URL that error text and logs name.
    origin: String,
    client: reqwest::Client,
    headers: HeaderMap,
    secrets: Secrets,
    session: Mutex<Option<HeaderValue>>,
    next_id: AtomicU64,
    receiver: OnceLock<Arc<dyn FromPlugin>>,
    events: mpsc::UnboundedSender<Value>,
    queued: AtomicUsize,
    dropped_events: AtomicU64,
    open_host_calls: Arc<AtomicUsize>,
    /// Ends every host call: the parent of each request's own token.
    all_host_calls: CancellationToken,
    closed: Mutex<Option<String>>,
    /// The runtime this carrier was started in: a request may be dropped,
    /// and its `cancel` sent, from anywhere.
    #[cfg(not(target_arch = "wasm32"))]
    runtime: tokio::runtime::Handle,
    me: Weak<Self>,
}

impl Drop for HttpCarrier {
    fn drop(&mut self) {
        self.all_host_calls.cancel();
    }
}

/// Where a host's request ids start: a random number, since one URL may
/// serve several hosts and `cancel` names a request by its id alone. Forty
/// bits, so ids stay whole numbers in every JSON reader.
#[cfg(not(target_arch = "wasm32"))]
fn first_id() -> u64 {
    use std::hash::{BuildHasher, Hasher};
    std::collections::hash_map::RandomState::new()
        .build_hasher()
        .finish()
        >> 24
}

/// As above. The standard library has no source of randomness on wasm32;
/// the host has.
#[cfg(target_arch = "wasm32")]
fn first_id() -> u64 {
    (js_sys::Math::random() * (1u64 << 40) as f64) as u64
}

/// The reply in `message`, as a request's outcome. An error's text may be
/// a gateway's, quoting the request: the connection's secrets are replaced.
fn outcome(message: &Value, secrets: &Secrets) -> Result<Value, CarrierError> {
    match message.get("error").filter(|error| !error.is_null()) {
        Some(error) => Err(CarrierError::Plugin {
            code: error.get("code").and_then(Value::as_i64).unwrap_or(-32000),
            message: secrets.redact(match error.get("message").and_then(Value::as_str) {
                Some(message) => message,
                None => error.as_str().unwrap_or("(no message)"),
            }),
        }),
        None => Ok(message.get("result").cloned().unwrap_or(Value::Null)),
    }
}

impl HttpCarrier {
    /// Natively, must be called inside a Tokio runtime: events are posted
    /// from a task.
    pub(crate) fn start(url: &str, options: HttpOptions) -> Result<Arc<Self>, PluginError> {
        // The URL may hold a key: errors about it never quote it.
        let parsed = reqwest::Url::parse(url)
            .ok()
            .filter(|url| matches!(url.scheme(), "http" | "https") && url.has_host())
            .ok_or_else(|| {
                PluginError::Spawn("the plugin's URL is not an http or https URL".into())
            })?;
        let client = match options.client {
            Some(client) => client,
            None => yoagent::http::client().map_err(|e| PluginError::Spawn(e.to_string()))?,
        };
        let values: Vec<&str> = options
            .headers
            .values()
            .filter_map(|value| value.to_str().ok())
            .collect();
        let secrets = Secrets::of_url(url).with_values(values);
        let (events, queue) = mpsc::unbounded_channel();
        let carrier = Arc::new_cyclic(|me| Self {
            origin: parsed.origin().ascii_serialization(),
            url: parsed,
            client,
            headers: options.headers,
            secrets,
            session: Mutex::new(None),
            next_id: AtomicU64::new(first_id()),
            receiver: OnceLock::new(),
            events,
            queued: AtomicUsize::new(0),
            dropped_events: AtomicU64::new(0),
            open_host_calls: Arc::new(AtomicUsize::new(0)),
            all_host_calls: CancellationToken::new(),
            closed: Mutex::new(None),
            #[cfg(not(target_arch = "wasm32"))]
            runtime: tokio::runtime::Handle::current(),
            me: me.clone(),
        });
        carrier.spawn(Self::post_events(Arc::downgrade(&carrier), queue));
        Ok(carrier)
    }

    /// Run `task` on its own: in the runtime the carrier was started in.
    #[cfg(not(target_arch = "wasm32"))]
    fn spawn(&self, task: impl Future<Output = ()> + Send + 'static) {
        self.runtime.spawn(task);
    }

    /// Run `task` on its own: on the host's executor.
    #[cfg(target_arch = "wasm32")]
    fn spawn(&self, task: impl Future<Output = ()> + 'static) {
        // The task goes on when its handle is dropped.
        drop(yoagent::rt::spawn(task));
    }

    /// A `POST` of `message`, with the host's headers and the session.
    fn post(&self, message: &Value) -> reqwest::RequestBuilder {
        let mut request = self
            .client
            .post(self.url.clone())
            .headers(self.headers.clone())
            .header(CONTENT_TYPE, "application/json")
            .header(ACCEPT, "application/json, application/x-ndjson");
        if let Some(session) = self.session.lock().unwrap().clone() {
            request = request.header(SESSION, session);
        }
        request.body(message.to_string())
    }

    /// Why sending failed, naming the origin and nothing else of the URL.
    fn failure(&self, error: reqwest::Error) -> String {
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(refused) = yoagent::http::refused_redirect(&error) {
            return refused;
        }
        let error = error.without_url();
        let mut text = error.to_string();
        let mut cause = std::error::Error::source(&error);
        while let Some(e) = cause {
            text.push_str(": ");
            text.push_str(&e.to_string());
            cause = e.source();
        }
        format!("{}: {}", self.origin, self.secrets.redact(&text))
    }

    /// Deliver a message nothing waits for, on a task of its own.
    fn post_aside(self: &Arc<Self>, message: Value, what: &'static str) {
        let carrier = self.clone();
        self.spawn(async move { carrier.deliver(&message, what).await });
    }

    async fn deliver(&self, message: &Value, what: &'static str) {
        let why = match timeout(SIDE_POST_LIMIT, self.post(message).send()).await {
            Ok(Ok(response)) if response.status().is_success() => return,
            Ok(Ok(response)) => format!("it answered HTTP {}", response.status()),
            Ok(Err(e)) => self.failure(e),
            Err(_) => "it took too long".to_string(),
        };
        // The plugin waits for the answer to its host call; nothing waits
        // for a notification.
        if what == HOST_CALL_ANSWER {
            tracing::warn!(origin = %self.origin, "{what} did not reach a plugin, which may wait for it: {why}");
        } else {
            tracing::debug!(origin = %self.origin, "{what} did not reach a plugin: {why}");
        }
    }

    /// Post the queued events one after another, in order.
    async fn post_events(carrier: Weak<Self>, mut queue: mpsc::UnboundedReceiver<Value>) {
        while let Some(event) = queue.recv().await {
            let Some(carrier) = carrier.upgrade() else {
                return;
            };
            carrier.queued.fetch_sub(1, Ordering::Relaxed);
            if carrier.closed.lock().unwrap().is_none() {
                carrier.deliver(&event, "an event").await;
            }
        }
    }

    fn gone(&self, why: &str) {
        self.closed
            .lock()
            .unwrap()
            .get_or_insert_with(|| why.to_string());
        self.all_host_calls.cancel();
    }

    /// One request and its reply.
    async fn exchange(
        &self,
        id: u64,
        method: &str,
        message: &Value,
        calls: &CancellationToken,
    ) -> Result<Value, CarrierError> {
        let failed = |why: String| CarrierError::Failed(why);
        let response = self
            .post(message)
            .send()
            .await
            .map_err(|e| failed(self.failure(e)))?;
        let status = response.status();
        let session = response.headers().get(SESSION).cloned();
        let kind = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|kind| kind.to_str().ok())
            .map(|kind| kind.trim_start().to_ascii_lowercase());
        let mut body = std::pin::pin!(response.bytes_stream());
        if status == StatusCode::NOT_FOUND && self.session.lock().unwrap().is_some() {
            let why = "it no longer knows this session (HTTP 404)";
            self.gone(why);
            return Err(CarrierError::Closed(why.into()));
        }
        if !status.is_success() {
            let (body, _) = self.read(&mut body, 4096).await;
            let said: String = self
                .secrets
                .redact(String::from_utf8_lossy(&body).trim())
                .chars()
                .take(200)
                .collect();
            let said = if said.is_empty() {
                said
            } else {
                format!(": {said}")
            };
            return Err(failed(format!("HTTP {status} from {}{said}", self.origin)));
        }
        if method == "initialize" {
            if let Some(mut session) = session {
                if session.to_str().is_ok() && session.len() <= MAX_SESSION_CHARS {
                    session.set_sensitive(true);
                    *self.session.lock().unwrap() = Some(session);
                } else {
                    return Err(failed("its session id is not usable".into()));
                }
            }
        }
        let streamed = kind
            .as_deref()
            .is_some_and(|kind| kind.starts_with("application/x-ndjson"));
        if !streamed {
            let kind = kind.unwrap_or_else(|| "no content type".to_string());
            let (body, problem) = self.read(&mut body, MAX_MESSAGE_BYTES).await;
            if let Some(problem) = problem {
                return Err(failed(problem));
            }
            return match serde_json::from_slice::<Value>(&body) {
                Ok(reply) if reply.get("id").and_then(Value::as_u64) == Some(id) => {
                    outcome(&reply, &self.secrets)
                }
                Ok(reply) if reply.get("id").is_some_and(|id| !id.is_null()) => Err(failed(
                    "the body answers another request than the one asked".into(),
                )),
                Ok(_) => Err(failed("the body is JSON, but not a reply".into())),
                Err(_) if body.is_empty() => Err(failed("the body is empty".into())),
                Err(_) => Err(failed(format!("the body is not JSON ({kind})"))),
            };
        }
        // `pending` holds the line not yet ended; only bytes that were not
        // looked at before are searched for its end.
        let mut pending: Vec<u8> = Vec::new();
        loop {
            let chunk = body
                .next()
                .await
                .transpose()
                .map_err(|e| failed(self.failure(e)))?;
            let ended = chunk.is_none();
            let searched = pending.len();
            if let Some(chunk) = chunk {
                pending.extend_from_slice(&chunk);
            }
            let mut start = 0;
            while let Some(found) = pending[start.max(searched)..]
                .iter()
                .position(|byte| *byte == b'\n')
            {
                let end = start.max(searched) + found;
                if let Some(reply) = self.line(id, &pending[start..end], calls) {
                    return reply;
                }
                start = end + 1;
            }
            pending.drain(..start);
            if ended {
                // A last line may come without its line end.
                return self
                    .line(id, &pending, calls)
                    .unwrap_or_else(|| Err(failed("the response ended without the reply".into())));
            }
            if pending.len() > MAX_MESSAGE_BYTES {
                return Err(failed(format!(
                    "a line of the response is longer than {MAX_MESSAGE_BYTES} bytes"
                )));
            }
        }
    }

    /// The response's body, up to `limit` bytes, and why that is not all
    /// of it when it is not.
    async fn read<B: AsRef<[u8]>>(
        &self,
        response: &mut (impl Stream<Item = Result<B, reqwest::Error>> + Unpin),
        limit: usize,
    ) -> (Vec<u8>, Option<String>) {
        let mut body = Vec::new();
        loop {
            match response.next().await {
                Some(Ok(chunk)) => {
                    let chunk = chunk.as_ref();
                    let room = limit - body.len();
                    if chunk.len() > room {
                        body.extend_from_slice(&chunk[..room]);
                        let problem = format!("the response is longer than {limit} bytes");
                        return (body, Some(problem));
                    }
                    body.extend_from_slice(chunk);
                }
                None => return (body, None),
                Some(Err(e)) => return (body, Some(self.failure(e))),
            }
        }
    }

    /// One line of a streamed response to request `id`: `Some` when it is
    /// the reply.
    fn line(
        &self,
        id: u64,
        line: &[u8],
        calls: &CancellationToken,
    ) -> Option<Result<Value, CarrierError>> {
        let line = String::from_utf8_lossy(line);
        if line.trim().is_empty() {
            return None;
        }
        let message = match serde_json::from_str::<Value>(&line) {
            Ok(message) if message.is_object() => message,
            _ => {
                tracing::warn!(origin = %self.origin, "a plugin sent a line that is not a JSON object; skipped");
                return None;
            }
        };
        let method = message.get("method").and_then(Value::as_str);
        let params = || message.get("params").cloned().unwrap_or(Value::Null);
        match (method, message.get("id").filter(|id| !id.is_null())) {
            (None, Some(reply)) if reply.as_u64() == Some(id) => {
                return Some(outcome(&message, &self.secrets))
            }
            (None, Some(other)) => {
                tracing::warn!(origin = %self.origin, id = %other, "a plugin answered another request than the one asked; skipped");
            }
            (Some(method), None) => {
                if let Some(receiver) = self.receiver.get() {
                    let mut params = params();
                    // A log line may quote the request it is about.
                    if let Some(said) = params.get("message").and_then(Value::as_str) {
                        params["message"] = json!(self.secrets.redact(said));
                    }
                    receiver.notification(method, &params);
                }
            }
            (Some(method), Some(own)) => {
                self.answer(own.clone(), method.to_string(), params(), calls.clone());
            }
            (None, None) => {
                tracing::warn!(origin = %self.origin, "a plugin sent a message with neither method nor id; skipped");
            }
        }
        None
    }

    /// Answer the plugin's request `id` on a task of its own; the answer is
    /// one more `POST`. The call ends with `ended`: the host request whose
    /// response carried it.
    fn answer(&self, id: Value, method: String, params: Value, ended: CancellationToken) {
        let Some(carrier) = self.me.upgrade() else {
            return;
        };
        let reply = move |outcome: Result<Value, CarrierError>| match outcome {
            Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
            Err(CarrierError::Plugin { code, message }) => {
                json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
            }
            Err(other) => {
                json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32000, "message": other.to_string()}})
            }
        };
        const WHAT: &str = HOST_CALL_ANSWER;
        let Some(receiver) = self.receiver.get().cloned() else {
            let error = CarrierError::Plugin {
                code: -32601,
                message: format!("unknown method {method}"),
            };
            carrier.post_aside(reply(Err(error)), WHAT);
            return;
        };
        struct Open(Arc<AtomicUsize>);
        impl Drop for Open {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::Relaxed);
            }
        }
        if self.open_host_calls.fetch_add(1, Ordering::Relaxed) >= MAX_OPEN_HOST_CALLS {
            self.open_host_calls.fetch_sub(1, Ordering::Relaxed);
            tracing::warn!(
                origin = %self.origin,
                method,
                "a plugin has too many host calls open; this one is refused"
            );
            let error = CarrierError::Plugin {
                code: -32000,
                message: format!("more than {MAX_OPEN_HOST_CALLS} host calls are open"),
            };
            carrier.post_aside(reply(Err(error)), WHAT);
            return;
        }
        let open = Open(self.open_host_calls.clone());
        self.spawn(async move {
            let _open = open;
            let outcome = tokio::select! {
                biased;
                _ = ended.cancelled() => Err(CarrierError::Plugin {
                    code: -32800,
                    message: "the request this call belongs to, or the plugin, has ended".into(),
                }),
                outcome = receiver.request(&method, params) => outcome,
            };
            carrier.deliver(&reply(outcome), WHAT).await;
        });
    }
}

/// Ends a request's host calls when the request ends, and tells the plugin
/// when the host stopped waiting for it.
struct GiveUp<'a> {
    carrier: &'a HttpCarrier,
    id: u64,
    calls: CancellationToken,
    answered: bool,
}

impl Drop for GiveUp<'_> {
    fn drop(&mut self) {
        self.calls.cancel();
        if !self.answered {
            self.carrier.notify("cancel", json!({"id": self.id}));
        }
    }
}

#[cfg_attr(target_arch = "wasm32", async_trait::async_trait(?Send))]
#[cfg_attr(not(target_arch = "wasm32"), async_trait::async_trait)]
impl Carrier for HttpCarrier {
    async fn request(&self, method: &str, params: Value) -> Result<Value, CarrierError> {
        if let Some(why) = self.closed.lock().unwrap().clone() {
            return Err(CarrierError::Closed(why));
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let message = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        // Created here, in the first poll: a future dropped before it was
        // polled sent nothing and cancels nothing.
        let mut waiting = GiveUp {
            carrier: self,
            id,
            calls: self.all_host_calls.child_token(),
            answered: false,
        };
        let calls = waiting.calls.clone();
        let answer = self.exchange(id, method, &message, &calls).await;
        waiting.answered = true;
        answer
    }

    fn notify(&self, method: &str, params: Value) {
        if self.closed.lock().unwrap().is_some() {
            return;
        }
        let message = json!({"jsonrpc": "2.0", "method": method, "params": params});
        if method != "event" {
            // A `cancel` does not wait behind queued events.
            if let Some(carrier) = self.me.upgrade() {
                carrier.post_aside(message, "a notification");
            }
            return;
        }
        if self.queued.load(Ordering::Relaxed) >= MAX_QUEUED_EVENTS {
            let dropped = self.dropped_events.fetch_add(1, Ordering::Relaxed) + 1;
            if dropped.is_power_of_two() {
                tracing::warn!(
                    origin = %self.origin,
                    dropped,
                    "a plugin is not taking events fast enough; events are being dropped"
                );
            }
            return;
        }
        self.queued.fetch_add(1, Ordering::Relaxed);
        if self.events.send(message).is_err() {
            self.queued.fetch_sub(1, Ordering::Relaxed);
        }
    }

    fn carries_notifications(&self) -> bool {
        true
    }

    fn attach(&self, receiver: Arc<dyn FromPlugin>) {
        let _ = self.receiver.set(receiver);
    }

    fn closed(&self) -> Option<String> {
        self.closed.lock().unwrap().clone()
    }

    /// Nothing is owned here but a session: the server is told it is over.
    async fn close(&self, grace: Duration) {
        let first = self.closed.lock().unwrap().is_none();
        self.gone("it was closed by the host");
        let session = self.session.lock().unwrap().take();
        if let (true, Some(session)) = (first, session) {
            let end = self
                .client
                .delete(self.url.clone())
                .headers(self.headers.clone())
                .header(SESSION, session)
                .send();
            match timeout(grace.min(SIDE_POST_LIMIT), end).await {
                Ok(Err(e)) => tracing::debug!("ending a plugin's session: {}", self.failure(e)),
                Err(_) => {
                    tracing::debug!(origin = %self.origin, "ending a plugin's session took too long")
                }
                Ok(Ok(answer)) if !answer.status().is_success() => tracing::debug!(
                    origin = %self.origin, status = %answer.status(), "a plugin did not end its session"
                ),
                Ok(Ok(_)) => {}
            }
        }
    }
}

impl Plugin {
    /// Take the plugin served at `url` into use (`PROTOCOL.md`, "HTTP").
    ///
    /// Requests go out with yoagent's HTTP client: it trusts the
    /// certificates added with `yoagent::tls::add_root_certificates`, and
    /// follows a redirect only within `url`'s origin. Errors and logs name
    /// the origin only; the rest of the URL may be a key. Nothing is ended
    /// when the plugin is dropped; [`close`](Self::close) tells a server
    /// that named a session that it is over. Natively, must be called
    /// inside a Tokio runtime.
    ///
    /// On wasm32 (a Worker) the host's `fetch` carries the requests, with
    /// its own certificates and its own redirect rules: there a redirect to
    /// another host takes the headers along, so give a URL that does not
    /// redirect.
    ///
    /// A request waits as long as its hook's time limit allows and no
    /// longer; a hook given no limit waits for a server that accepted the
    /// request and went quiet until the run is cancelled.
    pub async fn connect_http(url: &str) -> Result<Self, PluginError> {
        Self::connect_http_with(url, HttpOptions::new(), PluginOptions::new()).await
    }

    /// [`connect_http`](Self::connect_http), with headers to send and
    /// options.
    pub async fn connect_http_with(
        url: &str,
        http: HttpOptions,
        options: PluginOptions,
    ) -> Result<Self, PluginError> {
        let carrier = HttpCarrier::start(url, http)?;
        match Self::connect_with(carrier.clone(), options).await {
            Ok(plugin) => Ok(plugin),
            Err(e) => {
                // The server may have started a session for the
                // `initialize` that came to nothing: tell it.
                carrier.close(Duration::from_secs(2)).await;
                Err(e)
            }
        }
    }
}
