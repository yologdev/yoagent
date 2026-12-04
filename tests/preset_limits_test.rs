//! Every named preset's limits, pinned: its context window and `max_tokens`.
//!
//! The context window sets the compaction budget and `max_tokens` caps every
//! answer, so a preset whose limits move must fail here. (This file pinned
//! each preset's `CostConfig` too, until yoagent stopped bundling prices.)
//! Limits do not depend on any price table: nothing is installed here.

use yoagent::provider::ModelConfig;

fn pinned() -> Vec<(&'static str, ModelConfig)> {
    vec![
        ("claude_fable_5", ModelConfig::claude_fable_5()),
        ("claude_fable_5_1", ModelConfig::claude_fable_5_1()),
        ("claude_fable_5_2", ModelConfig::claude_fable_5_2()),
        ("claude_opus_5_5", ModelConfig::claude_opus_5_5()),
        ("claude_opus_5", ModelConfig::claude_opus_5()),
        ("claude_opus_4_8", ModelConfig::claude_opus_4_8()),
        ("claude_sonnet_5", ModelConfig::claude_sonnet_5()),
        ("claude_haiku_4_5", ModelConfig::claude_haiku_4_5()),
        ("gpt_5_5", ModelConfig::gpt_5_5()),
        ("gpt_6_astra", ModelConfig::gpt_6_astra()),
        ("gpt_6_sol", ModelConfig::gpt_6_sol()),
        ("gpt_6_luna", ModelConfig::gpt_6_luna()),
        (
            "meta(muse-spark-1.1)",
            ModelConfig::meta("muse-spark-1.1", "Muse Spark 1.1"),
        ),
        (
            "meta(muse-spark-1.2)",
            ModelConfig::meta("muse-spark-1.2", "Muse Spark 1.2"),
        ),
        ("claude_sonnet_5_5", ModelConfig::claude_sonnet_5_5()),
        ("claude_haiku_5_5", ModelConfig::claude_haiku_5_5()),
        ("gpt_6_1_sol", ModelConfig::gpt_6_1_sol()),
        ("gemini_4_argon", ModelConfig::gemini_4_argon()),
        ("gemini_4_carbon", ModelConfig::gemini_4_carbon()),
        ("gemini_4_neon", ModelConfig::gemini_4_neon()),
        ("gemini_4_hydrogen", ModelConfig::gemini_4_hydrogen()),
        ("gemini_3_8_flash", ModelConfig::gemini_3_8_flash()),
        ("grok_4_7", ModelConfig::grok_4_7()),
        ("mistral_large_4", ModelConfig::mistral_large_4()),
        ("glm_5_3", ModelConfig::glm_5_3()),
        ("glm_5_3_flash", ModelConfig::glm_5_3_flash()),
        ("qwen_3_8_max", ModelConfig::qwen_3_8_max()),
        ("qwen_3_8_flash", ModelConfig::qwen_3_8_flash()),
        ("gpt_6_1_terra", ModelConfig::gpt_6_1_terra()),
        ("glm_5_3_flashx", ModelConfig::glm_5_3_flashx()),
        ("qwen_3_8_omni_flash", ModelConfig::qwen_3_8_omni_flash()),
        ("claude_sonnet_4_6", ModelConfig::claude_sonnet_4_6()),
        ("gemini_3_6_flash", ModelConfig::gemini_3_6_flash()),
        (
            "gemini_3_5_flash_lite",
            ModelConfig::gemini_3_5_flash_lite(),
        ),
        (
            "gemini_3_1_flash_lite",
            ModelConfig::gemini_3_1_flash_lite(),
        ),
        (
            "gemini_3_flash_preview",
            ModelConfig::gemini_3_flash_preview(),
        ),
        (
            "gemini_2_5_flash_lite",
            ModelConfig::gemini_2_5_flash_lite(),
        ),
        (
            "gemini_3_1_pro_preview",
            ModelConfig::gemini_3_1_pro_preview(),
        ),
        (
            "meta(muse-spark-1.3)",
            ModelConfig::meta("muse-spark-1.3", "Muse Spark 1.3"),
        ),
        (
            "meta(muse-wonder-1.0)",
            ModelConfig::meta("muse-wonder-1.0", "Muse Wonder 1.0"),
        ),
    ]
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
    for (name, config) in pinned() {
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
    for (name, config) in pinned() {
        assert_eq!(
            config.max_tokens,
            expected_max_tokens(name),
            "{name}: the resolved max_tokens changed"
        );
    }
}

/// Limits are not prices: with no table installed, every pinned preset is
/// unpriced and still has its limits.
#[test]
fn pinned_presets_are_unpriced_without_a_table() {
    yoagent::provider::prices::global::clear_override();
    assert!(!yoagent::provider::prices::global::pricing_enabled());
    for (name, config) in pinned() {
        assert!(config.cost.is_none(), "{name} is priced");
        assert!(config.context_window >= config.max_tokens, "{name}");
    }
}

/// `ModelConfig::presets()` lists exactly the presets pinned here (by
/// provider and id), so a preset added to one and not the other fails.
#[test]
fn presets_lists_every_pinned_preset() {
    let mut pinned: Vec<(String, String)> = pinned()
        .into_iter()
        .filter(|(name, _)| !name.starts_with("meta("))
        .map(|(_, config)| (config.provider, config.id))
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
