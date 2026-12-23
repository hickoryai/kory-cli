//! Defaults name a model, never a version: each shipped name must resolve to its family's
//! current version, and an explicit version pin must still hold.

use kory_router::candidate::{CandidateId, glob_match};
use kory_router::config::Config;

const NIGHTLY_RECIPE: &str =
    include_str!("../../../workflow_recipes/kory_source_nightly/recipe.yaml");
const EXAMPLES: [(&str, &str); 2] = [
    (
        "router-full.yaml",
        include_str!("../examples/router-full.yaml"),
    ),
    (
        "router-preferred.yaml",
        include_str!("../examples/router-preferred.yaml"),
    ),
];

fn recipe_default(key: &str) -> String {
    let recipe: serde_yaml::Value = serde_yaml::from_str(NIGHTLY_RECIPE).unwrap();
    recipe["parameters"]
        .as_sequence()
        .unwrap()
        .iter()
        .find(|parameter| parameter["key"] == key)
        .and_then(|parameter| parameter["default"].as_str())
        .unwrap()
        .to_string()
}

#[test]
fn nightly_recipe_models_resolve_to_the_seats_current_version() {
    for (key, family) in [("reviewer_model", "grok"), ("judge_model", "opus")] {
        let reference = recipe_default(key);
        let (seat, name) = reference.split_once('/').unwrap();
        assert_eq!(name, family, "{key} names a model");

        let config = Config::from_yaml(&format!("agents:\n- name: {seat}\n")).unwrap();
        let resolved = config.resolve_reference(&reference);
        assert_eq!(resolved.len(), 1, "{key}: {resolved:?}");
        assert_eq!(resolved[0].agent, seat);
        assert!(config.auto_eligible(&resolved[0]), "{key}: {resolved:?}");
    }
}

#[test]
fn example_terra_selectors_choose_only_the_current_terra() {
    let config =
        Config::from_yaml("agents:\n- name: claude\n- name: codex\n- name: grok\n").unwrap();
    let terra = config.resolve_reference("codex/terra");
    assert_eq!(terra.len(), 1);
    for (name, yaml) in EXAMPLES {
        let example = Config::from_yaml(yaml).unwrap();
        let selector = example.skill_routing[0].candidates.last().unwrap();
        let selected: Vec<CandidateId> = config
            .agents
            .iter()
            .flat_map(|agent| {
                agent
                    .models
                    .iter()
                    .map(|model| CandidateId::new(&agent.name, &model.id))
            })
            .filter(|id| config.auto_eligible(id) && glob_match(selector, &id.to_string()))
            .collect();
        assert_eq!(selected, terra, "{name}: {selector}");
    }
}

#[test]
fn an_explicit_version_still_holds() {
    let older = CandidateId::new("codex", "gpt-6.1-sol");
    let unpinned = Config::from_yaml("agents:\n- name: codex\n").unwrap();
    assert_ne!(unpinned.resolve_reference("codex/sol"), vec![older.clone()]);
    assert_eq!(
        unpinned.resolve_reference("codex/gpt-6.1-sol"),
        vec![older.clone()]
    );

    let pinned =
        Config::from_yaml("pinned_versions:\n  codex/sol: gpt-6.1-sol\nagents:\n- name: codex\n")
            .unwrap();
    assert_eq!(pinned.resolve_reference("codex/sol"), vec![older]);
}
