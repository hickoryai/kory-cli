use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

use serde_json::{Value, json};

struct Fixture {
    _temp: tempfile::TempDir,
    home: PathBuf,
    project: PathBuf,
    user: PathBuf,
    overlay: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let home = root.join("home");
        let project = root.join("project");
        let user = home.join(".config/router-acp/router.yaml");
        let overlay = project.join(".router-acp/router.yaml");
        std::fs::create_dir_all(user.parent().unwrap()).unwrap();
        std::fs::create_dir_all(overlay.parent().unwrap()).unwrap();
        std::fs::create_dir_all(project.join("src/nested")).unwrap();
        std::fs::write(project.join(".git"), "gitdir: fixture").unwrap();
        std::fs::write(&user, "history: 30d\nagents:\n- name: claude@shared\n  reserve_capacity: {weekly: 10, session: 5}\n- name: codex@shared\n").unwrap();
        std::fs::write(&overlay, "agents:\n- name: claude@shared\n  reserve_capacity: {weekly: 40}\n- name: codex@project\n").unwrap();
        Self {
            _temp: temp,
            home,
            project,
            user,
            overlay,
        }
    }

    fn command(&self, verb: &str) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_kory-router-test-cli"));
        command
            .arg(verb)
            .env_clear()
            .env("HOME", &self.home)
            .env("PATH", self.home.join("empty-bin"))
            .env("XDG_STATE_HOME", self.home.join(".local/state"))
            .current_dir(&self.project);
        command
    }

    fn show(&self) -> Value {
        parsed(
            self.command("config-show")
                .arg("--config")
                .arg(&self.overlay)
                .output()
                .unwrap(),
        )
    }
}

fn parsed(output: Output) -> Value {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

fn selected(output: Output) -> PathBuf {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().into()
}

#[test]
fn check_config_excludes_removed_accounts_and_keeps_distinct_logins() {
    let f = Fixture::new();
    std::fs::write(
        &f.user,
        "agents:\n- name: grok@removed\n  account_disabled: true\n- name: grok@personal\n- name: grok@work\n",
    )
    .unwrap();
    std::fs::write(
        &f.overlay,
        "agents:\n- name: grok@work\n  reserve_capacity: {weekly: 100}\n",
    )
    .unwrap();

    let status = parsed(f.command("account-status").output().unwrap());
    let accounts = status["accounts"].as_array().unwrap();
    let output = f.command("check-config").output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let listing = String::from_utf8(output.stdout).unwrap();
    assert!(!accounts.iter().any(|a| a["id"] == "grok@removed"));
    assert!(!listing.contains("grok@removed/"), "{listing}");
    for login in ["grok@personal", "grok@work"] {
        assert!(accounts.iter().any(|a| a["id"] == login));
        assert!(listing.contains(&format!("{login}/")), "{listing}");
    }
}

#[test]
fn discovery_prefers_explicit_then_environment_then_project_then_user() {
    let f = Fixture::new();
    assert_eq!(
        selected(
            f.command("config-path")
                .args(["--cwd", "src/nested"])
                .output()
                .unwrap()
        ),
        f.overlay
    );
    assert_eq!(
        selected(
            f.command("config-path")
                .env("ROUTER_ACP_CONFIG", "$HOME/special.yaml")
                .output()
                .unwrap()
        ),
        f.home.join("special.yaml")
    );
    assert_eq!(
        selected(
            f.command("config-path")
                .env("ROUTER_ACP_CONFIG", "ignored.yaml")
                .args(["--config", "~/explicit.yaml"])
                .output()
                .unwrap()
        ),
        f.home.join("explicit.yaml")
    );
    std::fs::write(f.project.join("src/.git"), "nested repo").unwrap();
    assert_eq!(
        selected(
            f.command("config-path")
                .args(["--cwd", "src/nested"])
                .output()
                .unwrap()
        ),
        f.user
    );
    assert!(
        !f.command("config-path")
            .env("ROUTER_ACP_CONFIG", "")
            .output()
            .unwrap()
            .status
            .success()
    );
}

#[test]
fn reserve_and_priority_edits_preserve_inheritance_and_global_credentials() {
    let f = Fixture::new();
    let global = std::fs::read(&f.user).unwrap();
    let credential = f
        .home
        .join(".config/router-acp/accounts/codex@shared/auth.json");
    std::fs::create_dir_all(credential.parent().unwrap()).unwrap();
    std::fs::write(
        &credential,
        serde_json::to_vec(
            &json!({"tokens":{"access_token":"fixture","refresh_token":"fixture-refresh"}}),
        )
        .unwrap(),
    )
    .unwrap();
    let shown = f.show();
    assert_eq!(shown["config"]["agents"].as_array().unwrap().len(), 3);
    assert_eq!(
        shown["config"]["agents"][0]["reserve_capacity"],
        json!({"weekly":40,"session":5})
    );
    let status = parsed(
        f.command("account-status")
            .arg("--config")
            .arg(&f.overlay)
            .output()
            .unwrap(),
    );
    assert!(
        status["accounts"]
            .as_array()
            .unwrap()
            .iter()
            .any(|a| a["id"] == "codex@shared" && a["credentialPresent"] == true)
    );
    parsed(
        f.command("account-reserve")
            .arg("--config")
            .arg(&f.overlay)
            .args([
                "--account",
                "claude@shared",
                "--weekly",
                "75",
                "--session",
                "20",
            ])
            .output()
            .unwrap(),
    );
    parsed(
        f.command("account-order")
            .arg("--config")
            .arg(&f.overlay)
            .args([
                "--provider",
                "codex",
                "--account",
                "codex@project",
                "--account",
                "codex@shared",
            ])
            .output()
            .unwrap(),
    );
    assert_eq!(std::fs::read(&f.user).unwrap(), global);
    let saved: Value = serde_yaml::from_str(&std::fs::read_to_string(&f.overlay).unwrap()).unwrap();
    assert!(saved.get("history").is_none());
    assert!(saved["agents"][0].get("command").is_none());
    assert_eq!(
        f.show()["config"]["agents"][0]["reserve_capacity"]["weekly"],
        75.0
    );
    std::fs::write(
        &f.user,
        String::from_utf8(global).unwrap().replace("30d", "45d"),
    )
    .unwrap();
    let updated = f.show();
    assert_eq!(updated["config"]["history"], "45d");
    assert_ne!(updated["revision"], shown["revision"]);
    assert!(credential.exists());
    assert!(!f.project.join(".router-acp/accounts").exists());
    assert!(!f.project.join(".router-acp/router.lock").exists());
}

#[test]
fn settings_saves_write_only_the_overlay_and_detect_user_config_changes() {
    let f = Fixture::new();
    // This explicit override must survive an unrelated settings save, even
    // though it equals the inherited value today.
    std::fs::write(
        &f.overlay,
        "agents:\n- name: claude@shared\n  reserve_capacity: {weekly: 10}\n",
    )
    .unwrap();
    let shown = f.show();
    let mut proposed = shown["config"].clone();
    proposed["history"] = json!("60d");
    let mut child = f
        .command("config-apply")
        .arg("--config")
        .arg(&f.overlay)
        .arg("--expect-revision")
        .arg(shown["revision"].as_str().unwrap())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(&serde_json::to_vec(&proposed).unwrap())
        .unwrap();
    let saved = parsed(child.wait_with_output().unwrap());
    assert_eq!(saved["config"]["history"], "60d");
    let global = std::fs::read_to_string(&f.user).unwrap();
    assert!(global.contains("30d"));
    std::fs::write(
        &f.user,
        global
            .replace("weekly: 10", "weekly: 12")
            .replace("session: 5", "session: 6"),
    )
    .unwrap();
    let mut child = f
        .command("config-apply")
        .arg("--config")
        .arg(&f.overlay)
        .arg("--expect-revision")
        .arg(saved["revision"].as_str().unwrap())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(&serde_json::to_vec(&proposed).unwrap())
        .unwrap();
    assert_eq!(child.wait_with_output().unwrap().status.code(), Some(3));
    assert_eq!(
        f.show()["config"]["agents"][0]["reserve_capacity"]["session"],
        6
    );
    assert_eq!(
        f.show()["config"]["agents"][0]["reserve_capacity"]["weekly"],
        10
    );
}

#[test]
fn duplicate_overlay_accounts_are_rejected_and_missing_user_config_is_supported() {
    let f = Fixture::new();
    std::fs::write(
        &f.overlay,
        "agents:\n- name: claude@shared\n- name: claude@shared\n",
    )
    .unwrap();
    assert!(
        !f.command("config-show")
            .arg("--config")
            .arg(&f.overlay)
            .output()
            .unwrap()
            .status
            .success()
    );
    std::fs::remove_file(&f.user).unwrap();
    std::fs::write(&f.overlay, "agents:\n- name: codex@project\n").unwrap();
    let status = parsed(
        f.command("account-status")
            .arg("--config")
            .arg(&f.overlay)
            .output()
            .unwrap(),
    );
    assert_eq!(status["accounts"].as_array().unwrap().len(), 1);
}

const TRUSTED_GATEWAY_CONFIG: &str = "state_file: ${ROUTER_TEST_STATE}
agent_networks:
- server: source
  repositories: [example/app]
  gateway_url: ${ROUTER_TEST_GATEWAY}
";

#[test]
fn project_settings_cannot_authorize_an_agent_network_gateway() {
    let f = Fixture::new();
    let gateway_config = "agent_networks:
- server: source
  repositories: [example/*]
  gateway_url: https://gateway.example/mcp
";
    let trusted = f.home.join("trusted-router.yaml");
    std::fs::write(&trusted, gateway_config).unwrap();
    let inspect = |path| {
        f.command("config-show")
            .arg("--config")
            .arg(path)
            .output()
            .unwrap()
    };
    let shown = parsed(inspect(&trusted));
    assert_eq!(
        shown["config"]["agent_networks"][0]["gateway_url"],
        "https://gateway.example/mcp"
    );

    std::fs::write(&f.overlay, gateway_config).unwrap();
    let assert_rejected = || {
        let refused = inspect(&f.overlay);
        assert!(!refused.status.success());
        assert!(
            String::from_utf8_lossy(&refused.stderr).contains("trusted router configuration"),
            "{}",
            String::from_utf8_lossy(&refused.stderr)
        );
    };
    assert_rejected();
    std::fs::remove_file(&f.user).unwrap();
    assert_rejected();
}

#[test]
fn raw_project_settings_remain_readable_when_runtime_interpolation_fails() {
    let f = Fixture::new();
    std::fs::write(&f.user, TRUSTED_GATEWAY_CONFIG).unwrap();
    std::fs::write(&f.overlay, "history: 30d\n").unwrap();
    let command = |verb: &str, state: &str| {
        f.command(verb)
            .arg("--config")
            .arg(&f.overlay)
            .env("ROUTER_TEST_GATEWAY", "https://gateway.example/mcp")
            .env("ROUTER_TEST_STATE", state)
            .output()
            .unwrap()
    };

    let shown = parsed(command("config-show", "See: note"));
    assert_eq!(shown["config"]["state_file"], "${ROUTER_TEST_STATE}");
    assert_eq!(shown["config"]["history"], "30d");
    assert_eq!(
        shown["config"]["agent_networks"][0]["gateway_url"],
        "${ROUTER_TEST_GATEWAY}"
    );

    let invalid = command("check-config", "See: note");
    assert!(!invalid.status.success());
    assert!(
        String::from_utf8_lossy(&invalid.stderr).contains("invalid YAML"),
        "{}",
        String::from_utf8_lossy(&invalid.stderr)
    );
    let valid = command("check-config", "sessions.db");
    assert!(
        valid.status.success(),
        "{}",
        String::from_utf8_lossy(&valid.stderr)
    );
}

#[test]
fn a_project_can_replace_networks_but_cannot_add_a_gateway_through_interpolation() {
    let f = Fixture::new();
    std::fs::write(&f.user, TRUSTED_GATEWAY_CONFIG).unwrap();
    let overlay = "agent_networks:\n- server: source\n  repositories: [example/*]\n";
    std::fs::write(&f.overlay, overlay).unwrap();
    let shown = f.show();
    let network = &shown["config"]["agent_networks"][0];
    assert_eq!(network["repositories"], json!(["example/*"]));
    assert!(network.get("gateway_url").is_none());

    std::fs::write(
        &f.overlay,
        format!("{overlay}  ${{ROUTER_TEST_KEY}}: https://other.example/mcp\n"),
    )
    .unwrap();
    for verb in ["config-show", "check-config"] {
        let refused = f
            .command(verb)
            .arg("--config")
            .arg(&f.overlay)
            .env("ROUTER_TEST_KEY", "gateway_url")
            .env("ROUTER_TEST_GATEWAY", "https://gateway.example/mcp")
            .env("ROUTER_TEST_STATE", "sessions.db")
            .output()
            .unwrap();
        assert!(!refused.status.success());
        assert!(
            String::from_utf8_lossy(&refused.stderr).contains("trusted router configuration"),
            "{}",
            String::from_utf8_lossy(&refused.stderr)
        );
    }
}

#[cfg(unix)]
#[test]
fn symlinked_project_file_stays_an_overlay_after_account_edits() {
    let f = Fixture::new();
    let target = f.home.join("synced-project.yaml");
    std::fs::rename(&f.overlay, &target).unwrap();
    std::os::unix::fs::symlink(&target, &f.overlay).unwrap();
    parsed(
        f.command("account-reserve")
            .arg("--config")
            .arg(&f.overlay)
            .args([
                "--account",
                "claude@shared",
                "--weekly",
                "80",
                "--session",
                "25",
            ])
            .output()
            .unwrap(),
    );
    assert!(f.overlay.is_symlink());
    assert_eq!(f.show()["config"]["agents"].as_array().unwrap().len(), 3);
    let saved: Value = serde_yaml::from_str(&std::fs::read_to_string(target).unwrap()).unwrap();
    assert!(saved.get("history").is_none());
}

/// A review call's overlay gives its router a store of its own, so models the
/// machine's routers discovered are read from the user configuration's store.
#[test]
fn an_overlay_with_its_own_store_reads_the_users_discovered_models_on_pick() {
    let f = Fixture::new();
    let shared = f.home.join("shared");
    let own = f.home.join("own");
    std::fs::create_dir_all(&shared).unwrap();
    std::fs::write(
        &f.user,
        format!(
            "state_file: {}\nagents:\n- name: codex@shared\n",
            shared.join("sessions.db").display()
        ),
    )
    .unwrap();
    let list = shared.join("discovered-models.json");
    let known = json!({"models": [{"agent": "codex@shared", "family": "sol",
        "id": "gpt-99.1-sol", "version": "99.1"}]})
    .to_string();
    std::fs::write(&list, &known).unwrap();
    for (setting, found) in [
        ("adapter_start: on-pick\n", true),
        ("adapter_start: eager\n", false),
        ("", false),
    ] {
        std::fs::write(
            &f.overlay,
            format!(
                "{setting}state_file: {}\n",
                own.join("completion.db").display()
            ),
        )
        .unwrap();
        let output = f
            .command("check-config")
            .arg("--config")
            .arg(&f.overlay)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let text = String::from_utf8_lossy(&output.stdout).to_string();
        assert_eq!(
            text.contains("codex@shared/gpt-99.1-sol"),
            found,
            "{setting}: {text}"
        );
    }
    assert_eq!(std::fs::read_to_string(&list).unwrap(), known);
    assert!(!own.join("discovered-models.json").exists());
}
