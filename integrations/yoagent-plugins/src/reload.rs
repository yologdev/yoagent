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

use crate::plugin::Plugin;

/// An extension whose plugin can be replaced between runs.
///
/// Install the slot once ([`Agent::with_extension`](yoagent::Agent)); put a
/// plugin in with [`set`](Self::set). Each run takes the plugin that is in
/// the slot when it starts and keeps it to its end, so a replacement takes
/// effect with the next run. A run that started with the old plugin goes on
/// using it: end the old plugin after its runs, or its checks will refuse.
///
/// The slot's name and mode are its own and do not change with the plugin
/// in it. Cheap to clone; clones are the same slot.
#[derive(Clone)]
pub struct PluginSlot {
    name: Arc<str>,
    mode: ExtensionMode,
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

    /// Put `plugin` in the slot, for the runs that start from now on.
    /// Returns the plugin that was there, for the host to end.
    pub fn set(&self, plugin: Plugin) -> Option<Plugin> {
        self.current.lock().unwrap().replace(plugin)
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
        self.plugin()
            .is_some_and(|plugin| plugin.filters_tool_output())
    }

    fn rechecks_modified_calls(&self) -> bool {
        self.plugin()
            .is_some_and(|plugin| plugin.rechecks_modified_calls())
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

/// A tool source whose plugins can be added, replaced and removed while a
/// run is going.
///
/// Install it once ([`Agent::with_tool_source`](yoagent::Agent), through an
/// `Arc` you keep). Each plugin is put in under a name of the host's
/// choosing, and its tools are offered as `<name>__<tool>`, so two plugins
/// never collide and a rule can tell whose tool a call is for. Only the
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
    pub fn set(&self, name: impl Into<String>, plugin: Plugin) -> Option<Plugin> {
        let name = name.into();
        let mut plugins = self.plugins.lock().unwrap();
        let old = match plugins.iter_mut().find(|(n, _)| *n == name) {
            Some(entry) => Some(std::mem::replace(&mut entry.1, plugin)),
            None => {
                plugins.push((name, plugin));
                None
            }
        };
        self.changes.fetch_add(1, Ordering::Relaxed);
        old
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
                    .map(|tool| plugin.tool_outside_runs(tool, format!("{name}__{}", tool.name)))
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
