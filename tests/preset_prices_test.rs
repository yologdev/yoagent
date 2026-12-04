//! Every priced preset's full `CostConfig`, pinned.
//!
//! Written against the 0.19.0 literals *before* prices moved into
//! `src/provider/prices.json`, so a green run proves the data file reproduces
//! each preset exactly — every rate, every tier, bit for bit (`f64` equality,
//! not a tolerance). Change a price here only together with the data file and
//! the vendor page that justifies it.
//!
//! Each test first drops the user layer (a developer's `YOAGENT_PRICES`)
//! and opts in to the bundled snapshot (`prices::enable_bundled`), so presets
//! resolve against the snapshot alone.

use yoagent::provider::{ContextTier, CostConfig, ModelConfig};

fn pinned() -> Vec<(&'static str, ModelConfig, CostConfig)> {
    let flat = |i, o, r, w| CostConfig::new(i, o).with_cache_read(r).with_cache_write(w);
    let tiered_at = |above, base: CostConfig, i, o, r, w| {
        base.with_context_tier(
            ContextTier::new(above, i, o)
                .with_cache_read(r)
                .with_cache_write(w),
        )
    };
    let tiered = |base: CostConfig, i, o, r, w| tiered_at(272_000, base, i, o, r, w);
    let read_only = |i, o, r| CostConfig::new(i, o).with_cache_read(r);
    vec![
        (
            "claude_fable_5",
            ModelConfig::claude_fable_5(),
            flat(10.0, 50.0, 1.0, 12.5),
        ),
        (
            "claude_fable_5_1",
            ModelConfig::claude_fable_5_1(),
            flat(10.0, 50.0, 0.25, 12.5),
        ),
        (
            "claude_fable_5_2",
            ModelConfig::claude_fable_5_2(),
            flat(8.0, 40.0, 0.2, 10.0),
        ),
        (
            "claude_opus_5_5",
            ModelConfig::claude_opus_5_5(),
            flat(4.0, 20.0, 0.2, 5.0),
        ),
        (
            "claude_opus_5",
            ModelConfig::claude_opus_5(),
            flat(5.0, 25.0, 0.5, 6.25),
        ),
        (
            "claude_opus_4_8",
            ModelConfig::claude_opus_4_8(),
            flat(5.0, 25.0, 0.5, 6.25),
        ),
        (
            "claude_sonnet_5",
            ModelConfig::claude_sonnet_5(),
            flat(2.0, 10.0, 0.2, 2.5),
        ),
        (
            "claude_haiku_4_5",
            ModelConfig::claude_haiku_4_5(),
            flat(1.0, 5.0, 0.1, 1.25),
        ),
        (
            "gpt_5_5",
            ModelConfig::gpt_5_5(),
            tiered(flat(5.0, 30.0, 0.5, 5.0), 10.0, 45.0, 1.0, 10.0),
        ),
        (
            "gpt_6_astra",
            ModelConfig::gpt_6_astra(),
            tiered(flat(10.0, 50.0, 1.0, 12.5), 20.0, 75.0, 2.0, 25.0),
        ),
        (
            "gpt_6_sol",
            ModelConfig::gpt_6_sol(),
            tiered(flat(2.0, 10.0, 0.2, 2.5), 4.0, 15.0, 0.4, 5.0),
        ),
        (
            "gpt_6_luna",
            ModelConfig::gpt_6_luna(),
            tiered(flat(0.1, 0.5, 0.01, 0.125), 0.2, 0.75, 0.02, 0.25),
        ),
        (
            "meta(muse-spark-1.1)",
            ModelConfig::meta("muse-spark-1.1", "Muse Spark 1.1"),
            flat(1.25, 4.25, 0.15, 1.25),
        ),
        (
            "meta(muse-spark-1.2)",
            ModelConfig::meta("muse-spark-1.2", "Muse Spark 1.2"),
            flat(1.25, 4.25, 0.15, 1.25),
        ),
        (
            "claude_sonnet_5_5",
            ModelConfig::claude_sonnet_5_5(),
            flat(2.0, 10.0, 0.1, 2.5),
        ),
        (
            "claude_haiku_5_5",
            ModelConfig::claude_haiku_5_5(),
            tiered_at(100_000, flat(0.1, 0.5, 0.01, 0.125), 0.5, 2.5, 0.05, 0.625),
        ),
        (
            "gpt_6_1_sol",
            ModelConfig::gpt_6_1_sol(),
            tiered(flat(2.0, 10.0, 0.1, 2.5), 4.0, 15.0, 0.2, 5.0),
        ),
        (
            "gemini_4_argon",
            ModelConfig::gemini_4_argon(),
            read_only(4.0, 20.0, 0.2),
        ),
        (
            "gemini_4_carbon",
            ModelConfig::gemini_4_carbon(),
            read_only(4.0, 20.0, 0.2),
        ),
        (
            "gemini_4_neon",
            ModelConfig::gemini_4_neon(),
            read_only(3.0, 15.0, 0.15),
        ),
        (
            "gemini_4_hydrogen",
            ModelConfig::gemini_4_hydrogen(),
            read_only(1.5, 7.5, 0.075),
        ),
        (
            "gemini_3_8_flash",
            ModelConfig::gemini_3_8_flash(),
            read_only(1.5, 7.5, 0.15),
        ),
        (
            "grok_4_7",
            ModelConfig::grok_4_7(),
            read_only(2.0, 6.0, 0.5)
                .with_context_tier(ContextTier::new(200_000, 4.0, 12.0).with_cache_read(1.0)),
        ),
        (
            "mistral_large_4",
            ModelConfig::mistral_large_4(),
            read_only(0.7, 2.1, 0.07),
        ),
        ("glm_5_3", ModelConfig::glm_5_3(), read_only(1.4, 4.4, 0.26)),
        (
            "glm_5_3_flash",
            ModelConfig::glm_5_3_flash(),
            read_only(0.15, 0.5, 0.03),
        ),
        (
            "qwen_3_8_max",
            ModelConfig::qwen_3_8_max(),
            flat(2.0, 6.0, 0.25, 2.5),
        ),
        (
            "qwen_3_8_flash",
            ModelConfig::qwen_3_8_flash(),
            flat(0.15, 0.47, 0.016, 0.2),
        ),
        (
            "gpt_6_1_terra",
            ModelConfig::gpt_6_1_terra(),
            tiered(flat(1.0, 5.0, 0.05, 1.25), 2.0, 7.5, 0.1, 2.5),
        ),
        (
            "glm_5_3_flashx",
            ModelConfig::glm_5_3_flashx(),
            read_only(0.37, 1.25, 0.075),
        ),
        (
            "qwen_3_8_omni_flash",
            ModelConfig::qwen_3_8_omni_flash(),
            read_only(0.15, 0.47, 0.016),
        ),
        (
            "claude_sonnet_4_6",
            ModelConfig::claude_sonnet_4_6(),
            flat(3.0, 15.0, 0.3, 3.75),
        ),
        (
            "gemini_3_6_flash",
            ModelConfig::gemini_3_6_flash(),
            read_only(1.5, 7.5, 0.15),
        ),
        (
            "gemini_3_5_flash_lite",
            ModelConfig::gemini_3_5_flash_lite(),
            read_only(0.3, 2.5, 0.03),
        ),
        (
            "gemini_3_1_flash_lite",
            ModelConfig::gemini_3_1_flash_lite(),
            read_only(0.25, 1.5, 0.025),
        ),
        (
            "gemini_3_flash_preview",
            ModelConfig::gemini_3_flash_preview(),
            read_only(0.5, 3.0, 0.05),
        ),
        (
            "gemini_2_5_flash_lite",
            ModelConfig::gemini_2_5_flash_lite(),
            read_only(0.1, 0.4, 0.01),
        ),
        (
            "gemini_3_1_pro_preview",
            ModelConfig::gemini_3_1_pro_preview(),
            read_only(2.0, 12.0, 0.2)
                .with_context_tier(ContextTier::new(200_000, 4.0, 18.0).with_cache_read(0.4)),
        ),
        (
            "meta(muse-spark-1.3)",
            ModelConfig::meta("muse-spark-1.3", "Muse Spark 1.3"),
            flat(1.25, 4.25, 0.15, 1.25),
        ),
        (
            "meta(muse-wonder-1.0)",
            ModelConfig::meta("muse-wonder-1.0", "Muse Wonder 1.0"),
            flat(4.0, 20.0, 0.2, 4.0),
        ),
    ]
}

#[test]
fn every_preset_cost_config_is_pinned() {
    // List prices only: a developer's YOAGENT_PRICES must not change them.
    yoagent::provider::prices::global::clear_override();
    yoagent::provider::prices::enable_bundled();
    for (name, config, expected) in pinned() {
        assert_eq!(
            config.cost.as_ref(),
            Some(&expected),
            "{name}: the resolved CostConfig changed"
        );
    }
}

fn expected_max_tokens(name: &str) -> u32 {
    match name {
        "claude_fable_5" | "claude_fable_5_1" | "claude_fable_5_2" | "claude_opus_5_5"
        | "claude_opus_5" | "claude_opus_4_8" | "claude_sonnet_5" | "gpt_5_5" | "gpt_6_astra"
        | "gpt_6_sol" | "gpt_6_luna" => 64_000,
        "claude_haiku_4_5" => 32_000,
        "meta(muse-spark-1.1)"
        | "meta(muse-spark-1.2)"
        | "meta(muse-spark-1.3)"
        | "meta(muse-wonder-1.0)" => 131_072,
        "claude_sonnet_5_5" | "claude_sonnet_4_6" | "claude_haiku_5_5" | "gpt_6_1_sol"
        | "gpt_6_1_terra" | "grok_4_7" => 64_000,
        "gemini_4_argon"
        | "gemini_4_carbon"
        | "gemini_4_neon"
        | "gemini_4_hydrogen"
        | "gemini_3_8_flash"
        | "gemini_3_6_flash"
        | "gemini_3_5_flash_lite"
        | "gemini_3_1_flash_lite"
        | "gemini_3_flash_preview"
        | "gemini_2_5_flash_lite"
        | "gemini_3_1_pro_preview" => 65_536,
        "mistral_large_4" => 32_768,
        "glm_5_3" | "glm_5_3_flash" | "glm_5_3_flashx" => 128_000,
        "qwen_3_8_max" | "qwen_3_8_flash" | "qwen_3_8_omni_flash" => 131_072,
        _ => panic!("unrecognized pinned preset: {name}"),
    }
}

/// The context window sets the compaction budget: a wrong one means overflow
/// errors (too large) or needless compaction (too small).
fn expected_context_window(name: &str) -> u32 {
    match name {
        "claude_haiku_4_5" => 200_000,
        "gpt_5_5" => 1_000_000,
        "gpt_6_astra" | "gpt_6_sol" | "gpt_6_1_sol" | "gpt_6_1_terra" | "gpt_6_luna" => 1_050_000,
        "gemini_4_argon"
        | "gemini_4_carbon"
        | "gemini_4_neon"
        | "gemini_4_hydrogen"
        | "gemini_3_8_flash"
        | "gemini_3_6_flash"
        | "gemini_3_5_flash_lite"
        | "gemini_3_1_flash_lite"
        | "gemini_3_flash_preview"
        | "gemini_2_5_flash_lite"
        | "gemini_3_1_pro_preview"
        | "meta(muse-spark-1.1)"
        | "meta(muse-spark-1.2)"
        | "meta(muse-spark-1.3)"
        | "meta(muse-wonder-1.0)" => 1_048_576,
        "grok_4_7" => 500_000,
        "claude_fable_5"
        | "claude_fable_5_1"
        | "claude_fable_5_2"
        | "claude_opus_5_5"
        | "claude_opus_5"
        | "claude_opus_4_8"
        | "claude_sonnet_5"
        | "claude_sonnet_5_5"
        | "claude_sonnet_4_6"
        | "claude_haiku_5_5"
        | "mistral_large_4"
        | "glm_5_3"
        | "glm_5_3_flash"
        | "glm_5_3_flashx"
        | "qwen_3_8_max"
        | "qwen_3_8_flash"
        | "qwen_3_8_omni_flash" => 1_000_000,
        _ => panic!("unrecognized pinned preset: {name}"),
    }
}

#[test]
fn every_preset_context_window_is_pinned() {
    for (name, config, _) in pinned() {
        assert_eq!(
            config.context_window,
            expected_context_window(name),
            "{name}: the resolved context_window changed"
        );
    }
}

/// Models that always think are marked reasoning-capable, so a `ThinkingLevel`
/// reaches them without the "not marked reasoning-capable" warning.
#[test]
fn always_thinking_presets_are_marked_reasoning() {
    for config in [
        ModelConfig::gemini_4_argon(),
        ModelConfig::gemini_3_8_flash(),
        ModelConfig::gemini_3_6_flash(),
        ModelConfig::gemini_3_5_flash_lite(),
        ModelConfig::gemini_3_1_flash_lite(),
        ModelConfig::gemini_3_flash_preview(),
        ModelConfig::gemini_3_1_pro_preview(),
        ModelConfig::grok_4_7(),
        ModelConfig::glm_5_3(),
        ModelConfig::glm_5_3_flash(),
        ModelConfig::glm_5_3_flashx(),
        ModelConfig::gpt_6_1_sol(),
        ModelConfig::gpt_6_1_terra(),
    ] {
        assert!(config.reasoning, "{}", config.id);
    }
}

#[test]
fn every_preset_output_limit_is_pinned() {
    for (name, config, _) in pinned() {
        assert_eq!(
            config.max_tokens,
            expected_max_tokens(name),
            "{name}: the resolved max_tokens changed"
        );
    }
}

/// Positive control: the pin is exact, so a one-ULP change is caught.
#[test]
fn the_pin_detects_a_one_ulp_change() {
    yoagent::provider::prices::global::clear_override();
    yoagent::provider::prices::enable_bundled();
    let (_, config, expected) = pinned().remove(0);
    let mut nudged = config.cost.unwrap();
    nudged.input_per_million = f64::from_bits(nudged.input_per_million.to_bits() + 1);
    assert_ne!(nudged, expected);
    // A tiered preset, found by name so that a new row cannot move it.
    let tiered = || {
        let (_, config, _) = pinned()
            .into_iter()
            .find(|(name, ..)| *name == "gpt_5_5")
            .unwrap();
        config.cost.unwrap()
    };
    let mut detiered = tiered();
    detiered.context_tiers[0].cache_read_per_million = 0.5;
    assert_ne!(detiered, tiered());
}

/// `ModelConfig::presets()` lists exactly the presets pinned here (by
/// provider and id), so a preset added to one and not the other fails.
#[test]
fn presets_lists_every_pinned_preset() {
    let mut pinned: Vec<(String, String)> = pinned()
        .into_iter()
        .filter(|(name, _, _)| !name.starts_with("meta("))
        .map(|(_, config, _)| (config.provider, config.id))
        .collect();
    let mut listed: Vec<(String, String)> = ModelConfig::presets()
        .map(|config| (config.provider, config.id))
        .collect();
    pinned.sort();
    listed.sort();
    assert_eq!(listed, pinned);
}

/// Every Gemini 3+ text model on Google's models page (read 2026-11-09), and
/// Gemini 2.5 Flash-Lite (the one 2.5 text model Google does not deprecate), resolves
/// through `ModelConfig::preset` with the page's token limits — a
/// 1,048,576-token context and 65,536 output (Gemini 4 Argon's default cap;
/// its long decode is not used) for all of them — so a host need not keep its
/// own limits table.
#[test]
fn every_current_gemini_text_model_has_a_preset_with_its_limits() {
    for id in [
        "gemini-4-carbon",
        "gemini-4-neon",
        "gemini-4-hydrogen",
        "gemini-4-argon",
        "gemini-3.8-flash",
        "gemini-3.6-flash",
        "gemini-3.5-flash-lite",
        "gemini-3.1-flash-lite",
        "gemini-3.1-pro-preview",
        "gemini-3-flash-preview",
        "gemini-2.5-flash-lite",
    ] {
        let config = ModelConfig::preset("google", id).unwrap_or_else(|| panic!("{id}: no preset"));
        assert_eq!(config.id, id);
        assert_eq!(
            (config.context_window, config.max_tokens),
            (1_048_576, 65_536),
            "{id}: limits differ from Google's models page"
        );
        assert!(config.reasoning, "{id}: takes a thinking setting");
    }
}
