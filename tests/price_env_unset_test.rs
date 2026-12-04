//! An empty `YOAGENT_PRICES` counts as unset.
//!
//! Its own test binary with a single test: the variable is read once, when
//! the process-wide table is first touched.

use yoagent::provider::prices::global::{self, EnvOverride};
use yoagent::provider::{ModelConfig, PriceTable};

#[test]
fn an_empty_env_var_is_unset() {
    std::env::set_var("YOAGENT_PRICES", "");
    assert!(matches!(global::env_override_status(), EnvOverride::Unset));
    // No layer at all: nothing is priced until the process installs a table.
    assert!(global::resolved().is_empty());
    assert!(!global::pricing_enabled());
    assert!(ModelConfig::claude_sonnet_5().cost.is_none());
    let table = PriceTable::from_json_str(include_str!("fixtures/prices.json")).unwrap();
    let _ = global::install_fetched(table.clone());
    assert_eq!(global::resolved(), table);
    assert_eq!(
        ModelConfig::claude_sonnet_5().cost,
        table.cost("anthropic", "claude-sonnet-5")
    );
    assert!(global::load_env_override().unwrap().is_none());
    std::env::remove_var("YOAGENT_PRICES");
    assert!(global::load_env_override().unwrap().is_none());
}
