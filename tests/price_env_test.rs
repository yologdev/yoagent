//! `YOAGENT_PRICES` names a partial override file, read once on first use.
//! On its own it prices exactly the models it lists.
//!
//! Its own test binary with a single test: the variable is read when the
//! process-wide table is first touched, so nothing may touch it earlier.

use yoagent::provider::prices::global::{self, EnvOverride};
use yoagent::provider::{ModelConfig, PriceError, PriceTable};

#[test]
fn env_var_file_overrides_what_it_lists_and_is_read_once() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("prices.json");
    std::fs::write(
        &path,
        r#"{"schema": 1, "providers": {
            "anthropic": {"claude-haiku-4-5": {"input": 0.8, "output": 4.0}},
            "xai": {"grok-4.6": {"input": 3.0, "output": 15.0, "cache_read": 0.75}},
            "acme": {"rocket-1": {"input": 1.0, "output": 2.0}}}}"#,
    )
    .unwrap();
    std::env::set_var("YOAGENT_PRICES", &path);

    // Listed: overridden, whole entry.
    let haiku = ModelConfig::claude_haiku_4_5().cost.unwrap();
    assert_eq!(haiku.input_per_million, 0.8);
    assert_eq!(haiku.cache_read_per_million, 0.0);
    assert_eq!(
        ModelConfig::xai("grok-4.6", "Grok")
            .cost
            .unwrap()
            .output_per_million,
        15.0
    );
    // Unlisted: unpriced — the file alone prices only what it lists...
    assert!(ModelConfig::claude_opus_5().cost.is_none());
    // ...until a fetched table is installed under it.
    let fetched = PriceTable::from_json_str(include_str!("fixtures/prices.json")).unwrap();
    let _ = global::install_fetched(fetched.clone());
    assert_eq!(
        ModelConfig::claude_opus_5().cost,
        fetched.cost("anthropic", "claude-opus-5")
    );
    assert_eq!(
        ModelConfig::claude_haiku_4_5()
            .cost
            .unwrap()
            .input_per_million,
        0.8
    );

    // The outcome is visible to the host, with the warnings
    // install_override would report for a first table: nothing reads the
    // `acme` entry. (Nothing was below the file when it loaded, so there is
    // no replaced entry to compare cache rates with.)
    match global::env_override_status() {
        EnvOverride::Loaded {
            path: loaded,
            entries,
            warnings,
            ..
        } => {
            assert_eq!(loaded, path);
            assert_eq!(entries, 3);
            assert_eq!(warnings.len(), 1, "{warnings:?}");
            assert!(
                warnings[0].contains("acme/rocket-1")
                    && warnings[0].contains("no constructor looks up"),
                "{warnings:?}"
            );
        }
        other => panic!("expected Loaded, got {other:?}"),
    }

    // Read once: pointing the variable elsewhere changes nothing.
    std::env::set_var("YOAGENT_PRICES", dir.path().join("missing.json"));
    assert_eq!(
        ModelConfig::claude_haiku_4_5()
            .cost
            .unwrap()
            .input_per_million,
        0.8
    );

    // load_env_override reads now, strictly, without installing.
    assert!(matches!(
        global::load_env_override(),
        Err(PriceError::Io { .. })
    ));

    // install_override replaces the env-loaded layer, says so, and reports
    // the models that revert.
    let report = global::install_override(PriceTable::new());
    assert!(report.changes.is_empty());
    assert!(
        report
            .warnings
            .iter()
            .any(|w| w.contains("replaces the user layer loaded from YOAGENT_PRICES")),
        "{:?}",
        report.warnings
    );
    let mut reverted: Vec<String> = report
        .reverted
        .iter()
        .map(|c| format!("{}/{}:{}", c.provider, c.model, c.after.is_some()))
        .collect();
    reverted.sort();
    // Haiku reverts to the fetched price; the other two become unpriced.
    assert_eq!(
        reverted,
        [
            "acme/rocket-1:false",
            "anthropic/claude-haiku-4-5:true",
            "xai/grok-4.6:false"
        ]
    );
    assert_eq!(
        ModelConfig::claude_haiku_4_5().cost,
        fetched.cost("anthropic", "claude-haiku-4-5")
    );
}
