//! The bundled model limits (`limits.json`) and [`ModelLimits`], their
//! public reader.
//!
//! yoagent carries no prices, but it does carry limits: a model's context
//! window and its most output tokens in one response change rarely, and a
//! wrong one costs no more than the provider's generic default it replaces.
//! `src/provider/limits.json` is embedded at compile time and parsed
//! strictly at first use; it is not a public format.

use serde::Deserialize;
use std::collections::BTreeMap;
use std::sync::OnceLock;

/// The only `schema` value of `limits.json` this release reads.
const LIMITS_SCHEMA_VERSION: u32 = 1;

/// The bundled data, embedded at compile time.
const LIMITS_JSON: &str = include_str!("limits.json");

/// A model's limits as yoagent knows them: its context window and the most
/// output tokens it writes in one response, both in tokens.
///
/// These are the model's own limits, not a config's: a first-party
/// constructor sets
/// [`ModelConfig::max_tokens`](crate::provider::ModelConfig::max_tokens) to
/// half of `max_output`, at most 64,000 — or to the provider's own default
/// when that is higher and fits (DeepSeek's 384,000) (see
/// [`prices`](crate::provider::prices#limits)).
///
/// ```
/// use yoagent::provider::ModelLimits;
/// # yoagent::provider::prices::global::clear_override(); // ignore a developer's YOAGENT_PRICES
/// let limits = ModelLimits::of("anthropic", "claude-opus-4-7").unwrap();
/// assert_eq!((limits.context_window, limits.max_output), (1_000_000, 128_000));
/// assert!(ModelLimits::of("anthropic", "not-a-model").is_none());
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct ModelLimits {
    /// The model's context window.
    pub context_window: u32,
    /// The most output tokens the model writes in one response.
    pub max_output: u32,
}

impl ModelLimits {
    /// The limits yoagent knows for `(provider, id)`: a caller's table first
    /// ([`install_override`](crate::provider::prices::global::install_override)
    /// or `YOAGENT_PRICES`), then the bundled limits data, then a fetched
    /// table ([`install_fetched`](crate::provider::prices::global::install_fetched),
    /// `enable_live*`). `None` when none states them.
    ///
    /// `provider` and `id` are matched exactly, as
    /// [`ModelConfig::provider`](crate::provider::ModelConfig::provider) and
    /// [`ModelConfig::id`](crate::provider::ModelConfig::id) spell them.
    pub fn of(provider: &str, id: &str) -> Option<ModelLimits> {
        super::prices::global::resolved_limits(provider, id).map(|(context_window, max_output)| {
            ModelLimits {
                context_window,
                max_output,
            }
        })
    }
}

/// The parsed `limits.json`: `(context_window, max_output)` by provider,
/// then model id.
#[derive(Debug, Default)]
pub(crate) struct BundledLimits {
    rows: BTreeMap<String, BTreeMap<String, (u32, u32)>>,
}

impl BundledLimits {
    /// The `(context_window, max_output)` of `(provider, id)`.
    pub(crate) fn get(&self, provider: &str, id: &str) -> Option<(u32, u32)> {
        self.rows.get(provider)?.get(id).copied()
    }

    /// Every id of `provider`, sorted.
    pub(crate) fn ids<'a>(&'a self, provider: &str) -> impl Iterator<Item = &'a str> + 'a {
        self.rows
            .get(provider)
            .into_iter()
            .flat_map(|models| models.keys().map(String::as_str))
    }

    /// Every row as `(provider, id, (context_window, max_output))`, sorted.
    #[cfg(test)]
    pub(crate) fn iter(&self) -> impl Iterator<Item = (&str, &str, (u32, u32))> + '_ {
        self.rows.iter().flat_map(|(provider, models)| {
            models
                .iter()
                .map(move |(id, limits)| (provider.as_str(), id.as_str(), *limits))
        })
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FileWire {
    schema: u32,
    #[serde(default)]
    #[allow(dead_code)]
    comment: Option<String>,
    providers: BTreeMap<String, BTreeMap<String, RowWire>>,
}

/// One model's row. `source`, `verified` and `note` are for the people who
/// maintain the file; nothing reads them at run time.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RowWire {
    context_window: u32,
    max_output: u32,
    #[serde(default)]
    #[allow(dead_code)]
    source: Option<String>,
    #[serde(default)]
    #[allow(dead_code)]
    verified: Option<String>,
    #[serde(default)]
    #[allow(dead_code)]
    note: Option<String>,
}

/// Parse and validate a document in the `limits.json` format, strictly: an
/// unknown field, a missing limit, a limit of 0 or an output larger than the
/// context window is an error.
fn parse(json: &str) -> Result<BundledLimits, String> {
    let wire: FileWire = serde_json::from_str(json).map_err(|e| e.to_string())?;
    if wire.schema != LIMITS_SCHEMA_VERSION {
        return Err(format!(
            "unsupported limits schema {}; this yoagent reads schema {LIMITS_SCHEMA_VERSION}",
            wire.schema
        ));
    }
    let mut rows: BTreeMap<String, BTreeMap<String, (u32, u32)>> = BTreeMap::new();
    for (provider, models) in wire.providers {
        for (model, row) in models {
            if provider.is_empty() || model.is_empty() {
                return Err("provider and model id must be non-empty".into());
            }
            let (context, output) = (row.context_window, row.max_output);
            // A positive output no larger than the context implies a positive context.
            if output == 0 || output > context {
                return Err(format!(
                    "{provider}/{model}: limits are context_window {context} and max_output \
                     {output}; both must be above 0, with max_output no larger than \
                     context_window"
                ));
            }
            rows.entry(provider.clone())
                .or_default()
                .insert(model, (context, output));
        }
    }
    Ok(BundledLimits { rows })
}

/// The parsed bundled limits. The data is checked by this crate's tests, so
/// a parse failure is a build defect, not a runtime condition.
pub(crate) fn bundled() -> &'static BundledLimits {
    static BUNDLED: OnceLock<BundledLimits> = OnceLock::new();
    BUNDLED.get_or_init(|| {
        parse(LIMITS_JSON)
            .unwrap_or_else(|e| panic!("yoagent's bundled limits.json is invalid: {e}"))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc(row: &str) -> String {
        format!(r#"{{"schema": 1, "providers": {{"p": {{"m": {row}}}}}}}"#)
    }

    #[test]
    fn the_bundled_file_parses_strictly() {
        let limits = parse(LIMITS_JSON).expect("limits.json parses");
        assert_eq!(
            limits.get("anthropic", "claude-opus-4-7"),
            Some((1_000_000, 128_000))
        );
        assert_eq!(
            limits.get("anthropic", "claude-haiku-4-5"),
            Some((200_000, 64_000))
        );
        assert_eq!(limits.get("anthropic", "claude-unknown"), None);
        assert_eq!(limits.get("openai", "claude-opus-4-7"), None);
        let ids: Vec<&str> = limits.ids("anthropic").collect();
        assert_eq!(ids.len(), 14, "{ids:?}");
        assert!(ids.windows(2).all(|w| w[0] < w[1]), "sorted: {ids:?}");
        assert_eq!(limits.ids("nobody").count(), 0);
    }

    /// The file states limits and where they were checked — never a rate.
    #[test]
    fn the_bundled_file_carries_no_rates_and_says_where_each_row_was_checked() {
        let value: serde_json::Value = serde_json::from_str(LIMITS_JSON).unwrap();
        let providers = value["providers"].as_object().unwrap();
        for (provider, models) in providers {
            for (model, row) in models.as_object().unwrap() {
                let row = row.as_object().unwrap();
                for key in row.keys() {
                    assert!(
                        ["context_window", "max_output", "source", "verified", "note"]
                            .contains(&key.as_str()),
                        "{provider}/{model}: unexpected field {key}"
                    );
                }
                assert!(
                    row.get("source").and_then(|s| s.as_str()).is_some(),
                    "{provider}/{model} has no source"
                );
                let verified = row.get("verified").and_then(|s| s.as_str()).unwrap_or("");
                assert!(
                    verified.len() == 10 && verified.as_bytes()[4] == b'-',
                    "{provider}/{model}: verified is {verified:?}"
                );
                let note = row.get("note").and_then(|n| n.as_str()).unwrap_or("");
                assert!(
                    !note.contains('$'),
                    "{provider}/{model}: a price in {note:?}"
                );
            }
        }
    }

    #[test]
    fn unknown_fields_are_an_error() {
        // Positive control.
        assert!(parse(&doc(r#"{"context_window": 1000, "max_output": 100}"#)).is_ok());
        // A rate does not belong here.
        let err = parse(&doc(
            r#"{"context_window": 1000, "max_output": 100, "input": 3.0}"#,
        ))
        .unwrap_err();
        assert!(err.contains("input"), "{err}");
        let top = r#"{"schema": 1, "providers": {}, "generated": "x"}"#;
        assert!(parse(top).unwrap_err().contains("generated"));
    }

    #[test]
    fn limits_are_validated() {
        // The output may equal the context window.
        assert!(parse(&doc(r#"{"context_window": 1000, "max_output": 1000}"#)).is_ok());
        for bad in [
            r#"{"context_window": 1000}"#,
            r#"{"max_output": 100}"#,
            r#"{"context_window": 0, "max_output": 0}"#,
            r#"{"context_window": 100, "max_output": 0}"#,
            r#"{"context_window": 1000, "max_output": 2000}"#,
            r#"{"context_window": -1, "max_output": 1}"#,
        ] {
            assert!(parse(&doc(bad)).is_err(), "{bad}");
        }
        assert!(parse(r#"{"schema": 2, "providers": {}}"#)
            .unwrap_err()
            .contains("schema"));
        assert!(parse(r#"{"providers": {}}"#).is_err());
        assert!(parse(
            r#"{"schema": 1, "providers": {"": {"m": {"context_window": 2, "max_output": 1}}}}"#
        )
        .is_err());
    }
}
