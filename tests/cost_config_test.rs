//! `CostConfig` arithmetic that does not depend on any price table:
//! `is_configured`, and the context tier chosen by prompt size.
//!
//! Built from literals, so these keep testing the mechanism whatever a
//! caller's table says.

use yoagent::provider::{ContextTier, CostConfig};
use yoagent::types::Usage;

/// `is_configured` means *any* rate is set. It decides whether a persisted
/// `cost` object is a real price or the pre-0.19 all-zero "unknown" encoding
/// (which deserializes to `ModelConfig::cost == None`), so `any` vs `all`
/// decides whether a partially-priced config survives a reload.
///
/// The partial case is the load-bearing one. A config with no cache-write
/// rate is priced, and only that assertion distinguishes `any` from `all`.
#[test]
fn is_configured_means_any_rate_set() {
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
}

/// A request above the tier boundary must cost the tier rate.
///
/// The boundary is compared against *prompt* tokens — `input + cache_read +
/// cache_write` — so a long reply to a short prompt stays on the base rate.
#[test]
fn cost_usd_applies_the_context_tier_by_prompt_size() {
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
