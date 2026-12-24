#![cfg(unix)]
//! `kory run --messaging-grant-stdin`, with the real binary, router, credential
//! helper and a mock agent. The router accepts only public HTTPS gateways, so
//! registering with the grant is covered in `goose`'s `router_acp` tests.

use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use tempfile::TempDir;

const SECRET: &str = "session-7.secret-grant-value";

/// Answers the prompt only once the credential helper was asked, and records
/// what a process beside the run could read about it.
const AGENT: &str = r#"
import json, os, sys, time
root = sys.argv[1]
for raw in sys.stdin:
    msg = json.loads(raw)
    with open(root + "/agent-input", "a") as log:
        log.write(raw)
    if msg.get("id") is None:
        continue
    method, resp = msg.get("method"), {}
    if method == "initialize":
        resp = {"protocolVersion": 1, "agentCapabilities": {},
                "agentInfo": {"name": "mock", "version": "0.1.0"}}
    elif method == "session/new":
        resp = {"sessionId": "mock-sid-1"}
    elif method == "session/prompt":
        for name in ("cmdline", "environ"):
            path = "/proc/%d/%s" % (os.getppid(), name)
            if os.path.exists(path):
                with open(path, "rb") as seen, open(root + "/run-" + name, "wb") as out:
                    out.write(seen.read())
        with open(root + "/agent-environ", "w") as out:
            out.write(repr(dict(os.environ)))
        deadline = time.time() + 20
        while time.time() < deadline and not os.path.exists(root + "/helper/granted"):
            time.sleep(0.05)
        print(json.dumps({"jsonrpc": "2.0", "method": "session/update", "params": {
            "sessionId": msg["params"]["sessionId"], "update": {
                "sessionUpdate": "agent_message_chunk",
                "content": {"type": "text", "text": "job-finished"}}}}), flush=True)
        resp = {"stopReason": "end_turn"}
    print(json.dumps({"jsonrpc": "2.0", "id": msg["id"], "result": resp}), flush=True)
"#;

struct Job {
    root: TempDir,
}

impl Job {
    fn new() -> Self {
        let root = TempDir::new().unwrap();
        let path = root.path();
        for dir in ["home/.config/kory", "workspace", "helper"] {
            std::fs::create_dir_all(path.join(dir)).unwrap();
        }
        for args in [
            vec!["init", "-q"],
            vec!["remote", "add", "origin", "git@github.com:example/app.git"],
        ] {
            let status = Command::new("git")
                .arg("-C")
                .arg(path.join("workspace"))
                .args(args)
                .status()
                .unwrap();
            assert!(status.success());
        }
        std::fs::write(path.join("agent.py"), AGENT).unwrap();
        let root_text = path.display();
        std::fs::write(
            path.join("home/.config/kory/router.yaml"),
            format!(
                r#"router: static
state_file: {root_text}/state/sessions.db
delegation: {{enabled: false}}
failover: {{enabled: false}}
auto_upgrade: {{enabled: false}}
routers: {{static: {{candidate: mock/m1}}}}
mcp_credential_command:
  command: /bin/sh
  args: [-c, 'cat >> "$1/helper/personal"; exit 1', helper, '{root_text}']
agent_networks:
  - server: source
    repositories: [example/*]
    gateway_url: https://127.0.0.1:9/mcp
    messaging_credential_command:
      command: /bin/sh
      args: [-c, 'cat > "$1/helper/draft"; mv "$1/helper/draft" "$1/helper/granted"; exit 1', helper, '{root_text}']
agents:
  - name: mock
    command: {{type: stdio, command: python3, args: ['{root_text}/agent.py', '{root_text}']}}
    model_selection: {{type: spawn-config}}
    models: [{{id: m1, cost_rank: 1}}]
"#
            ),
        )
        .unwrap();
        Self { root }
    }

    fn command(&self, program: &str) -> Command {
        let home = self.root.path().join("home").canonicalize().unwrap();
        let mut command = Command::new(program);
        command
            .current_dir(self.root.path().join("workspace"))
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", home)
            .env("GOOSE_DISABLE_KEYRING", "1")
            .env("GOOSE_TELEMETRY_OFF", "1")
            .env("RUST_LOG", "trace")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }

    fn run(&self, stdin: Stdio) -> std::process::Child {
        self.command(env!("CARGO_BIN_EXE_kory"))
            .args(RUN)
            .stdin(stdin)
            .spawn()
            .unwrap()
    }

    fn helper(&self, name: &str) -> Option<String> {
        std::fs::read_to_string(self.root.path().join("helper").join(name)).ok()
    }

    /// Every file the run left, other than the helper's own request.
    fn files_with(&self, text: &str) -> Vec<PathBuf> {
        fn walk(dir: &Path, found: &mut Vec<PathBuf>) {
            for entry in std::fs::read_dir(dir).unwrap().flatten() {
                match entry.file_type().unwrap() {
                    kind if kind.is_dir() => walk(&entry.path(), found),
                    kind if kind.is_file() => found.push(entry.path()),
                    _ => {}
                }
            }
        }
        let mut files = Vec::new();
        walk(self.root.path(), &mut files);
        files.retain(|file| {
            !file.ends_with("helper/granted")
                && std::fs::read(file)
                    .unwrap()
                    .windows(text.len())
                    .any(|window| window == text.as_bytes())
        });
        files
    }
}

const RUN: [&str; 7] = [
    "run",
    "--no-session",
    "--no-profile",
    "-q",
    "--messaging-grant-stdin",
    "-t",
    "do the job",
];

fn finished(output: &Output) -> String {
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "stdout: {stdout}\nstderr: {stderr}"
    );
    assert!(stdout.contains("job-finished"), "{stdout}\n{stderr}");
    stderr
}

#[test]
fn the_grant_reaches_only_the_credential_helper_and_stdin_may_stay_open() {
    let job = Job::new();
    let mut child = job.run(Stdio::piped());
    let mut stdin = child.stdin.take().unwrap();
    stdin
        .write_all(format!("{SECRET}\nlater bytes").as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    drop(stdin);

    let stderr = finished(&output);
    assert!(!stderr.contains("Warning:"), "{stderr}");
    let request = job.helper("granted").expect("the helper was never asked");
    assert!(
        request.contains(&format!(r#""grant":"{SECRET}""#)),
        "{request}"
    );
    assert_eq!(job.helper("personal"), None, "a personal sign-in was tried");

    let trace = job.files_with(r#""level":"TRACE""#);
    assert!(!trace.is_empty(), "the run wrote no trace log to check");
    assert_eq!(job.files_with(SECRET), Vec::<PathBuf>::new());
    for stream in [&output.stdout, &output.stderr] {
        assert!(!String::from_utf8_lossy(stream).contains(SECRET));
    }
}

#[test]
fn a_run_without_a_usable_grant_warns_once_and_works_without_messaging() {
    let silent = "no grant line arrived within 10 seconds";
    let cases: Vec<(&str, Option<Vec<u8>>)> = vec![
        ("standard input closed before the end", Some(b"".to_vec())),
        (
            "standard input closed before the end",
            Some(SECRET.as_bytes().to_vec()),
        ),
        ("the grant line is empty", Some(b"\n".to_vec())),
        (
            "over 1024 bytes",
            Some(format!("{SECRET}{}\n", "g".repeat(1024)).into_bytes()),
        ),
        (
            "a character that is not allowed",
            Some(format!("{SECRET} x\n").into_bytes()),
        ),
        ("standard input cannot be read", None),
        ("standard input is a terminal", None),
        (silent, None),
    ];
    std::thread::scope(|scope| {
        for (reason, input) in cases {
            scope.spawn(move || {
                let job = Job::new();
                let mut open = None;
                let child = match (input, reason) {
                    (Some(input), _) => {
                        let mut child = job.run(Stdio::piped());
                        let _ = child.stdin.take().unwrap().write_all(&input);
                        child
                    }
                    (None, "standard input is a terminal") => job
                        .command("python3")
                        .args([
                            "-c",
                            "import os, subprocess, sys; _, tty = os.openpty(); \
                             sys.exit(subprocess.run(sys.argv[1:], stdin=tty).returncode)",
                            env!("CARGO_BIN_EXE_kory"),
                        ])
                        .args(RUN)
                        .spawn()
                        .unwrap(),
                    (None, "standard input cannot be read") => {
                        job.run(File::open(job.root.path()).unwrap().into())
                    }
                    _ => {
                        let mut child = job.run(Stdio::piped());
                        open = child.stdin.take();
                        child
                    }
                };
                let output = child.wait_with_output().unwrap();
                drop(open);

                let stderr = finished(&output);
                assert_eq!(stderr.matches("Warning:").count(), 1, "{stderr}");
                assert!(stderr.contains(reason), "{reason}: {stderr}");
                assert!(!stderr.contains(SECRET), "{stderr}");
                let request = job.helper("granted").expect("the helper was never asked");
                assert!(request.contains(r#""grant":"unavailable""#), "{request}");
                assert_eq!(job.helper("personal"), None, "{reason}");
                assert_eq!(job.files_with(SECRET), Vec::<PathBuf>::new(), "{reason}");
            });
        }
    });
}

#[test]
fn conflicting_flags_exit_2_before_anything_starts() {
    let text = ["-t", "do the job"];
    let cases: [&[&str]; 8] = [
        &["--instructions", "-"],
        &["-t", "do the job", "--interactive"],
        &["-t", "do the job", "--resume"],
        &["-t", "do the job", "--resume", "abc"],
        &["-t", "do the job", "--session-id", "abc"],
        &["-t", "do the job", "--path", "abc.jsonl"],
        &["--recipe", "job.yaml", "--explain"],
        &["--recipe", "job.yaml", "--render-recipe"],
    ];
    for case in cases {
        let job = Job::new();
        let output = job
            .command(env!("CARGO_BIN_EXE_kory"))
            .args(["run", "--messaging-grant-stdin"])
            .args(case)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(2), "{case:?}: {stderr}");
        assert!(stderr.contains("--messaging-grant-stdin"), "{stderr}");
        assert!(!job.root.path().join("state").exists(), "{case:?}");
        assert_eq!(job.helper("granted"), None, "{case:?}");
    }

    let job = Job::new();
    let output = job
        .command(env!("CARGO_BIN_EXE_kory"))
        .args(["run", "--no-session", "--no-profile", "-q"])
        .args(text)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(output.status.success());
    assert_eq!(job.helper("granted"), None, "a grant without the flag");
}
