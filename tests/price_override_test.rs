//! The process-wide price layers (`prices::global`): the user layer, the
//! fetched layer, what each install reports, and `reprice`.
//!
//! Every test mutates process-wide state or asserts on `tracing` output, so
//! all of them serialize on `LOCK` and start with no layer installed (the
//! default: yoagent bundles no prices). A test that needs a lower layer
//! installs the fixture `tests/fixtures/prices.json` as the fetched layer
//! with `install_base`.

use std::sync::{Arc, Mutex, MutexGuard};
use tracing_subscriber::layer::SubscriberExt;
use yoagent::provider::prices::global::{self, InstallPolicy, OverrideReport};
use yoagent::provider::{CostConfig, ModelConfig, ModelLimits, PriceChange, PriceTable};

static LOCK: Mutex<()> = Mutex::new(());

fn exclusive() -> MutexGuard<'static, ()> {
    let guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    global::clear_override();
    global::clear_fetched();
    guard
}

/// The test fixture: plausible rates for many models, not shipped as data.
fn fixture() -> PriceTable {
    table(include_str!("fixtures/prices.json"))
}

/// Install the fixture as the fetched layer: the layer below the user one.
fn install_base() -> PriceTable {
    let base = fixture();
    let _ = global::install_fetched(base.clone());
    base
}

fn limits(provider: &str, id: &str) -> Option<(u32, u32)> {
    ModelLimits::of(provider, id).map(|l| (l.context_window, l.max_output))
}

fn table(json: &str) -> PriceTable {
    PriceTable::from_json_str(json).unwrap()
}

fn sonnet_override() -> PriceTable {
    table(
        r#"{"schema": 1, "providers": {
            "anthropic": {"claude-sonnet-5": {"input": 1.8, "output": 9.0, "cache_read": 0.18, "cache_write": 2.25}},
            "mistral": {"mistral-large-latest": {"input": 0.3, "output": 1.2, "cache_read": 0.006}}}}"#,
    )
}

fn input(config: ModelConfig) -> f64 {
    config.cost.expect("priced").input_per_million
}

/// Captures every event's level and fields on this thread.
#[derive(Clone, Default)]
struct CapturedLogs(Arc<Mutex<Vec<String>>>);

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for CapturedLogs {
    fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        struct Fields(String);
        impl tracing::field::Visit for Fields {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                self.0.push_str(&format!(" {}={value:?}", field.name()));
            }
        }
        let mut fields = Fields(String::new());
        event.record(&mut fields);
        self.0
            .lock()
            .unwrap()
            .push(format!("{}:{}", event.metadata().level(), fields.0));
    }
}

/// Run `f` with `tracing` captured; return its result and the `WARN` lines.
fn warns_of<T>(f: impl FnOnce() -> T) -> (T, Vec<String>) {
    let logs = CapturedLogs::default();
    let out = {
        let _log =
            tracing::subscriber::set_default(tracing_subscriber::registry().with(logs.clone()));
        f()
    };
    let warns = logs
        .0
        .lock()
        .unwrap()
        .iter()
        .filter(|l| l.starts_with("WARN"))
        .cloned()
        .collect();
    (out, warns)
}

fn names(changes: &[PriceChange]) -> Vec<String> {
    let mut v: Vec<String> = changes
        .iter()
        .map(|c| format!("{}/{}", c.provider, c.model))
        .collect();
    v.sort();
    v
}

#[test]
fn user_override_beats_fetched_per_model() {
    let _g = exclusive();
    let base = install_base();
    let fetched_sonnet = ModelConfig::claude_sonnet_5().cost;
    assert_eq!(fetched_sonnet.as_ref().unwrap().input_per_million, 2.0);
    // Positive control: unlisted before the override.
    assert!(ModelConfig::mistral("mistral-large-latest", "M")
        .cost
        .is_none());

    let _ = global::install_override(sonnet_override());

    let sonnet = ModelConfig::claude_sonnet_5().cost.unwrap();
    assert_eq!(
        sonnet,
        CostConfig::new(1.8, 9.0)
            .with_cache_read(0.18)
            .with_cache_write(2.25)
    );
    // The generic constructor reads the same layer.
    assert_eq!(
        ModelConfig::anthropic("claude-sonnet-5", "S").cost,
        Some(sonnet)
    );
    // A partial override leaves everything else on the fetched layer.
    assert_eq!(
        ModelConfig::claude_opus_5().cost,
        base.cost("anthropic", "claude-opus-5")
    );
    // And can price a model the fetched layer does not know.
    assert_eq!(
        input(ModelConfig::mistral("mistral-large-latest", "M")),
        0.3
    );
    // Gateways still never look up, whatever the table says.
    assert!(ModelConfig::opencode_zen("claude-sonnet-5").cost.is_none());
    assert_eq!(
        global::resolved()
            .cost("anthropic", "claude-sonnet-5")
            .unwrap()
            .input_per_million,
        1.8
    );

    global::clear_override();
    assert_eq!(ModelConfig::claude_sonnet_5().cost, fetched_sonnet);
    assert!(ModelConfig::mistral("mistral-large-latest", "M")
        .cost
        .is_none());
}

/// A cost set on a config is not touched by later installs (only
/// constructors read the layers)...
#[test]
fn an_explicit_cost_wins_over_the_layers() {
    let _g = exclusive();
    let mut config = ModelConfig::claude_sonnet_5();
    config.cost = Some(CostConfig::new(7.0, 7.0));
    let _ = global::install_override(sonnet_override());
    let _ = global::install_fetched(sonnet_override());
    assert_eq!(config.cost, Some(CostConfig::new(7.0, 7.0)));
    // ...but reprice, as documented, replaces it on a constructor-priced
    // config. Positive control for the "explicit cost wins" claim's limits.
    assert_eq!(input(config.reprice()), 1.8);
}

/// Constructors resolve when they run: a config built before the override
/// keeps its price until `reprice`.
#[test]
fn configs_resolve_at_construction() {
    let _g = exclusive();
    install_base();
    let before = ModelConfig::claude_sonnet_5();
    let _ = global::install_override(sonnet_override());
    assert_eq!(before.cost.as_ref().unwrap().input_per_million, 2.0);
    assert_eq!(input(before.reprice()), 1.8);
}

#[test]
fn install_override_reports_changes_reverts_and_inert_entries() {
    let _g = exclusive();
    install_base();
    let (report, _) = warns_of(|| {
        global::install_override(table(
            r#"{"schema": 1, "providers": {
                "anthropic": {"claude-sonnet-5": {"input": 1.8, "output": 9.0, "cache_read": 0.18, "cache_write": 2.25}},
                "mistral": {"mistral-large-latest": {"input": 0.3, "output": 1.2}},
                "openrouter": {"x/y": {"input": 1, "output": 2}}}}"#,
        ))
    });
    assert_eq!(
        names(&report.changes),
        ["anthropic/claude-sonnet-5", "mistral/mistral-large-latest"]
    );
    // An inert entry is reported, never as a change.
    assert_eq!(report.inert, ["openrouter/x/y"]);
    let sonnet = report
        .changes
        .iter()
        .find(|c| c.model == "claude-sonnet-5")
        .unwrap();
    assert_eq!(sonnet.before.as_ref().unwrap().input_per_million, 2.0);
    assert!(report.reverted.is_empty());

    // Replacing it: mistral-large-latest reverts to unpriced, sonnet reverts to
    // its fetched price, and the replacement is warned about.
    let (report, warns) = warns_of(|| {
        global::install_override(table(
            r#"{"schema": 1, "providers": {"anthropic": {"claude-opus-5":
                {"input": 5, "output": 25, "cache_read": 0.5, "cache_write": 6.25}}}}"#,
        ))
    });
    // Restating the price already in effect is not a change.
    assert!(report.changes.is_empty(), "{:?}", report.changes);
    assert_eq!(
        names(&report.reverted),
        [
            "anthropic/claude-sonnet-5",
            "mistral/mistral-large-latest",
            "openrouter/x/y"
        ]
    );
    let flash = report
        .reverted
        .iter()
        .find(|c| c.model == "mistral-large-latest")
        .unwrap();
    assert!(flash.after.is_none());
    assert!(
        report
            .warnings
            .iter()
            .any(|w| w.contains("replaces a previously installed override of 3 entries")),
        "{:?}",
        report.warnings
    );
    assert_eq!(warns.len(), report.warnings.len(), "{warns:?}");
}

/// Whole-entry replacement stays, but its silent failure modes are warned
/// about — and returned.
#[test]
fn risky_overrides_are_warned_about() {
    let _g = exclusive();
    install_base();
    let (report, warns): (OverrideReport, _) = warns_of(|| {
        global::install_override(table(
            r#"{"schema": 1, "providers": {
                "openai": {"gpt-5.5": {"input": 5, "output": 30}},
                "openrouter": {"x/y": {"input": 1, "output": 2}}}}"#,
        ))
    });
    let all = report.warnings.join("\n");
    assert!(
        all.contains("openai/gpt-5.5 drops the 1 context tier"),
        "{all}"
    );
    assert!(
        all.contains("openai/gpt-5.5 leaves cache_read unset"),
        "{all}"
    );
    assert!(
        all.contains("openai/gpt-5.5 leaves cache_write unset"),
        "{all}"
    );
    assert!(all.contains("openrouter/x/y"), "{all}");
    assert_eq!(report.warnings.len(), 4, "{all}");
    assert_eq!(warns.len(), 4, "{warns:?}");

    // Positive control: a complete override of a looked-up provider is quiet.
    global::clear_override();
    let (report, warns) = warns_of(|| global::install_override(sonnet_override()));
    assert!(report.warnings.is_empty(), "{:?}", report.warnings);
    assert!(warns.is_empty(), "{warns:?}");
}

/// Item 18: override changes are computed against the resolved table — the
/// fetched layer's price, not "unpriced".
#[test]
fn an_override_after_a_fetch_reports_against_the_fetched_price() {
    let _g = exclusive();
    let _ = global::install_fetched(table(
        r#"{"schema": 1, "providers": {
            "anthropic": {"claude-sonnet-5": {"input": 1.5, "output": 7.5}},
            "mistral": {"mistral-large-latest": {"input": 0.15, "output": 0.6,
                "tiers": [{"above_prompt_tokens": 128000, "input": 0.3, "output": 1.2}]}}}}"#,
    ));
    let (report, _) = warns_of(|| {
        global::install_override(table(&format!(
            r#"{{"schema": 1, "providers": {{
                "anthropic": {{"claude-sonnet-5": {}}},
                "mistral": {{"mistral-large-latest": {{"input": 0.15, "output": 0.6}}}}}}}}"#,
            serde_json::to_string(&serde_json::json!({
                "input": 2.0, "output": 10.0, "cache_read": 0.2, "cache_write": 2.5
            }))
            .unwrap()
        )))
    });
    // The change is reported from the fetched layer's 1.5, not as a new
    // model.
    let sonnet: Vec<&PriceChange> = report
        .changes
        .iter()
        .filter(|c| c.model == "claude-sonnet-5")
        .collect();
    assert_eq!(sonnet.len(), 1, "{:?}", report.changes);
    assert_eq!(sonnet[0].before.as_ref().unwrap().input_per_million, 1.5);
    assert_eq!(
        sonnet[0].after,
        Some(
            CostConfig::new(2.0, 10.0)
                .with_cache_read(0.2)
                .with_cache_write(2.5)
        )
    );
    // Only the fetched layer had mistral-large-latest's tier; dropping it warns.
    assert!(
        report
            .warnings
            .iter()
            .any(|w| w.contains("mistral/mistral-large-latest drops the 1 context tier")),
        "{:?}",
        report.warnings
    );
}

#[test]
fn install_fetched_reports_against_the_previous_state_and_marks_shadowed() {
    let _g = exclusive();
    let first = table(
        r#"{"schema": 1, "providers": {
            "anthropic": {"claude-sonnet-5": {"input": 1.5, "output": 7.5}},
            "mistral": {"mistral-large-latest": {"input": 0.15, "output": 0.6}}}}"#,
    );
    let changes = global::install_fetched(first);
    assert_eq!(
        names(&changes),
        ["anthropic/claude-sonnet-5", "mistral/mistral-large-latest"]
    );
    assert!(changes.iter().all(|c| !c.shadowed));

    // The user layer overrides sonnet; a new fetched layer that drops
    // mistral-large-latest and moves sonnet again reports both — the revert, and
    // sonnet's change marked as shadowed (it bills at the override).
    let _ = global::install_override(table(
        r#"{"schema": 1, "providers": {"anthropic": {"claude-sonnet-5": {"input": 1.0, "output": 5.0}}}}"#,
    ));
    let (changes, warns) = warns_of(|| {
        global::install_fetched(table(
            r#"{"schema": 1, "providers": {"anthropic": {"claude-sonnet-5": {"input": 1.2, "output": 6.0}}}}"#,
        ))
    });
    assert_eq!(
        names(&changes),
        ["anthropic/claude-sonnet-5", "mistral/mistral-large-latest"]
    );
    let sonnet = changes
        .iter()
        .find(|c| c.model == "claude-sonnet-5")
        .unwrap();
    assert!(sonnet.shadowed);
    assert_eq!(sonnet.before.as_ref().unwrap().input_per_million, 1.5);
    assert!(sonnet.to_string().ends_with("[shadowed by the user layer]"));
    let flash = changes
        .iter()
        .find(|c| c.model == "mistral-large-latest")
        .unwrap();
    assert!(!flash.shadowed);
    assert!(flash.after.is_none(), "reverted to unpriced");
    // Replacing a non-empty fetched layer is warned about.
    assert!(
        warns
            .iter()
            .any(|w| w.contains("replaces a fetched layer of 2 entries")),
        "{warns:?}"
    );
    assert_eq!(input(ModelConfig::claude_sonnet_5()), 1.0);
}

/// `AddOnly` merges into the fetched layer only the models it does not
/// list yet, and never replaces an entry already there.
#[test]
fn add_only_merges_and_never_overrides() {
    let _g = exclusive();
    let _ = global::install_fetched(table(
        r#"{"schema": 1, "providers": {"mistral": {"mistral-large-latest": {"input": 0.15, "output": 0.6}}}}"#,
    ));
    let (changes, warns) = warns_of(|| {
        global::install_fetched_with(
            table(
                r#"{"schema": 1, "providers": {
                    "anthropic": {"claude-sonnet-5": {"input": 1.5, "output": 7.5}},
                    "mistral": {"mistral-large-latest": {"input": 9, "output": 9},
                                 "mistral-small-latest": {"input": 0.435, "output": 0.87}}}}"#,
            ),
            InstallPolicy::AddOnly,
        )
    });
    // Only the models the current fetched layer did not list.
    assert_eq!(
        names(&changes),
        ["anthropic/claude-sonnet-5", "mistral/mistral-small-latest"]
    );
    assert!(changes.iter().all(|c| c.before.is_none()));
    assert!(warns.is_empty(), "{warns:?}");
    assert_eq!(input(ModelConfig::claude_sonnet_5()), 1.5);
    // The earlier fetched entry survived (merged, not replaced).
    assert_eq!(
        input(ModelConfig::mistral("mistral-large-latest", "M")),
        0.15
    );
    assert_eq!(
        input(ModelConfig::mistral("mistral-small-latest", "D")),
        0.435
    );

    // Positive control: the default policy replaces the layer and overrides.
    let changes = global::install_fetched_with(
        table(
            r#"{"schema": 1, "providers": {"anthropic": {"claude-sonnet-5": {"input": 1.6, "output": 8.0}}}}"#,
        ),
        InstallPolicy::default(),
    );
    assert_eq!(
        names(&changes),
        [
            "anthropic/claude-sonnet-5",
            "mistral/mistral-large-latest",
            "mistral/mistral-small-latest"
        ]
    );
    assert_eq!(input(ModelConfig::claude_sonnet_5()), 1.6);
    assert!(ModelConfig::mistral("mistral-large-latest", "M")
        .cost
        .is_none());

    // `AddOnly` again cannot move sonnet back: the layer lists it.
    let changes = global::install_fetched_with(
        table(
            r#"{"schema": 1, "providers": {"anthropic": {"claude-sonnet-5": {"input": 1.5, "output": 7.5}}}}"#,
        ),
        InstallPolicy::AddOnly,
    );
    assert!(changes.is_empty(), "{changes:?}");
    assert_eq!(input(ModelConfig::claude_sonnet_5()), 1.6);
}

/// A first fetched install has nothing to replace or to disagree with: it
/// logs no warning, and reports every entry as new.
#[test]
fn a_first_fetched_install_is_quiet_and_reports_every_entry() {
    let _g = exclusive();
    let base = fixture();
    let (changes, warns) = warns_of(|| global::install_fetched(base.clone()));
    assert!(warns.is_empty(), "{warns:?}");
    assert_eq!(changes.len(), base.len());
    assert!(changes.iter().all(|c| c.before.is_none() && !c.shadowed));
    assert_eq!(global::resolved(), base);
}

/// Precedence end to end: user > fetched > nothing.
#[test]
fn precedence_user_over_fetched_over_nothing() {
    let _g = exclusive();
    // No layer: nothing is priced.
    assert!(!global::pricing_enabled());
    assert!(ModelConfig::claude_sonnet_5().cost.is_none());
    let _ = global::install_fetched(table(
        r#"{"schema": 1, "providers": {"anthropic": {
            "claude-sonnet-5": {"input": 1.5, "output": 7.5},
            "claude-haiku-4-5": {"input": 0.5, "output": 2.5}}}}"#,
    ));
    assert_eq!(input(ModelConfig::claude_sonnet_5()), 1.5);
    // A fetched layer prices exactly what it lists.
    assert!(ModelConfig::claude_opus_5().cost.is_none());
    let _ = global::install_override(table(
        r#"{"schema": 1, "providers": {"anthropic": {"claude-sonnet-5": {"input": 1.0, "output": 5.0}}}}"#,
    ));
    assert_eq!(input(ModelConfig::claude_sonnet_5()), 1.0);
    assert_eq!(input(ModelConfig::claude_haiku_4_5()), 0.5);
    global::clear_override();
    assert_eq!(input(ModelConfig::claude_sonnet_5()), 1.5);
    global::clear_fetched();
    assert!(ModelConfig::claude_sonnet_5().cost.is_none());
    assert!(global::resolved().is_empty());
}

/// `reprice` repeats the constructor lookup — including clearing a price
/// that is no longer listed — and only for configs a first-party constructor
/// priced whose provider constructors still look up.
#[test]
fn reprice_repeats_the_constructor_lookup() {
    let _g = exclusive();
    let base = install_base();
    let _ = global::install_override(sonnet_override());
    let flash = ModelConfig::mistral("mistral-large-latest", "M");
    let sonnet = ModelConfig::claude_sonnet_5();
    let generic = ModelConfig::anthropic("claude-sonnet-5", "S");
    let gateway_table = table(
        r#"{"schema": 1, "providers": {"opencode-zen": {"claude-sonnet-5": {"input": 2, "output": 10}}}}"#,
    );
    let gateway = ModelConfig::opencode_zen("claude-sonnet-5").with_prices(&gateway_table);
    assert!(flash.cost.is_some());
    assert!(gateway.cost.is_some());

    global::clear_override();
    // Listed before, not now: cleared (with_prices would never do this).
    assert!(flash.clone().reprice().cost.is_none());
    assert!(flash.with_prices(&global::resolved()).cost.is_some());
    let fetched = base.cost("anthropic", "claude-sonnet-5");
    assert!(fetched.is_some());
    assert_eq!(sonnet.reprice().cost, fetched);
    assert_eq!(generic.reprice().cost, fetched);
    // A gateway was not priced by its constructor: left alone.
    assert!(gateway.clone().reprice().cost.is_some());
    // Nor is a deserialized config (the marker is not persisted).
    let json = serde_json::to_string(&ModelConfig::claude_opus_5()).unwrap();
    let mut loaded: ModelConfig = serde_json::from_str(&json).unwrap();
    loaded.cost = Some(CostConfig::new(1.0, 1.0));
    assert_eq!(loaded.reprice().cost, Some(CostConfig::new(1.0, 1.0)));
}

/// Item 1: a first-party config whose provider was changed is left alone —
/// no panic (the constructor's debug assertion is not on this path) and no
/// lookup under a provider constructors do not read. Run in debug by
/// `cargo test` and in release by `cargo test --release`.
#[test]
fn reprice_ignores_a_config_whose_provider_changed() {
    let _g = exclusive();
    let base = install_base();
    let _ = global::install_override(table(
        r#"{"schema": 1, "providers": {"openrouter": {"claude-sonnet-5": {"input": 9, "output": 9}}}}"#,
    ));
    let mut config = ModelConfig::claude_sonnet_5();
    config.provider = "openrouter".into();
    config.cost = Some(CostConfig::new(3.0, 3.0));
    let repriced = config.reprice();
    assert_eq!(repriced.cost, Some(CostConfig::new(3.0, 3.0)));
    // Positive control: with its provider restored it reprices.
    let mut restored = repriced;
    restored.provider = "anthropic".into();
    assert_eq!(
        restored.reprice().cost,
        base.cost("anthropic", "claude-sonnet-5")
    );
}

/// With any price in effect (a user table, a fetched one, or both), a
/// first-party lookup that misses is warned about, once per model; with
/// nothing priced at all — the default — a miss stays quiet.
#[test]
fn a_miss_while_prices_are_in_effect_is_warned_once_per_model() {
    let _g = exclusive();
    let _ = global::install_override(sonnet_override());

    let (config, warns) = warns_of(|| ModelConfig::anthropic("claude-warn-test-a", "A"));
    assert!(config.cost.is_none());
    assert_eq!(warns.len(), 1, "{warns:?}");
    assert!(
        warns[0].contains("anthropic/claude-warn-test-a")
            && warns[0].contains("install_override")
            && warns[0].contains("unpriced"),
        "{warns:?}"
    );
    // Once per model: not again for the same one, but for another.
    let (_, warns) = warns_of(|| ModelConfig::anthropic("claude-warn-test-a", "A").reprice());
    assert!(warns.is_empty(), "{warns:?}");
    let (_, warns) = warns_of(|| ModelConfig::anthropic("claude-warn-test-b", "B"));
    assert_eq!(warns.len(), 1, "{warns:?}");
    // A listed model is not warned about.
    let (config, warns) = warns_of(ModelConfig::claude_sonnet_5);
    assert!(config.cost.is_some());
    assert!(warns.is_empty(), "{warns:?}");

    // A fetched table alone is prices in effect too: a miss is warned.
    global::clear_override();
    install_base();
    let (config, warns) = warns_of(|| ModelConfig::anthropic("claude-warn-test-c", "C"));
    assert!(config.cost.is_none());
    assert_eq!(warns.len(), 1, "{warns:?}");
    assert!(warns[0].contains("claude-warn-test-c"), "{warns:?}");

    // Nothing priced at all: the default, quiet.
    global::clear_fetched();
    let (config, warns) = warns_of(|| ModelConfig::anthropic("claude-warn-test-d", "D"));
    assert!(config.cost.is_none());
    assert!(warns.is_empty(), "{warns:?}");
}

/// A user table's limits win over the bundled limits; an entry without
/// limits leaves the bundled ones. `ModelLimits::of` reads the same answer.
#[test]
fn a_user_table_s_limits_win_over_the_bundled_ones() {
    let _guard = exclusive();
    // The bundled row, with no table installed at all.
    assert_eq!(
        ModelConfig::anthropic("claude-opus-4-6", "x").context_window,
        1_000_000
    );
    assert_eq!(
        limits("anthropic", "claude-opus-4-6"),
        Some((1_000_000, 128_000))
    );
    // Matched exactly, by provider and id; unknown is `None`.
    assert_eq!(limits("anthropic", "claude-no-such-model"), None);
    assert_eq!(limits("openai", "claude-opus-4-6"), None);
    assert_eq!(limits("anthropic", "Claude-Opus-4-6"), None);
    let _ = global::install_override(table(
        r#"{"schema": 1, "providers": {"anthropic": {
            "claude-opus-4-6": {"input": 5, "output": 25, "context_window": 500000, "max_output": 20000},
            "claude-opus-4-7": {"input": 5, "output": 25}}}}"#,
    ));
    let overridden = ModelConfig::anthropic("claude-opus-4-6", "x");
    // Half of 20K is 10K, but never below the provider's 16K default.
    assert_eq!(
        (overridden.context_window, overridden.max_tokens),
        (500_000, 16_000)
    );
    assert_eq!(
        limits("anthropic", "claude-opus-4-6"),
        Some((500_000, 20_000))
    );
    let kept = ModelConfig::anthropic("claude-opus-4-7", "x");
    assert_eq!((kept.context_window, kept.max_tokens), (1_000_000, 64_000));
    assert_eq!(
        limits("anthropic", "claude-opus-4-7"),
        Some((1_000_000, 128_000))
    );
    global::clear_override();
    assert_eq!(
        limits("anthropic", "claude-opus-4-6"),
        Some((1_000_000, 128_000))
    );
}

/// The bundled, checked limits win over a fetched table's; fetched limits
/// fill a model the bundled data does not list; a user table wins over both.
#[test]
fn fetched_limits_fill_gaps_but_do_not_replace_checked_ones() {
    let _guard = exclusive();
    assert_eq!(limits("anthropic", "claude-fetched-only"), None);
    let _ = global::install_fetched(table(
        r#"{"schema": 1, "providers": {"anthropic": {
            "claude-opus-4-6": {"input": 5, "output": 25, "context_window": 200000, "max_output": 64000},
            "claude-fetched-only": {"input": 1, "output": 2, "context_window": 300000, "max_output": 40000}}}}"#,
    ));
    let checked = ModelConfig::anthropic("claude-opus-4-6", "x");
    assert_eq!(checked.context_window, 1_000_000);
    let filled = ModelConfig::anthropic("claude-fetched-only", "x");
    assert_eq!(
        (filled.context_window, filled.max_tokens),
        (300_000, 20_000)
    );
    assert_eq!(
        limits("anthropic", "claude-opus-4-6"),
        Some((1_000_000, 128_000))
    );
    assert_eq!(
        limits("anthropic", "claude-fetched-only"),
        Some((300_000, 40_000))
    );
    // The user layer is first, over the bundled and the fetched limits.
    let _ = global::install_override(table(
        r#"{"schema": 1, "providers": {"anthropic": {
            "claude-opus-4-6": {"input": 5, "output": 25, "context_window": 400000, "max_output": 10000},
            "claude-fetched-only": {"input": 1, "output": 2, "context_window": 100000, "max_output": 8000}}}}"#,
    ));
    assert_eq!(
        limits("anthropic", "claude-opus-4-6"),
        Some((400_000, 10_000))
    );
    assert_eq!(
        limits("anthropic", "claude-fetched-only"),
        Some((100_000, 8_000))
    );
    global::clear_override();
    global::clear_fetched();
    assert_eq!(limits("anthropic", "claude-fetched-only"), None);
}

/// Limits are read when a config is built; `reprice` leaves them alone.
#[test]
fn reprice_leaves_limits_alone() {
    let _guard = exclusive();
    let built = ModelConfig::anthropic("claude-opus-4-6", "x");
    let _ = global::install_override(table(
        r#"{"schema": 1, "providers": {"anthropic": {
            "claude-opus-4-6": {"input": 5, "output": 25, "context_window": 500000, "max_output": 20000}}}}"#,
    ));
    let repriced = built.reprice();
    assert_eq!(
        (repriced.context_window, repriced.max_tokens),
        (1_000_000, 64_000)
    );
    global::clear_override();
}

/// OpenRouter finds a non-Anthropic vendor's model the table gives limits.
#[test]
fn openrouter_finds_another_vendor_s_model_the_table_gives_limits() {
    let _guard = exclusive();
    assert!(ModelConfig::preset("openrouter", "openai/listed-only").is_none());
    let _ = global::install_override(table(
        r#"{"schema": 1, "providers": {"openai": {
            "listed-only": {"input": 1, "output": 2, "context_window": 400000, "max_output": 100000}}}}"#,
    ));
    let routed = ModelConfig::preset("openrouter", "openai/listed-only").unwrap();
    assert_eq!(routed.provider, "openrouter");
    assert_eq!(
        (routed.context_window, routed.max_tokens),
        (400_000, 50_000)
    );
    global::clear_override();
}

/// The "limits are guesses" warning: a config built before the table
/// listed its model still warns, with a hint to build it again; one built
/// from table limits that happen to equal the defaults does not.
#[test]
fn the_limits_warning_tells_a_stale_config_from_a_listed_one() {
    let _guard = exclusive();
    let stale = ModelConfig::anthropic("claude-stale-config", "x");
    let _ = global::install_override(table(
        r#"{"schema": 1, "providers": {"anthropic": {
            "claude-stale-config": {"input": 1, "output": 2, "context_window": 300000, "max_output": 40000},
            "claude-default-sized": {"input": 1, "output": 2, "context_window": 200000, "max_output": 32000}}}}"#,
    ));
    let (_, warns) = warns_of(|| yoagent::Agent::from_config(stale));
    assert!(
        warns
            .iter()
            .any(|w| w.contains("claude-stale-config") && w.contains("build the config again")),
        "{warns:?}"
    );
    let listed = ModelConfig::anthropic("claude-default-sized", "x");
    assert_eq!(
        (listed.context_window, listed.max_tokens),
        (200_000, 16_000)
    );
    let (_, warns) = warns_of(|| yoagent::Agent::from_config(listed));
    assert!(
        !warns.iter().any(|w| w.contains("claude-default-sized")),
        "{warns:?}"
    );
    global::clear_override();
}

/// OpenRouter resolves an Anthropic id whose limits only a user table
/// states (dotted spelling), and not one the table prices without limits.
#[test]
fn openrouter_reads_anthropic_limits_from_a_user_table() {
    let _guard = exclusive();
    let _ = global::install_override(table(
        r#"{"schema": 1, "providers": {"anthropic": {
            "claude-user-9-1": {"input": 1, "output": 2, "context_window": 300000, "max_output": 40000},
            "claude-priced-9-2": {"input": 1, "output": 2}}}}"#,
    ));
    let routed = ModelConfig::preset("openrouter", "anthropic/claude-user-9.1").unwrap();
    assert_eq!(
        (routed.context_window, routed.max_tokens),
        (300_000, 20_000)
    );
    assert!(ModelConfig::preset("openrouter", "anthropic/claude-priced-9.2").is_none());
    global::clear_override();
}
