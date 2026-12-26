//! The child-process carrier: JSON-RPC 2.0 lines over the plugin's standard
//! input and output (`PROTOCOL.md`, "Child process").

use std::collections::HashMap;
use std::collections::VecDeque;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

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

/// How long the carrier waits, once the plugin's output has ended, for the
/// process to exit and its standard error to end, so that it can say how
/// it went.
const EXIT_GRACE: Duration = Duration::from_millis(500);

/// How often a process is looked at while waiting for it to exit.
const EXIT_POLL: Duration = Duration::from_millis(10);

/// How many host calls one plugin may have open at once. A plugin chooses
/// how many it makes, and each one may put a question to a person: past
/// this many, a call is refused.
const MAX_OPEN_HOST_CALLS: usize = 64;

type Pending = HashMap<u64, oneshot::Sender<Result<Value, CarrierError>>>;

/// The last lines a plugin wrote to its standard error, at most
/// [`StderrTail::MAX_BYTES`]: what a crash usually says about itself.
#[derive(Default)]
struct StderrTail {
    lines: VecDeque<String>,
    bytes: usize,
    /// The stream has ended: nothing more will come.
    done: bool,
}

impl StderrTail {
    const MAX_BYTES: usize = 4096;

    fn push(&mut self, line: String) {
        self.bytes += line.len();
        self.lines.push_back(line);
        while self.bytes > Self::MAX_BYTES && self.lines.len() > 1 {
            if let Some(old) = self.lines.pop_front() {
                self.bytes -= old.len();
            }
        }
    }

    /// `; last stderr:` and the kept lines, or nothing.
    fn suffix(&self) -> String {
        let tail = self.lines.iter().cloned().collect::<Vec<_>>().join("\n");
        if tail.trim().is_empty() {
            String::new()
        } else {
            format!("; last stderr:\n{tail}")
        }
    }
}

/// The leader `pid` as `waitid` sees it without collecting it (`WNOWAIT`):
/// `Some(true)` exited (a zombie, its pid still held), `Some(false)`
/// running, `None` not ours (collected, or reaped unseen under an ignored
/// SIGCHLD).
#[cfg(unix)]
fn leader_state(pid: u32) -> Option<bool> {
    let pid = libc::id_t::try_from(pid).ok()?;
    // SAFETY: `info` is a zeroed `siginfo_t` we own, written by `waitid`
    // only; `WNOWAIT` leaves a zombie for its owner to collect, `WNOHANG`
    // never blocks. `si_signo` stays 0 while the child runs (the struct
    // was zeroed; some systems do not fill it then) and is SIGCHLD once
    // it has exited.
    unsafe {
        let mut info: libc::siginfo_t = std::mem::zeroed();
        let ok = libc::waitid(
            libc::P_PID,
            pid,
            &mut info,
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        ) == 0;
        ok.then_some(info.si_signo == libc::SIGCHLD)
    }
}

/// Kill the process group `group` names (taken, so once), while its leader
/// `child` is still ours: running, or exited and not yet collected. Only
/// then is the id still that group's; a collected leader's id may belong to
/// someone else by now, and the group is left alone.
fn kill_group(group: &Mutex<Option<u32>>, child: &mut tokio::process::Child) {
    let Some(group) = group.lock().unwrap_or_else(|e| e.into_inner()).take() else {
        return;
    };
    #[cfg(unix)]
    {
        let ours = child.id().and_then(leader_state).is_some();
        let Some(pgid) = libc::pid_t::try_from(group).ok().filter(|_| ours) else {
            tracing::debug!(
                "a plugin's command is no longer ours to signal; its process group is left alone"
            );
            return;
        };
        // SAFETY: `killpg` takes two integers and touches no memory of
        // ours. The leader is ours and uncollected (just asked, with the
        // child locked by the caller): the id is still its group's.
        if unsafe { libc::killpg(pgid, libc::SIGKILL) } == -1 {
            let e = std::io::Error::last_os_error();
            // ESRCH: the group is already gone.
            if e.raw_os_error() != Some(libc::ESRCH) {
                tracing::debug!("killing a plugin's process group: {e}");
            }
        }
    }
    #[cfg(not(unix))]
    let _ = (group, child);
}

/// What is written to the plugin's input.
enum Out {
    Line(String),
    /// Close the input: how a plugin is told to exit.
    End,
}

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
    out: mpsc::UnboundedSender<Out>,
    pending: Mutex<Pending>,
    next_id: AtomicU64,
    /// Lines handed to the writer and not yet written.
    queued: AtomicUsize,
    /// Events not sent because the plugin was that far behind.
    dropped_events: AtomicU64,
    /// Why the process is gone, once it is.
    closed: Mutex<Option<String>>,
    receiver: OnceLock<Arc<dyn FromPlugin>>,
    stderr_tail: Arc<Mutex<StderrTail>>,
    /// The process group to kill with the plugin, when it leads one of its
    /// own. Taken by the one kill.
    group: Mutex<Option<u32>>,
    /// For each host request with host calls open: what ends them when
    /// the request ends.
    host_calls: Mutex<HashMap<u64, CancellationToken>>,
    /// Ends every host call still open: when the plugin is closed or
    /// dropped. The parent of every token in `host_calls`.
    all_host_calls: CancellationToken,
    /// Host calls being served.
    open_host_calls: Arc<AtomicUsize>,
    /// The host closed the plugin ([`Carrier::close`]).
    closed_by_host: AtomicBool,
    /// Killed when the carrier is dropped.
    child: Mutex<tokio::process::Child>,
}

impl Drop for ProcessCarrier {
    fn drop(&mut self) {
        // The group first, while its leader is still ours; the leader
        // itself goes with the child (`kill_on_drop`).
        let child = self.child.get_mut().unwrap_or_else(|e| e.into_inner());
        kill_group(&self.group, child);
        // What it asked of the host is no longer wanted.
        self.all_host_calls.cancel();
    }
}

impl ProcessCarrier {
    pub(crate) fn start(
        mut command: tokio::process::Command,
        own_process_group: bool,
    ) -> Result<Arc<Self>, PluginError> {
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(unix)]
        if own_process_group {
            command.process_group(0);
        }
        let mut child = command
            .spawn()
            .map_err(|e| PluginError::Spawn(e.to_string()))?;
        let mut stdin = child.stdin.take().expect("piped");
        let stdout = child.stdout.take().expect("piped");
        let stderr = child.stderr.take().expect("piped");

        // Its pid is its group's id, when it leads one.
        let group = child.id().filter(|_| own_process_group && cfg!(unix));
        let stderr_tail = Arc::new(Mutex::new(StderrTail::default()));
        let tail = stderr_tail.clone();
        tokio::spawn(async move {
            // Read to the end whatever the plugin writes: a reader that
            // stopped would leave the plugin blocked on a full pipe.
            let mut stderr = BufReader::new(stderr);
            let mut buffer = Vec::new();
            loop {
                match next_line(&mut stderr, &mut buffer).await {
                    Ok(Some(line)) => {
                        tracing::debug!(target: PLUGIN_STDERR_TARGET, "{line}");
                        tail.lock().unwrap().push(line);
                    }
                    Ok(None) => break,
                    Err(e) => {
                        tracing::debug!(target: PLUGIN_STDERR_TARGET, "standard error could not be read: {e}");
                        break;
                    }
                }
            }
            tail.lock().unwrap().done = true;
        });

        let (out, mut lines) = mpsc::unbounded_channel::<Out>();
        let carrier = Arc::new(Self {
            out,
            pending: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(1),
            queued: AtomicUsize::new(0),
            dropped_events: AtomicU64::new(0),
            closed: Mutex::new(None),
            receiver: OnceLock::new(),
            stderr_tail,
            group: Mutex::new(group),
            host_calls: Mutex::new(HashMap::new()),
            all_host_calls: CancellationToken::new(),
            open_host_calls: Arc::new(AtomicUsize::new(0)),
            closed_by_host: AtomicBool::new(false),
            child: Mutex::new(child),
        });
        tokio::spawn(Self::read(Arc::downgrade(&carrier), stdout));
        // The writer owns the plugin's input, and closes it when it ends:
        // at `Out::End` ([`Carrier::close`]), or when the carrier is dropped
        // (which drops `out`; the process is then killed at the same
        // moment, not waited for).
        let writer = Arc::downgrade(&carrier);
        tokio::spawn(async move {
            while let Some(Out::Line(mut line)) = lines.recv().await {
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
                    // Usually it has died, and how it went says more than
                    // the failed write.
                    let why = format!("its input could not be written: {e}");
                    drop(carrier);
                    Self::gone(writer, Some(why)).await;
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
                Ok(None) => break None,
                Err(e) => break Some(format!("its output could not be read: {e}")),
            }
        };
        Self::gone(carrier, why).await;
    }

    /// The plugin has stopped reading or writing: mark it gone, saying how
    /// its process went when it has exited, else `why` (or that its output
    /// closed while it runs on). Gives it a moment to exit and to finish
    /// its standard error first, so the reason carries both.
    async fn gone(carrier: Weak<Self>, why: Option<String>) {
        let started = tokio::time::Instant::now();
        let exit = loop {
            let Some(carrier) = carrier.upgrade() else {
                return;
            };
            let exit = carrier.exit_status();
            let settled = exit.is_some() && carrier.stderr_tail.lock().unwrap().done;
            if settled || started.elapsed() >= EXIT_GRACE {
                break exit;
            }
            drop(carrier);
            tokio::time::sleep(EXIT_POLL).await;
        };
        if let Some(carrier) = carrier.upgrade() {
            let how = match (exit, why) {
                (Some(status), _) => format!("it exited with {status}"),
                (None, Some(why)) => why,
                (None, None) => "it closed its output (its process is still running)".into(),
            };
            let tail = carrier.stderr_tail.lock().unwrap().suffix();
            carrier.close(format!("{how}{tail}"));
        }
    }

    /// How the process exited, if it has. With a process group of its own
    /// still to kill, the leader is first only looked at: once it is seen
    /// exited its group is killed, and only then is it collected (which
    /// frees its id, the group's).
    ///
    /// A status that cannot be read (a host that ignores SIGCHLD has it
    /// collected unseen) is an exit too, with an unknown status: the
    /// process is gone either way.
    fn exit_status(&self) -> Option<String> {
        let mut child = self.child.lock().unwrap();
        #[cfg(unix)]
        if self.group.lock().unwrap().is_some() {
            match child.id().and_then(leader_state) {
                Some(true) => kill_group(&self.group, &mut child),
                Some(false) => return None,
                None => {}
            }
        }
        match child.try_wait() {
            Ok(Some(status)) => Some(status.to_string()),
            Ok(None) => None,
            Err(e) => Some(format!("an unknown status ({e})")),
        }
    }

    fn receive(self: &Arc<Self>, line: &str) {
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
            // A request from the plugin: a call of a host function.
            (Some(method), Some(id)) => {
                let params = message.get("params").cloned().unwrap_or(Value::Null);
                self.answer(id.clone(), method.to_string(), params);
            }
            (None, None) => {
                tracing::warn!("a plugin wrote a message with neither method nor id; skipped");
            }
        }
    }

    /// Answer the plugin's request `id`, on a task of its own: the reader
    /// goes on reading meanwhile, and the plugin may have several open.
    fn answer(self: &Arc<Self>, id: Value, method: String, params: Value) {
        let reply = move |outcome: Result<Value, CarrierError>| match outcome {
            Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
            Err(CarrierError::Plugin { code, message }) => {
                json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
            }
            Err(other) => {
                json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32000, "message": other.to_string()}})
            }
        };
        let Some(receiver) = self.receiver.get().cloned() else {
            let error = CarrierError::Plugin {
                code: -32601,
                message: format!("unknown method {method}"),
            };
            self.send(reply(Err(error)));
            return;
        };
        // How many it may have open is the host's to bound, not the
        // plugin's to choose.
        struct Open(Arc<AtomicUsize>);
        impl Drop for Open {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::Relaxed);
            }
        }
        if self.open_host_calls.fetch_add(1, Ordering::Relaxed) >= MAX_OPEN_HOST_CALLS {
            self.open_host_calls.fetch_sub(1, Ordering::Relaxed);
            tracing::warn!(
                method,
                "a plugin has too many host calls open; this one is refused"
            );
            let error = CarrierError::Plugin {
                code: -32000,
                message: format!("more than {MAX_OPEN_HOST_CALLS} host calls are open"),
            };
            self.send(reply(Err(error)));
            return;
        }
        let open = Open(self.open_host_calls.clone());
        // The call belongs to the host request the plugin is answering,
        // and ends with it. One that names none, or one that is over,
        // ends with the plugin. `pending` is held while the token is
        // made: the request cannot end in between and leave a token
        // nobody cancels (`GiveUp` takes the two in the same order).
        let ended = {
            let pending = self.pending.lock().unwrap();
            let during = params.get("during").and_then(Value::as_u64);
            match during.filter(|during| pending.contains_key(during)) {
                Some(during) => {
                    let mut calls = self.host_calls.lock().unwrap();
                    let token = calls.entry(during);
                    token
                        .or_insert_with(|| self.all_host_calls.child_token())
                        .clone()
                }
                None => self.all_host_calls.clone(),
            }
        };
        let carrier = Arc::downgrade(self);
        tokio::spawn(async move {
            let _open = open;
            let ended = ended.cancelled();
            let outcome = tokio::select! {
                biased;
                _ = ended => Err(CarrierError::Plugin {
                    code: -32800,
                    message: "the request this call belongs to, or the plugin, has ended".into(),
                }),
                outcome = receiver.request(&method, params) => outcome,
            };
            if let Some(carrier) = carrier.upgrade() {
                carrier.send(reply(outcome));
            }
        });
    }

    /// The host request `id` is over, however it went: its open host
    /// calls end with it.
    fn end_host_calls(&self, id: u64) {
        if let Some(ended) = self.host_calls.lock().unwrap().remove(&id) {
            ended.cancel();
        }
    }

    fn send(&self, message: Value) -> bool {
        self.queued.fetch_add(1, Ordering::Relaxed);
        let sent = self.out.send(Out::Line(message.to_string())).is_ok();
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
        // The request leaves `pending` and its host calls end under one
        // lock: a host call arriving now either still finds the request
        // (and its token, cancelled here) or does not find it at all.
        let waiting = {
            let mut pending = self.carrier.pending.lock().unwrap();
            let waiting = pending.remove(&self.id).is_some();
            self.carrier.end_host_calls(self.id);
            waiting
        };
        // Only a request still waiting is cancelled: one the reader already
        // answered or failed (the plugin is gone) is not in `pending`.
        if !self.answered && waiting {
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

    async fn close(&self, grace: Duration) {
        // Every caller waits until the process is gone; the first one marks
        // it and tells it to exit.
        if !self.closed_by_host.swap(true, Ordering::SeqCst) {
            // A plugin that had already gone keeps its own reason (a host
            // restarts a crashed plugin, not one it closed). Said here: its
            // output may be held open by something it started, so the
            // reader may never see it end.
            let why = match self.exit_status() {
                Some(status) => {
                    let tail = self.stderr_tail.lock().unwrap().suffix();
                    format!("it exited with {status}{tail}")
                }
                None => "it was closed by the host".into(),
            };
            self.close(why);
            self.all_host_calls.cancel();
            // Closing its input is how a plugin is told to exit.
            let _ = self.out.send(Out::End);
        }
        let started = tokio::time::Instant::now();
        while self.exit_status().is_none() {
            if started.elapsed() >= grace {
                let mut child = self.child.lock().unwrap();
                kill_group(&self.group, &mut child);
                if let Err(e) = child.start_kill() {
                    tracing::debug!("killing a plugin that did not exit: {e}");
                }
                break;
            }
            tokio::time::sleep(EXIT_POLL).await;
        }
        // Whatever its children: an exit seen above took the group already.
        let mut child = self.child.lock().unwrap();
        kill_group(&self.group, &mut child);
    }
}

impl Plugin {
    /// Start `command` as a plugin and take it into use. Its standard input
    /// and output are the protocol's; its standard error is logged at
    /// `debug` (target [`PLUGIN_STDERR_TARGET`]).
    ///
    /// The host builds the whole command: program, arguments, environment,
    /// working directory, and any sandbox wrapped around it. The process is
    /// killed when the last clone of the plugin is dropped;
    /// [`close`](Self::close) ends it with time to exit on its own. Must be
    /// called inside a Tokio runtime.
    pub async fn spawn(command: tokio::process::Command) -> Result<Self, PluginError> {
        Self::spawn_with(command, PluginOptions::new()).await
    }

    /// [`spawn`](Self::spawn), with options.
    pub async fn spawn_with(
        command: tokio::process::Command,
        options: PluginOptions,
    ) -> Result<Self, PluginError> {
        let carrier = ProcessCarrier::start(command, options.own_process_group)?;
        Self::connect_with(carrier, options).await
    }
}
