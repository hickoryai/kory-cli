use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

use serde_json::Value;
use tempfile::TempDir;

fn kory_bin() -> &'static str {
    env!("CARGO_BIN_EXE_kory")
}

fn clean_command(home: &Path, cwd: &Path) -> Command {
    let mut cmd = Command::new(kory_bin());
    cmd.current_dir(cwd)
        .env("HOME", home)
        .env("GOOSE_DISABLE_KEYRING", "1")
        .env("GOOSE_TELEMETRY_OFF", "1")
        .env_remove("KORY_ROUTER_CONFIG")
        .env_remove("ROUTER_ACP_CONFIG")
        .env_remove("KORY_STATE_DIR")
        .env_remove("ROUTER_ACP_STATE_DIR")
        .env_remove("KORY_MCP_DIR")
        .env_remove("ROUTER_ACP_MCP_DIR")
        .env_remove("GOOSE_PROVIDER")
        .env_remove("GOOSE_MODEL")
        .env_remove("KORY_MODEL");
    cmd
}

#[test]
fn top_level_and_grouped_router_commands_default_to_kory_paths() {
    let temp = TempDir::new().unwrap();
    let home = temp.path().join("home");
    let workspace = temp.path().join("workspace");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&workspace).unwrap();

    let canonical_home = home.canonicalize().unwrap();

    let out = clean_command(&canonical_home, &workspace)
        .arg("config-path")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let printed = String::from_utf8_lossy(&out.stdout).trim().to_string();
    assert_eq!(
        Path::new(&printed),
        canonical_home.join(".config/kory/router.yaml")
    );

    let grouped = clean_command(&canonical_home, &workspace)
        .args(["router", "config-path"])
        .output()
        .unwrap();
    assert!(grouped.status.success());
    assert_eq!(
        String::from_utf8_lossy(&grouped.stdout).trim(),
        printed.as_str()
    );

    let status_out = clean_command(&canonical_home, &workspace)
        .arg("account-status")
        .output()
        .unwrap();
    assert!(
        status_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&status_out.stderr)
    );
    let status: Value = serde_json::from_slice(&status_out.stdout).unwrap();
    assert!(status["accounts"].is_array());

    let mut apply = clean_command(&canonical_home, &workspace)
        .arg("config-apply")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    apply
        .stdin
        .take()
        .unwrap()
        .write_all(br#"{"router":"escalation"}"#)
        .unwrap();
    let apply_out = apply.wait_with_output().unwrap();
    assert!(
        apply_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&apply_out.stderr)
    );
    assert!(canonical_home.join(".config/kory/router.yaml").exists());

    let shown_out = clean_command(&canonical_home, &workspace)
        .arg("config-show")
        .output()
        .unwrap();
    assert!(shown_out.status.success());
    let shown: Value = serde_json::from_slice(&shown_out.stdout).unwrap();
    assert_eq!(shown["config"]["router"].as_str(), Some("escalation"));

    let health_out = clean_command(&canonical_home, &workspace)
        .args(["state-query", "v1", "health"])
        .output()
        .unwrap();
    assert!(
        health_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&health_out.stderr)
    );
    let health: Value = serde_json::from_slice(&health_out.stdout).unwrap();
    assert!(health.is_object());
}

#[test]
fn router_commands_fall_back_to_legacy_router_acp_locations_and_multicall() {
    let temp = TempDir::new().unwrap();
    let home = temp.path().join("home");
    let workspace = temp.path().join("workspace");
    let legacy_dir = home.join(".config/router-acp");
    std::fs::create_dir_all(&legacy_dir).unwrap();
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::write(legacy_dir.join("router.yaml"), "router: pareto-code\n").unwrap();

    let canonical_home = home.canonicalize().unwrap();

    let out = clean_command(&canonical_home, &workspace)
        .arg("config-path")
        .output()
        .unwrap();
    assert!(out.status.success());
    assert_eq!(
        Path::new(String::from_utf8_lossy(&out.stdout).trim()),
        canonical_home.join(".config/router-acp/router.yaml")
    );

    let shown_out = clean_command(&canonical_home, &workspace)
        .arg("config-show")
        .output()
        .unwrap();
    assert!(shown_out.status.success());
    let shown: Value = serde_json::from_slice(&shown_out.stdout).unwrap();
    assert_eq!(shown["config"]["router"].as_str(), Some("pareto-code"));

    #[cfg(unix)]
    {
        let bin_dir = temp.path().join("bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let symlink_path = bin_dir.join("router-acp");
        std::os::unix::fs::symlink(kory_bin(), &symlink_path).unwrap();

        let multicall_out = Command::new(&symlink_path)
            .current_dir(&workspace)
            .env("HOME", &canonical_home)
            .env_remove("KORY_ROUTER_CONFIG")
            .env_remove("ROUTER_ACP_CONFIG")
            .arg("config-path")
            .output()
            .unwrap();
        assert!(
            multicall_out.status.success(),
            "stderr: {}",
            String::from_utf8_lossy(&multicall_out.stderr)
        );
        assert_eq!(
            Path::new(String::from_utf8_lossy(&multicall_out.stdout).trim()),
            canonical_home.join(".config/router-acp/router.yaml")
        );
    }
}

#[test]
fn cli_rejects_removed_provider_flags() {
    let temp = TempDir::new().unwrap();
    let home = temp.path().join("home");
    std::fs::create_dir_all(&home).unwrap();

    for args in [
        &["session", "--provider", "openai"][..],
        &["run", "--provider", "openai", "-t", "hi"][..],
        &["review", "--provider", "openai"][..],
    ] {
        let out = clean_command(&home, temp.path())
            .args(args)
            .output()
            .unwrap();
        assert!(
            !out.status.success(),
            "expected {:?} to fail when --provider is passed",
            args
        );
    }
}

#[cfg(unix)]
#[test]
fn kory_run_routes_in_process_without_external_router_acp_binary() {
    let temp = TempDir::new().unwrap();
    let home = temp.path().join("home");
    let workspace = temp.path().join("workspace");
    let kory_cfg_dir = home.join(".config/kory");
    let state_dir = home.join(".local/state/kory");
    std::fs::create_dir_all(&kory_cfg_dir).unwrap();
    std::fs::create_dir_all(&state_dir).unwrap();
    std::fs::create_dir_all(&workspace).unwrap();

    let mock_script = temp.path().join("mock_acp_agent.py");
    std::fs::write(
        &mock_script,
        r#"#!/usr/bin/env python3
import json
import sys

for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    req_id = msg.get("id")
    method = msg.get("method")
    if req_id is None:
        continue
    if method == "initialize":
        resp = {
            "protocolVersion": 1,
            "agentCapabilities": {},
            "agentInfo": {"name": "mock", "version": "0.1.0"},
        }
    elif method == "session/new":
        resp = {"sessionId": "mock-sid-1"}
    elif method == "session/set_mode":
        resp = {}
    elif method == "session/prompt":
        sid = msg["params"]["sessionId"]
        notif = {
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": sid,
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": {"type": "text", "text": "in-process-router-reply-ok"},
                },
            },
        }
        sys.stdout.write(json.dumps(notif) + "\n")
        sys.stdout.flush()
        resp = {"stopReason": "end_turn"}
    else:
        resp = {}
    sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": req_id, "result": resp}) + "\n")
    sys.stdout.flush()
"#,
    )
    .unwrap();

    let router_yaml = format!(
        r#"router: static
state_file: {}
delegation:
  enabled: false
failover:
  enabled: false
auto_upgrade:
  enabled: false
routers:
  static:
    candidate: mock/m1
agents:
  - name: mock
    command:
      type: stdio
      command: python3
      args:
        - {}
    model_selection:
      type: spawn-config
    models:
      - id: m1
        cost_rank: 1
"#,
        state_dir.join("sessions.db").display(),
        mock_script.display()
    );
    std::fs::write(kory_cfg_dir.join("router.yaml"), router_yaml).unwrap();

    let canonical_home = home.canonicalize().unwrap();
    let out = clean_command(&canonical_home, &workspace)
        .env("PATH", "/usr/bin:/bin")
        .args([
            "run",
            "--no-session",
            "--no-profile",
            "-q",
            "-t",
            "hello unified router",
        ])
        .output()
        .unwrap();

    assert!(
        out.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("in-process-router-reply-ok"),
        "expected reply from built-in router, got stdout: {stdout}"
    );
}

#[cfg(unix)]
#[test]
fn resume_errors_on_empty_directory_or_unknown_id_and_resumes_explicit_session_id() {
    let temp = TempDir::new().unwrap();
    let home = temp.path().join("home");
    let workspace_a = temp.path().join("workspace_a");
    let workspace_b = temp.path().join("workspace_b");
    let kory_cfg_dir = home.join(".config/kory");
    let state_dir = home.join(".local/state/kory");
    let data_root = temp.path().join("goose_root");
    std::fs::create_dir_all(&kory_cfg_dir).unwrap();
    std::fs::create_dir_all(&state_dir).unwrap();
    std::fs::create_dir_all(&workspace_a).unwrap();
    std::fs::create_dir_all(&workspace_b).unwrap();
    std::fs::create_dir_all(&data_root).unwrap();

    let canonical_home = home.canonicalize().unwrap();

    let empty_resume = clean_command(&canonical_home, &workspace_a)
        .env("GOOSE_PATH_ROOT", &data_root)
        .arg("--resume")
        .output()
        .unwrap();
    assert!(!empty_resume.status.success());
    let empty_err = String::from_utf8_lossy(&empty_resume.stderr);
    assert!(
        empty_err.contains("No recent sessions found"),
        "stderr: {empty_err}"
    );

    let missing_id = clean_command(&canonical_home, &workspace_a)
        .env("GOOSE_PATH_ROOT", &data_root)
        .args(["--resume", "nonexistent_session_999"])
        .output()
        .unwrap();
    assert!(!missing_id.status.success());
    let missing_err = String::from_utf8_lossy(&missing_id.stderr);
    assert!(
        missing_err.contains("No session found with ID 'nonexistent_session_999'"),
        "stderr: {missing_err}"
    );

    let mock_script = temp.path().join("mock_acp_resume.py");
    std::fs::write(
        &mock_script,
        r#"#!/usr/bin/env python3
import json
import sys

for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    req_id = msg.get("id")
    method = msg.get("method")
    if req_id is None:
        continue
    if method == "initialize":
        resp = {
            "protocolVersion": 1,
            "agentCapabilities": {},
            "agentInfo": {"name": "mock", "version": "0.1.0"},
        }
    elif method == "session/new":
        resp = {"sessionId": "mock-sid-resume"}
    elif method == "session/set_mode":
        resp = {}
    elif method == "session/prompt":
        sid = msg["params"]["sessionId"]
        notif = {
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": sid,
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": {"type": "text", "text": "resumed-turn-ok"},
                },
            },
        }
        sys.stdout.write(json.dumps(notif) + "\n")
        sys.stdout.flush()
        resp = {"stopReason": "end_turn"}
    else:
        resp = {}
    sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": req_id, "result": resp}) + "\n")
    sys.stdout.flush()
"#,
    )
    .unwrap();

    let router_yaml = format!(
        r#"router: static
state_file: {}
delegation:
  enabled: false
failover:
  enabled: false
auto_upgrade:
  enabled: false
routers:
  static:
    candidate: mock/m1
agents:
  - name: mock
    command:
      type: stdio
      command: python3
      args:
        - {}
    model_selection:
      type: spawn-config
    models:
      - id: m1
        cost_rank: 1
"#,
        state_dir.join("sessions.db").display(),
        mock_script.display()
    );
    std::fs::write(kory_cfg_dir.join("router.yaml"), router_yaml).unwrap();

    let first_run = clean_command(&canonical_home, &workspace_a)
        .env("GOOSE_PATH_ROOT", &data_root)
        .env("PATH", "/usr/bin:/bin")
        .args(["run", "--no-profile", "-q", "-t", "turn one"])
        .output()
        .unwrap();
    assert!(
        first_run.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&first_run.stderr)
    );

    let list_out = clean_command(&canonical_home, &workspace_a)
        .env("GOOSE_PATH_ROOT", &data_root)
        .args(["session", "list", "--format", "json"])
        .output()
        .unwrap();
    assert!(list_out.status.success());
    let listed: Value = serde_json::from_slice(&list_out.stdout).unwrap();
    let created_id = listed[0]["id"].as_str().expect("created session id");

    let other_dir_resume = clean_command(&canonical_home, &workspace_b)
        .env("GOOSE_PATH_ROOT", &data_root)
        .arg("--resume")
        .output()
        .unwrap();
    assert!(
        !other_dir_resume.status.success(),
        "sessions in workspace_a should not appear when resuming in workspace_b"
    );

    let explicit_resume = clean_command(&canonical_home, &workspace_a)
        .env("GOOSE_PATH_ROOT", &data_root)
        .env("PATH", "/usr/bin:/bin")
        .args([
            "run",
            "--resume",
            created_id,
            "--no-profile",
            "-q",
            "-t",
            "turn two",
        ])
        .output()
        .unwrap();
    assert!(
        explicit_resume.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&explicit_resume.stdout),
        String::from_utf8_lossy(&explicit_resume.stderr)
    );
    assert!(String::from_utf8_lossy(&explicit_resume.stdout).contains("resumed-turn-ok"));
}
