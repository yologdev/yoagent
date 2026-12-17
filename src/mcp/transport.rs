//! MCP transport implementations: stdio and HTTP+SSE.

use super::types::*;
#[cfg(feature = "native")]
use async_trait::async_trait;
use futures::StreamExt;
use std::collections::BTreeMap;
#[cfg(feature = "native")]
use std::collections::HashMap;
use std::sync::Arc;
#[cfg(feature = "native")]
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
#[cfg(feature = "native")]
use tokio::process::{Child, Command};
use tokio::sync::Mutex;
use tracing::{debug, warn};

/// Transport trait for MCP communication.
#[cfg_attr(target_arch = "wasm32", async_trait::async_trait(?Send))]
#[cfg_attr(not(target_arch = "wasm32"), async_trait::async_trait)]
pub trait McpTransport: crate::rt::MaybeSend + crate::rt::MaybeSync {
    /// Send a JSON-RPC request and receive the response.
    async fn send(&self, request: JsonRpcRequest) -> Result<JsonRpcResponse, McpError>;
    /// Send a JSON-RPC notification, which gets no response.
    ///
    /// The default sends it through [`send`](Self::send) as a request and
    /// waits for an answer, best-effort (an error is logged, not returned) —
    /// what this crate did before notifications had their own path. A
    /// spec-compliant server never answers a notification, so a transport
    /// should override this (the built-in ones do) to write it and return;
    /// an override's error fails the handshake.
    async fn notify(&self, notification: JsonRpcNotification) -> Result<(), McpError> {
        let method = notification.method.clone();
        if let Err(e) = self
            .send(JsonRpcRequest::new(
                notification.method,
                notification.params,
            ))
            .await
        {
            warn!("MCP notification '{method}' through send() failed: {e}");
        }
        Ok(())
    }
    /// Close the transport.
    async fn close(&self) -> Result<(), McpError>;

    /// Report the server notifications this transport reads to `to`
    /// ([`ServerNotifications::record`] each one's method), and return
    /// whether it will. The client calls this once, when it is built; what it
    /// learns backs [`McpClient::tools_list_changes`](crate::mcp::McpClient::tools_list_changes)
    /// and an [`McpToolSource`](crate::mcp::McpToolSource)'s generation.
    ///
    /// The default reports nothing and returns `false`, so a custom
    /// transport's server is taken never to change its tools
    /// ([`McpClient::reports_notifications`](crate::mcp::McpClient::reports_notifications)
    /// says so). The built-in transports report the notifications they read
    /// while a call is answered.
    fn report_notifications(&mut self, to: ServerNotifications) -> bool {
        let _ = to;
        false
    }

    /// A way to tell, without waiting, that the server has gone — read by
    /// [`McpClient::exited`](crate::mcp::McpClient::exited) outside the lock
    /// a call holds, so it never waits behind one. The client asks once,
    /// when it is built.
    ///
    /// The default is `None`: nothing to watch (the HTTP transport — a
    /// remote server has no process here — and custom transports, unless
    /// they implement it). The stdio transport watches its child process.
    fn exit_watch(&self) -> Option<ExitWatch> {
        None
    }
}

/// Tells whether an MCP server has gone, without waiting (see
/// [`McpTransport::exit_watch`]). Cheap to clone; clones share the check.
#[derive(Clone)]
pub struct ExitWatch {
    check: std::sync::Arc<dyn Fn() -> Option<String> + Send + Sync>,
}

impl std::fmt::Debug for ExitWatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExitWatch").finish_non_exhaustive()
    }
}

impl ExitWatch {
    /// A watch over `check`: `None` while the server runs, then why it went.
    /// It must not block (it is polled, and read every turn by an
    /// [`McpToolSource`](crate::mcp::McpToolSource)), and once it has
    /// answered `Some` it must keep doing so (the text may still change).
    pub fn new(check: impl Fn() -> Option<String> + Send + Sync + 'static) -> Self {
        Self {
            check: std::sync::Arc::new(check),
        }
    }

    /// `None` while the server runs; once it has gone, why (for stdio: its
    /// exit status and the last of its stderr). `Some` from then on.
    pub fn exited(&self) -> Option<String> {
        (self.check)()
    }
}

/// The notification a server sends when its tool list changed.
const TOOLS_LIST_CHANGED: &str = "notifications/tools/list_changed";

/// Where a transport reports the server notifications it reads (see
/// [`McpTransport::report_notifications`]). Cheap to clone; clones share the
/// counts.
#[derive(Clone, Debug, Default)]
pub struct ServerNotifications {
    tools_list_changed: std::sync::Arc<std::sync::atomic::AtomicU64>,
}

impl ServerNotifications {
    /// A fresh handle, nothing recorded.
    pub fn new() -> Self {
        Self::default()
    }

    /// Record a notification the server sent, by its JSON-RPC `method`.
    /// Methods the client does not act on are ignored.
    pub fn record(&self, method: &str) {
        if method == TOOLS_LIST_CHANGED {
            self.tools_list_changed
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            debug!("MCP server: its tool list changed");
        }
    }

    /// How many `notifications/tools/list_changed` were recorded.
    pub fn tools_list_changed(&self) -> u64 {
        self.tools_list_changed
            .load(std::sync::atomic::Ordering::SeqCst)
    }
}

/// Record a notification on `to`, when the transport has been given one.
fn note_notification(method: &str, to: Option<&ServerNotifications>) {
    if let Some(to) = to {
        to.record(method);
    }
}

// ---------------------------------------------------------------------------
// Stdio Transport
// ---------------------------------------------------------------------------

/// Communicates with an MCP server via stdin/stdout of a child process.
/// One JSON-RPC message per line (newline-delimited JSON). Native hosts only.
///
/// Each request waits for the response carrying its own id; the server's own
/// messages in between are handled (notifications skipped, `ping` answered,
/// other server requests declined). The server's stderr is drained
/// continuously — the last few KB are kept, so an error from a server that
/// exited can say why — and the process is killed when the transport is
/// dropped: the command alone, or its whole process group with
/// [`StdioOptions::own_process_group`] (see [`with_options`](Self::with_options)).
#[cfg(feature = "native")]
#[cfg_attr(docsrs, doc(cfg(feature = "native")))]
pub struct StdioTransport {
    stdin: Arc<Mutex<StdinWriter>>,
    stdout: Arc<Mutex<BufReader<tokio::process::ChildStdout>>>,
    child: Arc<Mutex<Child>>,
    stderr_tail: Arc<std::sync::Mutex<StderrTail>>,
    /// The stderr drain; awaited briefly when the server exits, so its last
    /// words are in the tail before the error is built.
    stderr_drain: Mutex<Option<tokio::task::JoinHandle<()>>>,
    command: String,
    /// Where server notifications are reported (see
    /// [`McpTransport::report_notifications`]).
    notifications: Option<ServerNotifications>,
    /// What the exit watch needs besides the process (see
    /// [`McpTransport::exit_watch`]).
    ended: Arc<Ended>,
    /// The server's own process group ([`StdioOptions::own_process_group`]):
    /// killed whole, once, on `close` or drop — while its leader is unreaped.
    group: Arc<std::sync::Mutex<Option<u32>>>,
}

/// How [`StdioTransport::with_options`] starts the server. Native hosts only.
#[cfg(feature = "native")]
#[cfg_attr(docsrs, doc(cfg(feature = "native")))]
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct StdioOptions {
    own_process_group: bool,
    /// Linux: the kernel kills the server when the host goes.
    #[cfg(target_os = "linux")]
    die_with_parent: bool,
    /// Inherited variables the server does not get.
    env_remove: Vec<std::ffi::OsString>,
    /// Inherit nothing but `env_keep`.
    env_clear: bool,
    /// With `env_clear`: inherited variables it keeps.
    env_keep: Vec<std::ffi::OsString>,
}

#[cfg(feature = "native")]
impl StdioOptions {
    /// The defaults: the server runs in the host's process group.
    pub fn new() -> Self {
        Self::default()
    }

    /// Run the server in a process group of its own (Unix; ignored
    /// elsewhere):
    /// - a Ctrl+C (or another signal) sent to the host's terminal no longer
    ///   reaches it — the host decides when it stops;
    /// - [`close`](McpTransport::close) and dropping the transport kill the
    ///   whole group: what the server started (`npx` → `node`, `uvx` →
    ///   `python`) goes with it, where by default only the command itself is
    ///   killed and a child that ignores its closed input lives on;
    /// - so does the command exiting on its own, as soon as it is seen (the
    ///   exit watch, or a call finding its output closed): the server is
    ///   gone, and what it left in its group has no client. A launcher that
    ///   backgrounds the real server on its own pipes and exits takes that
    ///   server down too — it reads as gone the moment the launcher exits.
    ///
    /// The costs:
    /// - when the host exits without dropping its clients — killed, an
    ///   uncaught Ctrl+C, `process::exit`, an abort — whatever in the group
    ///   ignores its closed input keeps running, where a terminal's Ctrl+C or
    ///   hangup would have reached it in the host's group. A terminal host
    ///   should catch Ctrl+C and drop (or close) its clients;
    /// - the group is signalled only while the command itself is still the
    ///   transport's — running, or exited and not yet collected — so its id
    ///   is safe to signal; under a host that ignores SIGCHLD the command is
    ///   reaped unseen, and its group is left alone.
    pub fn own_process_group(mut self, yes: bool) -> Self {
        self.own_process_group = yes;
        self
    }

    /// Linux only: have the kernel kill the server (`SIGKILL`) when the host
    /// process dies, however it dies — killed with `SIGKILL`, by the OOM
    /// killer, a `panic = "abort"`, `std::process::exit` without dropping the
    /// client. Without it the server keeps running after such an exit,
    /// adopted by init, since nothing in the host ran to kill it.
    ///
    /// It sets `PR_SET_PDEATHSIG` in the child before the command runs, then
    /// checks that the host is still its parent; if the host died in between,
    /// the command is not run.
    ///
    /// Linux ties the signal to the **thread** that started the server, not
    /// the process, and a Tokio runtime retires its threads (an idle blocking
    /// thread, a worker that handed its work over in `block_in_place`). So
    /// these servers are started from one thread of yoagent's own, made the
    /// first time the option is used and kept for the life of the process:
    /// the signal comes only when the host process ends, wherever you
    /// connect from.
    ///
    /// What it does not do: it reaches the command only. A launcher (`npx` →
    /// `node`, `uvx` → `python`) is killed, and what it started lives on
    /// unless that exits when its input closes (most MCP servers do), or the
    /// server is started directly.
    /// [`own_process_group`](Self::own_process_group) does not cover this
    /// case either: its group is killed by the host, which is gone.
    ///
    /// Not available on other systems: macOS and the BSDs have no such
    /// setting. Under a supervisor it may not be needed: a container whose
    /// first process is the host ends everything when the host ends, and
    /// systemd stops a unit's whole cgroup by default. Off by default.
    #[cfg(target_os = "linux")]
    #[cfg_attr(docsrs, doc(cfg(target_os = "linux")))]
    pub fn die_with_parent(mut self, yes: bool) -> Self {
        self.die_with_parent = yes;
        self
    }

    /// Do not pass the host's variable `name` to the server: it starts
    /// with `name` **unset**, not empty (an empty value is still a value —
    /// a credential set to `""` can break a server that would run fine
    /// without one). Repeatable. Applies to what the server inherits; a
    /// variable given in the `env` map of
    /// [`with_options`](StdioTransport::with_options) is still set.
    ///
    /// To keep the host's provider keys out of every server it starts:
    ///
    /// ```no_run
    /// # async fn run() -> Result<(), yoagent::mcp::McpError> {
    /// use yoagent::mcp::{McpClient, StdioOptions};
    /// let options = StdioOptions::new().env_remove_all(yoagent::provider::api_key_variables());
    /// let client = McpClient::connect_stdio_with("npx", &["-y", "some-mcp-server"], None, options).await?;
    /// # Ok(()) }
    /// ```
    pub fn env_remove(mut self, name: impl Into<std::ffi::OsString>) -> Self {
        self.env_remove.push(name.into());
        self
    }

    /// [`env_remove`](Self::env_remove) for each of `names`.
    pub fn env_remove_all<I, S>(mut self, names: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<std::ffi::OsString>,
    {
        self.env_remove.extend(names.into_iter().map(Into::into));
        self
    }

    /// Pass the server **only** the host's variables named in `keep` (those
    /// that are set; one that is not stays unset), plus, as always, the `env`
    /// map — an allow-list, the opposite default to
    /// [`env_remove`](Self::env_remove) (which still wins over it). Called
    /// again, the lists add up.
    ///
    /// Most servers need at least `PATH`: to find the command when it is
    /// not in `/bin` or `/usr/bin`, and for scripts such as `npx`
    /// (`#!/usr/bin/env node`) to find their interpreter. Often `HOME` too;
    /// on Windows also `SystemRoot` (Winsock and Node need it).
    ///
    /// ```no_run
    /// # async fn run() -> Result<(), yoagent::mcp::McpError> {
    /// use yoagent::mcp::{McpClient, StdioOptions};
    /// let options = StdioOptions::new().env_clear_except(["PATH", "HOME"]);
    /// let client = McpClient::connect_stdio_with("npx", &["-y", "some-mcp-server"], None, options).await?;
    /// # Ok(()) }
    /// ```
    pub fn env_clear_except<I, S>(mut self, keep: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<std::ffi::OsString>,
    {
        self.env_clear = true;
        self.env_keep.extend(keep.into_iter().map(Into::into));
        self
    }

    /// The server's environment changes, in order: clear (keeping the
    /// allow-list's variables that are set), remove, then the caller's
    /// `env` map.
    fn apply_env(&self, cmd: &mut Command, env: Option<HashMap<String, String>>) {
        if self.env_clear {
            cmd.env_clear();
            for name in &self.env_keep {
                if let Some(value) = std::env::var_os(name) {
                    cmd.env(name, value);
                }
            }
        }
        for name in &self.env_remove {
            cmd.env_remove(name);
        }
        for (k, v) in env.into_iter().flatten() {
            cmd.env(k, v);
        }
    }
}

/// Make the kernel send `SIGKILL` to the child when the thread that spawns it
/// exits, and refuse to run the command if `parent` is no longer its parent
/// by then (the host died between the fork and the `prctl`: the signal would
/// never come). See [`StdioOptions::die_with_parent`].
#[cfg(all(feature = "native", target_os = "linux"))]
fn arm_death_signal(cmd: &mut std::process::Command, parent: libc::pid_t) {
    // SAFETY: the closure runs in the child between fork and exec, so it may
    // only make async-signal-safe calls: `prctl` and `getppid` are, and the
    // errors are built from an errno with no allocation.
    unsafe {
        std::os::unix::process::CommandExt::pre_exec(cmd, move || {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL as libc::c_ulong) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::getppid() != parent {
                return Err(std::io::Error::from_raw_os_error(libc::ESRCH));
            }
            Ok(())
        });
    }
}

/// A spawn to run on [`lasting_spawner`]'s thread.
#[cfg(all(feature = "native", target_os = "linux"))]
type SpawnJob = Box<dyn FnOnce() + Send>;

/// The thread `die_with_parent` servers are started from: made on first use
/// and never ended, so the death signal, which Linux ties to the starting
/// thread, comes only when the process ends. `None` if it could not be made.
#[cfg(all(feature = "native", target_os = "linux"))]
fn lasting_spawner() -> Option<&'static std::sync::mpsc::Sender<SpawnJob>> {
    static SPAWNER: std::sync::OnceLock<Option<std::sync::mpsc::Sender<SpawnJob>>> =
        std::sync::OnceLock::new();
    SPAWNER
        .get_or_init(|| {
            let (tx, rx) = std::sync::mpsc::channel::<SpawnJob>();
            std::thread::Builder::new()
                .name("yoagent-mcp-spawner".into())
                .spawn(move || {
                    for job in rx {
                        job();
                    }
                })
                .ok()
                .map(|_| tx)
        })
        .as_ref()
}

/// Spawn `cmd` on [`lasting_spawner`]'s thread, inside the caller's runtime
/// (the child is reaped by it, as any other).
#[cfg(all(feature = "native", target_os = "linux"))]
async fn spawn_on_lasting_thread(mut cmd: Command) -> std::io::Result<tokio::process::Child> {
    let spawner = lasting_spawner()
        .ok_or_else(|| std::io::Error::other("could not start the server-spawning thread"))?;
    let runtime = tokio::runtime::Handle::current();
    let (tx, rx) = tokio::sync::oneshot::channel();
    let job: SpawnJob = Box::new(move || {
        let _in_runtime = runtime.enter();
        let _ = tx.send(cmd.spawn());
    });
    spawner
        .send(job)
        .map_err(|_| std::io::Error::other("the server-spawning thread is gone"))?;
    rx.await
        .map_err(|_| std::io::Error::other("the server-spawning thread dropped the request"))?
}

/// How a stdio server's end shows, besides its process exiting.
#[cfg(feature = "native")]
#[derive(Default)]
struct Ended {
    /// A call found its output closed (a wrapper can outlive the server).
    output_closed: std::sync::atomic::AtomicBool,
    /// A write to its input failed: it no longer reads it.
    input_closed: std::sync::atomic::AtomicBool,
    /// `close` stopped it: not a crash.
    closed_by_host: std::sync::atomic::AtomicBool,
    /// The stderr drain read to the end: the tail is complete.
    stderr_done: std::sync::atomic::AtomicBool,
}

/// How long, after an exit is first seen, its answer may still change (gain
/// the last of the server's stderr) before it is latched.
#[cfg(feature = "native")]
const EXIT_TAIL_GRACE: std::time::Duration = std::time::Duration::from_millis(500);

/// The server's stdin, and whether a write was cut off mid-message (a call
/// cancelled or timed out while the server was not reading).
#[cfg(feature = "native")]
struct StdinWriter {
    stdin: tokio::process::ChildStdin,
    interrupted: bool,
}

/// The last lines the server wrote to stderr, at most [`StderrTail::MAX_BYTES`].
#[cfg(feature = "native")]
#[derive(Default)]
struct StderrTail {
    lines: std::collections::VecDeque<String>,
    bytes: usize,
}

#[cfg(feature = "native")]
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

    fn render(&self) -> String {
        self.lines.iter().cloned().collect::<Vec<_>>().join("\n")
    }
}

#[cfg(feature = "native")]
impl StdioTransport {
    /// Spawn a child process and create a stdio transport.
    pub async fn new(
        command: &str,
        args: &[&str],
        env: Option<HashMap<String, String>>,
    ) -> Result<Self, McpError> {
        Self::with_options(command, args, env, StdioOptions::default()).await
    }

    /// [`new`](Self::new), started as `options` says (a process group of
    /// its own, say).
    pub async fn with_options(
        command: &str,
        args: &[&str],
        env: Option<HashMap<String, String>>,
        options: StdioOptions,
    ) -> Result<Self, McpError> {
        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut cmd = std::process::Command::new(command);
        // std's `process_group` (Rust 1.64) on a std command, converted: tokio's
        // own `process_group` needs tokio 1.40 and `as_std_mut` 1.39, newer than
        // the `tokio = "1"` this crate asks for.
        #[cfg(unix)]
        if options.own_process_group {
            std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
        }
        #[cfg(target_os = "linux")]
        if options.die_with_parent {
            // `std::process::id` always fits a `pid_t` on Linux.
            arm_death_signal(&mut cmd, std::process::id() as libc::pid_t);
        }
        let mut cmd = Command::from(cmd);
        cmd.args(args)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            // Dropping the transport (or the client) ends the server.
            .kill_on_drop(true);

        options.apply_env(&mut cmd, env);

        #[cfg(target_os = "linux")]
        let spawned = if options.die_with_parent {
            spawn_on_lasting_thread(cmd).await
        } else {
            cmd.spawn()
        };
        #[cfg(not(target_os = "linux"))]
        let spawned = cmd.spawn();
        let mut child = spawned
            .map_err(|e| McpError::Transport(format!("Failed to spawn '{}': {}", command, e)))?;
        // The group's id is the leader's pid.
        let group = if cfg!(unix) && options.own_process_group {
            child.id()
        } else {
            None
        };

        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| McpError::Transport("Failed to capture stdin".into()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| McpError::Transport("Failed to capture stdout".into()))?;

        let stderr_tail = Arc::new(std::sync::Mutex::new(StderrTail::default()));
        let ended = Arc::new(Ended::default());
        let stderr_drain = match child.stderr.take() {
            Some(stderr) => {
                let (server, tail, ended) =
                    (command.to_string(), stderr_tail.clone(), ended.clone());
                Some(tokio::spawn(async move {
                    drain_stderr(stderr, server, tail).await;
                    ended
                        .stderr_done
                        .store(true, std::sync::atomic::Ordering::SeqCst);
                }))
            }
            None => {
                ended
                    .stderr_done
                    .store(true, std::sync::atomic::Ordering::SeqCst);
                None
            }
        };

        Ok(Self {
            stdin: Arc::new(Mutex::new(StdinWriter {
                stdin,
                interrupted: false,
            })),
            stdout: Arc::new(Mutex::new(BufReader::new(stdout))),
            child: Arc::new(Mutex::new(child)),
            stderr_tail,
            stderr_drain: Mutex::new(stderr_drain),
            command: command.to_string(),
            notifications: None,
            ended,
            group: Arc::new(std::sync::Mutex::new(group)),
        })
    }

    /// Kill the server's own process group, everything in it (with
    /// [`StdioOptions::own_process_group`]) — once, and only while its leader
    /// (`child`, the server's command) is still ours: running, or exited and
    /// not yet collected (a zombie). Either way it holds its pid, the
    /// group's id, so the signal cannot reach an unrelated group. Asked
    /// without collecting it (`waitid` with `WNOWAIT`), so a wrapper that
    /// exited uncollected still has its children killed. A leader already
    /// collected — by a call or the exit watch — or not ours any more (a
    /// host ignoring SIGCHLD has it reaped unseen) leaves its group alone.
    fn kill_group(&self, child: &mut Child) {
        kill_group(&self.group, child, &self.command);
    }

    /// Write one newline-terminated message to the server.
    async fn write_message(&self, json: &str) -> Result<(), McpError> {
        let mut writer = self.stdin.lock().await;
        // A message cut off by a cancelled call is still on the line: start
        // this one on a fresh line, so the server sees one bad line (which it
        // answers with a parse error, or ignores) rather than two.
        let message = if writer.interrupted {
            format!("\n{json}\n")
        } else {
            format!("{json}\n")
        };
        writer.interrupted = true; // until the write completes
        let input_closed = |what: &str, e: std::io::Error| {
            // It no longer reads its input: gone, though its process may
            // live on (see the exit watch).
            self.ended
                .input_closed
                .store(true, std::sync::atomic::Ordering::SeqCst);
            McpError::Transport(format!("{what} error: {e}"))
        };
        writer
            .stdin
            .write_all(message.as_bytes())
            .await
            .map_err(|e| input_closed("Write", e))?;
        writer
            .stdin
            .flush()
            .await
            .map_err(|e| input_closed("Flush", e))?;
        writer.interrupted = false;
        Ok(())
    }

    /// The error for a server that closed its stdout: its exit status (when
    /// it has exited) and the last of its stderr, which is where servers say
    /// why they failed (a missing package, a missing API key, a traceback).
    async fn closed_error(&self, skipped: &str) -> McpError {
        // Stdout closing can be seen before the drain has read the last of
        // stderr; give it a moment to reach the end.
        // Taken, not borrowed: a finished JoinHandle must not be polled again
        // by a later call that also finds the connection closed.
        let drain = self.stderr_drain.lock().await.take();
        if let Some(drain) = drain {
            let _ = tokio::time::timeout(std::time::Duration::from_millis(500), drain).await;
        }
        // Stdout can close a moment before the process is reaped; wait
        // briefly for its exit status rather than report it as still running.
        let status = {
            let mut child = self.child.lock().await;
            let own_group = self
                .group
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_some();
            let exited = if own_group
                && self
                    .ended
                    .output_closed
                    .load(std::sync::atomic::Ordering::SeqCst)
            {
                // An earlier call waited its window: one look (no waiting) —
                // gone since, its group goes and it is collected.
                match settle_group(&self.group, &mut child, &self.command) {
                    Some(false) => None,
                    _ => tokio::time::timeout(std::time::Duration::from_millis(500), child.wait())
                        .await
                        .ok()
                        .and_then(Result::ok),
                }
            } else if own_group {
                // One 500 ms window, without collecting a running leader: its
                // exit is seen first (its group killed), then it is collected.
                let started = std::time::Instant::now();
                let mut running = true;
                while started.elapsed() < std::time::Duration::from_millis(500) {
                    if settle_group(&self.group, &mut child, &self.command) != Some(false) {
                        running = false;
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
                if running {
                    None
                } else {
                    tokio::time::timeout(std::time::Duration::from_millis(500), child.wait())
                        .await
                        .ok()
                        .and_then(Result::ok)
                }
            } else {
                tokio::time::timeout(std::time::Duration::from_millis(500), child.wait())
                    .await
                    .ok()
                    .and_then(Result::ok)
            };
            match exited {
                Some(status) => format!("exited with {status}"),
                None => {
                    // Still running after the wait: a wrapper outliving the
                    // server (the exit watch reports it as gone).
                    self.ended
                        .output_closed
                        .store(true, std::sync::atomic::Ordering::SeqCst);
                    "closed its output".to_string()
                }
            }
        };
        let tail = stderr_suffix(&self.stderr_tail);
        McpError::Transport(format!(
            "Connection closed: MCP server '{}' {status}{skipped}{tail}",
            self.command
        ))
    }
}

/// Kill `group` (taken once) while its leader `child` is still ours — see
/// [`StdioTransport::kill_group`]. Shared with the exit watch, which kills it
/// when it first sees the leader exited, before collecting it.
#[cfg(feature = "native")]
fn kill_group(group: &std::sync::Mutex<Option<u32>>, child: &mut Child, command: &str) {
    let Some(group) = group.lock().unwrap_or_else(|e| e.into_inner()).take() else {
        return;
    };
    // `None` once tokio collected it.
    let Some(pid) = child.id() else {
        debug!(
            "MCP server '{command}': its command already exited and was collected; its process group is left alone"
        );
        return;
    };
    #[cfg(unix)]
    if let (Ok(pgid), Some(_)) = (libc::pid_t::try_from(group), leader_state(pid)) {
        // SAFETY: `killpg` takes two integers and touches no memory of
        // ours. The leader is ours and uncollected (just asked, under the
        // lock): the id is still its group's.
        if unsafe { libc::killpg(pgid, libc::SIGKILL) } == -1 {
            let e = std::io::Error::last_os_error();
            // ESRCH: the group is already gone.
            if e.raw_os_error() != Some(libc::ESRCH) {
                debug!("MCP server '{command}': killing its process group: {e}");
            }
        }
    } else {
        debug!("MCP server '{command}': its command is no longer ours to signal; its process group is left alone");
    }
    #[cfg(not(unix))]
    let _ = (group, pid);
}

/// Whether the server process has already exited. With its own group the
/// leader is only looked at, never collected (its pid is the group's id,
/// which must stay ours until the group is killed); otherwise `try_wait`,
/// whose status tokio keeps for later reads. A process tokio has already
/// collected (`id()` is `None`) has exited; a leader `waitid` cannot see
/// (not ours any more, or SIGCHLD ignored) is asked through `try_wait`.
#[cfg(feature = "native")]
fn exited_already(group: &std::sync::Mutex<Option<u32>>, child: &mut Child) -> bool {
    let Some(pid) = child.id() else {
        return true;
    };
    #[cfg(unix)]
    if group.lock().unwrap_or_else(|e| e.into_inner()).is_some() {
        if let Some(exited) = leader_state(pid) {
            return exited;
        }
    }
    #[cfg(not(unix))]
    let _ = (group, pid);
    matches!(child.try_wait(), Ok(Some(_)))
}

/// The leader `pid` as `waitid` sees it without collecting it (`WNOWAIT`):
/// `Some(true)` exited (a zombie, its pid still held), `Some(false)`
/// running, `None` not ours (collected, or reaped unseen under an ignored
/// SIGCHLD).
#[cfg(all(feature = "native", unix))]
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

/// With an own process group still to kill: where the leader stands, its
/// group handled first. `Some(true)`: it exited, its group was killed — now
/// collect it. `Some(false)`: it runs — do not collect it (a collect racing
/// its exit would free its id with the group left). `None`: no group to
/// handle, or the leader cannot be judged — collect as usual.
#[cfg(feature = "native")]
fn settle_group(
    group: &std::sync::Mutex<Option<u32>>,
    child: &mut Child,
    command: &str,
) -> Option<bool> {
    if group.lock().unwrap_or_else(|e| e.into_inner()).is_none() {
        return None;
    }
    #[cfg(unix)]
    {
        let exited = child.id().and_then(leader_state)?;
        if exited {
            kill_group(group, child, command);
        }
        Some(exited)
    }
    #[cfg(not(unix))]
    {
        let _ = (child, command);
        None
    }
}

/// `; last stderr:` and the kept tail, or nothing when the server wrote none.
#[cfg(feature = "native")]
fn stderr_suffix(tail: &std::sync::Mutex<StderrTail>) -> String {
    let tail = tail.lock().map(|t| t.render()).unwrap_or_default();
    if tail.trim().is_empty() {
        String::new()
    } else {
        format!("; last stderr:\n{tail}")
    }
}

#[cfg(feature = "native")]
impl Drop for StdioTransport {
    fn drop(&mut self) {
        if self
            .group
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_none()
        {
            return;
        }
        // Before the child (`kill_on_drop` kills the command alone). Only
        // an exit-watch poll can hold the lock now (calls and `close`
        // borrow the transport), and only for a `try_wait`: wait for it
        // briefly — `blocking_lock` would panic inside a runtime.
        for _ in 0..1000 {
            if let Ok(mut child) = self.child.try_lock() {
                self.kill_group(&mut child);
                return;
            }
            std::thread::yield_now();
        }
        warn!(
            "MCP server '{}': its process stayed locked at drop; its process group was not \
             killed (what it started may still run)",
            self.command
        );
    }
}

/// Read the server's stderr to the end, logging each line and keeping the
/// last few KB. Bytes are decoded lossily and lines are read in bounded
/// chunks, so neither binary output nor a huge line stops the draining — a
/// piped stderr nobody reads fills up and blocks the server.
#[cfg(feature = "native")]
async fn drain_stderr(
    stderr: tokio::process::ChildStderr,
    server: String,
    tail: Arc<std::sync::Mutex<StderrTail>>,
) {
    use tokio::io::AsyncReadExt;
    let mut reader = BufReader::new(stderr);
    let mut buf = Vec::new();
    loop {
        buf.clear();
        match (&mut reader).take(8192).read_until(b'\n', &mut buf).await {
            Ok(0) => return,
            Ok(_) => {
                let line = String::from_utf8_lossy(&buf).trim_end().to_string();
                if line.is_empty() {
                    continue;
                }
                debug!(target: "yoagent::mcp::stderr", server = %server, "{line}");
                if let Ok(mut tail) = tail.lock() {
                    tail.push(line);
                }
            }
            Err(e) => {
                warn!("MCP server '{server}': reading its stderr failed ({e}); it may block if it keeps writing");
                return;
            }
        }
    }
}

/// The reply to a request the *server* sent: `ping` succeeds; anything else
/// (sampling, roots, elicitation — capabilities this client does not declare)
/// is "method not found", so the server does not wait forever.
#[cfg(feature = "native")]
fn server_request_reply(method: &str, id: serde_json::Value) -> serde_json::Value {
    if method == "ping" {
        serde_json::json!({"jsonrpc": "2.0", "id": id, "result": {}})
    } else {
        warn!("MCP server asked for '{method}', which this client does not support; declining");
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {"code": -32601, "message": format!("method not supported by this client: {method}")}
        })
    }
}

/// The id of a response, numeric or the string form of one (a server may
/// echo the id back as a string).
#[cfg(feature = "native")]
fn response_id(value: &serde_json::Value) -> Option<u64> {
    match value.get("id")? {
        serde_json::Value::Number(n) => n.as_u64(),
        serde_json::Value::String(s) => s.parse().ok(),
        _ => None,
    }
}

#[cfg(feature = "native")]
#[async_trait]
impl McpTransport for StdioTransport {
    async fn send(&self, request: JsonRpcRequest) -> Result<JsonRpcResponse, McpError> {
        let request_id = request.id;
        let method = request.method.clone();
        self.write_message(&serde_json::to_string(&request)?)
            .await?;

        // Read until this request's response. The server may interleave its
        // own messages: notifications (logging, progress) are skipped —
        // `tools/list_changed` is counted first — requests (ping, sampling, roots) are answered, and a
        // response for another id — one whose caller timed out — is dropped.
        let mut stdout = self.stdout.lock().await;
        let mut non_json = 0usize;
        let mut last_non_json = String::new();
        loop {
            let mut line = String::new();
            let bytes_read = stdout
                .read_line(&mut line)
                .await
                .map_err(|e| McpError::Transport(format!("Read error: {}", e)))?;
            if bytes_read == 0 {
                let skipped = if non_json > 0 {
                    format!(
                        " ({non_json} non-JSON line(s) on stdout skipped; the last began: {last_non_json:?})"
                    )
                } else {
                    String::new()
                };
                return Err(self.closed_error(&skipped).await);
            }
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let value: serde_json::Value = match serde_json::from_str(line) {
                Ok(v) => v,
                Err(e) => {
                    // Stray output (a banner, a debug print), the rest of a
                    // line a cancelled call left half-read — or the server's
                    // real answer, written broken. Say so: skipping it
                    // silently turns a broken answer into a timeout.
                    non_json += 1;
                    last_non_json = line.chars().take(80).collect();
                    warn!(
                        "MCP server '{}': skipping a non-JSON line on stdout during '{method}' ({} bytes, {e}): {last_non_json:?}",
                        self.command,
                        line.len()
                    );
                    continue;
                }
            };
            if let Some(server_method) = value.get("method").and_then(|m| m.as_str()) {
                match value.get("id").cloned() {
                    Some(id) => {
                        let reply = server_request_reply(server_method, id);
                        self.write_message(&reply.to_string()).await?;
                    }
                    None => {
                        debug!("MCP stdio: server notification '{server_method}'");
                        note_notification(server_method, self.notifications.as_ref());
                    }
                }
                continue;
            }
            match response_id(&value) {
                Some(id) if id == request_id => return Ok(serde_json::from_value(value)?),
                // JSON-RPC allows a null id on an error the server could not
                // attribute to a request — usually a line it could not parse.
                // Calls are one at a time, so it is taken as this one's;
                // logged, since an interrupted earlier write can cause it.
                None if value.get("error").is_some() => {
                    warn!(
                        "MCP server '{}': an error without an id arrived during '{method}'; reporting it for this call",
                        self.command
                    );
                    return Ok(serde_json::from_value(value)?);
                }
                other => debug!("MCP stdio: dropping a response for id {other:?} on '{method}'"),
            }
        }
    }

    async fn notify(&self, notification: JsonRpcNotification) -> Result<(), McpError> {
        self.write_message(&serde_json::to_string(&notification)?)
            .await
    }

    fn report_notifications(&mut self, to: ServerNotifications) -> bool {
        self.notifications = Some(to);
        true
    }

    fn exit_watch(&self) -> Option<ExitWatch> {
        // Weak: a watch kept after its client is dropped must not keep the
        // process alive (it is killed when the transport goes).
        let child = Arc::downgrade(&self.child);
        let (tail, ended, command, group) = (
            self.stderr_tail.clone(),
            self.ended.clone(),
            self.command.clone(),
            self.group.clone(),
        );
        // Gone is reported at once; the answer settles (the reason looked up
        // again, the stderr tail read again) until the drain has read the
        // tail or `EXIT_TAIL_GRACE` since first sight, then it is latched.
        let first_seen = std::sync::Mutex::new(None::<std::time::Instant>);
        // The reason last seen, without the stderr tail (added once below).
        let provisional = std::sync::Mutex::new(None::<String>);
        let latched = std::sync::Mutex::new(None::<String>);
        Some(ExitWatch::new(move || {
            use std::sync::atomic::Ordering::SeqCst;
            let mut latched = latched.lock().unwrap_or_else(|p| p.into_inner());
            // With a group still to kill, every poll looks once (no waiting,
            // nothing collected): a leader that outlived its first sight and
            // exits later still takes its group then.
            if group.lock().unwrap_or_else(|p| p.into_inner()).is_some() {
                if let Some(child) = child.upgrade() {
                    if let Ok(mut child) = child.try_lock() {
                        let _ = settle_group(&group, &mut child, &command);
                    }
                }
            }
            if let Some(why) = latched.as_ref() {
                return Some(why.clone());
            }
            let mut provisional = provisional.lock().unwrap_or_else(|p| p.into_inner());
            let why = if ended.closed_by_host.load(SeqCst) {
                Some(format!("MCP server '{command}' was closed (`close`)"))
            } else if let Some(child) = child.upgrade() {
                // Held only while a call reaps a server whose output closed,
                // by `close`, or by the transport's drop: the last answer, or
                // not known yet.
                match child.try_lock() {
                    Err(_) => provisional.clone(),
                    Ok(mut child) => {
                        // With an own group: an exited leader's group goes
                        // before `try_wait` collects it (its id is then
                        // free); a running one is not collected at all.
                        let state = match settle_group(&group, &mut child, &command) {
                            Some(false) => Ok(None),
                            _ => child.try_wait(),
                        };
                        match state {
                        Ok(Some(status)) => {
                            Some(format!("MCP server '{command}' exited with {status}"))
                        }
                        Ok(None) if ended.output_closed.load(SeqCst) => Some(format!(
                            "MCP server '{command}' closed its output (its process is still running)"
                        )),
                        Ok(None) if ended.input_closed.load(SeqCst) => Some(format!(
                            "MCP server '{command}' no longer reads its input (its process is still running)"
                        )),
                        Ok(None) => None,
                        // Not waitable (`ECHILD`: SIGCHLD ignored, or reaped
                        // elsewhere): it will not answer again either.
                        Err(e) => Some(format!(
                            "MCP server '{command}' has gone (exit status unknown: {e})"
                        )),
                        }
                    }
                }
            } else {
                // Its transport was dropped, killing it: nothing to wait for.
                let why = format!("MCP server '{command}' was closed: its client was dropped");
                *latched = Some(why.clone());
                return Some(why);
            };
            let why = why?;
            *provisional = Some(why.clone());
            // Before the tail is read: the drain pushes its last line, then
            // sets `stderr_done`, so a tail read after seeing it is complete.
            let done = ended.stderr_done.load(SeqCst);
            let why = format!("{why}{}", stderr_suffix(&tail));
            let first = *first_seen
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .get_or_insert_with(std::time::Instant::now);
            if done || first.elapsed() >= EXIT_TAIL_GRACE {
                *latched = Some(why.clone());
            }
            Some(why)
        }))
    }

    async fn close(&self) -> Result<(), McpError> {
        let mut child = self.child.lock().await;
        // A server that had already exited (crashed, say) is reported as
        // that, not as closed by the host: a host restarts a crashed server
        // and not a closed one, and nothing may have looked before `close`.
        if !exited_already(&self.group, &mut child) {
            self.ended
                .closed_by_host
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }
        // Kill the server and reap it. An error here means it had already
        // exited, which is what close wants anyway: logged, not returned.
        self.kill_group(&mut child);
        if let Err(e) = child.kill().await {
            debug!("MCP server '{}': kill on close: {e}", self.command);
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// HTTP Transport
// ---------------------------------------------------------------------------

/// Which HTTP redirects an [`HttpTransport`] follows ([`HttpTransport::with_redirects`]).
/// Native targets only: on wasm32 the host's `fetch` follows redirects itself.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum Redirects {
    /// None: a redirect is an error naming the origin it pointed to.
    None,
    /// Within the URL's own origin — scheme, host and port — up to 10: a
    /// server moving `/mcp` to `/mcp/` with a 307 or 308 works (a 301, 302
    /// or 303 makes the HTTP client resend the POST as a GET, without its
    /// body, which no MCP endpoint answers), while one pointing at another
    /// host, or from `https` to `http`, is an error naming the origin it
    /// pointed to, so the transport's headers never leave for it. The default.
    #[default]
    SameOrigin,
    /// Any, up to 10 (what earlier versions did). The HTTP client drops
    /// `Authorization` and `Cookie` on a hop to another host, but **not**
    /// other headers: an API key set with
    /// [`with_header`](HttpTransport::with_header) goes to wherever the
    /// server points.
    Any,
}

/// The redirect policy for `redirects`.
#[cfg(not(target_arch = "wasm32"))]
fn redirect_policy(redirects: Redirects) -> reqwest::redirect::Policy {
    use reqwest::redirect::Policy;
    match redirects {
        Redirects::None => Policy::custom(|attempt| {
            let to = url_origin(attempt.url());
            attempt.error(RedirectRefused(format!(
                "the server redirected (to {to}); redirects are off (HttpTransport::with_redirects)"
            )))
        }),
        Redirects::SameOrigin => crate::provider::same_origin_redirects(
            "refused, so the transport's headers do not go there (HttpTransport::with_redirects)",
        ),
        Redirects::Any => Policy::limited(10),
    }
}

#[cfg(not(target_arch = "wasm32"))]
use crate::provider::RedirectRefused;

/// Where a URL points, and nothing that may be a credential: its scheme,
/// host and port. The path (some services put a key in it), query, fragment
/// and userinfo are left out, so error text and logs — which reach the model
/// as a failed tool result — carry no key from the configured URL (one in a
/// host name, `https://<key>.example.com`, would still show).
fn url_origin(url: &reqwest::Url) -> String {
    url.origin().ascii_serialization()
}

/// [`url_origin`] of a configured URL; one that does not parse is named only
/// as "the server".
fn named_origin(url: &str) -> String {
    reqwest::Url::parse(url)
        .map(|u| url_origin(&u))
        .unwrap_or_else(|_| "the server".into())
}

/// The parts of a configured URL that may be a key — its path, query and
/// userinfo: every piece of 8 or more characters (a segment, a query pair or
/// value, the user name, the password; raw and percent-decoded), and the
/// whole path or query around one — so a server's body quoted into an error
/// (`Cannot POST /mcp/<key>`, an echoed `api_key=…`) and a JSON-RPC error's
/// `message` (not its `data`) have them replaced first. Built from the URL as
/// sent (trailing `/` trimmed). Longest first, so a whole part is replaced
/// before its pieces.
#[derive(Default, Clone)]
struct UrlSecrets(Vec<String>);

impl UrlSecrets {
    const MIN_PIECE: usize = 8;

    fn of(url: &str) -> Self {
        let Ok(url) = reqwest::Url::parse(url) else {
            return Self::default();
        };
        let mut all = Vec::new();
        // A part's pieces worth hiding, raw and decoded; the whole part goes
        // with them only when it has one, so a key-free `/mcp` stays readable.
        let mut part = |whole: &str, pieces: Vec<String>| {
            let pieces: Vec<String> = pieces
                .iter()
                .flat_map(|p| [p.clone(), percent_decoded(p)])
                .filter(|p| p.chars().count() >= Self::MIN_PIECE)
                .collect();
            if !pieces.is_empty() {
                all.push(whole.to_owned());
                all.extend(pieces);
            }
        };
        part(
            url.path(),
            url.path().split('/').map(str::to_owned).collect(),
        );
        if let Some(query) = url.query() {
            let mut pieces = Vec::new();
            for pair in query.split('&') {
                pieces.push(pair.to_owned());
                if let Some((_, value)) = pair.split_once('=') {
                    pieces.push(value.to_owned());
                }
            }
            pieces.extend(url.query_pairs().map(|(_, value)| value.into_owned()));
            part(query, pieces);
        }
        part(url.username(), vec![url.username().to_owned()]);
        if let Some(password) = url.password() {
            part(password, vec![password.to_owned()]);
        }
        all.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
        all.dedup();
        Self(all)
    }

    /// These secrets plus `values` (credentials the caller set or an
    /// [`AuthorizationSource`] handed out): each whole value and, after an
    /// auth scheme (`Bearer xyz`), its credential — pieces of 8 or more
    /// characters, longest first.
    fn with_values<'a>(&self, values: impl IntoIterator<Item = &'a str>) -> Self {
        let mut all = self.0.clone();
        for value in values {
            let credential = value.split_once(' ').map(|(_, c)| c.trim());
            for piece in [Some(value.trim()), credential].into_iter().flatten() {
                if piece.chars().count() >= Self::MIN_PIECE {
                    all.push(piece.to_owned());
                }
            }
        }
        all.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
        all.dedup();
        Self(all)
    }

    /// `text` with every secret replaced.
    fn scrub(&self, text: &str) -> String {
        let mut text = text.to_owned();
        for secret in &self.0 {
            if text.contains(secret.as_str()) {
                text = text.replace(secret.as_str(), "[redacted]");
            }
        }
        text
    }

    /// `body`, trimmed and scrubbed, cut to 200 characters.
    fn excerpt(&self, body: &str) -> String {
        self.scrub(body.trim()).chars().take(200).collect()
    }
}

/// `raw` with its `%XX` escapes decoded (lossy UTF-8); a malformed escape is
/// kept as written.
fn percent_decoded(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = |b: u8| (b as char).to_digit(16);
        match (
            bytes[i],
            bytes.get(i + 1).copied().and_then(hex),
            bytes.get(i + 2).copied().and_then(hex),
        ) {
            (b'%', Some(hi), Some(lo)) => {
                out.push((hi * 16 + lo) as u8);
                i += 3;
            }
            (b, _, _) => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// What a server said when it refused a request's credentials: handed to
/// [`AuthorizationSource::challenged`]. `#[non_exhaustive]`; fields may be
/// added (a parsed `resource_metadata`, say). Build one with
/// [`new`](Self::new) to test a source.
#[derive(Clone)]
#[non_exhaustive]
pub struct AuthChallenge {
    /// The response's status: 401 today. A later release may also pass a
    /// 403 `insufficient_scope` (step-up), so check it.
    pub status: u16,
    /// The response's `WWW-Authenticate` headers, if it sent any (several
    /// joined with `, `): how to sign in (`Bearer resource_metadata="…"`,
    /// an `error="invalid_token"`). Not redacted: a source needs the URLs in
    /// it.
    pub www_authenticate: Option<String>,
    /// Which request was refused, for logs and messages — not for matching:
    /// its JSON-RPC method (`initialize`, `tools/call`, …), or `DELETE` for
    /// the request that closes the session.
    pub method: String,
    /// The `Authorization` value the server refused (`None` if the request
    /// went without one). Private, and `[redacted]` in `Debug`.
    refused: Option<String>,
}

impl AuthChallenge {
    /// A challenge with no `WWW-Authenticate` and no refused value.
    pub fn new(status: u16, method: impl Into<String>) -> Self {
        Self {
            status,
            www_authenticate: None,
            method: method.into(),
            refused: None,
        }
    }

    /// With the response's `WWW-Authenticate` value.
    pub fn with_www_authenticate(mut self, challenge: impl Into<String>) -> Self {
        self.www_authenticate = Some(challenge.into());
        self
    }

    /// With the `Authorization` value the server refused.
    pub fn with_refused(mut self, value: impl Into<String>) -> Self {
        self.refused = Some(value.into());
        self
    }

    /// The `Authorization` value the server refused, `None` if the request
    /// carried none. Compare it with your current value: when several
    /// requests are refused at once, only the first needs a refresh — the
    /// others carry a value you already replaced, and can be answered with
    /// the current one.
    pub fn refused(&self) -> Option<&str> {
        self.refused.as_deref()
    }
}

impl std::fmt::Debug for AuthChallenge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AuthChallenge")
            .field("status", &self.status)
            .field("www_authenticate", &self.www_authenticate)
            .field("method", &self.method)
            .field("refused", &self.refused.as_ref().map(|_| "[redacted]"))
            .finish()
    }
}

/// Where an [`HttpTransport`] gets its `Authorization` header, request by
/// request: for credentials that change during a session — an OAuth access
/// token that expires and is refreshed — without a new transport (and so a
/// new MCP session). Installed with
/// [`HttpTransport::with_authorization`].
///
/// The transport asks [`authorization`](Self::authorization) before every
/// request (each POST, and the closing `DELETE`). When the server answers
/// 401 it calls [`challenged`](Self::challenged) once for that request; a
/// new value sends the request once more, the MCP session kept (the value
/// it refused again is not resent). Requests can run concurrently, so
/// several may report the same 401: collapsing those into one refresh is
/// the source's job ([`AuthChallenge::refused`] says which value each
/// carried).
///
/// Values are the whole header value (`Bearer <token>`), visible ASCII; the
/// transport marks them sensitive and replaces them (and the credential
/// after the scheme) with `[redacted]` in everything it quotes from the
/// server.
#[cfg_attr(target_arch = "wasm32", async_trait::async_trait(?Send))]
#[cfg_attr(not(target_arch = "wasm32"), async_trait::async_trait)]
pub trait AuthorizationSource: crate::rt::MaybeSend + crate::rt::MaybeSync {
    /// The `Authorization` value for the next request; `Ok(None)` sends it
    /// without one. An error fails the request before it is sent (as a
    /// `Transport` error naming the request and quoting it).
    async fn authorization(&self) -> Result<Option<String>, McpError>;

    /// The server refused a request with `challenge` (a 401 today; check
    /// [`status`](AuthChallenge::status)). A new value sends that request
    /// once more with it; `Ok(None)` (the default) gives up and the request
    /// fails with [`McpError::Http`], the challenge in its
    /// [`www_authenticate`](McpError::www_authenticate). An error fails the
    /// request (a `Transport` error naming the request and quoting it).
    async fn challenged(&self, challenge: &AuthChallenge) -> Result<Option<String>, McpError> {
        let _ = challenge;
        Ok(None)
    }
}

/// Whether a caller's header `name` carries a credential, so its value is
/// redacted: `authorization`, `proxy-authorization`, `cookie`, and any name
/// with `key`, `token`, `secret`, `auth` or `session` in it. A `User-Agent`
/// stays readable.
fn is_credential_header(name: &reqwest::header::HeaderName) -> bool {
    let name = name.as_str();
    matches!(name, "authorization" | "proxy-authorization" | "cookie")
        || ["key", "token", "secret", "auth", "session"]
            .iter()
            .any(|part| name.contains(part))
}

/// The response's `WWW-Authenticate` headers on a 401 or 403: every one (a
/// server may send one per scheme, `Basic` before `Bearer`), joined with
/// `, `, bytes outside visible ASCII decoded lossily rather than dropped.
fn challenge_of(resp: &reqwest::Response) -> Option<String> {
    let status = resp.status().as_u16();
    if status != 401 && status != 403 {
        return None;
    }
    let all: Vec<String> = resp
        .headers()
        .get_all(reqwest::header::WWW_AUTHENTICATE)
        .iter()
        .map(|v| String::from_utf8_lossy(v.as_bytes()).into_owned())
        .collect();
    (!all.is_empty()).then(|| all.join(", "))
}

/// How a request went through [`HttpTransport::send_authorized`].
struct Sent {
    resp: reqwest::Response,
    /// Sent a second time with a new value from the source.
    retried: bool,
}

/// A failed request as an error: `context`, then the HTTP client's error —
/// with, for a redirect not followed, why (its source). The client's error
/// names the request's URL; that is dropped (see [`url_origin`]).
fn http_error(context: &str, e: reqwest::Error) -> McpError {
    let e = e.without_url();
    let text = if e.is_redirect() {
        crate::provider::with_causes(&e)
    } else {
        e.to_string()
    };
    McpError::Transport(format!("{context}: {text}"))
}

/// Communicates with an MCP server via HTTP POST (JSON-RPC over HTTP).
///
/// Covers the **request/response subset of Streamable HTTP** — servers that
/// answer a POST with an SSE-framed response, whether or not they then close
/// the stream: `text/event-stream` bodies, `Mcp-Session-Id` capture and replay,
/// `202`/`204` acknowledgements, and session teardown on
/// [`close`](McpTransport::close). Plain JSON-RPC bodies keep working.
///
/// The body is parsed incrementally and [`send`](McpTransport::send) returns at
/// the blank-line-terminated frame carrying this request's response, so a
/// server that keeps the POST stream open after answering does not block the
/// call. Two consequences worth knowing: returning mid-body forgoes connection
/// reuse (a server that has not already closed the body costs a fresh
/// connection, and TLS handshake, next call), and a plain JSON-RPC body has no
/// frames to return early at, so it is read to the end as before.
///
/// A stalled server — one that accepts the POST and then sends nothing — is
/// bounded by an idle read timeout (120s) rather than hanging. The timer resets
/// on every read, so a slow-but-progressing call is never cut off.
///
/// Not covered: the `GET` server→client stream and `Last-Event-ID`
/// resumability. [`McpTransport`] is `send`/`close` only, so a server-initiated
/// message has nowhere to be delivered — supporting them would mean growing the
/// trait an inbound channel. Notifications that arrive on the POST stream
/// *before* the response are read and skipped; any that trail it are not, since
/// the call has already returned by then. A server that blocks awaiting a reply
/// to a `sampling/createMessage` it sent on this stream will therefore time out
/// rather than be answered.
///
/// Extra request headers — an auth token, a `User-Agent` — are set with
/// [`with_header`](Self::with_header) and go on every request of the session.
/// A credential that changes during the session (an OAuth access token) comes
/// from an [`AuthorizationSource`] instead
/// ([`with_authorization`](Self::with_authorization)).
pub struct HttpTransport {
    client: reqwest::Client,
    base_url: String,
    /// The server as errors name it: scheme, host and port ([`url_origin`]).
    origin: String,
    /// The URL's secrets; [`redactor`](Self::redactor) adds the credential
    /// values, for scrubbing a server's body or a JSON-RPC error's message.
    secrets: UrlSecrets,
    /// The caller's headers, on every request. Values are marked sensitive.
    headers: reqwest::header::HeaderMap,
    /// Where the `Authorization` header comes from, request by request.
    authorization: Option<Arc<dyn AuthorizationSource>>,
    /// The caller's credential header values ([`is_credential_header`]),
    /// redacted for the transport's life.
    fixed_secrets: Vec<String>,
    /// Values the source has handed out, redacted (the latest
    /// [`Self::MAX_ISSUED`]).
    issued: std::sync::Mutex<Vec<String>>,
    /// Session assigned by the server on `initialize`, replayed on subsequent
    /// requests. `Mutex` because [`McpTransport::send`] takes `&self`.
    session_id: Mutex<Option<String>>,
    /// Where notifications read on a POST stream are reported (see
    /// [`McpTransport::report_notifications`]).
    notifications: Option<ServerNotifications>,
}

impl HttpTransport {
    /// Idle bound between reads, not a bound on the whole call.
    ///
    /// A `tools/call` may legitimately run for minutes; what must not be
    /// tolerated is a server that accepts the POST and then sends *nothing*.
    /// `read_timeout` resets on every successful read, so a long call that
    /// streams progress frames keeps its connection alive while a stalled one
    /// is cut. (A whole-request `timeout` cannot tell those apart, which is why
    /// it is deliberately not used here.)
    #[cfg(not(target_arch = "wasm32"))]
    const READ_IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

    /// Create a new HTTP transport. It follows redirects within the URL's own
    /// origin only ([`Redirects::SameOrigin`]); see
    /// [`with_redirects`](Self::with_redirects).
    pub fn new(url: &str) -> Result<Self, McpError> {
        let client = Self::client_for(Redirects::default())?;
        Ok(Self {
            client,
            base_url: url.trim_end_matches('/').to_string(),
            origin: named_origin(url),
            secrets: UrlSecrets::of(url.trim_end_matches('/')),
            headers: reqwest::header::HeaderMap::new(),
            authorization: None,
            fixed_secrets: Vec::new(),
            issued: std::sync::Mutex::new(Vec::new()),
            session_id: Mutex::new(None),
            notifications: None,
        })
    }

    /// Per the spec, a 404 on a request carrying a session means the server
    /// dropped it. Keeping the dead id would make every later request fail
    /// identically, with an error that reads like a bad URL — so the current
    /// session, if it is the one the request carried, is cleared and named. `None` when `status` is not a 404, when the request carried
    /// no session (`sent`), or when the current session is not the one it
    /// carried (a newer one is kept).
    async fn expired_session(
        &self,
        status: reqwest::StatusCode,
        method: &str,
        sent: Option<&str>,
    ) -> Option<McpError> {
        if status != reqwest::StatusCode::NOT_FOUND {
            return None;
        }
        // Only the session this request carried has expired: a newer one (a
        // re-initialize while this request was in flight) is kept, and a
        // request sent without one says nothing about sessions. The id is not
        // logged: the server treats it as a bearer of the session.
        let mut current = self.session_id.lock().await;
        if sent.is_none() || current.as_deref() != sent {
            return None;
        }
        current.take();
        drop(current);
        warn!("MCP session was rejected (HTTP 404 on '{method}'); reconnect to start a new one");
        Some(McpError::http(
            404,
            format!(
                "MCP session expired (HTTP 404 on '{method}'); reconnect to start a new session"
            ),
        ))
    }

    fn client_for(redirects: Redirects) -> Result<reqwest::Client, McpError> {
        let builder = crate::tls::with_added_roots(reqwest::Client::builder());
        // The fetch-based wasm client has no read timeout and no redirect
        // policy; the host's own request limits and `fetch` apply there.
        #[cfg(not(target_arch = "wasm32"))]
        let builder = builder
            .read_timeout(Self::READ_IDLE_TIMEOUT)
            .redirect(redirect_policy(redirects));
        #[cfg(target_arch = "wasm32")]
        let _ = redirects;
        builder
            .build()
            .map_err(|e| McpError::Transport(crate::provider::client_build_error_text(&e)))
    }

    /// Which redirects to follow (native targets; on wasm32 the host's
    /// `fetch` decides). The default, [`Redirects::SameOrigin`], keeps the
    /// transport's headers — [`with_header`](Self::with_header)'s credentials —
    /// from following a redirect to another host, or from `https` to `http`.
    pub fn with_redirects(mut self, redirects: Redirects) -> Result<Self, McpError> {
        self.client = Self::client_for(redirects)?;
        Ok(self)
    }

    /// Headers the transport or the HTTP client sets itself; a caller's header
    /// of the same name would break the protocol or the request framing, so
    /// [`with_header`](Self::with_header) refuses them.
    const RESERVED_HEADERS: [&'static str; 7] = [
        "accept",
        "content-type",
        "mcp-session-id",
        "content-length",
        "transfer-encoding",
        "connection",
        "host",
    ];

    /// Send `name: value` on every request of the session: `initialize`, the
    /// `initialized` notification, tool calls and the closing `DELETE`.
    ///
    /// Setting the same name again replaces the value. The value is marked
    /// sensitive, so it stays out of debug output. An invalid name, a value
    /// that is not visible ASCII, or a name the transport or HTTP client sets
    /// itself (`Accept`, `Content-Type`, `Mcp-Session-Id`, `Content-Length`,
    /// `Transfer-Encoding`, `Connection`, `Host`) is an error here, before
    /// anything is sent. The headers are fixed for the transport's lifetime;
    /// for a token that changes during a session, use
    /// [`with_authorization`](Self::with_authorization). The value of a
    /// credential header — `authorization`, `proxy-authorization`, `cookie`,
    /// or a name containing `key`, `token`, `secret`, `auth` or `session` —
    /// is also replaced with `[redacted]` (whole, and the credential after an
    /// auth scheme; pieces of 8+ characters) in what the transport quotes
    /// from the server.
    ///
    /// ```no_run
    /// # async fn run(token: &str) -> Result<(), yoagent::mcp::McpError> {
    /// use yoagent::mcp::{HttpTransport, McpClient};
    /// let transport = HttpTransport::new("https://mcp.example.com/mcp")?
    ///     .with_header("authorization", format!("Bearer {token}"))?;
    /// let client = McpClient::connect_http_with(transport).await?;
    /// # Ok(()) }
    /// ```
    pub fn with_header(mut self, name: &str, value: impl AsRef<str>) -> Result<Self, McpError> {
        let header = reqwest::header::HeaderName::from_bytes(name.as_bytes())
            .map_err(|e| McpError::Transport(format!("invalid header name {name:?}: {e}")))?;
        if Self::RESERVED_HEADERS.contains(&header.as_str()) {
            return Err(McpError::Transport(format!(
                "header {name:?} is set by the MCP transport or HTTP client and cannot be overridden"
            )));
        }
        if header == reqwest::header::AUTHORIZATION && self.authorization.is_some() {
            return Err(Self::two_authorizations());
        }
        // The value may be a secret: name the header, never echo the value.
        // Visible ASCII only: `HeaderValue` also takes bytes 0x80-0xFF, which
        // many servers reject and wasm32's fetch-based client refuses on every
        // request — refuse them here instead.
        let invalid = || McpError::Transport(format!("invalid value for header {name:?}"));
        let mut value =
            reqwest::header::HeaderValue::from_str(value.as_ref()).map_err(|_| invalid())?;
        if value.to_str().is_err() {
            return Err(invalid());
        }
        value.set_sensitive(true);
        if is_credential_header(&header) {
            if let Ok(text) = value.to_str() {
                self.fixed_secrets.push(text.to_owned());
            }
        }
        self.headers.insert(header, value);
        Ok(self)
    }

    /// How many values from an [`AuthorizationSource`] are remembered for
    /// redaction: a token refreshed hourly for days stays well inside it.
    /// The caller's own header values are kept apart and never dropped.
    const MAX_ISSUED: usize = 256;

    fn two_authorizations() -> McpError {
        McpError::Transport(
            "an Authorization header and an authorization source cannot both be set: \
             the source supplies the header"
                .into(),
        )
    }

    /// Take the `Authorization` header from `source`, request by request:
    /// for a credential that changes during a session (an OAuth access token
    /// refreshed when it expires) without a new transport. See
    /// [`AuthorizationSource`]. An `authorization` header already set with
    /// [`with_header`](Self::with_header) is an error (and the other way
    /// round), so one transport has one source of credentials.
    ///
    /// ```no_run
    /// # use std::sync::Arc;
    /// # use yoagent::mcp::{AuthChallenge, AuthorizationSource, HttpTransport, McpClient, McpError};
    /// struct Tokens; // your OAuth client
    /// #[async_trait::async_trait]
    /// impl AuthorizationSource for Tokens {
    ///     async fn authorization(&self) -> Result<Option<String>, McpError> {
    ///         Ok(Some(format!("Bearer {}", "current-access-token")))
    ///     }
    ///     async fn challenged(&self, _: &AuthChallenge) -> Result<Option<String>, McpError> {
    ///         // Refresh, then retry the request once with the new token.
    ///         Ok(Some(format!("Bearer {}", "refreshed-access-token")))
    ///     }
    /// }
    /// # async fn run() -> Result<(), McpError> {
    /// let transport = HttpTransport::new("https://mcp.example.com/mcp")?
    ///     .with_authorization(Arc::new(Tokens))?;
    /// let client = McpClient::connect_http_with(transport).await?;
    /// # Ok(()) }
    /// ```
    pub fn with_authorization(
        mut self,
        source: Arc<dyn AuthorizationSource>,
    ) -> Result<Self, McpError> {
        if self.headers.contains_key(reqwest::header::AUTHORIZATION) {
            return Err(Self::two_authorizations());
        }
        self.authorization = Some(source);
        Ok(self)
    }

    /// Note a value the source handed out, for redaction.
    fn remember(&self, value: String) {
        let mut issued = self.issued.lock().unwrap_or_else(|e| e.into_inner());
        if issued.contains(&value) {
            return;
        }
        if issued.len() >= Self::MAX_ISSUED {
            issued.remove(0);
        }
        issued.push(value);
    }

    /// What to redact now: the URL's secrets and every credential value.
    fn redactor(&self) -> UrlSecrets {
        let issued = self.issued.lock().unwrap_or_else(|e| e.into_inner());
        self.secrets.with_values(
            self.fixed_secrets
                .iter()
                .chain(issued.iter())
                .map(String::as_str),
        )
    }

    /// A value from the source's `call` (`authorization()` /
    /// `challenged()`) as a header: visible ASCII, marked sensitive,
    /// remembered for redaction. Never echoes it in an error.
    fn authorization_value(
        &self,
        value: &str,
        call: &str,
        method: &str,
    ) -> Result<reqwest::header::HeaderValue, McpError> {
        let invalid = || {
            McpError::Transport(format!(
                "the authorization source's {call} returned a value for '{method}' that is not \
                 a valid header value (visible ASCII); not sent"
            ))
        };
        let mut header = reqwest::header::HeaderValue::from_str(value).map_err(|_| invalid())?;
        if header.to_str().is_err() {
            return Err(invalid());
        }
        header.set_sensitive(true);
        self.remember(value.to_owned());
        Ok(header)
    }

    /// Send the request `build` makes, with the source's `Authorization`
    /// when there is one; on a 401, ask the source once and, given a new
    /// value, send it once more. `build` is called again for the retry, so
    /// the request (session id included) is the same.
    async fn send_authorized(
        &self,
        method: &str,
        build: impl Fn() -> reqwest::RequestBuilder,
        context: impl Fn() -> String,
    ) -> Result<Sent, McpError> {
        let context = &context;
        let send = |builder: reqwest::RequestBuilder| async move {
            builder.send().await.map_err(|e| http_error(&context(), e))
        };
        let Some(source) = &self.authorization else {
            let resp = send(build()).await?;
            return Ok(Sent {
                resp,
                retried: false,
            });
        };
        let with = |value: Option<reqwest::header::HeaderValue>| match value {
            Some(value) => build().header(reqwest::header::AUTHORIZATION, value),
            None => build(),
        };
        let source_failed = |when: &str, e: McpError| {
            McpError::Transport(format!(
                "the authorization source failed {when} '{method}': {e}"
            ))
        };
        let first = source
            .authorization()
            .await
            .map_err(|e| source_failed("before", e))?;
        let header = match &first {
            Some(value) => Some(self.authorization_value(value, "authorization()", method)?),
            None => None,
        };
        let resp = send(with(header)).await?;
        if resp.status() != reqwest::StatusCode::UNAUTHORIZED {
            return Ok(Sent {
                resp,
                retried: false,
            });
        }
        let mut challenge = AuthChallenge::new(401, method);
        challenge.www_authenticate = challenge_of(&resp);
        challenge.refused = first.clone();
        let Some(retry) = source
            .challenged(&challenge)
            .await
            .map_err(|e| source_failed("after HTTP 401 on", e))?
        else {
            return Ok(Sent {
                resp,
                retried: false,
            });
        };
        if Some(&retry) == first.as_ref() {
            warn!(
                "the authorization source returned the value the server just refused on \
                 '{method}' (HTTP 401); not retrying"
            );
            return Ok(Sent {
                resp,
                retried: false,
            });
        }
        let header = self.authorization_value(&retry, "challenged()", method)?;
        debug!("MCP server refused the credentials on '{method}' (HTTP 401); retrying once with the source's new value");
        let resp = send(with(Some(header))).await?;
        if resp.status() == reqwest::StatusCode::UNAUTHORIZED {
            warn!(
                "MCP server refused the authorization source's new value too on '{method}' \
                 (HTTP 401)"
            );
        }
        Ok(Sent {
            resp,
            retried: true,
        })
    }

    /// A non-success response as an [`McpError::Http`]: its status, the
    /// server's body (redacted, cut), and on a 401 / 403 its
    /// `WWW-Authenticate`.
    async fn status_error(&self, sent: Sent, what: &str) -> McpError {
        let Sent { resp, retried } = sent;
        let status = resp.status();
        let challenge = challenge_of(&resp);
        let again = if retried && status == reqwest::StatusCode::UNAUTHORIZED {
            " (refused again after the authorization source supplied a new value)"
        } else {
            ""
        };
        // Carry the body: servers explain themselves in it, and dropping it
        // leaves the caller with a bare status to guess from.
        let message = match resp.text().await {
            Ok(body) if body.trim().is_empty() => {
                format!("HTTP {status} from server on {what}{again}")
            }
            Ok(body) => format!(
                "HTTP {status} from server on {what}{again}: {}",
                self.redactor().excerpt(body.trim())
            ),
            Err(e) => format!(
                "HTTP {status} from server on {what}{again} (body unreadable: {})",
                e.without_url()
            ),
        };
        McpError::http(status.as_u16(), message).with_www_authenticate(challenge)
    }

    /// A request to the server with the caller's headers; every request path
    /// goes through here so none of them misses them.
    fn request(&self, method: reqwest::Method) -> reqwest::RequestBuilder {
        self.client
            .request(method, &self.base_url)
            .headers(self.headers.clone())
    }

    /// Decide whether `payload` is *this request's* JSON-RPC response.
    ///
    /// Selection is structural rather than "does it deserialize". Every field
    /// of [`JsonRpcResponse`] except `jsonrpc` is optional and unknown keys are
    /// ignored, so a server→client notification like
    /// `{"jsonrpc":"2.0","method":"notifications/progress",...}` deserializes
    /// cleanly into an all-`None` shell. Streamable HTTP servers routinely emit
    /// progress and logging notifications on the POST stream *ahead of* the
    /// result, so accepting the first thing that parses would return the
    /// notification and silently discard the answer.
    fn response_for(payload: &str, request_id: u64) -> Option<JsonRpcResponse> {
        let value: serde_json::Value = serde_json::from_str(payload).ok()?;
        // Responses never carry `method`. The result-or-error check below
        // happens to reject every *well-formed* frame this one does; what this
        // still catches is a malformed frame carrying both — a server that
        // conflates the two shapes. Cheap insurance, and pinned by
        // `frame_with_both_method_and_result_is_not_the_response`.
        if value.get("method").is_some() {
            return None;
        }
        // A response carries a result or an error. This is the check that also
        // rejects a bare `{"jsonrpc":"2.0","id":N}` ack, which carries no
        // method and would otherwise pass.
        if value.get("result").is_none() && value.get("error").is_none() {
            return None;
        }
        let response: JsonRpcResponse = serde_json::from_value(value).ok()?;
        // Correlate. An absent id is tolerated: JSON-RPC allows a null id on
        // errors the server could not attribute to a request.
        if response.id.is_some_and(|id| id != request_id) {
            return None;
        }
        Some(response)
    }

    /// Join an SSE event's `data:` lines into its payload, per the SSE spec.
    ///
    /// Returns `None` for events that carry no data — comments, bare `event:`
    /// or `id:` lines, keep-alives.
    fn event_payload(event: &str) -> Option<String> {
        let data: Vec<&str> = event
            .lines()
            .filter_map(|line| {
                line.strip_prefix("data:")
                    .map(|d| d.trim_start_matches(' '))
            })
            .collect();
        if data.is_empty() {
            return None;
        }
        let payload = data.join("\n");
        let payload = payload.trim().to_string();
        (!payload.is_empty()).then_some(payload)
    }

    /// Note a frame that was valid JSON-RPC but not our answer.
    ///
    /// Counted by kind rather than collected verbatim: this ends up in an error
    /// string that `McpToolAdapter` hands to the model as a tool result, and a
    /// progress-heavy stream can emit thousands of identical frame names.
    /// Reaches a caller only on the EOF path — a mid-stream read error reports
    /// its own cause instead.
    fn note_skipped(
        payload: &str,
        method: &str,
        skipped: &mut BTreeMap<String, usize>,
        notifications: Option<&ServerNotifications>,
    ) {
        let what = match serde_json::from_str::<serde_json::Value>(payload) {
            Ok(value) => match value.get("method").and_then(|m| m.as_str()) {
                Some(m) => {
                    note_notification(m, notifications);
                    m.to_string()
                }
                None => match value.get("id").and_then(|i| i.as_u64()) {
                    Some(id) => format!("response for id {id}"),
                    None => "unrecognized JSON-RPC frame".to_string(),
                },
            },
            // No `else`-less `if let` here: a frame that is not valid JSON may
            // be the server's own answer, truncated mid-write. Dropping it
            // unrecorded is how that becomes undiagnosable.
            Err(e) => {
                warn!(
                    "SSE frame on '{method}' is not valid JSON ({} bytes): {e}; \
                     a truncated frame may be the server's real answer",
                    payload.len()
                );
                format!("malformed non-JSON frame ({} bytes)", payload.len())
            }
        };
        debug!("skipping SSE frame that is not the response to '{method}': {what}");
        *skipped.entry(what).or_default() += 1;
    }

    /// Render the skipped-frame tally for an error message.
    fn describe_skipped(skipped: &BTreeMap<String, usize>) -> String {
        if skipped.is_empty() {
            return String::new();
        }
        let total: usize = skipped.values().sum();
        let listed: Vec<String> = skipped
            .iter()
            .take(10)
            .map(|(what, n)| {
                if *n > 1 {
                    format!("{what} x{n}")
                } else {
                    what.clone()
                }
            })
            .collect();
        let more = skipped.len().saturating_sub(listed.len());
        let tail = if more > 0 {
            format!(", and {more} other kind(s)")
        } else {
            String::new()
        };
        format!(" (skipped {total} frame(s): {}{tail})", listed.join(", "))
    }

    /// Decode an event slice, refusing rather than substituting on bad UTF-8.
    ///
    /// Lossy decoding would replace invalid bytes with U+FFFD, and since that
    /// is legal JSON string content the frame would go on to parse and be
    /// returned as a successful — but silently mutated — tool result.
    fn decode(bytes: &[u8], method: &str) -> Result<String, McpError> {
        std::str::from_utf8(bytes).map(str::to_owned).map_err(|e| {
            McpError::Transport(format!(
                "invalid UTF-8 in the response body on '{method}' at byte {}: {e}",
                e.valid_up_to()
            ))
        })
    }

    /// Read the response body, returning as soon as this request's answer
    /// arrives rather than draining to EOF.
    ///
    /// The early return is the point: Streamable HTTP permits a server to keep
    /// the POST stream open after answering, so buffering the whole body would
    /// block until the server gave up. It also means a long `tools/call` that
    /// streams progress frames returns the moment the result lands, instead of
    /// waiting out the trailing traffic.
    ///
    /// Two costs come with it, both deliberate. Returning mid-body prevents the
    /// connection from being pooled, so a server that has not already closed
    /// the body costs a fresh connection (and TLS handshake) on the next call.
    /// And the early return only fires on a **blank-line-terminated** frame: an
    /// unterminated final event is recovered at EOF instead, so a server that
    /// neither terminates the frame nor closes the stream is bounded by the
    /// client's read timeout rather than returning promptly.
    ///
    /// A plain JSON-RPC body yields no `data:`-prefixed lines — a raw newline is
    /// illegal inside a JSON string, so no line can begin mid-string — and so
    /// never produces an event payload. It falls through to the whole-body parse
    /// at EOF. Note this reverses the previous ordering: JSON bodies now
    /// traverse the SSE scan first.
    async fn read_response(
        resp: reqwest::Response,
        request_id: u64,
        method: &str,
        status: reqwest::StatusCode,
        notifications: Option<&ServerNotifications>,
        secrets: &UrlSecrets,
    ) -> Result<JsonRpcResponse, McpError> {
        // Both `application/json` and `text/event-stream` mandate UTF-8, and
        // reading the body as a byte stream gives up the charset transcoding
        // `Response::text()` would have done. Refuse a declared non-UTF-8
        // charset rather than hand back mangled text.
        if let Some(charset) = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .and_then(|ct| {
                ct.split(';').skip(1).find_map(|p| {
                    p.trim()
                        .strip_prefix("charset=")
                        .map(|c| c.trim_matches('"').to_ascii_lowercase())
                })
            })
        {
            if !matches!(charset.as_str(), "utf-8" | "utf8" | "us-ascii" | "ascii") {
                return Err(McpError::Transport(format!(
                    "unsupported charset '{charset}' on '{method}': MCP bodies are UTF-8 \
                     (both application/json and text/event-stream mandate it)"
                )));
            }
        }

        // Scanning happens on bytes, not text: a chunk boundary can split a
        // multi-byte character, and decoding each chunk independently would
        // corrupt it. Whole events decode cleanly, and 0x0D can never appear
        // inside a multi-byte sequence (continuation bytes are >= 0x80), which
        // is what makes the CR normalization below safe to do pre-decode.
        //
        // `buf` is never compacted — `scanned` is a read cursor — so a stream
        // of discarded progress frames is retained for the life of the call.
        let mut buf: Vec<u8> = Vec::new();
        let mut scanned = 0usize;
        // Boundary-free below this point; a new 2-byte window can only be
        // completed by a newly-appended byte. Without it, a body with no
        // boundary (a plain JSON body, or one large SSE frame) rescans
        // everything on every chunk — quadratic, and seconds of CPU on a
        // multi-megabyte result.
        let mut searched = 0usize;
        let mut skipped: BTreeMap<String, usize> = BTreeMap::new();
        let mut pending_cr = false;
        let mut stream = resp.bytes_stream();

        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|e| {
                let e = e.without_url();
                McpError::Transport(format!(
                    "Response read error on '{method}' after {} byte(s){}: {e}",
                    buf.len(),
                    Self::describe_skipped(&skipped)
                ))
            })?;

            // SSE accepts CRLF, LF, or a bare CR as a line terminator.
            // Normalize all three to LF so boundaries are plain `\n\n`.
            // `pending_cr` carries the state across a chunk that ends mid-CRLF.
            // Within a JSON payload a raw CR is legal only as inter-token
            // whitespace (it is illegal unescaped inside a string, and a `\r`
            // escape is two ASCII bytes), so rewriting it cannot alter a value.
            for &b in chunk.iter() {
                if b == b'\r' {
                    buf.push(b'\n');
                    pending_cr = true;
                } else {
                    if pending_cr && b == b'\n' {
                        pending_cr = false;
                        continue;
                    }
                    pending_cr = false;
                    buf.push(b);
                }
            }

            loop {
                let from = scanned.max(searched);
                let Some(pos) = buf[from..].windows(2).position(|w| w == b"\n\n") else {
                    // The trailing byte may yet start a boundary.
                    searched = buf.len().saturating_sub(1);
                    break;
                };
                let end = from + pos;
                let event = Self::decode(&buf[scanned..end], method)?;
                scanned = end + 2;
                searched = scanned;

                let Some(payload) = Self::event_payload(&event) else {
                    continue;
                };
                if let Some(response) = Self::response_for(&payload, request_id) {
                    return Ok(response);
                }
                Self::note_skipped(&payload, method, &mut skipped, notifications);
            }
        }

        let body = Self::decode(&buf, method)?;
        // `Response::text()` used to strip a BOM; `from_utf8` does not, and
        // U+FEFF is not whitespace, so `trim()` leaves it in place to break the
        // JSON parse below.
        let body = body.strip_prefix('\u{feff}').unwrap_or(&body).to_string();

        if body.trim().is_empty() {
            // 202/204 with no body is how Streamable HTTP acknowledges a
            // notification — there is no JSON-RPC response to return, so
            // synthesize an empty success. Any other empty 2xx is a real
            // failure (a proxy answering instead of the MCP server, a drained
            // upstream) and must not be dressed up as one.
            if status == reqwest::StatusCode::ACCEPTED || status == reqwest::StatusCode::NO_CONTENT
            {
                return Ok(JsonRpcResponse {
                    jsonrpc: "2.0".into(),
                    id: Some(request_id),
                    result: None,
                    error: None,
                });
            }
            return Err(McpError::Transport(format!(
                "HTTP {status} with an empty body on '{method}' (expected a JSON-RPC response; \
                 an empty 2xx usually means a proxy or gateway answered instead of the MCP server)"
            )));
        }

        // Plain JSON-RPC: never yields a `data:` line, so nothing matched above.
        if let Some(response) = Self::response_for(&body, request_id) {
            return Ok(response);
        }

        // A final event the server never terminated with a blank line.
        if scanned < buf.len() {
            let tail = Self::decode(&buf[scanned..], method)?;
            if let Some(payload) = Self::event_payload(&tail) {
                if let Some(response) = Self::response_for(&payload, request_id) {
                    return Ok(response);
                }
                Self::note_skipped(&payload, method, &mut skipped, notifications);
            }
        }

        Err(McpError::Transport(format!(
            "HTTP {status}: no JSON-RPC response for '{method}' (id {request_id}) in the body{}: {}",
            Self::describe_skipped(&skipped),
            secrets.excerpt(&body)
        )))
    }
}

#[cfg_attr(target_arch = "wasm32", async_trait::async_trait(?Send))]
#[cfg_attr(not(target_arch = "wasm32"), async_trait::async_trait)]
impl McpTransport for HttpTransport {
    async fn send(&self, request: JsonRpcRequest) -> Result<JsonRpcResponse, McpError> {
        let request_id = request.id;
        let method = request.method.clone();

        let session = self.session_id.lock().await.clone();
        let build = || {
            let builder = self
                .request(reqwest::Method::POST)
                // Streamable HTTP servers pick their framing from this; JSON-only
                // servers still match `application/json`.
                .header("Accept", "application/json, text/event-stream")
                .json(&request);
            match &session {
                Some(session) => builder.header("Mcp-Session-Id", session),
                None => builder,
            }
        };
        let sent = self
            .send_authorized(&method, build, || {
                format!("HTTP error reaching {}", self.origin)
            })
            .await?;

        let status = sent.resp.status();
        if !status.is_success() {
            if let Some(expired) = self
                .expired_session(status, &method, session.as_deref())
                .await
            {
                return Err(expired);
            }
            return Err(self.status_error(sent, &format!("'{method}'")).await);
        }
        let resp = sent.resp;

        // Servers assign the session on `initialize`; any response carrying one
        // updates it.
        match resp.headers().get("mcp-session-id").map(|v| v.to_str()) {
            Some(Ok(session)) => *self.session_id.lock().await = Some(session.to_owned()),
            // A header we cannot read means every later request goes out
            // sessionless — the server then rejects them or silently starts a
            // fresh session, discarding the handshake. Only the operator can
            // fix that, so say so.
            Some(Err(e)) => warn!("ignoring unreadable Mcp-Session-Id header: {e}"),
            None => {}
        }

        let redactor = self.redactor();
        Self::read_response(
            resp,
            request_id,
            &method,
            status,
            self.notifications.as_ref(),
            &redactor,
        )
        .await
        .map(|mut response| {
            // A server's JSON-RPC error may echo its request target, or the
            // credential it was sent, too.
            if let Some(error) = response.error.as_mut() {
                error.message = redactor.scrub(&error.message);
            }
            response
        })
    }

    async fn notify(&self, notification: JsonRpcNotification) -> Result<(), McpError> {
        let method = notification.method.clone();
        let session = self.session_id.lock().await.clone();
        let build = || {
            let builder = self
                .request(reqwest::Method::POST)
                .header("Accept", "application/json, text/event-stream")
                .json(&notification);
            match &session {
                Some(session) => builder.header("Mcp-Session-Id", session),
                None => builder,
            }
        };
        // A notification is acknowledged with 202 and no body; nothing waits
        // for anything after the status.
        let sent = self
            .send_authorized(&method, build, || {
                format!("HTTP error on '{method}' reaching {}", self.origin)
            })
            .await?;
        let status = sent.resp.status();
        if status.is_success() {
            Ok(())
        } else if let Some(expired) = self
            .expired_session(status, &method, session.as_deref())
            .await
        {
            Err(expired)
        } else {
            Err(self
                .status_error(sent, &format!("notification '{method}'"))
                .await)
        }
    }

    fn report_notifications(&mut self, to: ServerNotifications) -> bool {
        self.notifications = Some(to);
        true
    }

    async fn close(&self) -> Result<(), McpError> {
        let session = self.session_id.lock().await.take();
        if let Some(session) = session {
            // Best-effort: session teardown is optional in the spec and plenty
            // of servers reject DELETE. Failing close() over it would turn a
            // successful run into an error. Best-effort is not the same as
            // unobservable, though — a rejection is fine, but a DELETE that
            // never reached the server leaks the session there, and that only
            // surfaces later as an unrelated connect failure.
            let build = || {
                self.request(reqwest::Method::DELETE)
                    .header("Mcp-Session-Id", &session)
            };
            match self
                .send_authorized("DELETE", build, || "DELETE".into())
                .await
            {
                Ok(sent) if sent.resp.status().is_success() => {}
                // Refused credentials leave the session open on the server.
                Ok(sent) if matches!(sent.resp.status().as_u16(), 401 | 403) => warn!(
                    "MCP session teardown refused with HTTP {} (credentials); \
                     the session may leak server-side",
                    sent.resp.status()
                ),
                Ok(sent) => debug!(
                    "MCP session teardown rejected with HTTP {}; it is optional, continuing",
                    sent.resp.status()
                ),
                Err(e) => warn!(
                    "MCP session teardown with {} failed: {e}; the session may leak server-side",
                    named_origin(&self.base_url),
                ),
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The race guard: a command whose parent is not the pid it was armed
    /// with (here, any pid but ours) is not run, and the spawn says why. With
    /// our own pid it runs.
    #[cfg(all(feature = "native", target_os = "linux"))]
    #[test]
    fn the_death_signal_refuses_to_run_when_the_host_is_no_longer_the_parent() {
        let ours = std::process::id() as libc::pid_t;

        let mut cmd = std::process::Command::new("true");
        arm_death_signal(&mut cmd, ours + 1);
        let err = cmd.spawn().expect_err("ran under the wrong parent");
        assert_eq!(err.raw_os_error(), Some(libc::ESRCH), "{err}");

        let mut cmd = std::process::Command::new("true");
        arm_death_signal(&mut cmd, ours);
        assert!(cmd.status().unwrap().success());
    }

    /// A 404 ends only the session the request carried: a newer one stays,
    /// and a request sent without one clears nothing.
    #[tokio::test]
    async fn a_404_clears_only_the_session_it_was_sent_with() {
        let t = HttpTransport::new("http://127.0.0.1:9/mcp").unwrap();
        let not_found = reqwest::StatusCode::NOT_FOUND;

        *t.session_id.lock().await = Some("new".into());
        assert!(t
            .expired_session(not_found, "tools/call", Some("old"))
            .await
            .is_none());
        assert_eq!(t.session_id.lock().await.as_deref(), Some("new"));
        assert!(t
            .expired_session(not_found, "tools/call", None)
            .await
            .is_none());
        assert_eq!(t.session_id.lock().await.as_deref(), Some("new"));

        assert!(t
            .expired_session(not_found, "tools/call", Some("new"))
            .await
            .is_some());
        assert_eq!(t.session_id.lock().await.as_deref(), None);
    }

    #[test]
    fn credential_values_are_listed_whole_and_after_their_scheme() {
        let secrets = UrlSecrets::default().with_values([
            "Bearer abcdefgh123",
            "abcdefgh456",
            "Bearer short",
            "Basic dXNlcjpwYXNz",
        ]);
        assert_eq!(
            secrets.0,
            [
                "Basic dXNlcjpwYXNz",
                "Bearer abcdefgh123",
                "Bearer short",
                "dXNlcjpwYXNz",
                "abcdefgh123",
                "abcdefgh456",
            ]
        );
        assert_eq!(
            secrets.scrub("got abcdefgh123 and Bearer short"),
            "got [redacted] and [redacted]"
        );
    }

    #[test]
    fn credential_headers_are_told_from_others() {
        let is = |name: &str| {
            is_credential_header(&reqwest::header::HeaderName::from_bytes(name.as_bytes()).unwrap())
        };
        for name in [
            "Authorization",
            "proxy-authorization",
            "Cookie",
            "X-Api-Key",
            "x-auth-token",
            "client-secret",
            "x-session",
        ] {
            assert!(is(name), "{name}");
        }
        for name in ["user-agent", "accept-language", "x-request-id"] {
            assert!(!is(name), "{name}");
        }
    }

    #[test]
    fn url_secrets_hide_keys_and_leave_a_plain_path_readable() {
        let plain = UrlSecrets::of("https://host/mcp?v=1");
        assert_eq!(
            plain.excerpt("Cannot POST /mcp?v=1"),
            "Cannot POST /mcp?v=1"
        );

        let keyed = UrlSecrets::of(
            "https://u:pa%24%24word-long@host/zap/k3y-0123456789/mcp?api_key=s3cr3t%2Bvalue&v=1",
        );
        let text = keyed.excerpt(
            "POST /zap/k3y-0123456789/mcp?api_key=s3cr3t%2Bvalue&v=1 / k3y-0123456789 / \
             s3cr3t+value / pa$$word-long / v=1",
        );
        assert_eq!(
            text,
            "POST [redacted]?[redacted] / [redacted] / [redacted] / [redacted] / v=1"
        );
        assert_eq!(percent_decoded("a%2Fb%zz%"), "a/b%zz%");
    }

    /// A transport dropped while its process is locked (an exit-watch poll
    /// on another thread) gives up the group kill after its bounded retries:
    /// no panic, no hang.
    #[cfg(all(feature = "native", unix))]
    #[tokio::test]
    async fn a_drop_with_the_child_locked_does_not_hang() {
        let transport = StdioTransport::with_options(
            "sleep",
            &["30"],
            None,
            StdioOptions::new().own_process_group(true),
        )
        .await
        .unwrap();
        let child = transport.child.clone();
        let held = child.try_lock().unwrap();
        let started = std::time::Instant::now();
        drop(transport);
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
        drop(held);
    }

    /// Before the answer is latched (stderr still held open by a process the
    /// server left behind), a busy child gives the last answer unchanged.
    #[cfg(all(feature = "native", unix))]
    #[tokio::test]
    async fn a_busy_child_repeats_the_provisional_answer() {
        let transport =
            StdioTransport::new("bash", &["-c", "echo bye >&2; sleep 3 & exit 5"], None)
                .await
                .unwrap();
        let watch = transport.exit_watch().unwrap();
        // Until the answer carries the tail (the exit can be seen before the
        // drain has read it): the provisional answer, not yet latched.
        let mut first = None;
        for _ in 0..200 {
            first = watch.exited().filter(|why| why.contains("bye"));
            if first.is_some() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        let first = first.expect("the exit was seen, with its stderr");
        let busy = transport.child.lock().await;
        assert_eq!(watch.exited().as_deref(), Some(first.as_str()));
        assert_eq!(watch.exited().as_deref(), Some(first.as_str()));
        drop(busy);
        assert_eq!(first.matches("last stderr").count(), 1, "{first}");
    }

    /// The watch never waits on the child's lock: busy (a call reaping the
    /// server, or `close`) reads as not known yet, then the exit is seen —
    /// with the server's last stderr.
    #[cfg(all(feature = "native", unix))]
    #[tokio::test]
    async fn the_exit_watch_does_not_wait_on_a_busy_child() {
        let transport = StdioTransport::new("bash", &["-c", "echo bye >&2; exit 5"], None)
            .await
            .unwrap();
        let watch = transport.exit_watch().unwrap();
        let busy = transport.child.lock().await;
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert_eq!(watch.exited(), None, "the child's lock is held");
        drop(busy);
        let mut why = None;
        for _ in 0..200 {
            why = watch.exited();
            if why.is_some() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        let why = why.expect("the exit was seen");
        assert!(
            why.contains("exit status: 5") && why.contains("bye"),
            "{why}"
        );
        assert_eq!(watch.exited().as_deref(), Some(why.as_str()), "latched");
    }

    #[test]
    fn caller_header_values_are_sensitive() {
        let transport = HttpTransport::new("http://127.0.0.1:9/mcp")
            .unwrap()
            .with_header("x-api-key", "s3cret")
            .unwrap();
        assert!(transport.headers["x-api-key"].is_sensitive());
        assert!(!format!("{:?}", transport.headers).contains("s3cret"));
    }

    #[cfg(feature = "native")]
    #[tokio::test]
    async fn test_stdio_transport_with_cat() {
        // Use `cat` as a simple echo server — it reflects stdin to stdout.
        let transport = StdioTransport::new("cat", &[], None).await.unwrap();

        let request = JsonRpcRequest::new("test/echo", Some(serde_json::json!({"hello": "world"})));
        let request_id = request.id;

        // Write the request; cat will echo it back as-is.
        // Since cat echoes JSON-RPC requests, the "response" will actually be the request.
        // This tests the transport layer I/O, not protocol correctness.
        let mut line = serde_json::to_string(&request).unwrap();
        line.push('\n');

        {
            let mut writer = transport.stdin.lock().await;
            writer.stdin.write_all(line.as_bytes()).await.unwrap();
            writer.stdin.flush().await.unwrap();
        }

        let mut response_line = String::new();
        {
            let mut stdout = transport.stdout.lock().await;
            stdout.read_line(&mut response_line).await.unwrap();
        }

        // Cat echoes the request, so we can parse it as a request
        let echoed: JsonRpcRequest = serde_json::from_str(response_line.trim()).unwrap();
        assert_eq!(echoed.id, request_id);
        assert_eq!(echoed.method, "test/echo");

        transport.close().await.unwrap();
    }

    #[test]
    fn test_http_transport_creation() {
        let transport = HttpTransport::new("http://localhost:8080/mcp").unwrap();
        assert_eq!(transport.base_url, "http://localhost:8080/mcp");

        // Trailing slash stripped
        let transport = HttpTransport::new("http://localhost:8080/mcp/").unwrap();
        assert_eq!(transport.base_url, "http://localhost:8080/mcp");
    }
}
