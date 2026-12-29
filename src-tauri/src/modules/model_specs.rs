//! Gateway-side fallback for a model's context window / output limit.
//!
//! `/v1/models` only advertises `max_input_tokens` / `max_output_tokens` when the
//! local model record has a value (imported from upstream or typed by hand).
//! Most OpenAI-compatible upstreams never report those fields, so the gateway
//! fills the gap from an editable rule file keyed on the model name.
//!
//! Priority is always: local record (upstream pass-through or manual) → name
//! rule → field omitted. Nothing here is ever written back to `models.json`,
//! so editing the rule file takes effect without re-importing, and a later
//! upstream value still wins.
//!
//! Matching always runs on the BARE model name: the gateway's own namespace
//! prefix (`<platform_prefix>:<model>`) is stripped first, so a rule written
//! for `deepseek-v4` also covers `sensenova:deepseek-v4`.

use std::path::PathBuf;
use std::sync::Mutex;
use std::time::SystemTime;

use once_cell::sync::Lazy;
use serde::Deserialize;

use super::platform_manager;

const SPECS_FILE: &str = "model_specs.json";

/// Written to the data dir on first use. Edit it there; it is never overwritten
/// once it exists.
pub const DEFAULT_SPECS_JSON: &str = r#"{
  "_readme": "网关兜底规则：/v1/models 里本地记录没有上下文/输出上限时，按模型名匹配。match 为子串（不区分大小写），匹配前会先去掉网关自己加的 '平台前缀:' 命名空间，命中最长关键字的规则生效；数字请按上游实际规格核对。改完无需重启（受 /v1/models 60 秒缓存影响，最长 60 秒生效）。",
  "rules": [
    { "match": ["sensenova-6.8-flash-lite"], "max_input_tokens": 262144, "max_output_tokens": 65536 },
    { "match": ["sensenova-6.9-flash"], "max_input_tokens": 1048576, "max_output_tokens": 393216 },
    { "match": ["deepseek-flash"], "_note": "百炼 DeepSeek-V4-Flash：上下文 1M / 最大输出 393216；MiniMax 托管 DeepSeek-Flash 亦为最大 384K", "max_input_tokens": 1048576, "max_output_tokens": 393216 },
    { "match": ["deepseek-v4"], "_note": "百炼 DeepSeek-V4.1-Flash / V4-Flash：上下文 1M / 最大输出 393216（思考模式同值）", "max_input_tokens": 1048576, "max_output_tokens": 393216 },
    { "match": ["qwen4-max"], "_note": "千问平台：上下文 1M；非思考最大输出 131072，思考模式思考+回答合计 262144（默认开启思考）", "max_input_tokens": 1000000, "max_output_tokens": 262144 },
    { "match": ["qwen3.6"], "_note": "Qwen3.6-27B HF 模型卡：原生上下文 262144（YaRN 可扩至 1010000）；官方建议复杂任务 max_tokens 81920", "max_input_tokens": 262144, "max_output_tokens": 81920 },
    { "match": ["glm-5.3"], "_note": "Lithos GLM-5.3-Flash：上下文 1048576 / 最大输出 131072（始终思考，max_tokens 含思考）", "max_input_tokens": 1048576, "max_output_tokens": 131072 },
    { "match": ["glm-5.1", "glm-5"], "_note": "智谱 GLM-5.1 官方：上下文 200K / 最大输出 128K（FP8 为同一模型量化版）", "max_input_tokens": 204800, "max_output_tokens": 131072 },
    { "match": ["kimi-k3"], "_note": "Kimi 官方 K3 系列上下文 1048576；K3.2 Flash 最大输出 1048576（DMXAPI 引官方，默认 max_completion_tokens 131072）", "max_input_tokens": 1048576, "max_output_tokens": 1048576 },
    { "match": ["kimi-k2"], "_note": "Kimi 官方 K2 系列上下文 262144；最大输出官方未公布，不填", "max_input_tokens": 262144 },
    { "match": ["minimax-m3"], "_note": "MiniMax 官方矩阵：M3.1-Flash / M3 上下文 1M，最大输出 512K（默认 128K）", "max_input_tokens": 1000000, "max_output_tokens": 524288 },
    { "match": ["dots3-note"], "_note": "dots3-note-prev 官方 README：上下文 512K；最大输出未公布，不填", "max_input_tokens": 524288 },
    { "match": ["agnes-3.0-flash"], "_note": "Agnes 官方文档：Context window 512K / Maximum output 65,536（开源预览版另有 262144 说法）", "max_input_tokens": 524288, "max_output_tokens": 65536 }
  ]
}
"#;

#[derive(Debug, Clone, Deserialize)]
pub struct SpecRule {
    /// Substrings matched against the model name (case-insensitive).
    #[serde(rename = "match", default)]
    pub patterns: Vec<String>,
    #[serde(default)]
    pub max_input_tokens: Option<u64>,
    #[serde(default)]
    pub max_output_tokens: Option<u64>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct SpecFile {
    #[serde(default)]
    pub rules: Vec<SpecRule>,
}

struct Cached {
    path: PathBuf,
    mtime: Option<SystemTime>,
    rules: Vec<SpecRule>,
}

static CACHE: Lazy<Mutex<Option<Cached>>> = Lazy::new(|| Mutex::new(None));

/// Path of the editable rule file inside the app data dir.
pub fn specs_path() -> Result<PathBuf, String> {
    Ok(platform_manager::get_data_dir()?.join(SPECS_FILE))
}

/// Load the rules, re-reading the file only when its mtime changed.
pub fn load_rules() -> Vec<SpecRule> {
    let Ok(path) = specs_path() else { return Vec::new() };
    if !path.exists() {
        // First run: seed the editable file. A failure here is not fatal — the
        // gateway simply advertises no fallback values.
        let _ = std::fs::write(&path, DEFAULT_SPECS_JSON);
    }
    let mtime = std::fs::metadata(&path).and_then(|m| m.modified()).ok();

    let mut guard = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(cached) = guard.as_ref() {
        // Keyed on the path as well as the mtime: tests (and a data-dir change)
        // point at a different file, which may share the same mtime.
        if cached.path == path && mtime.is_some() && cached.mtime == mtime {
            return cached.rules.clone();
        }
    }
    let rules = std::fs::read_to_string(&path)
        .ok()
        .and_then(|content| serde_json::from_str::<SpecFile>(&content).ok())
        .map(|file| file.rules)
        .unwrap_or_default();
    *guard = Some(Cached { path, mtime, rules: rules.clone() });
    rules
}

/// Strip the gateway's own namespace prefix from a model id.
///
/// Public ids are `<platform_prefix>:<model_name>`, and a prefix can never
/// contain `:` (see `platform_manager::validate_path_prefix`), so everything
/// before the first colon is ours and must not take part in rule matching.
pub fn bare_model_name(model_id: &str) -> &str {
    match model_id.find(':') {
        Some(pos) => &model_id[pos + 1..],
        None => model_id,
    }
}

/// Fallback `(max_input_tokens, max_output_tokens)` for one model name.
pub fn lookup(model_name: &str) -> (Option<u64>, Option<u64>) {
    match_rules(&load_rules(), model_name)
}

/// The most specific (longest matching keyword) rule wins; ties keep file order.
pub fn match_rules(rules: &[SpecRule], model_name: &str) -> (Option<u64>, Option<u64>) {
    let name = bare_model_name(model_name).to_ascii_lowercase();
    let mut best: Option<(usize, &SpecRule)> = None;
    for rule in rules {
        for pattern in &rule.patterns {
            let pattern = pattern.trim().to_ascii_lowercase();
            if pattern.is_empty() || !name.contains(&pattern) {
                continue;
            }
            let better = match best {
                Some((len, _)) => pattern.len() > len,
                None => true,
            };
            if better {
                best = Some((pattern.len(), rule));
            }
        }
    }
    match best {
        Some((_, rule)) => (rule.max_input_tokens, rule.max_output_tokens),
        None => (None, None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rules() -> Vec<SpecRule> {
        serde_json::from_str::<SpecFile>(DEFAULT_SPECS_JSON).unwrap().rules
    }

    #[test]
    fn default_file_parses_and_has_rules() {
        let rules = rules();
        assert!(!rules.is_empty(), "default rule file must contain rules");
        assert!(rules.iter().any(|r| r.max_input_tokens.is_some()));
    }

    #[test]
    fn matches_by_substring_case_insensitively() {
        let (input, output) = match_rules(&rules(), "DeepSeek-V4.1-flash-1214-free");
        assert_eq!(input, Some(1048576));
        assert_eq!(output, Some(393216));
    }

    #[test]
    fn published_specs_are_used() {
        assert_eq!(match_rules(&rules(), "agnes-3.0-flash"), (Some(524288), Some(65536)));
        assert_eq!(match_rules(&rules(), "qwen4-max"), (Some(1000000), Some(262144)));
        assert_eq!(match_rules(&rules(), "qwen3.6-27b"), (Some(262144), Some(81920)));
        assert_eq!(match_rules(&rules(), "glm-5.1-fp8"), (Some(204800), Some(131072)));
        assert_eq!(match_rules(&rules(), "glm-5.3-flash"), (Some(1048576), Some(131072)));
        assert_eq!(match_rules(&rules(), "kimi-k3.2-flash"), (Some(1048576), Some(1048576)));
        assert_eq!(match_rules(&rules(), "minimax-m3.1-flash"), (Some(1000000), Some(524288)));
        assert_eq!(match_rules(&rules(), "dots3-note-prev"), (Some(524288), None));
        assert_eq!(match_rules(&rules(), "deepseek/deepseek-v4.1-flash-1214-free"), (Some(1048576), Some(393216)));
    }

    #[test]
    fn longest_keyword_wins() {
        let rules = vec![
            SpecRule { patterns: vec!["deepseek".into()], max_input_tokens: Some(1), max_output_tokens: Some(1) },
            SpecRule { patterns: vec!["deepseek-v4".into()], max_input_tokens: Some(2), max_output_tokens: Some(2) },
        ];
        assert_eq!(match_rules(&rules, "deepseek-v4-flash"), (Some(2), Some(2)));
    }

    #[test]
    fn unknown_model_yields_nothing() {
        assert_eq!(match_rules(&rules(), "note3:totally-unknown-model"), (None, None));
        assert_eq!(match_rules(&[], "anything"), (None, None));
    }

    #[test]
    fn image_model_has_no_context_rule() {
        // `agnes-image-2.5-flash` is an image-generation model: the upstream
        // documents no context window, so no rule may claim one for it.
        assert_eq!(match_rules(&rules(), "agnes-cn:agnes-image-2.5-flash"), (None, None));
    }

    #[test]
    fn gateway_namespace_prefix_is_stripped_before_matching() {
        assert_eq!(bare_model_name("sensenova:deepseek-v4-flash"), "deepseek-v4-flash");
        assert_eq!(bare_model_name("deepseek-v4-flash"), "deepseek-v4-flash");
        // Only the first colon is ours; a colon inside the model name stays.
        assert_eq!(bare_model_name("mozi:qwen:max"), "qwen:max");
        assert_eq!(match_rules(&rules(), "sensenova:deepseek-v4-flash"), (Some(1048576), Some(393216)));
        assert_eq!(match_rules(&rules(), "agnes:agnes-3.0-flash"), (Some(524288), Some(65536)));
    }

    #[test]
    fn empty_pattern_is_ignored() {
        let rules = vec![SpecRule { patterns: vec!["  ".into()], max_input_tokens: Some(9), max_output_tokens: None }];
        assert_eq!(match_rules(&rules, "any-model"), (None, None));
    }
}
