//! The child-process carrier: JSON-RPC 2.0 lines over the plugin's standard
//! input and output (`PROTOCOL.md`, "Child process").

use std::collections::HashMap;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot};

use crate::carrier::{Carrier, CarrierError, FromPlugin};
use crate::plugin::{Plugin, PluginError, PluginOptions};

/// The `tracing` target of what a plugin writes to its standard error, at
/// `debug`.
pub const PLUGIN_STDERR_TARGET: &str = "yoagent_plugins::stderr";

type Pending = HashMap<u64, oneshot::Sender<Result<Value, CarrierError>>>;

/// One plugin process: its standard input as a queue of lines, and the
/// requests waiting for a reply.
pub(crate) struct ProcessCarrier {
    out: mpsc::UnboundedSender<String>,
    pending: Mutex<Pending>,
    next_id: AtomicU64,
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

        // Dropping the carrier drops `out`, which ends this task and closes
        // the plugin's input: its signal to exit.
        let (out, mut lines) = mpsc::unbounded_channel::<String>();
        tokio::spawn(async move {
            while let Some(mut line) = lines.recv().await {
                line.push('\n');
                if stdin.write_all(line.as_bytes()).await.is_err() || stdin.flush().await.is_err() {
                    break;
                }
            }
        });
        tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                tracing::debug!(target: PLUGIN_STDERR_TARGET, "{line}");
            }
        });

        let carrier = Arc::new(Self {
            out,
            pending: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(1),
            closed: Mutex::new(None),
            receiver: OnceLock::new(),
            _child: child,
        });
        tokio::spawn(Self::read(Arc::downgrade(&carrier), stdout));
        Ok(carrier)
    }

    /// Read the plugin's output until it closes, then fail whatever still
    /// waits.
    async fn read(carrier: Weak<Self>, stdout: tokio::process::ChildStdout) {
        let mut lines = BufReader::new(stdout).lines();
        let why = loop {
            match lines.next_line().await {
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
        let Some(carrier) = carrier.upgrade() else {
            return;
        };
        // Mark it closed and take the waiting requests under one lock, so a
        // request that starts now either sees `closed` or is failed here.
        let waiting: Vec<_> = {
            let mut pending = carrier.pending.lock().unwrap();
            *carrier.closed.lock().unwrap() = Some(why.clone());
            pending.drain().collect()
        };
        for (_, reply) in waiting {
            let _ = reply.send(Err(CarrierError::Closed(why.clone())));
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
                    // Answered after the host gave up: nobody waits.
                    return;
                };
                let answer = match message.get("error").filter(|error| !error.is_null()) {
                    Some(error) => Err(CarrierError::Plugin {
                        code: error.get("code").and_then(Value::as_i64).unwrap_or(-32000),
                        message: error
                            .get("message")
                            .and_then(Value::as_str)
                            .unwrap_or("(no message)")
                            .to_string(),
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
        self.out.send(message.to_string()).is_ok()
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
