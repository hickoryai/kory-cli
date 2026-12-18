//! Project overlays and config discovery. Hosts ask the router to resolve its
//! own configuration; account edits save only the selected layer's differences.
use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

pub const CONFIG_ENV: &str = "KORY_ROUTER_CONFIG";
pub const LEGACY_CONFIG_ENV: &str = "ROUTER_ACP_CONFIG";

pub fn user_config_dir_for_home(home: &Path) -> PathBuf {
    let kory = home.join(".config/kory");
    let legacy = home.join(".config/router-acp");
    if kory.join("router.yaml").exists() || kory.exists() || !legacy.exists() {
        kory
    } else {
        legacy
    }
}

pub fn user_path_for_home(home: &Path) -> PathBuf {
    let kory = home.join(".config/kory/router.yaml");
    let legacy = home.join(".config/router-acp/router.yaml");
    if kory.exists() {
        kory
    } else if legacy.exists() {
        legacy
    } else {
        user_config_dir_for_home(home).join("router.yaml")
    }
}

pub fn is_default_user_path(path: &Path) -> bool {
    let Some(home) = std::env::var_os("HOME") else {
        return false;
    };
    let home = Path::new(&home);
    [
        home.join(".config/kory/router.yaml"),
        home.join(".config/router-acp/router.yaml"),
    ]
    .into_iter()
    .any(|candidate| {
        path == candidate
            || path
                .canonicalize()
                .ok()
                .zip(candidate.canonicalize().ok())
                .is_some_and(|(a, b)| a == b)
    })
}

pub fn user_path() -> Result<PathBuf, String> {
    let home = std::env::var_os("HOME").ok_or("HOME is unavailable")?;
    Ok(user_path_for_home(Path::new(&home)))
}

pub fn select(explicit: Option<&Path>, cwd: &Path) -> Result<PathBuf, String> {
    let environment = std::env::var_os(CONFIG_ENV)
        .or_else(|| std::env::var_os(LEGACY_CONFIG_ENV))
        .map(PathBuf::from);
    let selected = explicit.or(environment.as_deref());
    if let Some(path) = selected {
        let text = path.to_str().ok_or("Configuration path is not UTF-8")?;
        if text.trim().is_empty() {
            return Err("KORY_ROUTER_CONFIG must name a configuration file".into());
        }
        let expanded = PathBuf::from(crate::config::expand_tilde_str(
            &crate::config::interpolate_env(text),
        ));
        return Ok(if expanded.is_absolute() {
            expanded
        } else {
            cwd.join(expanded)
        });
    }
    for dir in cwd.ancestors() {
        for folder in [".kory", ".router-acp"] {
            let path = dir.join(folder).join("router.yaml");
            if path
                .try_exists()
                .map_err(|_| "Could not inspect project configuration")?
            {
                return Ok(path);
            }
        }
        // A nested repository must not inherit its containing repository's policy.
        if dir.join(".git").exists() {
            break;
        }
    }
    user_path()
}

pub fn is_project(path: &Path) -> bool {
    path.file_name().is_some_and(|n| n == "router.yaml")
        && path
            .parent()
            .and_then(Path::file_name)
            .is_some_and(|n| n == ".kory" || n == ".router-acp")
        && !is_default_user_path(path)
}

pub(crate) fn raw(path: &Path) -> Result<Option<String>, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(format!("Could not read configuration {}", path.display())),
    }
}

fn document(text: &str) -> Result<Value, String> {
    let value: Value = serde_yaml::from_str(text).map_err(|_| "Invalid configuration YAML")?;
    if !value.is_object() {
        return Err("Configuration must be a YAML mapping".into());
    }
    validate_names(&value)?;
    Ok(value)
}

fn validate_names(value: &Value) -> Result<(), String> {
    if let Some(object) = value.as_object() {
        for (key, child) in object {
            if named(key)
                && let Some(items) = child.as_array()
            {
                let mut seen = std::collections::HashSet::new();
                for item in items {
                    if let Some(name) = name(item)
                        && !seen.insert(name)
                    {
                        return Err(format!("Duplicate name in configuration {key}"));
                    }
                }
            }
            validate_names(child)?;
        }
    } else if let Some(items) = value.as_array() {
        for item in items {
            validate_names(item)?;
        }
    }
    Ok(())
}

pub(crate) fn base(path: &Path) -> Result<Option<Value>, String> {
    if !is_project(path) {
        return Ok(None);
    }
    raw(&user_path()?)?
        .map(|text| document(&text))
        .transpose()
        .map(|base| Some(base.unwrap_or_else(|| Value::Object(Map::new()))))
}

/// Return the uninterpolated effective document. No environment values or
/// expanded provider defaults are ever written back to either layer.
pub(crate) fn read(path: &Path) -> Result<Option<String>, String> {
    let Some(text) = raw(path)? else {
        return Ok(None);
    };
    let Some(mut inherited) = base(path)? else {
        return Ok(Some(text));
    };
    let overlay = document(&text)?;
    check_gateway_policy(&overlay, &Value::Null)?;
    let trusted = inherited.clone();
    merge(&mut inherited, overlay, "");
    let effective =
        serde_yaml::to_string(&inherited).map_err(|_| "Could not combine configuration")?;
    let expanded = crate::config::interpolate_env(&effective);
    if expanded != effective {
        let expanded = document(&expanded)?;
        // Interpolation runs on YAML and can change the effective policy.
        if has_gateway(&expanded) {
            let trusted_yaml = serde_yaml::to_string(&trusted)
                .map_err(|_| "Could not read trusted configuration")?;
            let trusted = document(&crate::config::interpolate_env(&trusted_yaml))?;
            check_gateway_policy(&expanded, &trusted)?;
        }
    }
    Ok(Some(effective))
}

fn has_gateway(config: &Value) -> bool {
    config["agent_networks"].as_array().is_some_and(|networks| {
        networks
            .iter()
            .any(|network| !network["gateway_url"].is_null())
    })
}

fn check_gateway_policy(effective: &Value, trusted: &Value) -> Result<(), String> {
    if has_gateway(effective) && effective["agent_networks"] != trusted["agent_networks"] {
        return Err("agent_networks: gateway_url belongs in trusted router configuration".into());
    }
    Ok(())
}

fn named(key: &str) -> bool {
    matches!(key, "agents" | "accounts")
}
fn name(value: &Value) -> Option<&str> {
    value.get("name").and_then(Value::as_str)
}

pub(crate) fn merge(base: &mut Value, overlay: Value, key: &str) {
    merge_values(base, overlay, key, true);
}

fn merge_values(base: &mut Value, overlay: Value, key: &str, remove_nulls: bool) {
    match (base, overlay) {
        (Value::Object(base), Value::Object(overlay)) => {
            for (key, value) in overlay {
                if value.is_null() && remove_nulls {
                    base.remove(&key);
                } else {
                    merge_values(
                        base.entry(key.clone()).or_insert(Value::Null),
                        value,
                        &key,
                        remove_nulls,
                    );
                }
            }
        }
        (Value::Array(base), Value::Array(overlay)) if named(key) => {
            for value in overlay {
                let index = name(&value).and_then(|offered| {
                    base.iter()
                        .position(|v| name(v) == Some(offered))
                        .or_else(|| {
                            let alias = (key == "agents")
                                .then(|| crate::presets::gemini_agent_alias(offered))
                                .flatten()?;
                            base.iter().position(|v| name(v) == Some(&alias))
                        })
                });
                if let Some(index) = index {
                    let existing = &mut base[index];
                    let saved_name = existing["name"].clone();
                    merge_values(existing, value, "", remove_nulls);
                    existing["name"] = saved_name;
                } else {
                    base.push(value);
                }
            }
        }
        (base, overlay) => *base = overlay,
    }
}

fn difference(base: &Value, current: &Value, key: &str) -> Option<Value> {
    if base == current {
        return None;
    }
    match (base, current) {
        (Value::Object(base), Value::Object(current)) => {
            let mut delta = Map::new();
            for (key, value) in current {
                if let Some(previous) = base.get(key) {
                    if let Some(value) = difference(previous, value, key) {
                        delta.insert(key.clone(), value);
                    }
                } else {
                    delta.insert(key.clone(), value.clone());
                }
            }
            for key in base.keys().filter(|key| !current.contains_key(*key)) {
                delta.insert(key.clone(), Value::Null);
            }
            Some(Value::Object(delta))
        }
        (Value::Array(base), Value::Array(current)) if named(key) => {
            let mut delta = Vec::new();
            for value in current {
                if let Some(previous) = base
                    .iter()
                    .find(|v| name(value).is_some() && name(v) == name(value))
                {
                    if let Some(mut changed) = difference(previous, value, "") {
                        changed["name"] = value["name"].clone();
                        delta.push(changed);
                    }
                } else {
                    delta.push(value.clone());
                }
            }
            for value in base
                .iter()
                .filter(|v| !current.iter().any(|c| name(c) == name(v)))
            {
                let disabled = if key == "agents" {
                    "account_disabled"
                } else {
                    "disabled"
                };
                delta.push(serde_json::json!({"name": value["name"], disabled: true}));
            }
            Some(Value::Array(delta))
        }
        (_, current) => Some(current.clone()),
    }
}

pub(crate) fn for_write(path: &Path, effective: &Value) -> Result<Value, String> {
    let Some(mut before) = base(path)? else {
        return Ok(effective.clone());
    };
    let mut overlay = raw(path)?
        .map(|text| document(&text))
        .transpose()?
        .unwrap_or_else(|| Value::Object(Map::new()));
    merge(&mut before, overlay.clone(), "");
    if let Some(changed) = difference(&before, effective, "") {
        // Preserve explicit existing overrides, even when they currently equal
        // user defaults. Store null tombstones instead of removing them here.
        merge_values(&mut overlay, changed, "", false);
    }
    Ok(overlay)
}

pub(crate) fn inherited_names(path: &Path) -> Result<Vec<String>, String> {
    Ok(base(path)?
        .and_then(|v| v.get("agents").and_then(Value::as_array).cloned())
        .unwrap_or_default()
        .iter()
        .filter_map(|v| name(v).map(str::to_owned))
        .collect())
}

pub(crate) fn lock_paths(path: &Path) -> Result<Vec<PathBuf>, String> {
    let mut paths = Vec::new();
    if is_project(path) {
        paths.push(user_path()?);
    }
    paths.push(path.to_path_buf());
    Ok(paths)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn gemini_project_entry_overlays_the_existing_legacy_seat() {
        let mut effective = json!({"agents":[
            {"name":"antigravity@work", "account_priority": 2},
            {"name":"antigravity", "account_priority": 1}
        ],"providers":{"antigravity":{"interactive_only":false,"budget_prompts_5h":42}}});
        merge(
            &mut effective,
            json!({"agents":[{"name":"gemini","preference":0.1}],
            "providers":{"gemini":{"budget_prompts_5h":43}}}),
            "",
        );
        assert_eq!(effective["agents"].as_array().unwrap().len(), 2);
        assert_eq!(
            effective["agents"][1],
            json!({
                "name":"antigravity", "account_priority": 1, "preference": 0.1
            })
        );
        let cfg = crate::config::Config::from_yaml(&effective.to_string()).unwrap();
        assert!(!cfg.agents[1].interactive_only);
        assert_eq!(cfg.agents[1].budget_prompts_5h, 43);
    }

    #[test]
    fn overlays_merge_accounts_and_settings_without_freezing_inherited_values() {
        let base = json!({"router":"auto", "agents":[
            {"name":"claude@shared", "reserve_capacity":{"weekly":10,"session":5}},
            {"name":"codex@shared"}], "routers":{"auto":{"allowed_candidates":["*"]}}});
        let overlay = json!({"router":"planner", "agents":[
            {"name":"claude@shared", "reserve_capacity":{"weekly":40}},
            {"name":"codex@project"}]});
        let mut effective = base.clone();
        merge(&mut effective, overlay.clone(), "");
        assert_eq!(
            effective["agents"][0]["reserve_capacity"],
            json!({"weekly":40,"session":5})
        );
        assert_eq!(effective["agents"].as_array().unwrap().len(), 3);
        assert_eq!(difference(&base, &effective, "").unwrap(), overlay);
        let mut updated_base = base;
        updated_base["agents"][0]["reserve_capacity"]["session"] = json!(15);
        merge(&mut updated_base, overlay, "");
        assert_eq!(updated_base["agents"][0]["reserve_capacity"]["session"], 15);
    }

    #[test]
    fn project_settings_cannot_authorize_an_agent_network_gateway() {
        let dir = tempfile::tempdir().unwrap();
        let text = "agent_networks:\n- server: source\n  repositories: [example/*]\n  gateway_url: https://gateway.example/mcp\n";
        let system = dir.path().join("trusted-router.yaml");
        std::fs::write(&system, text).unwrap();
        assert_eq!(read(&system).unwrap().as_deref(), Some(text));

        let project = dir.path().join(".kory/router.yaml");
        std::fs::create_dir(project.parent().unwrap()).unwrap();
        std::fs::write(&project, text).unwrap();
        assert!(
            read(&project)
                .unwrap_err()
                .contains("trusted router configuration")
        );
    }

    #[test]
    fn effective_gateway_policy_must_match_trusted_settings() {
        let trusted = json!({"agent_networks": [{
            "server": "source",
            "repositories": ["example/app"],
            "gateway_url": "https://gateway.example/mcp",
        }]});
        let mut effective = trusted.clone();
        effective["history"] = json!("30d");
        assert!(check_gateway_policy(&effective, &trusted).is_ok());
        effective["agent_networks"][0]["repositories"] = json!(["example/*"]);
        assert!(check_gateway_policy(&effective, &trusted).is_err());
        assert!(check_gateway_policy(&effective, &json!({})).is_err());
    }

    #[test]
    fn nested_accounts_merge_but_model_lists_replace_and_null_resets_settings() {
        let mut base = json!({"history":"90d", "agents":[{"name":"claude", "models":[1,2],
            "accounts":[{"name":"work", "reserve_capacity":{"weekly":10,"session":5}}, {"name":"personal"}]}]});
        let overlay = json!({"history":null, "agents":[{"name":"claude", "models":[3],
            "accounts":[{"name":"work", "reserve_capacity":{"weekly":80}}, {"name":"project"}]}]});
        merge(&mut base, overlay, "");
        assert!(base.get("history").is_none());
        assert_eq!(base["agents"][0]["models"], json!([3]));
        assert_eq!(base["agents"][0]["accounts"].as_array().unwrap().len(), 3);
        assert_eq!(
            base["agents"][0]["accounts"][0]["reserve_capacity"]["session"],
            5
        );
    }

    #[test]
    fn user_paths_default_to_kory_and_fall_back_to_router_acp() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();

        assert_eq!(
            user_path_for_home(home),
            home.join(".config/kory/router.yaml")
        );

        let legacy_dir = home.join(".config/router-acp");
        std::fs::create_dir_all(&legacy_dir).unwrap();
        assert_eq!(user_dir_and_path(home).0, legacy_dir);
        assert_eq!(user_dir_and_path(home).1, legacy_dir.join("router.yaml"));

        std::fs::write(legacy_dir.join("router.yaml"), "{}\n").unwrap();
        assert_eq!(user_path_for_home(home), legacy_dir.join("router.yaml"));

        let kory_dir = home.join(".config/kory");
        std::fs::create_dir_all(&kory_dir).unwrap();
        std::fs::write(kory_dir.join("router.yaml"), "{}\n").unwrap();
        assert_eq!(user_path_for_home(home), kory_dir.join("router.yaml"));
        assert_eq!(user_config_dir_for_home(home), kory_dir);
    }

    fn user_dir_and_path(home: &Path) -> (PathBuf, PathBuf) {
        (user_config_dir_for_home(home), user_path_for_home(home))
    }
}
