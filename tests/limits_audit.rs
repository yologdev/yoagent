//! Limits audit — do this crate's bundled model limits still match
//! models.dev?
//!
//! yoagent bundles no prices, but it does bundle limits
//! (`src/provider/limits.json`): each model's context window and the most
//! output tokens it writes in one response. They change rarely, but a row
//! can still be mistyped or go stale, so every row is compared with
//! [models.dev](https://models.dev)'s `limit.context` / `limit.output`:
//!
//! - offline, against the slice in `tests/fixtures/models_dev_slice.json`,
//!   on every `cargo test`;
//! - live, against <https://models.dev/api.json>, before a release:
//!
//! ```text
//! cargo test --all-features --test limits_audit -- --ignored --nocapture
//! ```
//!
//! models.dev is community-maintained and not authoritative. A mismatch is
//! an alarm that sends a human to the row's `source` (the vendor's page);
//! it is never a reason to copy models.dev. A row that is right where
//! models.dev is wrong goes in `EXCEPTIONS` with the reason.

use std::collections::BTreeMap;
use yoagent::provider::prices::global;
use yoagent::provider::ModelLimits;

/// The bundled file, read as text: it is not a public format.
const LIMITS_JSON: &str = include_str!("../src/provider/limits.json");

/// A slice of the real models.dev document (see `price_fetch_test`).
const MODELS_DEV_SLICE: &str = include_str!("fixtures/models_dev_slice.json");

const DB_URL: &str = "https://models.dev/api.json";

/// Rows allowed to differ from models.dev (or to be missing there), as
/// `(provider, id, reason)`. The reason says what the vendor's page states
/// and when that was checked. Empty unless needed; an entry that no longer
/// differs fails the live audit, so the list cannot go stale.
const EXCEPTIONS: &[(&str, &str, &str)] = &[];

/// The fewest rows `limits.json` may hold: a count derived from the file
/// itself could not notice it shrinking.
const MIN_ROWS: usize = 16;

/// Every row of `limits.json` as `((provider, id), (context_window, max_output))`.
fn rows() -> BTreeMap<(String, String), (u64, u64)> {
    let value: serde_json::Value = serde_json::from_str(LIMITS_JSON).expect("limits.json is JSON");
    let mut rows = BTreeMap::new();
    for (provider, models) in value["providers"].as_object().expect("providers") {
        for (id, row) in models.as_object().expect("models") {
            let read = |key: &str| {
                row[key]
                    .as_u64()
                    .unwrap_or_else(|| panic!("{provider}/{id}: no {key}"))
            };
            rows.insert(
                (provider.clone(), id.clone()),
                (read("context_window"), read("max_output")),
            );
        }
    }
    rows
}

/// models.dev's provider key for one of ours.
fn upstream_provider(ours: &str) -> &str {
    match ours {
        "qwen" => "alibaba",
        other => other,
    }
}

/// models.dev's `(context, output)` for a model, when it lists the model
/// with a `limit` object carrying both.
fn upstream(db: &serde_json::Value, provider: &str, id: &str) -> Option<(u64, u64)> {
    let limit = db
        .get(upstream_provider(provider))?
        .get("models")?
        .get(id)?
        .get("limit")?;
    Some((
        limit.get("context")?.as_u64()?,
        limit.get("output")?.as_u64()?,
    ))
}

#[derive(Debug, PartialEq)]
enum Verdict {
    Agrees,
    Differs { upstream: (u64, u64) },
    Missing,
}

fn compare(db: &serde_json::Value, provider: &str, id: &str, ours: (u64, u64)) -> Verdict {
    match upstream(db, provider, id) {
        Some(theirs) if theirs == ours => Verdict::Agrees,
        Some(theirs) => Verdict::Differs { upstream: theirs },
        None => Verdict::Missing,
    }
}

/// What the public API answers is what the file states, row for row (no
/// table is installed in this binary), and the file is not shrinking.
#[test]
fn the_public_reader_answers_every_row() {
    // A developer's YOAGENT_PRICES could state other limits.
    global::clear_override();
    let rows = rows();
    assert!(
        rows.len() >= MIN_ROWS,
        "limits.json has {} rows; expected at least {MIN_ROWS}",
        rows.len()
    );
    for ((provider, id), (context, output)) in &rows {
        let limits = ModelLimits::of(provider, id)
            .unwrap_or_else(|| panic!("ModelLimits::of({provider}, {id}) is None"));
        assert_eq!(
            (
                u64::from(limits.context_window),
                u64::from(limits.max_output)
            ),
            (*context, *output),
            "{provider}/{id}"
        );
    }
}

/// Offline: every row the fixture lists a `limit` for agrees with it. The
/// fixture is a slice, so most rows are not in it — but the ones named here
/// must be, or the comparison would pass having compared nothing.
#[test]
fn every_row_agrees_with_the_models_dev_slice() {
    let db: serde_json::Value = serde_json::from_str(MODELS_DEV_SLICE).unwrap();
    let mut compared = Vec::new();
    for ((provider, id), ours) in rows() {
        match compare(&db, &provider, &id, ours) {
            Verdict::Agrees => compared.push(format!("{provider}/{id}")),
            Verdict::Differs { upstream } => panic!(
                "{provider}/{id}: limits.json says {ours:?}, the models.dev slice {upstream:?}"
            ),
            Verdict::Missing => {}
        }
    }
    assert_eq!(
        compared,
        [
            "anthropic/claude-haiku-4-5",
            "anthropic/claude-opus-5-5",
            "anthropic/claude-sonnet-4-6",
            "anthropic/claude-sonnet-5",
            "deepseek/deepseek-flash",
            "deepseek/deepseek-v4-pro",
        ],
        "the rows the slice lists limits for"
    );
}

/// The comparison itself, on a document built here: a mismatch and a
/// missing model are told apart from agreement, so the audit cannot pass
/// by comparing nothing.
#[test]
fn the_comparison_tells_agreement_from_a_mismatch_and_from_absence() {
    let db = serde_json::json!({
        "anthropic": {"models": {
            "same": {"limit": {"context": 1000, "output": 100}},
            "other": {"limit": {"context": 2000, "output": 100}},
            "no-limit": {"cost": {"input": 1, "output": 2}},
            "half": {"limit": {"context": 1000}}
        }},
        "alibaba": {"models": {"q": {"limit": {"context": 1000, "output": 100}}}}
    });
    let ours = (1000, 100);
    assert_eq!(compare(&db, "anthropic", "same", ours), Verdict::Agrees);
    assert_eq!(
        compare(&db, "anthropic", "other", ours),
        Verdict::Differs {
            upstream: (2000, 100)
        }
    );
    for absent in ["no-limit", "half", "not-listed"] {
        assert_eq!(compare(&db, "anthropic", absent, ours), Verdict::Missing);
    }
    assert_eq!(compare(&db, "nobody", "same", ours), Verdict::Missing);
    // Our `qwen` is models.dev's `alibaba`.
    assert_eq!(compare(&db, "qwen", "q", ours), Verdict::Agrees);
}

/// Live: every row against models.dev now. Prints a table; fails on a
/// mismatch or a row models.dev does not list, unless `EXCEPTIONS` records
/// why — and fails on an exception that no longer applies.
#[tokio::test]
#[ignore = "network: fetches models.dev; run before a release"]
async fn bundled_limits_have_not_drifted() {
    let response = reqwest::get(DB_URL)
        .await
        .unwrap_or_else(|e| panic!("GET {DB_URL}: {e}"));
    let status = response.status();
    assert!(status.is_success(), "GET {DB_URL} returned HTTP {status}");
    let db: serde_json::Value = response
        .json()
        .await
        .unwrap_or_else(|e| panic!("{DB_URL} is not JSON: {e}"));
    assert!(
        db.as_object().is_some_and(|o| o.len() > 10),
        "{DB_URL}: not the provider map this audit reads"
    );

    let rows = rows();
    let mut problems = Vec::new();
    let mut agreed = 0;
    println!(
        "{:<40} {:>24} {:>24}  verdict",
        "model", "limits.json", "models.dev"
    );
    for ((provider, id), ours) in &rows {
        let verdict = compare(&db, provider, id, *ours);
        let excused = EXCEPTIONS
            .iter()
            .find(|(p, m, _)| p == provider && m == id)
            .map(|(_, _, why)| *why);
        let theirs = match &verdict {
            Verdict::Agrees => format!("{ours:?}"),
            Verdict::Differs { upstream } => format!("{upstream:?}"),
            Verdict::Missing => "—".to_string(),
        };
        let word = match (&verdict, excused) {
            (Verdict::Agrees, None) => {
                agreed += 1;
                "ok".to_string()
            }
            (Verdict::Agrees, Some(_)) => {
                problems.push(format!(
                    "{provider}/{id} agrees with models.dev now: remove it from EXCEPTIONS"
                ));
                "STALE EXCEPTION".to_string()
            }
            (_, Some(why)) => format!("excepted: {why}"),
            (Verdict::Differs { upstream }, None) => {
                problems.push(format!(
                    "{provider}/{id}: limits.json says {ours:?}, models.dev {upstream:?} — \
                     check the row's source"
                ));
                "MISMATCH".to_string()
            }
            (Verdict::Missing, None) => {
                problems.push(format!(
                    "{provider}/{id}: models.dev lists no limits for it — check the row's \
                     source, then record it in EXCEPTIONS"
                ));
                "MISSING UPSTREAM".to_string()
            }
        };
        println!(
            "{:<40} {:>24} {:>24}  {word}",
            format!("{provider}/{id}"),
            format!("{ours:?}"),
            theirs
        );
    }
    println!(
        "{} rows, {agreed} agree, {} excepted, {} problem(s)",
        rows.len(),
        rows.len() - agreed - problems.len(),
        problems.len()
    );
    for (provider, id, _) in EXCEPTIONS {
        assert!(
            rows.contains_key(&(provider.to_string(), id.to_string())),
            "EXCEPTIONS names {provider}/{id}, which is not in limits.json"
        );
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}
