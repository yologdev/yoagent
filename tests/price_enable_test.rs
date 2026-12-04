//! The live route: `prices::enable_live` / `enable_live_cached` fetch a
//! table and install it as the fetched layer. A failed fetch installs
//! nothing and says so — there is no bundled table to fall back to.
//!
//! Every test resets the process-wide layers, so they serialize on `LOCK`.

use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};
use yoagent::provider::prices::{self, global};
use yoagent::provider::{CacheOptions, ModelConfig, PriceOrigin, PriceSource, PriceTable};

static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Serialize, and start from nothing priced.
async fn reset() -> tokio::sync::MutexGuard<'static, ()> {
    let guard = LOCK.lock().await;
    global::clear_override();
    global::clear_fetched();
    guard
}

const FETCHED: &str = r#"{"schema": 1, "providers": {"anthropic": {"claude-sonnet-5": {"input": 1.5, "output": 7.5}}}}"#;

async fn serve(status: u16, body: &str) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/prices.json"))
        .respond_with(ResponseTemplate::new(status).set_body_string(body))
        .mount(&server)
        .await;
    server
}

fn source(server: &MockServer) -> PriceSource {
    PriceSource::Url(format!("{}/prices.json", server.uri()))
}

fn input(config: ModelConfig) -> f64 {
    config.cost.expect("priced").input_per_million
}

fn table(json: &str) -> PriceTable {
    PriceTable::from_json_str(json).unwrap()
}

#[tokio::test]
async fn a_successful_fetch_is_installed_and_prices_what_it_lists() {
    let _g = reset().await;
    let server = serve(200, FETCHED).await;
    assert!(ModelConfig::claude_sonnet_5().cost.is_none());

    let live = prices::enable_live(&source(&server)).await;
    assert!(
        matches!(live.origin, PriceOrigin::Fetched { .. }),
        "{:?}",
        live.origin
    );
    assert!(!live.is_unavailable());
    assert!(global::pricing_enabled());
    // Exactly what the fetched table lists: nothing is underneath it.
    assert_eq!(global::resolved(), table(FETCHED));
    assert_eq!(input(ModelConfig::claude_sonnet_5()), 1.5);
    assert!(ModelConfig::claude_opus_5().cost.is_none());
    // Reported against the unpriced state before the call.
    assert_eq!(live.changes.len(), 1);
    let sonnet = &live.changes[0];
    assert_eq!(sonnet.model, "claude-sonnet-5");
    assert!(sonnet.before.is_none());
    assert_eq!(sonnet.after.as_ref().unwrap().input_per_million, 1.5);
}

#[tokio::test]
async fn a_failed_fetch_prices_nothing_and_says_so() {
    let _g = reset().await;
    let server = serve(500, "down").await;

    let live = prices::enable_live(&source(&server)).await;
    assert!(live.is_unavailable());
    assert!(
        matches!(live.origin, PriceOrigin::Unavailable { .. }),
        "{:?}",
        live.origin
    );
    assert!(live.origin.fetch_error().is_some(), "{:?}", live.origin);
    assert!(live.changes.is_empty());
    // Nothing was installed: no fallback table exists.
    assert!(!global::pricing_enabled());
    assert!(global::resolved().is_empty());
    for config in ModelConfig::presets() {
        assert!(config.cost.is_none(), "{} is priced", config.id);
    }
}

/// A failed refresh leaves an earlier successful install in place.
#[tokio::test]
async fn a_failed_fetch_leaves_an_earlier_fetched_layer_alone() {
    let _g = reset().await;
    let good = serve(200, FETCHED).await;
    let _ = prices::enable_live(&source(&good)).await;
    assert_eq!(input(ModelConfig::claude_sonnet_5()), 1.5);

    let down = serve(500, "down").await;
    let live = prices::enable_live(&source(&down)).await;
    assert!(live.is_unavailable());
    assert!(live.changes.is_empty());
    assert_eq!(global::resolved(), table(FETCHED));
    assert_eq!(input(ModelConfig::claude_sonnet_5()), 1.5);
}

#[tokio::test]
async fn a_fresh_cache_is_installed_without_a_request() {
    let _g = reset().await;
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_string(FETCHED))
        .expect(0)
        .mount(&server)
        .await;
    let source = source(&server);
    let dir = tempfile::tempdir().unwrap();
    let cache = dir.path().join("prices-cache.json");
    let prices: serde_json::Value = serde_json::from_str(FETCHED).unwrap();
    std::fs::write(
        &cache,
        serde_json::json!({"yoagent_price_cache": 1, "source": source.url(), "prices": prices})
            .to_string(),
    )
    .unwrap();

    let live = prices::enable_live_cached(&source, &cache, CacheOptions::new()).await;
    assert!(
        matches!(live.origin, PriceOrigin::Cache { .. }),
        "{:?}",
        live.origin
    );
    assert!(!live.is_unavailable());
    assert_eq!(input(ModelConfig::claude_sonnet_5()), 1.5);
    assert!(ModelConfig::claude_opus_5().cost.is_none());
}

#[tokio::test]
async fn a_failed_cached_fetch_without_a_cache_prices_nothing() {
    let _g = reset().await;
    let server = serve(503, "busy").await;
    let dir = tempfile::tempdir().unwrap();

    let live = prices::enable_live_cached(
        &source(&server),
        dir.path().join("missing.json"),
        CacheOptions::new(),
    )
    .await;
    assert!(live.is_unavailable());
    assert!(live.origin.fetch_error().is_some());
    assert!(live.changes.is_empty());
    assert!(global::resolved().is_empty());
    assert!(ModelConfig::claude_sonnet_5().cost.is_none());
}

/// A user layer stays on top of a live install.
#[tokio::test]
async fn a_user_layer_still_wins_over_live_prices() {
    let _g = reset().await;
    let _ = global::install_override(table(
        r#"{"schema": 1, "providers": {"anthropic": {"claude-sonnet-5": {"input": 1.8, "output": 9.0}}}}"#,
    ));
    // Alone, the user layer prices exactly what it lists.
    assert_eq!(input(ModelConfig::claude_sonnet_5()), 1.8);
    assert!(ModelConfig::claude_opus_5().cost.is_none());

    let fetched = r#"{"schema": 1, "providers": {"anthropic": {
        "claude-sonnet-5": {"input": 1.5, "output": 7.5},
        "claude-opus-5": {"input": 4.5, "output": 22.5}}}}"#;
    let server = serve(200, fetched).await;
    let live = prices::enable_live(&source(&server)).await;
    assert_eq!(input(ModelConfig::claude_sonnet_5()), 1.8);
    assert_eq!(input(ModelConfig::claude_opus_5()), 4.5);
    // What constructors bill for sonnet did not change, so it is not listed.
    assert!(live.changes.iter().all(|c| c.model != "claude-sonnet-5"));
    assert!(live.changes.iter().any(|c| c.model == "claude-opus-5"));

    // A user layer also survives a failed fetch.
    let down = serve(500, "down").await;
    global::clear_fetched();
    let live = prices::enable_live(&source(&down)).await;
    assert!(live.is_unavailable());
    assert_eq!(input(ModelConfig::claude_sonnet_5()), 1.8);
    assert!(ModelConfig::claude_opus_5().cost.is_none());
}
