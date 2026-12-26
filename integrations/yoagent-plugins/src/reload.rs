//! Replacing plugins while the agent lives.
//!
//! An agent's extensions and tool sources are fixed when it is built. These
//! two are the fixed thing, with a plugin inside that the host may change:
//!
//! - [`PluginSlot`]: an extension whose plugin is replaced between runs. A
//!   new version of a policy takes effect with the next run.
//! - [`PluginTools`]: a tool source whose plugins are added, replaced and
//!   removed at any time. Their tools reach the model from the next turn,
//!   also in the middle of a run.
//!
//! Neither restarts anything by itself: the host starts the new plugin
//! ([`Plugin::spawn`](crate::Plugin::spawn), or any other way), puts it
//! in, and ends the old one ([`Plugin::close`](crate::Plugin::close)) when
//! it wants to.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use yoagent::extension::{Extension, ExtensionError, ExtensionMode, RunContext, RunHooks};
use yoagent::types::AgentTool;
use yoagent::ToolSource;

use crate::plugin::{Plugin, PluginError};

/// An extension whose plugin can be replaced between runs.
///
/// Install the slot once ([`Agent::with_extension`](yoagent::Agent)); put a
/// plugin in with [`set`](Self::set). Each run takes the plugin that is in
/// the slot when it starts and keeps it to its end, so a replacement takes
/// effect with the next run. A run that started with the old plugin goes on
/// using it: end the old plugin after its runs, or its checks will refuse.
///
/// The slot's name, its mode and what it declares to the loop
/// ([`filters_tool_output`](Self::filters_tool_output),
/// [`rechecks_modified_calls`](Self::rechecks_modified_calls)) are its own
/// and do not change with the plugin in it: the loop reads them when a run
/// starts, and a run must not start with one plugin's answers and another
/// plugin's hooks. The plugin's own [`required`](Plugin::required) is
/// ignored: the slot's mode decides. Cheap to clone; clones are the same
/// slot.
#[derive(Clone)]
pub struct PluginSlot {
    name: Arc<str>,
    mode: ExtensionMode,
    filters: bool,
    rechecks: bool,
    current: Arc<Mutex<Option<Plugin>>>,
}

/// The hooks of a run that started while the slot was empty: none.
struct NoHooks;

impl RunHooks for NoHooks {}

impl PluginSlot {
    /// An empty slot named `name` (in logs and failure messages). Advisory:
    /// a run that finds it empty goes on without it.
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into().into(),
            mode: ExtensionMode::Advisory,
            filters: false,
            rechecks: false,
            current: Arc::new(Mutex::new(None)),
        }
    }

    /// A failure of the plugin in this slot fails the run, **and so does an
    /// empty slot**: no run starts without its plugin. For a policy that
    /// must be there.
    pub fn required(mut self) -> Self {
        self.mode = ExtensionMode::Required;
        self
    }

    /// The slot is for a plugin whose `after_tool` filters tool output. The
    /// loop then withholds partial output and a result the filter could not
    /// see, in every run, also while the slot is empty. A plugin that
    /// declares `filters_tool_output` fits only a slot that does.
    pub fn filters_tool_output(mut self) -> Self {
        self.filters = true;
        self
    }

    /// The slot is for a plugin whose `before_tool` is asked again about a
    /// call a later extension rewrote. A plugin that declares
    /// `rechecks_modified_calls` fits only a slot that does.
    pub fn rechecks_modified_calls(mut self) -> Self {
        self.rechecks = true;
        self
    }

    /// Put `plugin` in the slot, for the runs that start from now on.
    /// Returns the plugin that was there, for the host to end.
    ///
    /// Refused ([`PluginError::Unfit`]) when the plugin declares something
    /// the slot does not: the loop would run it without what it asked for
    /// (a filter whose partial output gets through unfiltered).
    pub fn set(&self, plugin: Plugin) -> Result<Option<Plugin>, PluginError> {
        for (declared, has, what) in [
            (
                plugin.info().filters_tool_output(),
                self.filters,
                "filters_tool_output",
            ),
            (
                plugin.info().rechecks_modified_calls(),
                self.rechecks,
                "rechecks_modified_calls",
            ),
        ] {
            if declared && !has {
                return Err(PluginError::Unfit(format!(
                    "it declares `{what}`, which the slot `{}` does not",
                    self.name
                )));
            }
        }
        let plugin = plugin.with_mode(self.mode);
        Ok(self.current.lock().unwrap().replace(plugin))
    }

    /// Empty the slot. Returns the plugin that was there.
    pub fn clear(&self) -> Option<Plugin> {
        self.current.lock().unwrap().take()
    }

    /// The plugin in the slot now.
    pub fn plugin(&self) -> Option<Plugin> {
        self.current.lock().unwrap().clone()
    }
}

impl std::fmt::Debug for PluginSlot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PluginSlot")
            .field("name", &self.name)
            .field("mode", &self.mode)
            .field("plugin", &self.plugin())
            .finish()
    }
}

#[cfg_attr(target_arch = "wasm32", async_trait::async_trait(?Send))]
#[cfg_attr(not(target_arch = "wasm32"), async_trait::async_trait)]
impl Extension for PluginSlot {
    fn name(&self) -> &str {
        &self.name
    }

    fn mode(&self) -> ExtensionMode {
        self.mode
    }

    fn filters_tool_output(&self) -> bool {
        self.filters
    }

    fn rechecks_modified_calls(&self) -> bool {
        self.rechecks
    }

    async fn start_run(&self, run: &RunContext<'_>) -> Result<Box<dyn RunHooks>, ExtensionError> {
        match self.plugin() {
            Some(plugin) => plugin.start_run(run).await,
            None if self.mode == ExtensionMode::Required => {
                Err(ExtensionError::new("no plugin is in the slot"))
            }
            None => Ok(Box::new(NoHooks)),
        }
    }
}

/// The longest tool name every model provider takes.
const MAX_TOOL_NAME: usize = 64;

/// A tool source whose plugins can be added, replaced and removed while a
/// run is going.
///
/// Install it once ([`Agent::with_tool_source`](yoagent::Agent), through an
/// `Arc` you keep). Each plugin is put in under a name of the host's
/// choosing (letters, digits, `-` and single `_`), and its tools are
/// offered as `<name>__<tool>`: the part before the first `__` says whose
/// tool a call is for, and two plugins never collide. A tool whose full
/// name a model provider would refuse (other characters, more than 64 of
/// them) is left out, with a warning. Only the
/// tools a plugin lists in `initialize` are offered, and none of its hooks
/// are asked: connect such a plugin with
/// [`PluginOptions::tools_only`](crate::PluginOptions::tools_only), so that
/// it is told.
///
/// A change reaches the model with the next request, also in the middle of
/// a run. A plugin that is gone ([`Plugin::exited`]) is no longer offered.
#[derive(Default)]
pub struct PluginTools {
    plugins: Mutex<Vec<(String, Plugin)>>,
    changes: AtomicU64,
}

impl PluginTools {
    /// No plugins yet.
    pub fn new() -> Self {
        Self::default()
    }

    /// Put `plugin` in under `name`, in place of the one that was there.
    /// Returns that one, for the host to end.
    ///
    /// Refused ([`PluginError::Unfit`]) for a name that is empty, holds
    /// anything but ASCII letters, digits, `-` and `_`, or holds `__`:
    /// the name is part of every tool name the model sees.
    pub fn set(
        &self,
        name: impl Into<String>,
        plugin: Plugin,
    ) -> Result<Option<Plugin>, PluginError> {
        let name = name.into();
        let plain = name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
        if name.is_empty() || !plain || name.contains("__") {
            return Err(PluginError::Unfit(format!(
                "`{name}` is not a name tools can be offered under"
            )));
        }
        let mut plugins = self.plugins.lock().unwrap();
        let old = match plugins.iter_mut().find(|(n, _)| *n == name) {
            Some(entry) => Some(std::mem::replace(&mut entry.1, plugin)),
            None => {
                plugins.push((name, plugin));
                None
            }
        };
        self.changes.fetch_add(1, Ordering::Relaxed);
        Ok(old)
    }

    /// Take the plugin under `name` out. Returns it.
    pub fn remove(&self, name: &str) -> Option<Plugin> {
        let mut plugins = self.plugins.lock().unwrap();
        let at = plugins.iter().position(|(n, _)| n == name)?;
        self.changes.fetch_add(1, Ordering::Relaxed);
        Some(plugins.remove(at).1)
    }

    /// The names in use, in the order they were first put in.
    pub fn names(&self) -> Vec<String> {
        let plugins = self.plugins.lock().unwrap();
        plugins.iter().map(|(name, _)| name.clone()).collect()
    }

    /// The plugin under `name`.
    pub fn get(&self, name: &str) -> Option<Plugin> {
        let plugins = self.plugins.lock().unwrap();
        plugins
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, plugin)| plugin.clone())
    }
}

#[cfg_attr(target_arch = "wasm32", async_trait::async_trait(?Send))]
#[cfg_attr(not(target_arch = "wasm32"), async_trait::async_trait)]
impl ToolSource for PluginTools {
    async fn tools(&self) -> Vec<Arc<dyn AgentTool>> {
        let plugins = self.plugins.lock().unwrap().clone();
        plugins
            .iter()
            .filter(|(_, plugin)| plugin.exited().is_none())
            .flat_map(|(name, plugin)| {
                plugin
                    .info()
                    .tools()
                    .iter()
                    .filter_map(|tool| {
                        let offered_as = format!("{name}__{}", tool.name);
                        // One name a provider refuses fails every request
                        // of the run, not this tool alone.
                        let plain = offered_as
                            .chars()
                            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
                        if !plain || offered_as.len() > MAX_TOOL_NAME {
                            tracing::warn!(plugin = %name, tool = %tool.name, "a tool name no model provider would take; not offered");
                            return None;
                        }
                        Some(plugin.tool_outside_runs(tool, offered_as))
                    })
                    .collect::<Vec<_>>()
            })
            .collect()
    }

    /// Moves with every change made here, and when a plugin is found gone.
    fn generation(&self) -> u64 {
        let plugins = self.plugins.lock().unwrap();
        let gone = plugins
            .iter()
            .filter(|(_, plugin)| plugin.exited().is_some())
            .count();
        // Changes count double so that a plugin going (one more `gone`)
        // and a plugin replaced (one fewer `gone`, one more change) both
        // move the number forward.
        self.changes.load(Ordering::Relaxed) * 2 + gone as u64
    }
}
