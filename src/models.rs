use crate::acp::protocol::SessionNewResult;
use crate::config::{CUSTOM_API_ID, models_cache_path, now_ms};
use crate::fs_util::write_private_file_atomic;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::HashMap;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscoveredModel {
    pub id: String,
    pub name: String,
    pub efforts: Vec<String>,
    pub default_effort: Option<String>,
    pub context_window: u64,
    pub max_tokens: u64,
    pub reasoning: bool,
    pub supports_images: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelsCache {
    pub schema_version: u32,
    pub discovered_at_ms: u64,
    pub agy_version: Option<String>,
    pub tier_name: Option<String>,
    pub models: Vec<DiscoveredModel>,
}

impl ModelsCache {
    pub fn load() -> Option<Self> {
        let raw = std::fs::read_to_string(models_cache_path()).ok()?;
        let parsed: Self = serde_json::from_str(&raw).ok()?;
        if parsed.schema_version != 1 {
            return None;
        }
        Some(parsed)
    }

    pub fn save(&self) -> Result<()> {
        let body = serde_json::to_string_pretty(self)?;
        write_private_file_atomic(&models_cache_path(), body.as_bytes())?;
        Ok(())
    }
}

pub fn default_fallback_models() -> Vec<DiscoveredModel> {
    vec![
        DiscoveredModel {
            id: "gemini-4-neon".into(),
            name: "Gemini Neon".into(),
            efforts: vec!["low".into(), "medium".into(), "high".into(), "xhigh".into()],
            default_effort: Some("high".into()),
            context_window: 1_048_576,
            max_tokens: 65_536,
            reasoning: true,
            supports_images: true,
        },
        DiscoveredModel {
            id: "gemini-4-carbon".into(),
            name: "Gemini Carbon".into(),
            efforts: vec!["low".into(), "medium".into(), "high".into()],
            default_effort: Some("high".into()),
            context_window: 1_048_576,
            max_tokens: 65_536,
            reasoning: true,
            supports_images: true,
        },
        DiscoveredModel {
            id: "gemini-helium".into(),
            name: "Gemini Helium".into(),
            efforts: vec!["low".into(), "medium".into(), "high".into(), "xhigh".into()],
            default_effort: Some("high".into()),
            context_window: 1_048_576,
            max_tokens: 65_536,
            reasoning: true,
            supports_images: true,
        },
        DiscoveredModel {
            id: "gemini-4-hydrogen".into(),
            name: "Gemini Hydrogen".into(),
            efforts: vec!["low".into(), "medium".into(), "high".into(), "xhigh".into()],
            default_effort: Some("high".into()),
            context_window: 1_048_576,
            max_tokens: 65_536,
            reasoning: true,
            supports_images: true,
        },
    ]
}

pub fn infer_context_and_max_tokens(model_id: &str) -> (u64, u64) {
    let lower = model_id.to_ascii_lowercase();
    if lower.starts_with("claude-") {
        (1_000_000, 128_000)
    } else if lower.starts_with("gemini-") {
        (1_048_576, 65_536)
    } else {
        (200_000, 65_536)
    }
}

/// Build a `ModelsCache` from a live `session/new` probe response.
pub fn build_models_cache(session: &SessionNewResult, agy_version: Option<String>) -> ModelsCache {
    let effort_order = ["none", "minimal", "low", "medium", "high", "xhigh", "max"];

    let mut efforts_by_base: HashMap<String, Vec<String>> = HashMap::new();
    let mut current_default_by_base: HashMap<String, String> = HashMap::new();

    if let Some(models_info) = &session.models {
        if let Some(current_id) = &models_info.current_model_id {
            for eff in effort_order {
                let suffix = format!("-{eff}");
                if let Some(base) = current_id.strip_suffix(&suffix) {
                    current_default_by_base.insert(base.to_string(), eff.to_string());
                    break;
                }
            }
        }
        for m in &models_info.available_models {
            for eff in effort_order {
                let suffix = format!("-{eff}");
                if let Some(base) = m.model_id.strip_suffix(&suffix) {
                    let entry = efforts_by_base.entry(base.to_string()).or_default();
                    if !entry.iter().any(|e| e == eff) {
                        entry.push(eff.to_string());
                    }
                    break;
                }
            }
        }
    }

    // If `thought_level` configOption reports a current value or options, capture them too.
    let active_model_base = session
        .config_options
        .iter()
        .find(|c| c.id == "model")
        .and_then(|c| c.current_value.clone());
    let thought_cfg_opt = session
        .config_options
        .iter()
        .find(|c| c.id == "thought_level");
    let active_thought = thought_cfg_opt.and_then(|c| c.current_value.clone());
    let fallback_thought_efforts: Vec<String> = thought_cfg_opt
        .map(|c| {
            let mut vals: Vec<String> = c
                .options
                .iter()
                .map(|o| o.value.trim().to_ascii_lowercase())
                .filter(|v| !v.is_empty())
                .collect();
            vals.sort_by_key(|e| {
                effort_order
                    .iter()
                    .position(|k| k == e)
                    .unwrap_or(usize::MAX)
            });
            vals.dedup();
            vals
        })
        .unwrap_or_default();
    if let (Some(base), Some(thought)) = (active_model_base, active_thought) {
        current_default_by_base.entry(base).or_insert(thought);
    }

    for list in efforts_by_base.values_mut() {
        list.sort_by_key(|e| {
            effort_order
                .iter()
                .position(|k| k == e)
                .unwrap_or(usize::MAX)
        });
    }

    let mut discovered = Vec::new();

    if let Some(model_cfg) = session.config_options.iter().find(|c| c.id == "model") {
        for opt in &model_cfg.options {
            let (ctx_win, max_tok) = infer_context_and_max_tokens(&opt.value);
            let mut efforts = efforts_by_base.remove(&opt.value).unwrap_or_default();
            if efforts.is_empty() && !fallback_thought_efforts.is_empty() {
                efforts = fallback_thought_efforts.clone();
            }
            let default_effort = current_default_by_base
                .remove(&opt.value)
                .filter(|eff| efforts.iter().any(|e| e == eff))
                .or_else(|| {
                    if efforts.iter().any(|e| e == "high") {
                        Some("high".to_string())
                    } else if efforts.iter().any(|e| e == "medium") {
                        Some("medium".to_string())
                    } else {
                        efforts.last().cloned()
                    }
                });
            discovered.push(DiscoveredModel {
                id: opt.value.clone(),
                name: opt.name.clone(),
                efforts,
                default_effort,
                context_window: ctx_win,
                max_tokens: max_tok,
                reasoning: true,
                supports_images: true,
            });
        }
    } else if let Some(models_info) = &session.models {
        for m in &models_info.available_models {
            let (ctx_win, max_tok) = infer_context_and_max_tokens(&m.model_id);
            let efforts = fallback_thought_efforts.clone();
            let default_effort = if efforts.iter().any(|e| e == "high") {
                Some("high".to_string())
            } else if efforts.iter().any(|e| e == "medium") {
                Some("medium".to_string())
            } else {
                efforts.last().cloned()
            };
            discovered.push(DiscoveredModel {
                id: m.model_id.clone(),
                name: m.name.clone(),
                efforts,
                default_effort,
                context_window: ctx_win,
                max_tokens: max_tok,
                reasoning: true,
                supports_images: true,
            });
        }
    }

    let tier_name = session
        .meta
        .as_ref()
        .and_then(|m| m.pointer("/antigravity/tier/name"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());

    ModelsCache {
        schema_version: 1,
        discovered_at_ms: now_ms(),
        agy_version,
        tier_name,
        models: discovered,
    }
}

/// Resolve an OMP thinking level (`off`, `minimal`, `low`, `medium`, `high`, `xhigh`, `max`,
/// `auto`, `persistent`, or `None`) onto a valid Antigravity `thought_level` for `model_id`.
pub fn resolve_effort(
    models: &[DiscoveredModel],
    model_id: &str,
    requested: Option<&str>,
    disable_reasoning: bool,
) -> Option<String> {
    const STANDARD_EFFORTS: &[&str] = &["low", "medium", "high", "xhigh"];

    let model = models.iter().find(|m| m.id == model_id);
    let model_efforts: Vec<&str> = model
        .map(|m| m.efforts.iter().map(String::as_str).collect())
        .unwrap_or_default();
    let supported: &[&str] = if model_efforts.is_empty() {
        STANDARD_EFFORTS
    } else {
        &model_efforts
    };

    if disable_reasoning {
        return Some(supported[0].to_string());
    }

    let req = match requested {
        Some(r) if !r.trim().is_empty() => r.trim().to_ascii_lowercase(),
        _ => {
            return model
                .and_then(|m| m.default_effort.clone())
                .or_else(|| {
                    if model_efforts.is_empty() {
                        None
                    } else {
                        supported.last().map(|s| (*s).to_string())
                    }
                });
        }
    };

    if let Some(exact) = supported.iter().find(|e| **e == req) {
        return Some((*exact).to_string());
    }

    match req.as_str() {
        "off" | "none" | "minimal" => Some(supported[0].to_string()),
        "auto" | "persistent" => model
            .and_then(|m| m.default_effort.clone())
            .or_else(|| supported.iter().find(|e| **e == "high").map(|s| (*s).to_string()))
            .or_else(|| supported.last().map(|s| (*s).to_string())),
        "xhigh" | "max" => supported
            .iter()
            .find(|e| **e == "xhigh")
            .or_else(|| supported.iter().find(|e| **e == "high"))
            .or_else(|| supported.last())
            .map(|s| (*s).to_string()),
        _ => supported
            .iter()
            .find(|e| **e == "high")
            .or_else(|| supported.last())
            .map(|s| (*s).to_string()),
    }
}

/// Convert a `DiscoveredModel` into the JSON object shape expected by OMP's `pi.registerProvider`.
pub fn to_omp_model_json(m: &DiscoveredModel) -> serde_json::Value {
    let mut obj = json!({
        "id": m.id,
        "name": format!("{} (Antigravity ACP)", m.name),
        "api": CUSTOM_API_ID,
        "reasoning": m.reasoning,
        "promptCache": true,
        "input": if m.supports_images { json!(["text", "image"]) } else { json!(["text"]) },
        "cost": {
            "input": 0,
            "output": 0,
            "cacheRead": 0,
            "cacheWrite": 0
        },
        "contextWindow": m.context_window,
        "maxTokens": m.max_tokens
    });
    if !m.efforts.is_empty() {
        obj["thinking"] = json!({
            "mode": "effort",
            "efforts": m.efforts
        });
    }
    obj
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::acp::protocol::{AvailableModel, ConfigOption, ConfigSelectOption, ModelsInfo};

    #[test]
    fn build_models_cache_uses_current_and_prefers_high_default() {
        let session = SessionNewResult {
            session_id: "s1".into(),
            models: Some(ModelsInfo {
                current_model_id: Some("gemini-4-neon-high".into()),
                available_models: vec![
                    AvailableModel {
                        model_id: "claude-opus-5-5-low".into(),
                        name: "Claude Opus (Low)".into(),
                    },
                    AvailableModel {
                        model_id: "claude-opus-5-5-high".into(),
                        name: "Claude Opus (High)".into(),
                    },
                    AvailableModel {
                        model_id: "gemini-4-neon-low".into(),
                        name: "Neon (Low)".into(),
                    },
                    AvailableModel {
                        model_id: "gemini-4-neon-high".into(),
                        name: "Neon (High)".into(),
                    },
                ],
            }),
            modes: None,
            config_options: vec![ConfigOption {
                id: "model".into(),
                name: "Model".into(),
                category: Some("model".into()),
                kind: Some("select".into()),
                current_value: Some("gemini-4-neon".into()),
                options: vec![
                    ConfigSelectOption {
                        value: "gemini-4-neon".into(),
                        name: "Gemini 4 Neon".into(),
                        description: None,
                    },
                    ConfigSelectOption {
                        value: "claude-opus-5-5".into(),
                        name: "Claude Opus 5.5".into(),
                        description: None,
                    },
                ],
            }],
            meta: None,
        };

        let cache = build_models_cache(&session, Some("1.5.32".into()));
        let neon = cache.models.iter().find(|m| m.id == "gemini-4-neon").unwrap();
        let opus = cache.models.iter().find(|m| m.id == "claude-opus-5-5").unwrap();
        assert_eq!(neon.default_effort.as_deref(), Some("high"));
        assert_eq!(opus.default_effort.as_deref(), Some("high"));
        assert_eq!(neon.efforts, vec!["low", "high"]);
    }

    #[test]
    fn resolve_effort_clamps_omp_levels() {
        let models = default_fallback_models();
        assert_eq!(
            resolve_effort(&models, "gemini-4-neon", Some("off"), false).as_deref(),
            Some("low")
        );
        assert_eq!(
            resolve_effort(&models, "gemini-4-carbon", Some("max"), false).as_deref(),
            Some("high")
        );
        assert_eq!(
            resolve_effort(&models, "gemini-4-neon", Some("max"), false).as_deref(),
            Some("xhigh")
        );
        assert_eq!(
            resolve_effort(&models, "gemini-4-neon", Some("auto"), false).as_deref(),
            Some("high")
        );
        assert_eq!(
            resolve_effort(&models, "gemini-4-neon", Some("high"), true).as_deref(),
            Some("low")
        );
    }

    #[test]
    fn build_models_cache_uses_thought_level_options_as_fallback_efforts() {
        let session = SessionNewResult {
            session_id: "s2".into(),
            models: None,
            modes: None,
            config_options: vec![
                ConfigOption {
                    id: "model".into(),
                    name: "Model".into(),
                    category: Some("model".into()),
                    kind: Some("select".into()),
                    current_value: Some("gemini-5-next".into()),
                    options: vec![ConfigSelectOption {
                        value: "gemini-5-next".into(),
                        name: "Gemini 5 Next".into(),
                        description: None,
                    }],
                },
                ConfigOption {
                    id: "thought_level".into(),
                    name: "Thought Level".into(),
                    category: Some("thought_level".into()),
                    kind: Some("select".into()),
                    current_value: Some("medium".into()),
                    options: vec![
                        ConfigSelectOption {
                            value: "high".into(),
                            name: "High".into(),
                            description: None,
                        },
                        ConfigSelectOption {
                            value: "low".into(),
                            name: "Low".into(),
                            description: None,
                        },
                        ConfigSelectOption {
                            value: "medium".into(),
                            name: "Medium".into(),
                            description: None,
                        },
                    ],
                },
            ],
            meta: None,
        };

        let cache = build_models_cache(&session, Some("1.6.0".into()));
        let model = cache.models.iter().find(|m| m.id == "gemini-5-next").unwrap();
        assert_eq!(model.efforts, vec!["low", "medium", "high"]);
        assert_eq!(model.default_effort.as_deref(), Some("medium"));
    }

    #[test]
    fn resolve_effort_validates_standard_levels_for_uncached_model() {
        let models = default_fallback_models();
        assert_eq!(
            resolve_effort(&models, "brand-new-model", Some("medium"), false).as_deref(),
            Some("medium")
        );
        assert_eq!(
            resolve_effort(&models, "brand-new-model", Some("max"), false).as_deref(),
            Some("xhigh")
        );
        assert_eq!(
            resolve_effort(&models, "brand-new-model", Some("off"), false).as_deref(),
            Some("low")
        );
        assert_eq!(
            resolve_effort(&models, "brand-new-model", None, false),
            None
        );
        assert_eq!(
            resolve_effort(&models, "brand-new-model", None, true).as_deref(),
            Some("low")
        );
    }
}
