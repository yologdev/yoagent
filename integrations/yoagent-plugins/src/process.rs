//! The child-process carrier: JSON-RPC 2.0 lines over the plugin's standard
//! input and output (`PROTOCOL.md`, "Child process").

use std::collections::HashMap;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot};

use crate::carrier::{Carrier, CarrierError, FromPlugin};
use crate::plugin::{Plugin, PluginError, PluginOptions};

/// The `tracing` target of what a plugin writes to its standard error, at
/// `debug`.
pub const PLUGIN_STDERR_TARGET: &str = "yoagent_plugins::stderr";

/// Past this many lines waiting to be written, events are dropped: a plugin
/// that reads slowly, or not at all, must not grow the host's memory. The
/// protocol lets a carrier drop events; requests and cancels are always
/// queued (a request that is never read times out).
const MAX_QUEUED_EVENTS: usize = 1024;

type Pending = HashMap<u64, oneshot::Sender<Result<Value, CarrierError>>>;

/// The next line of `reader`, without its line end: `None` at the end of the
/// stream. Only `\n` ends a line, and bytes that are not UTF-8 are replaced
/// rather than ending the read.
async fn next_line<R: AsyncRead + Unpin>(
    reader: &mut BufReader<R>,
    buffer: &mut Vec<u8>,
) -> std::io::Result<Option<String>> {
    buffer.clear();
    if reader.read_until(b'\n', buffer).await? == 0 {
        return Ok(None);
    }
    if buffer.last() == Some(&b'\n') {
        buffer.pop();
    }
    Ok(Some(String::from_utf8_lossy(buffer).into_owned()))
}

/// One plugin process: its standard input as a queue of lines, and the
/// requests waiting for a reply.
pub(crate) struct ProcessCarrier {
    out: mpsc::UnboundedSender<String>,
    pending: Mutex<Pending>,
    next_id: AtomicU64,
    /// Lines handed to the writer and not yet written.
    queued: AtomicUsize,
    /// Events not sent because the plugin was that far behind.
    dropped_events: AtomicU64,
    /// Why the process is gone, once it is.
    closed: Mutex<Option<String>>,
    receiver: OnceLock<Arc<dyn FromPlugin>>,
    /// Killed when the carrier is dropped.
    _child: tokio::process::Child,
}

impl ProcessCarrier {
    pub(crate) fn start(mut command: tokio::process::Command) -> Result<Arc<Self>, PluginError> {
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let mut child = command
            .spawn()
            .map_err(|e| PluginError::Spawn(e.to_string()))?;
        let mut stdin = child.stdin.take().expect("piped");
        let stdout = child.stdout.take().expect("piped");
        let stderr = child.stderr.take().expect("piped");

        tokio::spawn(async move {
            // Read to the end whatever the plugin writes: a reader that
            // stopped would leave the plugin blocked on a full pipe.
            let mut stderr = BufReader::new(stderr);
            let mut buffer = Vec::new();
            while let Ok(Some(line)) = next_line(&mut stderr, &mut buffer).await {
                tracing::debug!(target: PLUGIN_STDERR_TARGET, "{line}");
            }
        });

        let (out, mut lines) = mpsc::unbounded_channel::<String>();
        let carrier = Arc::new(Self {
            out,
            pending: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(1),
            queued: AtomicUsize::new(0),
            dropped_events: AtomicU64::new(0),
            closed: Mutex::new(None),
            receiver: OnceLock::new(),
            _child: child,
        });
        tokio::spawn(Self::read(Arc::downgrade(&carrier), stdout));
        // The writer owns the plugin's input. Dropping the carrier drops
        // `out`, which ends this task and closes that input; the process is
        // killed at the same moment (`kill_on_drop`), not waited for.
        let writer = Arc::downgrade(&carrier);
        tokio::spawn(async move {
            while let Some(mut line) = lines.recv().await {
                line.push('\n');
                let written = async {
                    stdin.write_all(line.as_bytes()).await?;
                    stdin.flush().await
                };
                let written = written.await;
                let Some(carrier) = writer.upgrade() else {
                    return;
                };
                carrier.queued.fetch_sub(1, Ordering::Relaxed);
                if let Err(e) = written {
                    // It no longer reads: nothing sent from here on arrives.
                    carrier.close(format!("its input could not be written: {e}"));
                    return;
                }
            }
        });
        Ok(carrier)
    }

    /// Mark the plugin gone and fail whatever still waits. The first reason
    /// given stands.
    fn close(&self, why: String) {
        // Mark it closed and take the waiting requests under one lock, so a
        // request that starts now either sees `closed` or is failed here.
        let (why, waiting): (String, Vec<_>) = {
            let mut pending = self.pending.lock().unwrap();
            let mut closed = self.closed.lock().unwrap();
            let why = closed.get_or_insert(why).clone();
            (why, pending.drain().collect())
        };
        for (_, reply) in waiting {
            let _ = reply.send(Err(CarrierError::Closed(why.clone())));
        }
    }

    /// Read the plugin's output until it closes, then fail whatever still
    /// waits.
    async fn read(carrier: Weak<Self>, stdout: tokio::process::ChildStdout) {
        let mut stdout = BufReader::new(stdout);
        let mut buffer = Vec::new();
        let why = loop {
            match next_line(&mut stdout, &mut buffer).await {
                Ok(Some(line)) => {
                    let Some(carrier) = carrier.upgrade() else {
                        return;
                    };
                    carrier.receive(&line);
                }
                Ok(None) => break "it closed its output".to_string(),
                Err(e) => break format!("its output could not be read: {e}"),
            }
        };
        if let Some(carrier) = carrier.upgrade() {
            carrier.close(why);
        }
    }

    fn receive(&self, line: &str) {
        if line.trim().is_empty() {
            return;
        }
        let message = match serde_json::from_str::<Value>(line) {
            Ok(message) if message.is_object() => message,
            _ => {
                tracing::warn!("a plugin wrote a line that is not a JSON object; skipped");
                return;
            }
        };
        let method = message.get("method").and_then(Value::as_str);
        match (method, message.get("id").filter(|id| !id.is_null())) {
            // A reply.
            (None, Some(id)) => {
                let Some(reply) = id
                    .as_u64()
                    .and_then(|id| self.pending.lock().unwrap().remove(&id))
                else {
                    // An id this host gave out: answered after it gave up,
                    // nobody waits. Any other id is the plugin's mistake,
                    // and its requests will look unanswered.
                    let given_out = id
                        .as_u64()
                        .is_some_and(|id| id < self.next_id.load(Ordering::Relaxed));
                    if !given_out {
                        tracing::warn!(%id, "a plugin answered a request this host did not send; skipped");
                    }
                    return;
                };
                let answer = match message.get("error").filter(|error| !error.is_null()) {
                    Some(error) => Err(CarrierError::Plugin {
                        code: error.get("code").and_then(Value::as_i64).unwrap_or(-32000),
                        message: match error.get("message").and_then(Value::as_str) {
                            Some(message) => message.to_string(),
                            // Not the protocol's shape: say what came.
                            None => error.as_str().unwrap_or("(no message)").to_string(),
                        },
                    }),
                    None => Ok(message.get("result").cloned().unwrap_or(Value::Null)),
                };
                let _ = reply.send(answer);
            }
            // A notification.
            (Some(method), None) => {
                if let Some(receiver) = self.receiver.get() {
                    let params = message.get("params").cloned().unwrap_or(Value::Null);
                    receiver.notification(method, &params);
                }
            }
            // A request from the plugin: this host offers no host functions.
            (Some(method), Some(id)) => {
                tracing::debug!(method, "a request from a plugin; this host answers none");
                let error = json!({"code": -32601, "message": format!("unknown method {method}")});
                self.send(json!({"jsonrpc": "2.0", "id": id, "error": error}));
            }
            (None, None) => {
                tracing::warn!("a plugin wrote a message with neither method nor id; skipped");
            }
        }
    }

    fn send(&self, message: Value) -> bool {
        self.queued.fetch_add(1, Ordering::Relaxed);
        let sent = self.out.send(message.to_string()).is_ok();
        if !sent {
            self.queued.fetch_sub(1, Ordering::Relaxed);
        }
        sent
    }
}

/// Tells the plugin when the host stops waiting for a request.
struct GiveUp<'a> {
    carrier: &'a ProcessCarrier,
    id: u64,
    answered: bool,
}

impl Drop for GiveUp<'_> {
    fn drop(&mut self) {
        if self.answered {
            return;
        }
        // Only a request still waiting is cancelled: one the reader already
        // failed (the plugin is gone) is not in `pending`.
        if self
            .carrier
            .pending
            .lock()
            .unwrap()
            .remove(&self.id)
            .is_some()
        {
            self.carrier.notify("cancel", json!({"id": self.id}));
        }
    }
}

#[async_trait::async_trait]
impl Carrier for ProcessCarrier {
    async fn request(&self, method: &str, params: Value) -> Result<Value, CarrierError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (reply, answer) = oneshot::channel();
        {
            let mut pending = self.pending.lock().unwrap();
            if let Some(why) = self.closed.lock().unwrap().clone() {
                return Err(CarrierError::Closed(why));
            }
            pending.insert(id, reply);
        }
        let mut waiting = GiveUp {
            carrier: self,
            id,
            answered: false,
        };
        if !self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})) {
            self.pending.lock().unwrap().remove(&id);
            waiting.answered = true;
            return Err(CarrierError::Closed("its input is closed".into()));
        }
        let answer = answer.await;
        waiting.answered = true;
        answer.unwrap_or_else(|_| Err(CarrierError::Closed("it is gone".into())))
    }

    fn notify(&self, method: &str, params: Value) {
        if method == "event" && self.queued.load(Ordering::Relaxed) >= MAX_QUEUED_EVENTS {
            // Said at the 1st, 2nd, 4th, 8th… drop: an observer that misses
            // events must be visible, without a line per event.
            let dropped = self.dropped_events.fetch_add(1, Ordering::Relaxed) + 1;
            if dropped.is_power_of_two() {
                tracing::warn!(
                    dropped,
                    "a plugin is not reading fast enough; events are being dropped"
                );
            }
            return;
        }
        self.send(json!({"jsonrpc": "2.0", "method": method, "params": params}));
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
}

impl Plugin {
    /// Start `command` as a plugin and take it into use. Its standard input
    /// and output are the protocol's; its standard error is logged at
    /// `debug` (target [`PLUGIN_STDERR_TARGET`]).
    ///
    /// The host builds the whole command: program, arguments, environment,
    /// working directory, and any sandbox wrapped around it. The process is
    /// killed when the last clone of the plugin is dropped. Must be called
    /// inside a Tokio runtime.
    pub async fn spawn(command: tokio::process::Command) -> Result<Self, PluginError> {
        Self::spawn_with(command, PluginOptions::new()).await
    }

    /// [`spawn`](Self::spawn), with options.
    pub async fn spawn_with(
        command: tokio::process::Command,
        options: PluginOptions,
    ) -> Result<Self, PluginError> {
        let carrier = ProcessCarrier::start(command)?;
        Self::connect_with(carrier, options).await
    }
}
