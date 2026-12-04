//! The decision presets are unpriced until the process installs a table
//! that lists their keys (yoagent bundles no prices), and the same handles
//! are priced right after — their prices are resolved at evaluation time,
//! not at construction.
//!
//! Its own test binary with a single test: it asserts on the process-wide
//! price table before anything installs a layer, and it points the process
//! at a plain-HTTP proxy (`HTTP_PROXY`), so that requests to the presets'
//! own hosts (`http://api.typesafe.ai`, `http://api.openai.com`) reach a
//! wiremock server — the host check that gates their list price stays
//! exactly as in production. `clef(..)` and `gpt_6_luna()` themselves are
//! fixed to `https://`, which a plain proxy cannot answer; the
//! `gpt_6_luna()` pricing path is driven through
//! `from_openai_backend`, which prices exactly as the preset does.
#![cfg(all(feature = "decision", feature = "native"))]

use serde_json::json;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};
use yoagent::decision::{DecisionModel, OpenAiDecisionBackend};
use yoagent::provider::prices::global;
use yoagent::provider::PriceTable;
use yoagent::retry::RetryConfig;

#[tokio::test]
async fn decision_presets_are_unpriced_until_a_table_lists_their_keys() {
    // A developer's YOAGENT_PRICES would be a table of its own.
    global::clear_override();
    assert!(!global::pricing_enabled());

    let proxy = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/systemone"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "model": "jev-1.13.0",
            "answers": {"q": {"type": "noul", "noul": 0.25}},
            "usage": {"input_tokens": 1_000_000, "output_tokens": 3}
        })))
        .mount(&proxy)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/decisions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "model": "gpt-6-luna",
            "answers": [{"type": "predicate", "name": "q", "probability": 0.25}],
            "usage": {"input_tokens": 1_000_000, "output_tokens": 3}
        })))
        .mount(&proxy)
        .await;

    // Read when each client is built: set before building the models.
    for var in ["NO_PROXY", "no_proxy", "ALL_PROXY", "all_proxy"] {
        std::env::remove_var(var);
    }
    std::env::set_var("HTTP_PROXY", proxy.uri());
    std::env::set_var("http_proxy", proxy.uri());
    std::env::set_var("TYPESAFE_BASE_URL", "http://api.typesafe.ai");
    std::env::set_var("TYPESAFE_API_KEY", "test-key");

    let jev = DecisionModel::jev().with_retry(RetryConfig::none());
    let luna = DecisionModel::from_openai_backend(
        OpenAiDecisionBackend::new()
            .with_base_url("http://api.openai.com/v1")
            .with_api_key("test-key")
            .with_retry(RetryConfig::none()),
        "gpt-6-luna",
    );

    // With no table: answered, with usage, and unpriced.
    let eval = jev.ask("s").noul("q", "q?").send().await.unwrap();
    assert_eq!(eval.model(), "jev-1.13.0");
    assert_eq!(eval.cost_usd(), None, "jev() is unpriced by default");
    let eval = luna.ask("s").noul("q", "q?").send().await.unwrap();
    assert_eq!(eval.model(), "gpt-6-luna");
    assert_eq!(eval.cost_usd(), None, "gpt-6-luna is unpriced by default");
    // Both requests went through the proxy to the presets' own hosts.
    let hosts: Vec<String> = proxy
        .received_requests()
        .await
        .unwrap()
        .iter()
        .map(|r| r.url.host_str().unwrap_or_default().to_string())
        .collect();
    assert_eq!(hosts, ["api.typesafe.ai", "api.openai.com"]);

    // A table that lists other models only does not price them: models.dev,
    // for one, lists neither key.
    let _ = global::install_fetched(
        PriceTable::from_json_str(
            r#"{"schema": 1, "providers": {"openai": {"gpt-6-luna": {"input": 9, "output": 9}}}}"#,
        )
        .unwrap(),
    );
    let eval = luna.ask("s").noul("q", "q?").send().await.unwrap();
    assert_eq!(
        eval.cost_usd(),
        None,
        "the chat rate is not the decision rate"
    );

    // Once the caller's table lists the keys, the same handles are priced
    // at its rates: here $0.042 / $0.10 per million input tokens, output free.
    let report = global::install_override(
        PriceTable::from_json_str(
            r#"{"schema": 1, "providers": {
                "typesafe": {"jev-1.13.0": {"input": 0.042, "output": 0.0}},
                "openai-decisions": {"gpt-6-luna": {"input": 0.1, "output": 0.0}}}}"#,
        )
        .unwrap(),
    );
    // Decision keys are read in this build, so they are not inert entries.
    assert!(report.inert.is_empty(), "{:?}", report.inert);
    let eval = jev.ask("s").noul("q", "q?").send().await.unwrap();
    let cost = eval.cost_usd().expect("jev() priced by the table");
    assert!((cost - 0.042).abs() < 1e-12, "{cost}");
    let eval = luna.ask("s").noul("q", "q?").send().await.unwrap();
    let cost = eval.cost_usd().expect("gpt-6-luna priced by the table");
    assert!((cost - 0.10).abs() < 1e-12, "{cost}");

    // And unpriced again once the table is removed.
    global::clear_override();
    global::clear_fetched();
    let eval = jev.ask("s").noul("q", "q?").send().await.unwrap();
    assert_eq!(eval.cost_usd(), None);
}
