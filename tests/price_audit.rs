//! Price drift audit — do this crate's hardcoded token prices still match
//! reality?
//!
//! This crate's prices live in `src/provider/prices.json`, compiled into the
//! crate; every priced preset and first-party constructor reads it. When a
//! vendor reprices, the built-in data keeps the old numbers until someone
//! edits the file (users can override at runtime; see
//! `docs/concepts/pricing.md`), and nothing detects the gap. That is
//! not hypothetical: `claude_sonnet_5` carried Sonnet **4.6's** rates —
//! $3/$15 against the published $2/$10 — from **v0.9.0 through v0.16.5**,
//! 18 tagged releases, overstating every `cost_usd` for that model by 50%.
//! It was found by someone asking, not by any mechanism.
//!
//! The 0.16.x maintenance line got the correction in 0.16.6, a back-port;
//! that line does not carry this audit.
//!
//! ```text
//! cargo test --test price_audit -- --ignored --nocapture
//! ```
//!
//! Run it before a release, at step 3 of the release checklist.
//!
//! # Why models.dev, and what it is not
//!
//! [models.dev](https://github.com/anomalyco/models.dev) is an MIT-licensed,
//! schema-validated database served as JSON. It carries `cache_read` and
//! `cache_write`, which this crate needs and which many aggregators omit —
//! cache pricing is the subject of the compaction and telemetry work.
//!
//! It is **community-maintained and therefore not authoritative.** A failure
//! here is a *drift alarm* that sends a human to the vendor's own pricing page.
//! If the two disagree, the answer is "go read Anthropic", never "copy
//! models.dev". This test deliberately does not, and should never, update the
//! data file for you. (`PriceSource::ModelsDev` exists for users who choose to
//! trust it at runtime, loudly; this audit takes the opposite stance.)
//!
//! # How this instrument avoids going quiet
//!
//! An audit that reports "clean" because it compared nothing is worse than no
//! audit — it converts an open question into false assurance. Review of the
//! first version found six distinct ways to reach a green pass having checked
//! zero fields: a renamed provider key, a restructured envelope, a renamed
//! `models`/`cost` level, an HTTP error with a JSON body, `null`, or `{}`.
//! Each is plausible for a community database with ~190 providers.
//!
//! So the pass condition is not "no drift found". It is:
//!
//! - **every field is accounted for** — compared against a number, or recorded
//!   as absent upstream. A count short of the expected total fails.
//! - **every `prices.json` entry is found** unless it carries an explicit, dated
//!   `absent_upstream` note. A rename silently dropping a model out
//!   of coverage is the failure this catches.
//! - **absent is not zero.** A missing `cache_write` prints `—`, never `0`, so
//!   the table never claims a comparison it did not make. A rate models.dev
//!   omits must be `0` in the crate, with one asserted exception:
//!   the entry's `cache_write_at_input` flag, for a vendor with no separate
//!   cache-write charge whose entry states the input rate explicitly. That
//!   allowance holds only while the crate's rate equals the band's input rate
//!   *and* models.dev still omits the field; either changing is drift.
//! - **unknown cost keys fail.** models.dev carries structure this audit may
//!   not understand; ignoring it would certify an entry that is knowably
//!   wrong somewhere.
//! - **tiers are compared, not waved through.** An entry with context tiers
//!   is checked tier by tier — threshold and all four rates — against
//!   models.dev's `tiers` array (and its `context_over_200k` mirror). A tiered
//!   entry against a flat upstream, or the reverse, or a different number of
//!   tiers, is drift.
//! - **HTTP status is checked**, and a non-JSON body reports the status,
//!   content type and first bytes rather than a bare parse error.

use yoagent::provider::{CostConfig, ModelConfig, PriceTable};

const DB_URL: &str = "https://models.dev/api.json";

/// Cost keys this audit understands. Anything else means models.dev is
/// describing pricing structure this audit does not compare.
const KNOWN_COST_KEYS: [&str; 4] = ["input", "output", "cache_read", "cache_write"];

/// models.dev's context-tier keys. Understood — and compared — only for an
/// entry that is itself tiered; on a flat entry they are unknown structure
/// and fail like any other unrecognised key.
///
/// `context_over_200k` is models.dev's older single-tier encoding, still
/// emitted beside `tiers` with the same rates (whatever its name says, on the
/// OpenAI entries it mirrors a 272K tier). It is compared against the
/// entry's first tier so the two encodings cannot drift apart unnoticed.
const TIER_KEYS: [&str; 2] = ["tiers", "context_over_200k"];

/// The fewest entries `prices.json` may hold. `expected` below is derived
/// from the entries themselves, so it cannot notice the file shrinking — an
/// empty table produced "0 compared, 0 drifted" and a green pass. Raise this
/// when you add an entry.
const MIN_ENTRIES: usize = 16;

/// A `prices.json` entry and where to look when it drifts.
struct Preset {
    /// Where to edit, so a failure names the entry: `prices.json provider/id`.
    constructor: String,
    /// models.dev provider key (ours, mapped where the two differ).
    provider: String,
    /// models.dev model key — the same as ours.
    model: String,
    /// The vendor's own page (the entry's `source`) — the authority when the
    /// two disagree.
    vendor_page: String,
    cost: CostConfig,
    /// The entry's `absent_upstream`: set only when models.dev genuinely
    /// lacks this model, with the date it was checked by hand. `None` means
    /// "must be present": absence is a failure, because a rename dropping a
    /// model out of coverage looks exactly like a database that has not
    /// caught up yet.
    absent_upstream: Option<String>,
    /// Set when models.dev lists cost structure a flat `CostConfig` cannot
    /// express. Records *exactly* what was acknowledged, so the note cannot
    /// become a blanket amnesty for whatever appears later. Audit-local (see
    /// [`FLAT_RATE_GAPS`]), not data: it records a decision about models.dev.
    flat_rate_gap: Option<&'static FlatRateGap>,
    /// The entry's `cache_write_at_input`: the vendor charges nothing extra
    /// for cache writes, models.dev omits `cache_write`, and the entry states
    /// it explicitly as the input rate (what `CostConfig::cost_usd` would
    /// bill an unset rate at anyway). Without this, "absent upstream ⇒ must
    /// be 0" would force the entry to leave the rate implicit.
    ///
    /// Asserted, not waived: in every band, the crate's `cache_write` must
    /// equal that band's `input`, and models.dev must still omit the field.
    /// If upstream starts listing it, or the crate's rate is 0 or anything
    /// but the input rate, the allowance is stale and the audit fails.
    cache_write_at_input: bool,
    /// The entry's `note`, printed with the results — e.g. a rate that
    /// matches upstream but that the vendor's page does not itself state.
    note: Option<String>,
}

/// A recorded, verified gap between what models.dev carries and what a flat
/// `CostConfig` can express.
///
/// Prose alone made this a waiver: the audit checked only that a note existed,
/// so a *new* unknown key — a second tier, an audio rate, a reasoning rate —
/// folded silently into the old note and the entry stayed green forever. The
/// reverse went unnoticed too: if the upstream claim vanished, or its key was
/// renamed (indistinguishable from removal), nothing said the recorded decision
/// had gone stale.
///
/// So the acknowledgement names the keys and the rates it was made against, and
/// both directions are assertions.
struct FlatRateGap {
    /// Cost keys this gap covers. Any *other* unknown key is drift.
    keys: &'static [&'static str],
    /// Upstream rates the decision was reasoned against, as
    /// `(json_pointer, value)`. A revision makes the recorded reasoning stale.
    rates: &'static [(&'static str, f64)],
    why: &'static str,
}

/// DeepSeek bills reasoning tokens as output; models.dev lists them as a
/// separate `reasoning` rate equal to its output rate.
const DEEPSEEK_REASONING: &str =
    "models.dev's `reasoning` rate is its output rate: DeepSeek bills \
     reasoning tokens as output tokens (its pricing page lists no separate rate).";

/// Gemini lists an audio-input rate equal to its text-input rate.
const GEMINI_AUDIO: &str =
    "models.dev's `input_audio` rate equals the text `input` rate (both at the \
     same price, regular or introductory): audio input bills like text, so the \
     flat rate holds.";

/// Gemini lists a higher audio-input rate than its text-input rate.
const GEMINI_AUDIO_HIGHER: &str =
    "models.dev's `input_audio` rate is above the text `input` rate, as on \
     Google's pricing page: a flat rate cannot carry both, so the crate \
     carries the text rate and under-counts audio input (see the entry's \
     `note`).";

/// Recorded gaps, as `(provider, model, gap)`.
const FLAT_RATE_GAPS: &[(&str, &str, FlatRateGap)] = &[
    (
        "google",
        "gemini-4-argon",
        FlatRateGap {
            keys: &["input_audio"],
            rates: &[("/input_audio", 4.0), ("/input", 4.0)],
            why: GEMINI_AUDIO,
        },
    ),
    (
        "google",
        "gemini-4-carbon",
        FlatRateGap {
            keys: &["input_audio"],
            rates: &[("/input_audio", 4.0), ("/input", 4.0)],
            why: GEMINI_AUDIO,
        },
    ),
    (
        "google",
        "gemini-4-neon",
        FlatRateGap {
            keys: &["input_audio"],
            rates: &[("/input_audio", 3.0), ("/input", 3.0)],
            why: GEMINI_AUDIO,
        },
    ),
    (
        "google",
        "gemini-4-hydrogen",
        FlatRateGap {
            keys: &["input_audio"],
            rates: &[("/input_audio", 1.5), ("/input", 1.5)],
            why: GEMINI_AUDIO,
        },
    ),
    // models.dev added `input_audio` for it; Google's pricing page lists
    // one rate for "text / image / video / audio" (read 2026-12-04).
    (
        "google",
        "gemini-3.5-flash-lite",
        FlatRateGap {
            keys: &["input_audio"],
            rates: &[("/input_audio", 0.3), ("/input", 0.3)],
            why: GEMINI_AUDIO,
        },
    ),
    (
        "google",
        "gemini-3.8-flash",
        FlatRateGap {
            keys: &["input_audio"],
            rates: &[("/input_audio", 0.75), ("/input", 0.75)],
            why: GEMINI_AUDIO,
        },
    ),
    (
        "google",
        "gemini-3.6-flash",
        FlatRateGap {
            keys: &["input_audio"],
            rates: &[("/input_audio", 0.75), ("/input", 0.75)],
            why: GEMINI_AUDIO,
        },
    ),
    (
        "google",
        "gemini-3.1-flash-lite",
        FlatRateGap {
            keys: &["input_audio"],
            rates: &[("/input_audio", 0.5), ("/input", 0.25)],
            why: GEMINI_AUDIO_HIGHER,
        },
    ),
    (
        "google",
        "gemini-2.5-flash-lite",
        FlatRateGap {
            keys: &["input_audio"],
            rates: &[("/input_audio", 0.3), ("/input", 0.1)],
            why: GEMINI_AUDIO_HIGHER,
        },
    ),
    (
        "google",
        "gemini-3-flash-preview",
        FlatRateGap {
            keys: &["input_audio"],
            rates: &[("/input_audio", 1.0), ("/input", 0.5)],
            why: GEMINI_AUDIO_HIGHER,
        },
    ),
    (
        "deepseek",
        "deepseek-flash",
        FlatRateGap {
            keys: &["reasoning"],
            rates: &[("/reasoning", 0.6), ("/output", 0.6)],
            why: DEEPSEEK_REASONING,
        },
    ),
    (
        "deepseek",
        "deepseek-v4-flash",
        FlatRateGap {
            keys: &["reasoning"],
            rates: &[("/reasoning", 0.6), ("/output", 0.6)],
            why: DEEPSEEK_REASONING,
        },
    ),
    (
        "deepseek",
        "deepseek-v4-flash-vision-exp",
        FlatRateGap {
            keys: &["reasoning"],
            rates: &[("/reasoning", 0.6), ("/output", 0.6)],
            why: DEEPSEEK_REASONING,
        },
    ),
    (
        "deepseek",
        "deepseek-v4-pro",
        FlatRateGap {
            keys: &["reasoning"],
            rates: &[("/reasoning", 1.98), ("/output", 1.98)],
            why: DEEPSEEK_REASONING,
        },
    ),
];

/// Vendors that bill a peak rate and half of it off-peak, which a flat
/// `CostConfig` cannot express: the crate carries the peak rate (an upper
/// bound) and models.dev the off-peak one. For these, `input`, `output` and
/// `cache_read` must be exactly twice models.dev's — asserted, not waived: if
/// models.dev starts listing the peak rate, or the ratio changes, it is drift.
const PEAK_IS_TWICE_UPSTREAM: &[&str] = &["deepseek"];

/// Models on a temporary half-price promotion, which models.dev lists: the
/// crate carries the regular rate (an upper bound until the promotion ends;
/// see each entry's `note`). `input`, `output` and `cache_read` must be
/// exactly twice models.dev's — asserted, not waived: when the promotion ends
/// and models.dev lists the regular rate, the audit fails, and the model
/// leaves this list.
const PROMO_IS_HALF_REGULAR: &[(&str, &str)] = &[
    // Gemini 4 Argon left on 2026-12-04: its introductory price ended on
    // 2026-11-30, and models.dev lists the regular rate the crate carries.
    ("google", "gemini-3.8-flash"),
    ("google", "gemini-3.6-flash"),
    // Mistral Large 4 left on 2026-10-23: its launch sale ended, and
    // models.dev lists the regular rate the crate carries.
];

/// Whether the crate's `input`/`output`/`cache_read` are twice models.dev's
/// for this entry (a peak rate, or a regular rate during a promotion).
fn twice_upstream(provider: &str, model: &str) -> bool {
    PEAK_IS_TWICE_UPSTREAM.contains(&provider) || PROMO_IS_HALF_REGULAR.contains(&(provider, model))
}

/// models.dev's provider key for one of ours. The two agree except where
/// models.dev names the vendor differently.
fn upstream_provider(ours: &str) -> &str {
    match ours {
        "qwen" => "alibaba",
        other => other,
    }
}

/// Every entry of the built-in `prices.json`, as an audit row. The audit
/// covers the data file, not a hand-kept list of presets, so an entry cannot
/// be added without being audited.
fn presets() -> Vec<Preset> {
    PriceTable::builtin()
        .iter()
        .map(|(provider, model, entry)| Preset {
            constructor: format!("prices.json {provider}/{model}"),
            provider: upstream_provider(provider).to_string(),
            model: model.to_string(),
            vendor_page: entry
                .source
                .clone()
                .unwrap_or_else(|| panic!("prices.json {provider}/{model} has no `source`")),
            cost: entry.cost.clone(),
            absent_upstream: entry.absent_upstream.clone(),
            flat_rate_gap: FLAT_RATE_GAPS
                .iter()
                .find(|(p, m, _)| *p == provider && *m == model)
                .map(|(_, _, gap)| gap),
            cache_write_at_input: entry.cache_write_at_input,
            note: entry.note.clone(),
        })
        .collect()
}

/// Every priced preset constructor must resolve through an audited entry.
/// Independent of `presets()`, which is derived from the data file: a preset
/// that stopped reading the table (a literal creeping back into
/// `model.rs`) would be priced but unaudited.
#[test]
fn every_priced_preset_is_an_audited_entry() {
    // List prices only: a developer's YOAGENT_PRICES must not change them.
    yoagent::provider::prices::global::clear_override();
    // The snapshot under audit, opted in (nothing is priced by default).
    yoagent::provider::prices::enable_bundled();
    let table = PriceTable::builtin();
    for config in [
        ModelConfig::claude_fable_5(),
        ModelConfig::claude_fable_5_1(),
        ModelConfig::claude_fable_5_2(),
        ModelConfig::claude_opus_5_5(),
        ModelConfig::claude_opus_5(),
        ModelConfig::claude_opus_4_8(),
        ModelConfig::claude_sonnet_5(),
        ModelConfig::claude_haiku_4_5(),
        ModelConfig::gpt_5_5(),
        ModelConfig::gpt_6_astra(),
        ModelConfig::gpt_6_sol(),
        ModelConfig::gpt_6_luna(),
        ModelConfig::meta("muse-spark-1.1", "Muse Spark 1.1"),
        ModelConfig::meta("muse-spark-1.2", "Muse Spark 1.2"),
        ModelConfig::meta("muse-spark-1.3", "Muse Spark 1.3"),
        ModelConfig::meta("muse-wonder-1.0", "Muse Wonder 1.0"),
        ModelConfig::deepseek("deepseek-flash", "DeepSeek Flash"),
        ModelConfig::deepseek("deepseek-v4-flash", "DeepSeek V4 Flash"),
        ModelConfig::deepseek("deepseek-v4-pro", "DeepSeek V4 Pro"),
        ModelConfig::claude_sonnet_5_5(),
        ModelConfig::claude_haiku_5_5(),
        ModelConfig::gpt_6_1_sol(),
        ModelConfig::gemini_4_argon(),
        ModelConfig::gemini_4_carbon(),
        ModelConfig::gemini_4_neon(),
        ModelConfig::gemini_4_hydrogen(),
        ModelConfig::gemini_3_8_flash(),
        ModelConfig::grok_4_7(),
        ModelConfig::mistral_large_4(),
        ModelConfig::glm_5_3(),
        ModelConfig::glm_5_3_flash(),
        ModelConfig::qwen_3_8_max(),
        ModelConfig::qwen_3_8_flash(),
        ModelConfig::gpt_6_1_terra(),
        ModelConfig::glm_5_3_flashx(),
        ModelConfig::qwen_3_8_omni_flash(),
        ModelConfig::claude_sonnet_4_6(),
        ModelConfig::gemini_3_6_flash(),
        ModelConfig::gemini_3_1_pro_preview(),
        ModelConfig::gemini_3_5_flash_lite(),
        ModelConfig::gemini_3_1_flash_lite(),
        ModelConfig::gemini_3_flash_preview(),
        ModelConfig::gemini_2_5_flash_lite(),
    ] {
        let entry = table
            .entry(&config.provider, &config.id)
            .unwrap_or_else(|| {
                panic!("{}/{} has no prices.json entry", config.provider, config.id)
            });
        assert_eq!(
            config.cost.as_ref(),
            Some(&entry.cost),
            "{} is not priced from its entry",
            config.id
        );
    }
    assert!(presets().len() >= MIN_ENTRIES);
}

/// What models.dev says about one cost field.
///
/// Absent is deliberately not folded into `0.0`: a preset whose rate is
/// legitimately zero would then be unauditable on that field forever, and the
/// operator-facing table would print a comparison that never happened.
#[derive(Debug)]
enum Upstream {
    Value(f64),
    Absent,
    /// Present but not a number — the schema retyped, which is always drift.
    Malformed(String),
}

fn field(cost: &serde_json::Value, name: &str) -> Upstream {
    match cost.get(name) {
        None | Some(serde_json::Value::Null) => Upstream::Absent,
        Some(v) => match v.as_f64() {
            Some(n) => Upstream::Value(n),
            None => Upstream::Malformed(v.to_string()),
        },
    }
}

/// The verdict on a field models.dev does not list: `None` if the crate's
/// value is acceptable, else the drift message.
///
/// Absent upstream means the crate must carry `0` — except a `cache_write`
/// covered by [`Preset::cache_write_at_input`], which must then equal
/// `input`, the same band's input rate, exactly. An allowance on a preset
/// whose rate is `0` is stale too: it is recorded for a rate that is not
/// there.
fn check_absent(p: &Preset, field_name: &str, ours: f64, input: f64) -> Option<String> {
    let is_cache_write = field_name.ends_with("cache_write");
    match (is_cache_write, p.cache_write_at_input) {
        (true, true) if ours == 0.0 => Some(format!(
            "{}: {field_name} is 0 in the crate but `cache_write_at_input` is recorded for \
             {} — the allowance is stale; set the rate to the input rate or delete it.",
            p.model, p.constructor
        )),
        (true, true) if (ours - input).abs() < 1e-9 => None,
        (true, true) => Some(format!(
            "{}: {field_name} is {ours} in the crate; `cache_write_at_input` allows an \
             unlisted cache_write only at the band's input rate ({input}). Check {}.",
            p.model, p.vendor_page
        )),
        _ if ours != 0.0 => Some(format!(
            "{}: {field_name} is {ours} in the crate and models.dev does not list \
             it — one of the two is wrong. Check {}.",
            p.model, p.vendor_page
        )),
        _ => None,
    }
}

/// The reverse direction of [`check_absent`]: a `cache_write_at_input`
/// allowance on a field models.dev *does* list has gone stale.
fn stale_allowance(p: &Preset, field_name: &str) -> Option<String> {
    (field_name.ends_with("cache_write") && p.cache_write_at_input).then(|| {
        format!(
            "{}: models.dev now lists {field_name}, so the `cache_write_at_input` \
             allowance on {} is stale — the value is compared directly now; delete \
             the allowance.",
            p.model, p.constructor
        )
    })
}

#[tokio::test]
#[ignore = "network: fetches models.dev; run before a release"]
async fn hardcoded_prices_have_not_drifted() {
    let resp = reqwest::get(DB_URL)
        .await
        .unwrap_or_else(|e| panic!("GET {DB_URL} failed: {e}"));
    let status = resp.status();
    let content_type = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("<none>")
        .to_string();
    let body = resp.text().await.expect("read models.dev body");
    let head = &body[..body.len().min(300)];

    // `reqwest::get` returns Ok for 4xx/5xx, so without this a JSON error
    // envelope parses cleanly and every lookup misses — a green run that
    // compared nothing.
    assert!(
        status.is_success(),
        "GET {DB_URL} -> {status} ({content_type})\nfirst 300 bytes:\n{head}"
    );
    let db: serde_json::Value = serde_json::from_str(&body).unwrap_or_else(|e| {
        panic!(
            "GET {DB_URL} -> {status} ({content_type}) is not JSON: {e}\nfirst 300 bytes:\n{head}"
        )
    });

    let all = presets();
    let outcome = audit(&db, &all);
    assert_clean(&all, &outcome);
}

/// What one audit run found.
struct Outcome {
    drift: Vec<String>,
    unexpectedly_missing: Vec<String>,
    notes: Vec<String>,
    compared: usize,
    absent: usize,
}

/// Compare every entry of `all` against a models.dev document. Shared by the
/// live audit and the offline fixture test, so the comparison logic itself
/// runs in CI.
fn audit(db: &serde_json::Value, all: &[Preset]) -> Outcome {
    let mut drift: Vec<String> = Vec::new();
    let mut unexpectedly_missing: Vec<String> = Vec::new();
    let mut notes: Vec<String> = Vec::new();
    let (mut compared, mut absent) = (0usize, 0usize);
    for provider in PEAK_IS_TWICE_UPSTREAM {
        notes.push(format!(
            "{provider}: peak rates, compared as twice models.dev's off-peak ones"
        ));
    }
    for (provider, model) in PROMO_IS_HALF_REGULAR {
        notes.push(format!(
            "{provider}/{model}: regular rate, compared as twice models.dev's promotional one"
        ));
    }

    println!(
        "\n{:<30} {:<14} {:>10} {:>12}",
        "model", "field", "yoagent", "models.dev"
    );
    println!("{}", "-".repeat(72));

    for p in all {
        let Some(cost) = db
            .get(p.provider.as_str())
            .and_then(|v| v.get("models"))
            .and_then(|v| v.get(p.model.as_str()))
            .and_then(|v| v.get("cost"))
        else {
            match &p.absent_upstream {
                Some(why) => {
                    absent += 4 + 5 * p.cost.context_tiers.len();
                    notes.push(format!("{} absent upstream — {why}", p.model));
                }
                None => unexpectedly_missing.push(format!(
                    "{} ({}/{}) — was covered, now absent. A rename or removal drops it \
                     silently out of coverage; confirm at {} and either fix the key or \
                     set `absent_upstream` with today's date and a reason.",
                    p.constructor, p.provider, p.model, p.vendor_page
                )),
            }
            continue;
        };

        // Structure this audit does not understand is a reason to fail, not to
        // read past. Tiered rates mean the flat preset is wrong somewhere.
        if let Some(obj) = cost.as_object() {
            let tiered = !p.cost.context_tiers.is_empty();
            let unknown: Vec<String> = obj
                .keys()
                .filter(|k| !KNOWN_COST_KEYS.contains(&k.as_str()))
                .filter(|k| !(tiered && TIER_KEYS.contains(&k.as_str())))
                .cloned()
                .collect();

            match p.flat_rate_gap {
                Some(gap) => {
                    // Anything beyond what was acknowledged is new structure,
                    // not covered by an old decision. Without this the note is
                    // a blanket amnesty: a second tier or an audio rate would
                    // fold into it and the preset would stay green forever.
                    let unacknowledged: Vec<&String> = unknown
                        .iter()
                        .filter(|k| !gap.keys.contains(&k.as_str()))
                        .collect();
                    if !unacknowledged.is_empty() {
                        drift.push(format!(
                            "{}: models.dev carries cost keys beyond the recorded gap: \
                             {unacknowledged:?}. The note covers {:?} only. Check {} and \
                             either fix {} or widen the acknowledgement.",
                            p.model, gap.keys, p.vendor_page, p.constructor
                        ));
                    }

                    // The reverse is just as important. If the claim vanishes —
                    // or a key is renamed, which is indistinguishable from
                    // removal — the recorded decision has gone stale and
                    // nothing would otherwise say so.
                    let missing: Vec<&&str> =
                        gap.keys.iter().filter(|k| !obj.contains_key(**k)).collect();
                    if !missing.is_empty() {
                        drift.push(format!(
                            "{}: the recorded gap names {missing:?}, which models.dev no \
                             longer carries. Either upstream dropped the claim — re-check \
                             {} and delete the note — or a key was renamed and this preset \
                             is now silently uncovered.",
                            p.model, p.vendor_page
                        ));
                    }

                    // And the rates the decision was reasoned against.
                    for (pointer, expected) in gap.rates {
                        match cost.pointer(pointer).and_then(|v| v.as_f64()) {
                            Some(actual) if (actual - expected).abs() < 1e-9 => {}
                            other => drift.push(format!(
                                "{}: recorded gap expects {pointer} == {expected}, models.dev \
                                 now says {other:?}. The decision in {} was reasoned against \
                                 the old figure; re-check {}.",
                                p.model, p.constructor, p.vendor_page
                            )),
                        }
                    }
                    notes.push(format!("{}: {}", p.model, gap.why));
                }
                None if !unknown.is_empty() => drift.push(format!(
                    "{}: models.dev carries cost keys this audit ignores: {unknown:?}. \
                     `CostConfig` is one flat rate — if those are tiers, {} is wrong \
                     above the boundary. Check {}, then either fix the preset or record \
                     it in `flat_rate_gap`.",
                    p.model, p.constructor, p.vendor_page
                )),
                None => {}
            }
        }

        for (name, ours) in [
            ("input", p.cost.input_per_million),
            ("output", p.cost.output_per_million),
            ("cache_read", p.cost.cache_read_per_million),
            ("cache_write", p.cost.cache_write_per_million),
        ] {
            match field(cost, name) {
                Upstream::Value(theirs) => {
                    compared += 1;
                    drift.extend(stale_allowance(p, name));
                    // A peak or regular rate, against models.dev's off-peak or
                    // promotional one.
                    let twice = twice_upstream(&p.provider, &p.model) && name != "cache_write";
                    let expected = if twice { 2.0 * theirs } else { theirs };
                    let same = (ours - expected).abs() < 1e-9;
                    println!(
                        "{:<30} {:<14} {:>10} {:>12}  {}{}",
                        p.model,
                        name,
                        ours,
                        theirs,
                        if same { "ok" } else { "DRIFT" },
                        if twice {
                            " (2 × models.dev: peak or regular)"
                        } else {
                            ""
                        }
                    );
                    if !same {
                        let rule = if twice {
                            format!(" (expected {expected}: twice models.dev's off-peak or promotional rate)")
                        } else {
                            String::new()
                        };
                        drift.push(format!(
                            "{}: {name} is {ours} in the crate, {theirs} in models.dev{rule} — \
                             check {} and edit {} if the vendor agrees",
                            p.model, p.vendor_page, p.constructor
                        ));
                    }
                }
                Upstream::Absent => {
                    absent += 1;
                    // `—`, never `0`: the table must not claim a comparison it
                    // did not make.
                    println!(
                        "{:<30} {:<14} {:>10} {:>12}  not listed upstream",
                        p.model, name, ours, "—"
                    );
                    drift.extend(check_absent(p, name, ours, p.cost.input_per_million));
                }
                Upstream::Malformed(raw) => {
                    compared += 1;
                    drift.push(format!(
                        "{}: {name} is {raw} in models.dev, not a number — the schema \
                         changed and this audit's key path needs re-deriving.",
                        p.model
                    ));
                }
            }
        }

        // Context tiers, when the preset has any: threshold and every rate of
        // every tier. A flat preset never reaches here — upstream tiers on it
        // were reported as unknown keys above.
        if !p.cost.context_tiers.is_empty() {
            let upstream_tiers = cost.get("tiers").and_then(|t| t.as_array());
            let Some(upstream_tiers) = upstream_tiers else {
                drift.push(format!(
                    "{}: {} is tiered at {:?} but models.dev carries no `tiers` array. \
                     Either upstream flattened it or the key moved — check {}.",
                    p.model,
                    p.constructor,
                    p.cost
                        .context_tiers
                        .iter()
                        .map(|t| t.above_prompt_tokens)
                        .collect::<Vec<_>>(),
                    p.vendor_page
                ));
                // Account for the fields as compared-and-failed so the
                // coverage assertion does not fire on top of the real error.
                compared += 5 * p.cost.context_tiers.len();
                continue;
            };
            if upstream_tiers.len() != p.cost.context_tiers.len() {
                drift.push(format!(
                    "{}: {} has {} context tier(s), models.dev has {}. Check {}.",
                    p.model,
                    p.constructor,
                    p.cost.context_tiers.len(),
                    upstream_tiers.len(),
                    p.vendor_page
                ));
            }
            for (i, ours) in p.cost.context_tiers.iter().enumerate() {
                let label = format!("tier{i}");
                let tier_input = ours.input_per_million;
                let Some(theirs) = upstream_tiers.get(i) else {
                    compared += 5;
                    continue;
                };
                let size = theirs.pointer("/tier/size").and_then(|v| v.as_f64());
                compared += 1;
                let same_size = size == Some(ours.above_prompt_tokens as f64);
                println!(
                    "{:<30} {:<14} {:>10} {:>12}  {}",
                    p.model,
                    format!("{label}.above"),
                    ours.above_prompt_tokens,
                    size.map_or("—".into(), |s| s.to_string()),
                    if same_size { "ok" } else { "DRIFT" }
                );
                if !same_size {
                    drift.push(format!(
                        "{}: {label} starts above {} prompt tokens in the crate, models.dev \
                         says {size:?}. Check {}.",
                        p.model, ours.above_prompt_tokens, p.vendor_page
                    ));
                }
                for (name, ours) in [
                    ("input", ours.input_per_million),
                    ("output", ours.output_per_million),
                    ("cache_read", ours.cache_read_per_million),
                    ("cache_write", ours.cache_write_per_million),
                ] {
                    let field_name = format!("{label}.{name}");
                    match field(theirs, name) {
                        Upstream::Value(v) => {
                            compared += 1;
                            drift.extend(stale_allowance(p, &field_name));
                            let same = (ours - v).abs() < 1e-9;
                            println!(
                                "{:<30} {:<14} {:>10} {:>12}  {}",
                                p.model,
                                field_name,
                                ours,
                                v,
                                if same { "ok" } else { "DRIFT" }
                            );
                            if !same {
                                drift.push(format!(
                                    "{}: {field_name} is {ours} in the crate, {v} in models.dev \
                                     — check {} and edit {} if the vendor agrees",
                                    p.model, p.vendor_page, p.constructor
                                ));
                            }
                        }
                        Upstream::Absent => {
                            absent += 1;
                            println!(
                                "{:<30} {:<14} {:>10} {:>12}  not listed upstream",
                                p.model, field_name, ours, "—"
                            );
                            drift.extend(check_absent(p, &field_name, ours, tier_input));
                        }
                        Upstream::Malformed(raw) => {
                            compared += 1;
                            drift.push(format!(
                                "{}: {field_name} is {raw} in models.dev, not a number.",
                                p.model
                            ));
                        }
                    }
                }
            }
            // The legacy mirror must agree with the first tier. Not counted
            // toward coverage — it duplicates `tiers[0]` — but a disagreement
            // is drift either way.
            if let (Some(mirror), Some(first)) =
                (cost.get("context_over_200k"), p.cost.context_tiers.first())
            {
                for (name, ours) in [
                    ("input", first.input_per_million),
                    ("output", first.output_per_million),
                    ("cache_read", first.cache_read_per_million),
                    ("cache_write", first.cache_write_per_million),
                ] {
                    let theirs = match field(mirror, name) {
                        Upstream::Value(v) => v,
                        // The same rule as the base and tier fields.
                        Upstream::Absent => {
                            let field_name = format!("context_over_200k.{name}");
                            drift.extend(check_absent(
                                p,
                                &field_name,
                                ours,
                                first.input_per_million,
                            ));
                            continue;
                        }
                        Upstream::Malformed(raw) => {
                            drift.push(format!(
                                "{}: context_over_200k.{name} is {raw}, not a number.",
                                p.model
                            ));
                            continue;
                        }
                    };
                    if (ours - theirs).abs() >= 1e-9 {
                        drift.push(format!(
                            "{}: context_over_200k.{name} is {theirs} in models.dev but the \
                             crate's first tier says {ours}. Check {}.",
                            p.model, p.vendor_page
                        ));
                    }
                }
            }
        }
        if let Some(n) = &p.note {
            notes.push(format!("{}: {n}", p.model));
        }
        if p.cache_write_at_input {
            notes.push(format!(
                "{}: cache_write at input rate (allowance recorded in prices.json)",
                p.model
            ));
        }
    }

    println!("{}", "-".repeat(72));
    println!(
        "{compared} compared, {absent} not listed upstream, {} drifted, {} unexpectedly missing",
        drift.len(),
        unexpectedly_missing.len()
    );
    for n in &notes {
        println!("  note: {n}");
    }

    Outcome {
        drift,
        unexpectedly_missing,
        notes,
        compared,
        absent,
    }
}

/// The pass condition (see the module docs).
fn assert_clean(all: &[Preset], o: &Outcome) {
    // A rename must not quietly reduce coverage.
    assert!(
        o.unexpectedly_missing.is_empty(),
        "\n\nPresets vanished from models.dev:\n\n{}\n",
        o.unexpectedly_missing.join("\n")
    );

    // The load-bearing assertion. Without it, every schema change at or above
    // the `cost` level yields o.drift.is_empty() == true and a green pass having
    // verified nothing.
    assert!(
        all.len() >= MIN_ENTRIES,
        "\n\nThe audit is checking {} entries but prices.json shipped at least {MIN_ENTRIES}. \
         A price is unaudited — its rates can drift for as many releases as it takes \
         someone to notice, which for `claude_sonnet_5` was 18.\n",
        all.len()
    );

    // Four base rates per preset, plus threshold + four rates per tier.
    let expected: usize = all.iter().map(|p| 4 + 5 * p.cost.context_tiers.len()).sum();
    assert_eq!(
        o.compared + o.absent,
        expected,
        "\n\nThe audit accounted for {} of {expected} fields. It is not reporting \
         clean prices — it is reporting nothing. models.dev's schema or hosting \
         changed underneath this test; re-derive the key path against {DB_URL}.\n",
        o.compared + o.absent
    );

    assert!(
        o.drift.is_empty(),
        "\n\nPrice drift detected. models.dev is community-maintained and NOT \
         authoritative — confirm against the vendor page before changing any \
         constant, and never copy models.dev blindly.\n\n{}\n",
        o.drift.join("\n")
    );
}

/// A slice of the real models.dev document (see
/// `tests/fixtures/models_dev_slice.json`).
const FIXTURE: &str = include_str!("fixtures/models_dev_slice.json");

/// The `prices.json` entries the fixture covers.
fn fixture_presets(db: &serde_json::Value) -> Vec<Preset> {
    presets()
        .into_iter()
        .filter(|p| {
            db.get(p.provider.as_str())
                .and_then(|v| v.get("models"))
                .and_then(|v| v.get(p.model.as_str()))
                .is_some()
        })
        .collect()
}

fn fields(all: &[Preset]) -> usize {
    all.iter().map(|p| 4 + 5 * p.cost.context_tiers.len()).sum()
}

/// The audit's comparison logic, offline: flat entries, tiers (and the
/// `context_over_200k` mirror) and the `cache_write_at_input` allowance all
/// run in CI against a checked-in slice of models.dev, not only in the
/// `--ignored` live run.
#[test]
fn the_audit_logic_runs_offline_against_the_fixture() {
    let db: serde_json::Value = serde_json::from_str(FIXTURE).unwrap();
    let all = fixture_presets(&db);
    let names: Vec<&str> = all.iter().map(|p| p.model.as_str()).collect();
    for covered in [
        "claude-opus-5-5",
        "gpt-5.5",
        "gpt-6-sol",
        "muse-spark-1.2",
        "muse-spark-1.3",
        "muse-wonder-1.0",
        "gpt-6.1-terra",
        "glm-5.3-flashx",
        "qwen3.8-omni-flash",
        "deepseek-flash",
        "deepseek-v4-pro",
        "mistral-large-4",
        "claude-sonnet-4-6",
        "gemini-3.6-flash",
        "gemini-3.1-pro-preview",
        "gemini-3.5-flash-lite",
        "gemini-3.1-flash-lite",
        "gemini-3-flash-preview",
        "gemini-2.5-flash-lite",
    ] {
        assert!(
            names.contains(&covered),
            "fixture lost {covered}: {names:?}"
        );
    }
    let o = audit(&db, &all);
    assert!(o.drift.is_empty(), "{:#?}", o.drift);
    assert!(
        o.unexpectedly_missing.is_empty(),
        "{:?}",
        o.unexpectedly_missing
    );
    assert_eq!(o.compared + o.absent, fields(&all));
    // The caveats recorded in the data are surfaced.
    assert!(
        o.notes.iter().any(|n| n.starts_with("gpt-5.5: The >272K")),
        "{:?}",
        o.notes
    );
    // Unlisted cache_write accepted by the allowance: gpt-5.5 base and tier,
    // Muse Spark 1.2 and 1.3, Muse Wonder 1.0, and the three DeepSeek
    // entries; and Mistral Large 4's, Qwen3.8-Omni-Flash's, Gemini 3.6 Flash's,
    // Gemini 3.1 Pro's (base and tier), Gemini 3.5 Flash-Lite's, 3.1
    // Flash-Lite's, 3 Flash Preview's and 2.5 Flash-Lite's, unset on both
    // sides.
    assert_eq!(o.absent, 17);
    // Mistral Large 4's launch sale is over: compared at models.dev's own
    // rate, with no promotion note.
    assert!(
        !o.notes
            .iter()
            .any(|n| n.starts_with("mistral/mistral-large-4")),
        "{:?}",
        o.notes
    );

    // Positive controls: each kind of drift is caught.
    let drift_after = |mutate: &dyn Fn(&mut Preset)| {
        let mut all = fixture_presets(&db);
        for p in &mut all {
            mutate(p);
        }
        audit(&db, &all).drift
    };
    let base = drift_after(&|p| {
        if p.model == "claude-sonnet-5" {
            p.cost.input_per_million = 3.0;
        }
    });
    assert_eq!(base.len(), 1, "{base:?}");
    let tier = drift_after(&|p| {
        if p.model == "gpt-6-sol" {
            p.cost.context_tiers[0].cache_read_per_million = 0.5;
        }
    });
    // The tier field and its context_over_200k mirror both disagree.
    assert_eq!(tier.len(), 2, "{tier:?}");
    let allowance = drift_after(&|p| {
        if p.model == "gpt-5.5" {
            p.cache_write_at_input = false;
        }
    });
    // Base, tier and mirror cache_write are now unexplained.
    assert_eq!(allowance.len(), 3, "{allowance:?}");
    // A peak-priced vendor's entry at the off-peak rate is drift, not a match.
    let off_peak = drift_after(&|p| {
        if p.model == "deepseek-flash" {
            p.cost.input_per_million = 0.15;
        }
    });
    // Its cache_write (the old input rate) no longer matches the input either.
    assert_eq!(off_peak.len(), 2, "{off_peak:?}");
    assert!(
        off_peak
            .iter()
            .any(|d| d.contains("twice models.dev's off-peak")),
        "{off_peak:?}"
    );
    // An entry left at a sale price after the sale ended is drift, compared
    // directly (Mistral Large 4 left `PROMO_IS_HALF_REGULAR` on 2026-10-23).
    let stale_sale = drift_after(&|p| {
        if p.model == "mistral-large-4" {
            p.cost.input_per_million = 0.68;
        }
    });
    assert_eq!(stale_sale.len(), 1, "{stale_sale:?}");
    assert!(
        stale_sale[0].contains("input is 0.68 in the crate, 0.7 in models.dev"),
        "{stale_sale:?}"
    );
    // Without the recorded gap, models.dev's `reasoning` rate is unknown
    // structure.
    let reasoning = drift_after(&|p| {
        if p.model == "deepseek-v4-pro" {
            p.flat_rate_gap = None;
        }
    });
    assert_eq!(reasoning.len(), 1, "{reasoning:?}");
    // Gemini 3.6 Flash carries the regular rate during Google's half-price
    // promotion: an entry at the promotional rate models.dev lists is drift.
    let at_promo = drift_after(&|p| {
        if p.model == "gemini-3.6-flash" {
            p.cost.input_per_million = 0.75;
        }
    });
    assert_eq!(at_promo.len(), 1, "{at_promo:?}");
    assert!(
        at_promo[0].contains("input is 0.75 in the crate, 0.75 in models.dev")
            && at_promo[0].contains("twice models.dev's off-peak or promotional rate"),
        "{at_promo:?}"
    );
    // And when the promotion ends and models.dev lists the regular rate, the
    // doubled comparison and the recorded `input_audio` gap both say so.
    let mut ended = db.clone();
    for key in ["input", "input_audio"] {
        ended["google"]["models"]["gemini-3.6-flash"]["cost"][key] = serde_json::json!(1.5);
    }
    let promo_over = audit(&ended, &fixture_presets(&ended)).drift;
    assert_eq!(promo_over.len(), 3, "{promo_over:?}");
    assert!(
        promo_over
            .iter()
            .any(|d| d.contains("input is 1.5 in the crate, 1.5 in models.dev")),
        "{promo_over:?}"
    );
    // Gemini 3.1 Pro's >200k tier: the tier field and its context_over_200k
    // mirror both disagree.
    let pro_tier = drift_after(&|p| {
        if p.model == "gemini-3.1-pro-preview" {
            p.cost.context_tiers[0].cache_read_per_million = 0.5;
        }
    });
    assert_eq!(pro_tier.len(), 2, "{pro_tier:?}");
    assert!(
        pro_tier
            .iter()
            .any(|d| d.contains("tier0.cache_read is 0.5 in the crate, 0.4 in models.dev"))
            && pro_tier
                .iter()
                .any(|d| d.contains("context_over_200k.cache_read is 0.4")),
        "{pro_tier:?}"
    );
}

/// An entry models.dev lacks is drift unless it records `absent_upstream` —
/// and then all its fields, tiers included, count as accounted for.
#[test]
fn absent_upstream_accounts_for_every_field() {
    let db: serde_json::Value = serde_json::from_str(FIXTURE).unwrap();
    let renamed = |absent: Option<&str>| {
        let mut all: Vec<Preset> = fixture_presets(&db)
            .into_iter()
            .filter(|p| p.model == "gpt-6-sol")
            .collect();
        all[0].model = "gpt-6-sol-renamed".into();
        all[0].absent_upstream = absent.map(str::to_string);
        all
    };
    let missing = audit(&db, &renamed(None));
    assert_eq!(missing.unexpectedly_missing.len(), 1);
    let all = renamed(Some("not on models.dev yet, checked 2026-09-26"));
    let o = audit(&db, &all);
    assert!(o.unexpectedly_missing.is_empty());
    assert_eq!(o.compared, 0);
    // Four base rates plus threshold and four rates for its one tier.
    assert_eq!(o.absent, 9);
    assert_eq!(o.compared + o.absent, fields(&all));
}

/// `PriceSource::ModelsDev` against the live document: the mapper must still
/// understand models.dev's schema — it maps thousands of models, and every
/// built-in entry among them — so a user opting into it is not silently
/// handed a near-empty table. Disagreements are printed, not failed: the
/// audit above owns drift.
#[tokio::test]
#[ignore = "network: fetches models.dev; run before a release"]
async fn models_dev_source_still_maps() {
    use yoagent::provider::PriceSource;
    let fetched = PriceTable::fetch(&PriceSource::ModelsDev)
        .await
        .unwrap_or_else(|e| panic!("PriceSource::ModelsDev: {e}"));
    let builtin = PriceTable::builtin();
    println!("models.dev mapped {} entries", fetched.len());
    assert!(
        fetched.len() >= 1000,
        "only {} models mapped — has models.dev's schema changed?",
        fetched.len()
    );
    // Time-of-day-priced providers are skipped by the mapping on purpose (its
    // off-peak rate must not replace the snapshot's peak one), and must stay so.
    for (p, m, _) in builtin.iter() {
        if PEAK_IS_TWICE_UPSTREAM.contains(&p) {
            assert!(
                fetched.entry(p, m).is_none(),
                "{p}/{m}: the models.dev mapping took an off-peak rate"
            );
        }
    }
    let missing: Vec<String> = builtin
        .iter()
        .filter(|(p, _, _)| !PEAK_IS_TWICE_UPSTREAM.contains(p))
        .filter(|(p, m, e)| e.absent_upstream.is_none() && fetched.entry(p, m).is_none())
        .map(|(p, m, _)| format!("{p}/{m}"))
        .collect();
    assert!(
        missing.is_empty(),
        "built-in entries the models.dev mapping dropped: {missing:?}"
    );
    for change in fetched
        .changes_from(&builtin)
        .iter()
        .filter(|c| c.before.is_some())
    {
        println!("  differs from built-in: {change}");
    }
}

/// `is_configured` means *any* rate is set. It decides whether a persisted
/// `cost` object is a real price or the pre-0.19 all-zero "unknown" encoding
/// (which deserializes to `ModelConfig::cost == None`), so `any` vs `all`
/// decides whether a partially-priced config survives a reload.
///
/// Asserted against `CostConfig` values rather than particular presets: pinning
/// a preset as unpriced would forbid a future improvement (pricing DeepSeek is
/// exactly what this file encourages) and would fail with a message describing
/// a regression that did not happen.
///
/// The partial case is the load-bearing one. A preset with no cache-write rate
/// is priced, and only that assertion distinguishes `any` from `all` — an
/// earlier version used two presets whose fields were all-nonzero and all-zero,
/// so it survived flipping the `||` chain to `&&`.
#[test]
fn is_configured_means_any_rate_set() {
    use yoagent::provider::ContextTier;

    assert!(
        !CostConfig::default().is_configured(),
        "all-zero rates set no rate"
    );

    let no_cache_write = CostConfig::new(5.0, 30.0).with_cache_read(0.5);
    assert!(
        no_cache_write.is_configured(),
        "a provider that charges nothing for cache writes is priced, not unknown"
    );

    let only_one_field = CostConfig::new(0.0, 0.0).with_cache_read(0.1);
    assert!(
        only_one_field.is_configured(),
        "any single rate is enough to count as priced"
    );

    assert!(
        !ContextTier::new(1, 0.0, 0.0).is_configured(),
        "a tier with no rates is not configured"
    );
    assert!(
        ContextTier::new(1, 0.0, 0.0)
            .with_cache_read(0.1)
            .is_configured(),
        "a single configured tier rate is enough"
    );
    assert!(
        ContextTier::new(1, 2.0, 0.0).is_configured(),
        "a tier with only an input rate is configured"
    );
    assert!(
        ContextTier::new(1, 0.0, 3.0).is_configured(),
        "a tier with only an output rate is configured"
    );

    for p in presets() {
        assert!(
            p.cost.is_configured(),
            "{} is in the price audit but reads as unpriced",
            p.constructor
        );
    }
}

/// A request above the tier boundary must cost the tier rate.
///
/// Built from a literal, not a preset, so it keeps testing the mechanism
/// whatever happens to the shipped presets' rates. The boundary is
/// compared against *prompt* tokens — `input + cache_read + cache_write` — so a
/// long reply to a short prompt stays on the base rate.
#[test]
fn cost_usd_applies_the_context_tier_by_prompt_size() {
    use yoagent::provider::{ContextTier, CostConfig};
    use yoagent::types::Usage;

    let cfg = CostConfig::new(5.0, 30.0)
        .with_cache_read(0.5)
        .with_context_tier(ContextTier::new(272_000, 10.0, 45.0).with_cache_read(1.0));

    let usage = |input: u64, output: u64| Usage {
        input,
        output,
        cache_read: 0,
        cache_write: 0,
        total_tokens: input + output,
    };

    // Below: base rates. 100k in, 1k out => 100k*$5/M + 1k*$30/M.
    let below = cfg.cost_usd(&usage(100_000, 1_000));
    assert!(
        (below - (0.5 + 0.03)).abs() < 1e-9,
        "below the boundary must use base rates, got {below}"
    );

    // Above: tier rates. 300k in, 1k out => 300k*$10/M + 1k*$45/M.
    let above = cfg.cost_usd(&usage(300_000, 1_000));
    assert!(
        (above - (3.0 + 0.045)).abs() < 1e-9,
        "above the boundary must use tier rates, got {above}"
    );

    // Exactly at the boundary is *below* — the field is `above_prompt_tokens`.
    let at = cfg.cost_usd(&usage(272_000, 0));
    assert!(
        (at - 1.36).abs() < 1e-9,
        "the boundary itself must stay on the base rate, got {at}"
    );

    // Cached tokens count toward prompt size: 272k cache reads and 1 fresh
    // token is a 272_001-token prompt, so the tier applies.
    let cached = cfg.cost_usd(&Usage {
        input: 1,
        output: 0,
        cache_read: 272_000,
        cache_write: 0,
        total_tokens: 272_001,
    });
    assert!(
        (cached - (272_000.0 + 10.0) / 1_000_000.0).abs() < 1e-9,
        "cache reads must count toward the boundary and bill at the tier's \
         cache rate, got {cached}"
    );

    // Output does not push a short prompt over the line.
    let long_reply = cfg.cost_usd(&usage(1_000, 400_000));
    assert!(
        (long_reply - (0.005 + 12.0)).abs() < 1e-9,
        "the tier keys on prompt size, not total, got {long_reply}"
    );
}

/// The `cache_write_at_input` allowance, offline: it accepts exactly the
/// band's input rate on an unlisted `cache_write`, and nothing else — so the
/// audit cannot pass vacuously by recording an allowance.
#[test]
fn cache_write_at_input_allowance_is_asserted_both_ways() {
    let preset = |allowance: bool| Preset {
        constructor: "prices.json p/m".into(),
        provider: "p".into(),
        model: "m".into(),
        vendor_page: "https://example.invalid".into(),
        cost: CostConfig::new(5.0, 30.0),
        absent_upstream: None,
        flat_rate_gap: None,
        cache_write_at_input: allowance,
        note: None,
    };
    let with = preset(true);
    let without = preset(false);

    // Positive control: without the allowance, a non-zero unlisted rate is
    // drift — the rule the allowance relaxes.
    assert!(check_absent(&without, "cache_write", 5.0, 5.0).is_some());
    assert!(check_absent(&without, "cache_write", 0.0, 5.0).is_none());
    // With it: the input rate passes, in the base band and in a tier.
    assert!(check_absent(&with, "cache_write", 5.0, 5.0).is_none());
    assert!(check_absent(&with, "tier0.cache_write", 10.0, 10.0).is_none());
    assert!(check_absent(&with, "context_over_200k.cache_write", 10.0, 10.0).is_none());
    // Near-misses: another rate (the base rate in a tier), or zero.
    assert!(check_absent(&with, "cache_write", 6.25, 5.0).is_some());
    assert!(check_absent(&with, "tier0.cache_write", 5.0, 10.0).is_some());
    assert!(check_absent(&with, "cache_write", 0.0, 5.0).is_some());
    // It covers cache_write only.
    assert!(check_absent(&with, "cache_read", 5.0, 5.0).is_some());
    // And goes stale the moment upstream lists the field.
    assert!(stale_allowance(&with, "cache_write").is_some());
    assert!(stale_allowance(&with, "tier0.cache_write").is_some());
    assert!(stale_allowance(&with, "cache_read").is_none());
    assert!(stale_allowance(&without, "cache_write").is_none());
}

/// models.dev lists no TypeSafe provider, so the decision-model price
/// (`typesafe/jev-1.13.0`, read by `DecisionModel::jev()` under the
/// `decision` feature) is covered by an explicit, dated `absent_upstream`
/// note: its fields are counted as accounted for and the note is printed —
/// not skipped. Should models.dev add the provider, the same entry is
/// compared field by field like any other.
#[test]
fn typesafe_decision_price_is_audited_as_explicitly_absent() {
    let db: serde_json::Value = serde_json::from_str(FIXTURE).unwrap();
    let typesafe = || -> Vec<Preset> {
        presets()
            .into_iter()
            .filter(|p| p.provider == "typesafe")
            .collect()
    };
    let all = typesafe();
    assert_eq!(all.len(), 1, "one TypeSafe entry expected");
    assert_eq!(all[0].model, "jev-1.13.0");
    assert_eq!(all[0].cost.input_per_million, 0.042);
    assert_eq!(all[0].cost.output_per_million, 0.0);
    assert!(
        all[0]
            .absent_upstream
            .as_deref()
            .is_some_and(|why| why.contains("2026-")),
        "the absence must be recorded with a date"
    );

    let o = audit(&db, &all);
    assert!(
        o.unexpectedly_missing.is_empty(),
        "{:?}",
        o.unexpectedly_missing
    );
    assert!(o.drift.is_empty(), "{:?}", o.drift);
    assert_eq!(o.compared, 0);
    assert_eq!(o.absent, fields(&all));
    assert!(
        o.notes
            .iter()
            .any(|n| n.starts_with("jev-1.13.0 absent upstream")),
        "{:?}",
        o.notes
    );

    // Positive control: without the note, the same entry fails the audit.
    let mut bare = typesafe();
    bare[0].absent_upstream = None;
    assert_eq!(audit(&db, &bare).unexpectedly_missing.len(), 1);
}
