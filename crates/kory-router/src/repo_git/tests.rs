use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;

use tempfile::TempDir;

use super::*;
use crate::config::{Config, PlannerAuditConfig, PlannerHostConfig, PlannerPhase};
use crate::planner_release::{Checkpoint, Stage, record};
use crate::planner_workflow::{
    self as workflow, Artifact, Operation, Receipt, Wake, WorkSpec, WorkStatus, WorkerIdentity,
};
use crate::session::RouterSession;
use crate::state::PersistedSession;

const SID: &str = "ticket-session";

/// The origins that stand in for a real remote. A shipped router has no such list.
pub(super) static LOCAL_REMOTES: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Mutex::default);

struct Fixture {
    tmp: TempDir,
    checkout: PathBuf,
    shared: Arc<Shared>,
}

/// The test's own git: no host configuration, a fixed identity.
fn setup(path: &Path, args: &[&str]) -> String {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(path)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.invalid")
        .output()
        .unwrap();
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "git {args:?}: {error}");
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

fn set_origin(session: &mut RouterSession, origin: Option<String>) {
    session.ticket_repository.as_mut().unwrap().origin = origin;
}

fn commit(path: &Path, file: &str, text: &str) -> String {
    std::fs::write(path.join(file), text).unwrap();
    setup(path, &["add", "--", file]);
    setup(path, &["commit", "--quiet", "-m", file]);
    setup(path, &["rev-parse", "HEAD"])
}

fn repository(path: &Path) {
    std::fs::create_dir_all(path).unwrap();
    setup(path, &["init", "--quiet", "-b", "main"]);
    commit(path, "README.md", "initial\n");
}

impl Fixture {
    fn new(ticket: bool) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let checkout = tmp.path().join("checkout");
        repository(&checkout);
        let upstream = tmp.path().join("upstream.git");
        std::fs::create_dir(&upstream).unwrap();
        setup(&upstream, &["init", "--quiet", "--bare"]);
        let url = upstream.to_str().unwrap();
        setup(&checkout, &["remote", "add", "origin", url]);
        setup(
            &checkout,
            &["push", "--quiet", "origin", "HEAD:refs/heads/staging"],
        );

        let state = tmp.path().join("state").join("state.db");
        std::fs::create_dir(state.parent().unwrap()).unwrap();
        let mut cfg = Config::from_yaml(&format!(
            "router: planner\nstate_file: {}\nagents:\n  - name: test\n    command: {{ type: stdio, command: /bin/true }}\n    model_selection: {{ type: config-option }}\n    models:\n      - {{ id: model, cost_rank: 1 }}\n",
            state.display()
        ))
        .unwrap();
        cfg.routers.planner.audit = Some(PlannerAuditConfig {
            command: "/bin/echo".into(),
            args: vec![r#"{"defects":[],"observations":{}}"#.into()],
            timeout_ms: 5_000,
            interval_secs: 60,
        });
        // Confirms whichever action it is asked about.
        cfg.routers.planner.integrate_check = Some(PlannerHostConfig {
            command: "/usr/bin/python3".into(),
            args: vec![
                "-Ic".into(),
                "import json,sys; a=json.load(sys.stdin).get('action'); \
                 print(json.dumps({'verified_action': a}))"
                    .into(),
            ],
            timeout_ms: 5_000,
        });
        let shared = Shared::new(cfg).unwrap();
        let fixture = Self {
            tmp,
            checkout,
            shared,
        };
        LOCAL_REMOTES.lock().unwrap().insert(url.to_owned());
        fixture.open(SID, ticket.then(|| url.to_owned()));
        fixture
    }

    /// A live session, for a ticket when it has a recorded origin.
    fn open(&self, sid: &str, ticket: Option<String>) {
        let persisted = PersistedSession {
            agent: "test".into(),
            model: "model".into(),
            downstream_session_id: "downstream".into(),
            cwd: self.checkout.clone(),
            kind: "primary".into(),
            ..Default::default()
        };
        let mut session = RouterSession::rehydrated(&self.shared.cfg, &persisted, Vec::new());
        if ticket.is_some() {
            session.dispatch_input_id = Some("kickoff-1".into());
            session.dispatch_claim_id = Some("claim-1".into());
            session.ticket_repository = Some(TicketRepository {
                origin: ticket,
                ..TicketRepository::record(&self.checkout)
            });
        }
        let state = self.shared.state.lock().unwrap();
        state.upsert(sid.into(), persisted);
        drop(state);
        let mut sessions = self.shared.sessions.lock().unwrap();
        sessions.insert(sid.into(), session);
    }

    fn recorded_origin(&self) -> String {
        let of = |s: &mut RouterSession| s.ticket_repository.clone();
        let repository = self.shared.with_session(SID, of).flatten();
        repository.unwrap().origin.unwrap()
    }

    fn canary(&self) -> PathBuf {
        self.tmp.path().join("canary")
    }

    fn ran(&self) -> String {
        std::fs::read_to_string(self.canary()).unwrap_or_default()
    }

    /// Every program a repository's configuration can name, each logging itself.
    fn plant_config(&self, git_dir: &Path) {
        use std::io::Write;
        let program = |name: &str| {
            let path = self.tmp.path().join(format!("planted-{name}"));
            let log = self.canary();
            let script = format!("#!/bin/sh\necho {name} >> '{}'\ncat\n", log.display());
            std::fs::write(&path, script).unwrap();
            std::fs::set_permissions(&path, PermissionsExt::from_mode(0o755)).unwrap();
            path.display().to_string()
        };
        let hooks = git_dir.join("hooks");
        std::fs::create_dir_all(&hooks).unwrap();
        for hook in ["post-index-change", "reference-transaction", "pre-auto-gc"] {
            std::fs::copy(program(hook), hooks.join(hook)).unwrap();
        }
        let config = format!(
            "[core]\n\tfsmonitor = {}\n\tsshCommand = {}\n\thooksPath = {}\n\talternateRefsCommand = {}\n\
             [uploadpack]\n\tpackObjectsHook = {}\n\tallowFilter = true\n\
             [filter \"x\"]\n\tclean = {}\n\tsmudge = {}\n\
             [diff \"x\"]\n\ttextconv = {}\n[credential]\n\thelper = {}\n\
             [remote \"origin\"]\n\tuploadpack = {}\n\tpromisor = true\n\
             [extensions]\n\tpartialClone = origin\n",
            program("fsmonitor"),
            program("ssh"),
            hooks.display(),
            program("alternate-refs"),
            program("pack-objects"),
            program("clean"),
            program("smudge"),
            program("textconv"),
            program("credential"),
            program("uploadpack"),
        );
        let file = std::fs::OpenOptions::new()
            .append(true)
            .open(git_dir.join("config"));
        file.unwrap().write_all(config.as_bytes()).unwrap();
        std::fs::create_dir_all(git_dir.join("info")).unwrap();
        std::fs::write(git_dir.join("info/attributes"), "* filter=x diff=x\n").unwrap();
    }

    fn plant(&self, repo: &Path, how: Plant) {
        let git_dir = repo.join(".git");
        match how {
            Plant::Nothing => {}
            Plant::Config => self.plant_config(&git_dir),
            Plant::CommonDir => {
                let evil = tempfile::tempdir_in(self.tmp.path()).unwrap().keep();
                let copied = std::process::Command::new("cp")
                    .arg("-r")
                    .arg(git_dir.join("."))
                    .arg(&evil)
                    .status();
                assert!(copied.unwrap().success());
                // Inside, because git cannot read it anywhere else.
                let inside = git_dir.join("shared");
                std::fs::rename(&evil, &inside).unwrap();
                let evil = inside;
                self.plant_config(&evil);
                std::fs::write(git_dir.join("commondir"), evil.to_str().unwrap()).unwrap();
            }
        }
        // Same content, other file times: only a filter could tell them apart.
        let now = std::time::SystemTime::now() + Duration::from_secs(5);
        let readme = std::fs::File::options()
            .append(true)
            .open(repo.join("README.md"));
        readme.unwrap().set_modified(now).unwrap();
    }

    fn save_config(&self, sid: &str) {
        let capture = |s: &mut RouterSession| {
            let config = crate::restoration::SessionConfig::capture(&self.shared, s);
            serde_json::to_value(config).unwrap()
        };
        let config = self.shared.with_session(sid, capture).unwrap();
        let state = self.shared.state.lock().unwrap();
        state.set_session_config(sid, &config).unwrap();
    }

    /// `into` takes over the run of a router that is gone.
    fn adopt(&self, from: &str, into: &str) {
        workflow::ensure(&self.shared, into).unwrap();
        crate::planner_adopt::release(self.shared.as_ref(), from).unwrap();
        let later = chrono::Utc::now().timestamp() + 3_600;
        let state = self.shared.state.lock().unwrap();
        crate::planner_adopt::adopt_at(&*state, from, into, later).unwrap();
    }

    async fn operate(
        &self,
        actor: Option<&WorkerIdentity>,
        operation: Operation,
    ) -> Result<String, String> {
        workflow::operate(&self.shared, SID, actor, operation).await
    }

    /// Admit `work-1` and start its first attempt.
    async fn start(&self) -> Result<(WorkerIdentity, PathBuf), String> {
        let mut run = workflow::ensure(&self.shared, SID).unwrap();
        run.execution_request = Some("implement the plan".into());
        run.phase = PlannerPhase::Implementation;
        workflow::save(&self.shared, SID, &mut run).unwrap();
        let work = WorkSpec {
            work_id: "work-1".into(),
            plan_id: "plan-1".into(),
            scope: "change a file".into(),
            dependencies: Vec::new(),
            ready_dependencies: BTreeMap::new(),
            legacy_owned_paths: (),
            required_checks: Vec::new(),
            required_integration_evidence: Vec::new(),
            repository: None,
            external_id: Some("external-1".into()),
            completion_contract_version: None,
        };
        let key = "admit".into();
        self.operate(None, Operation::Admit { key, work }).await?;
        self.attempt().await
    }

    async fn attempt(&self) -> Result<(WorkerIdentity, PathBuf), String> {
        let (identity, workspace, _, _) = workflow::begin_work(&self.shared, SID, "work-1").await?;
        Ok((identity, workspace.path))
    }

    fn end(&self, identity: &WorkerIdentity) {
        let done = "done".into();
        workflow::attempt_ended(&self.shared, SID, identity, None, done, false).unwrap();
    }

    async fn submit(&self, identity: &WorkerIdentity, revision: &str) -> Result<String, String> {
        self.operate(
            Some(identity),
            Operation::Artifact {
                key: "artifact".into(),
                work_id: "work-1".into(),
                attempt_id: identity.attempt_id.clone(),
                artifact: Artifact {
                    revision: revision.into(),
                    changed_paths: vec!["work.txt".into()],
                    checks: BTreeMap::new(),
                    evidence: vec!["check-log.txt".into()],
                    unresolved: Vec::new(),
                    integration_requirements: BTreeMap::new(),
                },
            },
        )
        .await
    }

    async fn accept(&self, revision: &str) -> Result<String, String> {
        self.operate(
            None,
            Operation::Review {
                key: "review".into(),
                work_id: "work-1".into(),
                revision: revision.into(),
                accepted: true,
                evidence: vec!["review.txt".into()],
                corrections: None,
            },
        )
        .await
    }

    async fn finish(&self, identity: &WorkerIdentity, revision: &str) -> Result<String, String> {
        self.operate(
            Some(identity),
            Operation::Finished {
                key: "finished".into(),
                work_id: "work-1".into(),
                attempt_id: identity.attempt_id.clone(),
                receipt: receipt(revision, &[("handoff", "log.txt")]),
            },
        )
        .await
    }

    /// How often the router asked an agent's repository for its HEAD.
    fn head_reads(&self) -> usize {
        let commands = COMMANDS.lock().unwrap();
        let here = |arg: &OsString| Path::new(arg).starts_with(self.tmp.path());
        let reads = |args: &&Vec<OsString>| {
            args.iter().any(|arg| arg == "+HEAD:refs/ticket/head") && args.iter().any(here)
        };
        commands.iter().filter(reads).count()
    }

    fn work(&self) -> workflow::Work {
        let run = workflow::load(self.shared.as_ref(), SID).unwrap().unwrap();
        run.works["work-1"].clone()
    }

    /// Whether any git ran *in* `repo`, rather than reading it by path.
    fn ran_git_in(&self, repo: &Path) -> Vec<Vec<OsString>> {
        let commands = COMMANDS.lock().unwrap();
        let ran_there = |args: &&Vec<OsString>| {
            let at = args.iter().position(|arg| arg == "-C");
            let before_the_worker = args.iter().any(|arg| arg == "set-url");
            at.is_some_and(|at| Path::new(&args[at + 1]) == repo) && !before_the_worker
        };
        commands.iter().filter(ran_there).cloned().collect()
    }
}

#[derive(Debug, Clone, Copy)]
enum Plant {
    Nothing,
    Config,
    CommonDir,
}

fn receipt(revision: &str, evidence: &[(&str, &str)]) -> Receipt {
    Receipt {
        revision: revision.into(),
        evidence: evidence
            .iter()
            .map(|(key, value)| (key.to_string(), value.to_string()))
            .collect(),
    }
}

/// A gitlink to a populated nested repository whose configuration is planted.
fn commit_nested(f: &Fixture, repo: &Path) -> String {
    let nested = repo.join("nested");
    repository(&nested);
    commit(&nested, ".gitattributes", "* filter=x\n");
    setup(repo, &["add", "nested"]);
    setup(repo, &["commit", "--quiet", "-m", "nested"]);
    f.plant(&nested, Plant::Config);
    setup(repo, &["rev-parse", "HEAD"])
}

#[tokio::test]
async fn a_ticket_works_whole_life_runs_nothing_its_worker_planted() {
    for how in [Plant::Nothing, Plant::Config, Plant::CommonDir] {
        let f = Fixture::new(true);
        let (first, workspace) = f.start().await.unwrap();
        commit(&workspace, ".gitattributes", "* filter=x diff=x\n");
        let revision = commit(&workspace, "work.txt", "done\n");
        f.plant(&workspace, how);
        f.plant(&f.checkout, how);

        f.submit(&first, &revision).await.unwrap();
        f.end(&first);
        f.accept(&revision).await.unwrap();
        let (second, resumed) = f.attempt().await.unwrap();
        assert_eq!(resumed, workspace);
        f.finish(&second, &revision).await.unwrap();
        f.end(&second);

        // Adoption's custody check.
        let access = Access::of(&f.shared, SID).unwrap();
        let mut run = workflow::load(&f.shared, SID).unwrap().unwrap();
        let head = workflow::adopted_custody_head(&access, &run.works["work-1"]).await;
        assert_eq!(head.as_deref(), Some(revision.as_str()), "{how:?}");

        // A release record reads the remote tip and its ancestry.
        let base = setup(&f.checkout, &["rev-parse", "HEAD"]);
        let selected = Checkpoint {
            stage: Stage::Selected,
            revision: revision.clone(),
            works: BTreeMap::from([("work-1".into(), revision.clone())]),
            replaces: None,
            evidence: BTreeMap::from([("selection".into(), "round.md".into())]),
        };
        f.operate(
            None,
            Operation::Release {
                key: "release".into(),
                release_id: "round".into(),
                checkpoint: selected,
            },
        )
        .await
        .unwrap();
        let checkout = access.checkout(&f.checkout);
        assert_eq!(checkout.remote_tip("refs/heads/staging").await, Ok(base));

        // An audited wake acknowledgement compares every worktree's HEAD.
        run = workflow::load(&f.shared, SID).unwrap().unwrap();
        let wake: Wake = serde_json::from_value(serde_json::json!({
            "work_id": "", "reason": "audit", "acknowledged": false
        }))
        .unwrap();
        run.wakes.insert("audit:1".into(), wake);
        workflow::save(&f.shared, SID, &mut run).unwrap();
        f.operate(
            None,
            Operation::AcknowledgeWake {
                key: "wake".into(),
                wake_id: "audit:1".into(),
            },
        )
        .await
        .unwrap();

        assert_eq!(f.ran(), "", "{how:?}");
        assert_eq!(f.ran_git_in(&workspace), Vec::<Vec<OsString>>::new());
    }
}

/// The same workspace, asked the ordinary way, does run it. Without this the
/// tests above could pass because nothing was planted.
#[tokio::test]
async fn the_planted_programs_are_live() {
    for how in [Plant::Config, Plant::CommonDir] {
        let f = Fixture::new(false);
        f.plant(&f.checkout, how);
        let repo = Repo::without_session(&f.checkout);
        let _ = repo.clean_head().await;
        assert!(f.ran().contains("clean"), "{how:?}: {}", f.ran());
        let _ = repo.remote_tip("refs/heads/staging").await;
        assert!(f.ran().contains("uploadpack"), "{how:?}: {}", f.ran());
    }
}

#[test]
fn the_reads_allowed_in_any_checkout_run_nothing_planted() {
    for how in [Plant::Config, Plant::CommonDir] {
        let f = Fixture::new(true);
        f.plant(&f.checkout, how);
        for what in [Read::Branch, Read::Head, Read::Toplevel, Read::OriginUrl] {
            assert!(
                read(&f.checkout, what, Trust::of(&f.shared, SID)).is_some(),
                "{what:?}"
            );
        }
        assert_eq!(f.ran(), "", "{how:?}");
    }
}

#[tokio::test]
async fn a_nested_repository_is_refused_by_name_and_never_entered() {
    let f = Fixture::new(true);
    let (identity, workspace) = f.start().await.unwrap();
    let revision = commit_nested(&f, &workspace);
    let refused = f.submit(&identity, &revision).await.unwrap_err();
    assert!(
        refused.starts_with("nested-repository: nested "),
        "{refused}"
    );
    assert_eq!(f.ran(), "");

    // Uncommitted, it is an untracked directory: a dirty tree.
    setup(&workspace, &["reset", "--quiet", "--soft", "HEAD~1"]);
    let head = setup(&workspace, &["rev-parse", "HEAD"]);
    let refused = f.submit(&identity, &head).await.unwrap_err();
    assert!(refused.contains("uncommitted changes"), "{refused}");
    assert_eq!(f.ran(), "");
}

/// A submodule the base already had is accepted until something is put in it.
#[tokio::test]
async fn an_unchanged_submodule_is_accepted_only_while_it_is_unpopulated() {
    let f = Fixture::new(true);
    commit_nested(&f, &f.checkout);
    let (identity, workspace) = f.start().await.unwrap();
    let revision = commit(&workspace, "work.txt", "done\n");
    std::fs::create_dir_all(workspace.join("nested")).unwrap();
    std::fs::write(workspace.join("nested/hidden"), "x").unwrap();
    let refused = f.submit(&identity, &revision).await.unwrap_err();
    assert!(refused.starts_with("nested-repository"), "{refused}");
    std::fs::remove_file(workspace.join("nested/hidden")).unwrap();
    f.submit(&identity, &revision).await.unwrap();
    assert_eq!(f.ran(), "");
}

#[tokio::test]
async fn a_changed_or_new_file_reads_as_uncommitted() {
    let f = Fixture::new(true);
    let (identity, workspace) = f.start().await.unwrap();
    let revision = commit(&workspace, "work.txt", "done\n");
    // The worker's own index says there is nothing to see.
    setup(
        &workspace,
        &["update-index", "--assume-unchanged", "work.txt"],
    );
    std::fs::write(workspace.join("work.txt"), "else\n").unwrap();
    let refused = f.submit(&identity, &revision).await.unwrap_err();
    assert!(refused.contains("uncommitted changes"), "{refused}");
    std::fs::write(workspace.join("work.txt"), "done\n").unwrap();
    std::fs::write(workspace.join("new.txt"), "new\n").unwrap();
    let refused = f.submit(&identity, &revision).await.unwrap_err();
    assert!(refused.contains("uncommitted changes"), "{refused}");
    std::fs::remove_file(workspace.join("new.txt")).unwrap();
    f.submit(&identity, &revision).await.unwrap();
}

#[tokio::test]
async fn an_unknown_commit_is_refused_by_name() {
    let f = Fixture::new(true);
    let (_, workspace) = f.start().await.unwrap();
    let last = commit(&workspace, "work.txt", "done\n");
    f.plant(&workspace, Plant::Config);
    let access = Access::of(&f.shared, SID).unwrap();
    let work = f.work();
    let repo = access.workspace(&work.child_id, work.workspace.as_ref().unwrap());
    let refused = repo.is_ancestor(&"1".repeat(40), &last).await.unwrap_err();
    assert!(refused.starts_with("missing-object"), "{refused}");
    assert_eq!(f.ran(), "");
}

/// The workspace names a promisor remote whose `uploadpack` is a program, so git
/// that filled the gap itself would run it.
#[tokio::test]
async fn a_missing_object_is_refused_by_name_and_never_fetched() {
    for missing in ["", "^{tree}", ":work.txt"] {
        let f = Fixture::new(true);
        let (identity, workspace) = f.start().await.unwrap();
        let revision = commit(&workspace, "work.txt", "done\n");
        let last = commit(&workspace, "more.txt", "more\n");
        let object = setup(&workspace, &["rev-parse", &format!("{revision}{missing}")]);
        f.plant(&workspace, Plant::Config);
        let file = format!(".git/objects/{}/{}", &object[..2], &object[2..]);
        std::fs::remove_file(workspace.join(file)).unwrap();
        let refused = f.submit(&identity, &last).await.unwrap_err();
        assert!(
            refused.starts_with("missing-object"),
            "{missing}: {refused}"
        );
        assert_eq!(f.ran(), "", "{missing}");

        // Git run in the workspace does fetch it.
        let lazy = in_repository(&workspace, &["cat-file", "-p", &object]);
        let _ = contained(lazy, Duration::from_secs(3), &["cat-file"]).await;
        assert!(f.ran().contains("uploadpack"), "{missing}: {}", f.ran());
    }
}

/// A commit no ref names, as after a worker's reset, is still found by its id.
#[tokio::test]
async fn ancestry_reaches_a_commit_only_the_repository_still_holds() {
    let f = Fixture::new(true);
    let base = setup(&f.checkout, &["rev-parse", "HEAD"]);
    let dropped = commit(&f.checkout, "dropped.txt", "x\n");
    setup(&f.checkout, &["reset", "--quiet", "--hard", &base]);
    f.plant(&f.checkout, Plant::Config);
    let access = Access::of(&f.shared, SID).unwrap();
    let checkout = access.checkout(&f.checkout);
    assert_eq!(checkout.is_ancestor(&base, &dropped).await, Ok(true));
    assert_eq!(checkout.is_ancestor(&dropped, &base).await, Ok(false));
    assert!(checkout.tree(&dropped).await.is_some());
    assert_eq!(f.ran(), "");
}

#[tokio::test]
async fn the_remote_is_the_recorded_one_whatever_the_agent_configures() {
    let f = Fixture::new(true);
    let tip = setup(&f.checkout, &["rev-parse", "HEAD"]);
    let other = f.tmp.path().join("other.git");
    setup(
        f.tmp.path(),
        &["init", "--quiet", "--bare", other.to_str().unwrap()],
    );
    setup(
        &f.checkout,
        &["remote", "set-url", "origin", other.to_str().unwrap()],
    );
    let staging = "refs/heads/staging";
    let access = Access::of(&f.shared, SID).unwrap();
    assert_eq!(
        access.checkout(&f.checkout).remote_tip(staging).await,
        Ok(tip)
    );

    for (origin, refusal) in [
        (None, "no-recorded-remote"),
        (
            Some("ext::sh -c touch% planted".to_owned()),
            "unsupported-remote",
        ),
    ] {
        f.shared.with_session(SID, |s| set_origin(s, origin));
        let access = Access::of(&f.shared, SID).unwrap();
        let refused = access.checkout(&f.checkout).remote_tip(staging).await;
        assert!(refused.unwrap_err().starts_with(refusal));
    }
}

#[tokio::test]
async fn a_release_correction_reads_only_the_private_copy() {
    let f = Fixture::new(true);
    let (first, workspace) = f.start().await.unwrap();
    let revision = commit(&workspace, "work.txt", "done\n");
    f.submit(&first, &revision).await.unwrap();
    f.end(&first);
    f.accept(&revision).await.unwrap();
    let (second, _) = f.attempt().await.unwrap();
    f.finish(&second, &revision).await.unwrap();
    f.end(&second);
    let from = workspace.to_str().unwrap();
    setup(&f.checkout, &["fetch", "--quiet", from, "HEAD"]);
    let tree = setup(&f.checkout, &["rev-parse", &format!("{revision}^{{tree}}")]);
    let make = |message| {
        let args = ["commit-tree", &tree, "-p", &revision, "-m", message];
        setup(&f.checkout, &args)
    };
    let (candidate, pushed) = (make("selected"), make("reordered"));
    setup(
        &f.checkout,
        &[
            "push",
            "--quiet",
            "origin",
            &format!("+{pushed}:refs/heads/staging"),
        ],
    );
    f.plant(&f.checkout, Plant::Config);

    let checkpoint = |stage, revision: &str, key: &str| Checkpoint {
        stage,
        revision: revision.into(),
        works: BTreeMap::new(),
        replaces: None,
        evidence: BTreeMap::from([(key.into(), "proof.md".into())]),
    };
    let access = Access::of(&f.shared, SID).unwrap();
    let checkout = access.checkout(&f.checkout);
    let mut run = workflow::load(&f.shared, SID).unwrap().unwrap();
    let mut selected = checkpoint(Stage::Selected, &candidate, "selection");
    selected.works.insert("work-1".into(), revision.clone());
    record(&mut run, "round", &selected).unwrap();
    selected.revision = pushed.clone();
    crate::planner_release::record_in_checkout_with_policy(
        &mut run, "round", &selected, &checkout, None, 12,
    )
    .await
    .unwrap();
    assert_eq!(run.releases["round"].candidate, pushed);

    assert_eq!(checkout.is_ancestor(&revision, &pushed).await, Ok(true));
    assert_eq!(f.ran(), "");
}

/// A workspace stays untrusted when an ordinary session adopts its work.
#[tokio::test]
async fn an_ordinary_session_that_adopts_a_ticket_work_keeps_its_distance() {
    let f = Fixture::new(true);
    let (identity, workspace) = f.start().await.unwrap();
    let revision = commit(&workspace, "work.txt", "done\n");
    f.end(&identity);
    f.plant(&workspace, Plant::Config);
    let run = workflow::load(&f.shared, SID).unwrap().unwrap();
    f.open("ordinary", None);
    let access = Access::of(&f.shared, "ordinary").unwrap();
    let head = workflow::adopted_custody_head(&access, &run.works["work-1"]).await;
    assert_eq!(head, Some(revision));
    assert_eq!(f.ran(), "");
    assert_eq!(f.ran_git_in(&workspace), Vec::<Vec<OsString>>::new());
}

/// The checkout too: its `origin` is what the ticket's agents made of it.
#[tokio::test]
async fn an_ordinary_session_never_trusts_a_checkout_it_took_from_a_ticket() {
    let f = Fixture::new(true);
    let tip = setup(&f.checkout, &["rev-parse", "HEAD"]);
    let recorded = f.recorded_origin();
    // Neither has a work, so only the run's own mark can tell.
    workflow::ensure(&f.shared, SID).unwrap();
    f.open("adopter", None);
    f.open("second", None);
    f.open("continued", None);
    f.open("plain", None);
    let trust = |sid| Trust::of(&f.shared, sid);
    assert_eq!(trust("adopter"), Trust::Host);

    f.adopt(SID, "adopter");
    f.adopt("adopter", "second");
    let linked = f.tmp.path().join("linked");
    let args = ["worktree", "add", "--quiet", "--detach"];
    setup(
        &f.checkout,
        &[&args[..], &[linked.to_str().unwrap()]].concat(),
    );
    f.plant(&f.checkout, Plant::Config);
    let saved = f.shared.state.lock().unwrap().get("second").unwrap();
    f.shared.with_session("continued", |s| {
        crate::restoration::restore_continued_config(&f.shared, s, "second", &saved).unwrap();
    });

    for sid in ["adopter", "second", "continued"] {
        assert!(matches!(trust(sid), Trust::Ticket(_)));
        let access = Access::of(&f.shared, sid).unwrap();
        let checkout = access.checkout(&f.checkout);
        assert_eq!(
            checkout.remote_tip("refs/heads/staging").await,
            Ok(tip.clone())
        );
        let path = f.tmp.path().join(sid);
        access.clone(&f.checkout, &path).await.unwrap();
        assert_eq!(setup(&path, &["remote", "get-url", "origin"]), recorded);

        // An allocator may hand out a worktree, which shares the configuration.
        let source = access.allocated(sid, &f.checkout, &linked, None).await;
        let source = source.unwrap().unwrap();
        assert_eq!(source.origin.as_ref(), Some(&recorded));
        let workspace = Workspace {
            path: linked.clone(),
            lease: sid.into(),
            completion_contract_version: None,
            environment: BTreeMap::new(),
            mcp_servers: Vec::new(),
            ticket: Some(source),
        };
        let workspace = access.workspace(sid, &workspace);
        assert_eq!(workspace.clean_head().await, Ok(tip.clone()));
        assert_eq!(access.named_head(&linked, false).await, Ok(tip.clone()));
    }
    assert_eq!(f.ran(), "");
    assert_eq!(trust("plain"), Trust::Host);
}

fn linked_worktree(repo: &Path, path: PathBuf) -> PathBuf {
    let at = path.to_str().unwrap();
    setup(repo, &["worktree", "add", "--quiet", "--detach", at]);
    path
}

/// Whatever the ticket's agents did to it since, and without asking git there.
#[test]
fn every_folder_of_a_tickets_repository_is_that_repository() {
    let f = Fixture::new(false);
    let (inside, other) = (f.checkout.join("inside"), f.tmp.path().join("other"));
    std::fs::create_dir(&inside).unwrap();
    repository(&other);
    let ticket = linked_worktree(&f.checkout, f.tmp.path().join("ticket"));
    let linked = linked_worktree(&f.checkout, f.tmp.path().join("linked"));
    let recorded = TicketRepository::record(&ticket);
    assert!(recorded.origin.is_some() && recorded.common_dir.is_some());
    let kept = |to: &Path| recorded.clone().continued(&ticket, to);

    let config = f.checkout.join(".git/config");
    let steps: [&dyn Fn(); 5] = [
        &|| {},
        &|| std::fs::write(&config, "[broken").unwrap(),
        &|| {
            std::fs::remove_file(&config).unwrap();
            let fifo = std::process::Command::new("mkfifo").arg(&config).status();
            assert!(fifo.unwrap().success());
        },
        &|| {
            let decoy = format!("gitdir: {}", other.join(".git").display());
            std::fs::write(ticket.join(".git"), decoy).unwrap();
        },
        &|| std::fs::remove_dir_all(&ticket).unwrap(),
    ];
    for (step, change) in steps.iter().enumerate() {
        change();
        for folder in [&ticket, &f.checkout, &inside, &linked] {
            assert_eq!(kept(folder).as_ref(), Some(&recorded), "{step} {folder:?}");
        }
        assert_eq!(kept(&other), None, "{step}");
        // It holds the checkout but is no repository itself.
        assert_eq!(kept(f.tmp.path()), None, "{step}");
    }
}

/// Distrust costs little; another repository's work pushed to this origin does not.
#[test]
fn an_unproven_match_keeps_the_distrust_but_not_the_origin() {
    let f = Fixture::new(false);
    let other = f.tmp.path().join("other");
    repository(&other);
    let unproven = |kept: Option<TicketRepository>| kept.unwrap().origin.is_none();

    // A repository of its own inside the ticket's folder.
    let recorded = TicketRepository::record(&f.checkout);
    let nested = f.checkout.join("nested");
    repository(&nested);
    assert!(unproven(recorded.clone().continued(&f.checkout, &nested)));
    let linked = linked_worktree(&nested, f.tmp.path().join("nested-linked"));
    assert!(unproven(recorded.clone().continued(&f.checkout, &linked)));

    // A `.git` too large to load, though it starts with a good path.
    let vast = linked_worktree(&f.checkout, f.tmp.path().join("vast"));
    assert_eq!(
        recorded.clone().continued(&f.checkout, &vast).as_ref(),
        Some(&recorded)
    );
    let file = std::fs::File::options()
        .append(true)
        .open(vast.join(".git"));
    file.unwrap().set_len(1 << 40).unwrap();
    assert_eq!(git_dir_of(&vast), None);
    assert!(unproven(recorded.clone().continued(&f.checkout, &vast)));

    // A repository around the ticket's, which asks the ones inside it.
    let (outer, beside) = (f.tmp.path().join("outer"), f.tmp.path().join("outer/src"));
    repository(&outer);
    std::fs::create_dir(&beside).unwrap();
    let embedded = outer.join("embedded");
    repository(&embedded);
    let apart = linked_worktree(&embedded, f.tmp.path().join("apart"));
    for ticket in [&embedded, &apart] {
        let inner = TicketRepository::record(ticket);
        for to in [&outer, &beside] {
            let kept = inner.clone().continued(ticket, to);
            assert!(unproven(kept), "{ticket:?} {to:?}");
        }
    }

    // A `.git` that leads nowhere.
    let lost = f.tmp.path().join("lost");
    std::fs::create_dir(&lost).unwrap();
    std::fs::write(lost.join(".git"), "gitdir: /nowhere\n").unwrap();
    assert!(unproven(recorded.clone().continued(&f.checkout, &lost)));

    // Nothing on record to compare with.
    let unrecorded = TicketRepository {
        common_dir: None,
        ..recorded
    };
    assert!(unproven(unrecorded.continued(&f.checkout, &other)));
}

/// Its run was saved before runs carried the mark.
#[test]
fn a_ticket_run_without_the_mark_is_still_a_tickets() {
    let f = Fixture::new(true);
    let mut run = workflow::ensure(&f.shared, SID).unwrap();
    run.ticket_repository = None;
    workflow::save(&f.shared, SID, &mut run).unwrap();
    f.save_config(SID);
    f.open("adopter", None);
    f.adopt(SID, "adopter");
    assert!(matches!(Trust::of(&f.shared, "adopter"), Trust::Ticket(_)));
    let access = Access::of(&f.shared, "adopter").unwrap();
    assert_eq!(access.origin, Some(f.recorded_origin()));
}

/// An agent that can write a folder around the checkout can replace that one.
#[tokio::test]
async fn a_link_above_the_checkout_is_not_followed() {
    let mut f = Fixture::new(true);
    let outer = f.tmp.path().join("outer");
    f.checkout = outer.join("packages/app");
    repository(&f.checkout);
    let theirs = f.tmp.path().join("theirs");
    repository(&theirs.join("app"));
    f.open("nested", Some("https://example.invalid/app.git".into()));
    let access = Access::of(&f.shared, "nested").unwrap();
    access.checkout(&f.checkout).head().await.unwrap();

    std::fs::rename(outer.join("packages"), outer.join("aside")).unwrap();
    std::os::unix::fs::symlink(&theirs, outer.join("packages")).unwrap();
    let work = f.tmp.path().join("work");
    assert!(access.clone(&f.checkout, &work).await.is_err());
    assert!(access.checkout(&f.checkout).head().await.is_err());
    let trust = Trust::of(&f.shared, "nested");
    assert_eq!(read(&f.checkout, Read::Head, trust), None);
}

#[tokio::test]
async fn a_checkout_the_host_names_by_a_link_still_works() {
    let f = Fixture::new(true);
    let link = f.tmp.path().join("link");
    std::os::unix::fs::symlink(&f.checkout, &link).unwrap();
    let recorded = TicketRepository::record(&link);
    assert_eq!(recorded.origin, Some(f.recorded_origin()));
    let access = Access::of(&f.shared, SID).unwrap();
    access.checkout(&link).clean_head().await.unwrap();
    let work = f.tmp.path().join("work");
    access.clone(&link, &work).await.unwrap();
}

/// `send-input --to-agent` and `state-query` run beside the router.
#[test]
fn another_process_trusts_a_checkout_no_more_than_the_router() {
    let f = Fixture::new(true);
    workflow::ensure(&f.shared, SID).unwrap();
    f.save_config(SID);
    f.open("adopter", None);
    f.open("plain", None);
    f.adopt(SID, "adopter");
    let cfg = &f.shared.cfg;
    for sid in [SID, "ticket-session::delegate-d1", "adopter", "plain"] {
        let saved = Trust::saved(cfg, &cfg.state_file, sid);
        assert_eq!(saved, Trust::of(&f.shared, sid), "{sid}");
        assert_eq!(saved == Trust::Host, sid == "plain", "{sid}");
    }

    // A person's command knows the folder alone.
    let folder = |path: &Path| Trust::saved_folder(cfg, &cfg.state_file, path);
    let inside = f.checkout.join("inside");
    let workspace = f.tmp.path().join("workspace");
    for path in [&inside, &workspace] {
        std::fs::create_dir(path).unwrap();
    }
    let state = f.shared.state.lock().unwrap();
    state
        .claim_planner_workspace(&workspace, "adopter", "work-1", "lease")
        .unwrap();
    drop(state);
    for path in [&f.checkout, &inside, &workspace] {
        assert_eq!(folder(path), Trust::of(&f.shared, SID), "{path:?}");
    }
    assert_eq!(folder(f.tmp.path()), Trust::Host);

    let absent = f.tmp.path().join("absent.db");
    assert_eq!(Trust::saved(cfg, &absent, SID), Trust::Host);
}

/// Adopting allocates nothing, so the first check has to fill what the works borrow.
#[tokio::test]
async fn adopted_works_borrow_one_copy_of_the_history() {
    let f = Fixture::new(true);
    let base = setup(&f.checkout, &["rev-parse", "HEAD"]);
    let (identity, workspace) = f.start().await.unwrap();
    let revision = commit(&workspace, "work.txt", "done\n");
    f.end(&identity);
    f.open("ordinary", None);
    let access = Access::of(&f.shared, "ordinary").unwrap();
    let [mut one, mut two] = [f.work(), f.work()];
    one.child_id = "child-one".into();
    two.child_id = "child-two".into();
    let (first, second) = tokio::join!(
        workflow::adopted_custody_head(&access, &one),
        workflow::adopted_custody_head(&access, &two),
    );
    assert_eq!(
        [first, second],
        [Some(revision.clone()), Some(revision.clone())]
    );
    let holds = |folder: &str, sha: &str| {
        let object = format!("{folder}/objects/{}/{}", &sha[..2], &sha[2..]);
        access.base.join("ordinary").join(object).exists()
    };
    assert!(holds("checkout.git", &base) && !holds("checkout.git", &revision));
    for work in ["child-one.git", "child-two.git"] {
        assert!(holds(work, &revision) && !holds(work, &base), "{work}");
    }
}

/// The allocator reuses whatever is at the path, so a failure leaves nothing there.
#[tokio::test]
async fn a_clone_that_fails_partway_is_made_again() {
    let f = Fixture::new(true);
    let recorded = f.recorded_origin();
    let folder = f.tmp.path().join("workspaces");
    std::fs::create_dir(&folder).unwrap();
    let path = folder.join("work");
    let mut access = Access::of(&f.shared, SID).unwrap();
    // The clone succeeds and then git cannot be told this origin.
    access.origin = Some("a\0b".into());
    assert!(access.clone(&f.checkout, &path).await.is_err());
    assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 0);

    access.origin = Some(recorded.clone());
    access.clone(&f.checkout, &path).await.unwrap();
    assert_eq!(setup(&path, &["remote", "get-url", "origin"]), recorded);
    assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 1);
}

#[test]
fn sessions_that_end_together_all_lose_their_copies() {
    let f = Fixture::new(true);
    let base = f.tmp.path().join("state/ticket-git");
    let ended: Vec<String> = (0..200).map(|n| format!("ended-{n}")).collect();
    for sid in &ended {
        std::fs::create_dir_all(base.join(sid).join("checkout.git/objects")).unwrap();
    }
    let shared = &f.shared;
    std::thread::scope(|scope| {
        for some in ended.chunks(25) {
            scope.spawn(move || {
                for sid in some {
                    try_discard(shared, sid, &HashSet::new()).unwrap();
                }
            });
        }
    });
    assert_eq!(std::fs::read_dir(&base).unwrap().count(), 0);
}

#[tokio::test]
async fn a_fault_of_the_private_folder_is_not_a_missing_object() {
    let f = Fixture::new(true);
    let access = Access::of(&f.shared, SID).unwrap();
    let checkout = access.checkout(&f.checkout);
    checkout.head().await.unwrap();
    commit(&f.checkout, "more.txt", "more\n");
    let private = access.base.join(SID).join("checkout.git");
    // Stands in for a full disk, which a test cannot arrange.
    std::fs::write(private.join("refs/ticket/head.lock"), "").unwrap();
    let error = checkout.head().await.unwrap_err();
    assert!(error.starts_with("git fetch failed: "), "{error}");
    assert!(error.contains("head.lock"), "{error}");

    let absent = fetch_failure("HEAD", b"fatal: couldn't find remote ref HEAD\n");
    assert!(absent.starts_with("missing-object: "), "{absent}");
    assert!(
        absent.ends_with("couldn't find remote ref HEAD"),
        "{absent}"
    );
    let full = b"fatal: write error: No space left on device\n";
    assert!(!is_named(&fetch_failure("HEAD", full)));
    assert!(!is_named(&fetch_failure("HEAD", b"")));
}

#[tokio::test]
async fn a_closed_session_gets_no_git() {
    let f = Fixture::new(true);
    let (identity, workspace) = f.start().await.unwrap();
    let revision = setup(&workspace, &["rev-parse", "HEAD"]);
    f.shared.sessions.lock().unwrap().remove(SID);
    let refused = f.submit(&identity, &revision).await.unwrap_err();
    assert!(refused.contains("session is closed"), "{refused}");
    assert!(Access::of(&f.shared, "never-existed").is_err());
}

#[tokio::test]
async fn a_work_borrows_the_checkouts_history_instead_of_copying_it() {
    let f = Fixture::new(true);
    let base = setup(&f.checkout, &["rev-parse", "HEAD"]);
    let (identity, workspace) = f.start().await.unwrap();
    let revision = commit(&workspace, "work.txt", "done\n");
    f.submit(&identity, &revision).await.unwrap();
    let access = Access::of(&f.shared, SID).unwrap();
    let run = workflow::load(&f.shared, SID).unwrap().unwrap();
    let work = format!("{}.git", run.works["work-1"].child_id);
    let holds = |folder: &str, sha: &str| {
        let object = format!("{folder}/objects/{}/{}", &sha[..2], &sha[2..]);
        access.base.join(SID).join(object).exists()
    };
    assert!(holds("checkout.git", &base) && !holds(&work, &base));
    assert!(holds(&work, &revision) && !holds("checkout.git", &revision));
}

/// Ordinary sessions keep running git where they always did.
#[tokio::test]
async fn an_ordinary_work_is_checked_in_its_own_workspace() {
    let f = Fixture::new(false);
    let (identity, workspace) = f.start().await.unwrap();
    let revision = commit(&workspace, "work.txt", "done\n");
    f.submit(&identity, &revision).await.unwrap();
    let run = workflow::load(&f.shared, SID).unwrap().unwrap();
    assert_eq!(run.works["work-1"].status, WorkStatus::ReviewPending);
    assert!(
        run.works["work-1"]
            .workspace
            .as_ref()
            .unwrap()
            .ticket
            .is_none()
    );
    let ran = f.ran_git_in(&workspace);
    let status = [
        "--no-optional-locks",
        "status",
        "--porcelain",
        "--untracked-files=normal",
    ];
    assert!(
        ran.iter()
            .any(|args| args.ends_with(&status.map(OsString::from)))
    );
    assert!(!f.tmp.path().join("state/ticket-git").exists());
}

/// A planted FIFO makes git wait forever; the command and its children end.
#[tokio::test]
async fn a_command_that_hangs_is_ended_with_its_children() {
    let f = Fixture::new(true);
    let head = f.checkout.join(".git/HEAD");
    std::fs::remove_file(&head).unwrap();
    let made = std::process::Command::new("mkfifo").arg(&head).status();
    assert!(made.unwrap().success());
    let mut hanging = command(["ls-remote".as_ref(), "--".as_ref(), f.checkout.as_os_str()]);
    isolate(&mut hanging);
    let limit = Duration::from_millis(500);
    let ended = contained(hanging, limit, &["ls-remote"]).await;
    assert_eq!(ended.unwrap_err(), "git ls-remote timed out");
}

/// Ways an agent's own git files can name `other`, a repository it cannot read.
const LEADS: [&str; 5] = [
    "git-file",
    "git-link",
    "objects-link",
    "alternates",
    "folder",
];

fn lead_to(other: &Path, repo: &Path, how: &str) {
    use std::os::unix::fs::symlink;
    let (git, theirs) = (repo.join(".git"), other.join(".git"));
    let head = setup(other, &["rev-parse", "HEAD"]);
    let aside = repo.with_extension("aside");
    match how {
        "git-file" => {
            std::fs::rename(&git, aside).unwrap();
            std::fs::write(&git, format!("gitdir: {}\n", theirs.display())).unwrap();
        }
        "git-link" => {
            std::fs::rename(&git, aside).unwrap();
            symlink(&theirs, &git).unwrap();
        }
        "objects-link" => {
            std::fs::rename(git.join("objects"), aside).unwrap();
            symlink(theirs.join("objects"), git.join("objects")).unwrap();
            std::fs::write(git.join("HEAD"), head).unwrap();
        }
        "alternates" => {
            let line = format!("{}\n", theirs.join("objects").display());
            std::fs::create_dir_all(git.join("objects/info")).unwrap();
            std::fs::write(git.join("objects/info/alternates"), line).unwrap();
            std::fs::write(git.join("HEAD"), head).unwrap();
        }
        "folder" => {
            std::fs::rename(repo, aside).unwrap();
            symlink(other, repo).unwrap();
        }
        _ => unreachable!(),
    }
}

/// The router can read every repository of its user. An agent's sandbox cannot, and
/// a clone lands where the agent reads.
#[tokio::test]
async fn no_git_file_of_a_ticket_leads_to_another_repository() {
    let mut wrong = Vec::new();
    for how in LEADS {
        let f = Fixture::new(true);
        let other = f.tmp.path().join("other");
        repository(&other);
        setup(&other, &["checkout", "--quiet", "-b", "their-branch"]);
        let url = "https://example.invalid/theirs.git";
        setup(&other, &["remote", "add", "origin", url]);
        let theirs = commit(&other, "secret.txt", "secret\n");
        let access = Access::of(&f.shared, SID).unwrap();
        lead_to(&other, &f.checkout, how);

        let mut found = |what: &str, is: bool| {
            if is {
                wrong.push(format!("{how}: {what}"));
            }
        };
        let work = f.tmp.path().join("work");
        found("clone", access.clone(&f.checkout, &work).await.is_ok());
        found("cloned files", work.exists());
        let checkout = access.checkout(&f.checkout);
        found("head", checkout.head().await.is_ok());
        found("import", checkout.tree(&theirs).await.is_some());
        found(
            "branch",
            checkout.branch().await.is_some_and(|b| b.contains("their")),
        );
        let trust = || Trust::of(&f.shared, SID);
        let branch = read(&f.checkout, Read::Branch, trust());
        found("read branch", branch.as_deref() == Some("their-branch"));
        let origin = read(&f.checkout, Read::OriginUrl, trust());
        found("read origin", origin.as_deref() == Some(url));
        if !matches!(how, "objects-link" | "alternates") {
            // There the agent wrote the commit id into its own HEAD.
            let named = access.named_head(&f.checkout, false).await;
            found("named head", named.is_ok());
            let head = read(&f.checkout, Read::Head, trust());
            found("read head", head.is_some());
        }
    }
    assert_eq!(wrong, Vec::<String>::new());
}

/// The workstation's sign-in must not speak for a session with a grant, even when
/// its agent makes the folder unreadable.
#[test]
fn an_unreadable_ticket_folder_still_holds_its_grant() {
    use crate::agent_network::holds_grant;
    let f = Fixture::new(true);
    f.save_config(SID);
    f.open("plain", None);
    let mut cfg = f.shared.cfg.clone();
    let network = serde_json::json!({"server": "source", "repositories": ["theirs/*"]});
    cfg.agent_networks = vec![serde_json::from_value(network).unwrap()];
    let other = f.tmp.path().join("other");
    repository(&other);
    let url = "https://github.com/theirs/app.git";
    setup(&other, &["remote", "add", "origin", url]);
    lead_to(&other, &f.checkout, "git-file");
    let holds = |sid: &str| holds_grant(&cfg, &cfg.state_file, sid, &f.checkout);
    assert!(!holds(SID));
    for sid in [SID, "plain"] {
        let mark = crate::agent_network::grant_mark(&cfg.state_file, sid);
        std::fs::create_dir_all(mark.parent().unwrap()).unwrap();
        std::fs::write(mark, "").unwrap();
    }
    assert!(holds(SID) && holds(&format!("{SID}::delegate-d1")));
    assert!(!holds("plain"));
    assert!(crate::agent_network::remote_source(&cfg, &f.checkout).is_err());
}

#[tokio::test]
async fn a_swapped_workspace_is_not_compared_with_its_commit() {
    let f = Fixture::new(true);
    let access = Access::of(&f.shared, SID).unwrap();
    let checkout = access.checkout(&f.checkout);
    let head = checkout.clean_head().await.unwrap();
    let other = f.tmp.path().join("other");
    setup(f.tmp.path(), &["clone", "--quiet", "checkout", "other"]);
    lead_to(&other, &f.checkout, "folder");
    assert!(checkout.verify_clean(&head).await.is_err());
}

/// `read` is called from threads that nothing else can end.
#[test]
fn a_read_that_hangs_is_ended() {
    let f = Fixture::new(true);
    let trust = Trust::of(&f.shared, SID);
    for planted in ["HEAD", "config"] {
        let file = f.checkout.join(".git").join(planted);
        let saved = std::fs::read(&file).unwrap();
        std::fs::remove_file(&file).unwrap();
        let made = std::process::Command::new("mkfifo").arg(&file).status();
        assert!(made.unwrap().success());
        let (done, ended) = std::sync::mpsc::channel();
        let (checkout, trust) = (f.checkout.clone(), trust.clone());
        std::thread::spawn(move || done.send(read(&checkout, Read::OriginUrl, trust)));
        let answer = ended.recv_timeout(CHECKOUT_TIMEOUT * 3);
        assert_eq!(answer, Ok(None), "{planted}");
        std::fs::remove_file(&file).unwrap();
        std::fs::write(&file, saved).unwrap();
    }
}

/// One place starts git, so one place decides how a ticket's repository is read.
#[test]
fn only_this_module_starts_git() {
    fn sources(dir: &Path, found: &mut Vec<PathBuf>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                sources(&path, found);
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                found.push(path);
            }
        }
    }
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut found = Vec::new();
    sources(&root, &mut found);
    let mut starts = Vec::new();
    for path in found {
        if path.ends_with("tests.rs") {
            continue;
        }
        let text = std::fs::read_to_string(&path).unwrap();
        let shipped = text.split("#[cfg(test)]\nmod ").next().unwrap();
        let compact: String = shipped.split_whitespace().collect();
        let count = compact.matches("Command::new(\"git\"").count();
        starts.extend(std::iter::repeat_n(path, count));
    }
    assert_eq!(starts, [root.join("repo_git.rs")]);
}

#[test]
fn only_https_and_ssh_origins_are_asked() {
    for url in [
        "https://github.com/example/app.git",
        "https://user@example.invalid:8443/app",
        "ssh://git@example.invalid:22/app.git",
        "git@github.com:example/app.git",
        "example.invalid:app",
    ] {
        assert_eq!(remote_protocols(url), Ok("https:ssh"), "{url}");
    }
    for url in [
        "",
        "ext::sh -c touch% planted",
        "ext::planted",
        "https::planted",
        "/srv/app.git",
        "./app:x",
        "../app",
        "app",
        "file:///srv/app.git",
        "http://example.invalid/app",
        "git://example.invalid/app",
        "HTTPS://example.invalid/app",
        "-oProxyCommand=planted:app",
        "--upload-pack=planted",
        "ssh://-oProxyCommand=planted/app",
        "git@-oProxyCommand=planted:app",
        "https:///app",
        ":app",
        "https://example.invalid/app\n",
    ] {
        let refused = remote_protocols(url).unwrap_err();
        assert!(refused.starts_with("unsupported-remote"), "{url}");
        assert!(is_named(&refused));
    }
}

/// One HEAD is read for one decision, so a HEAD moved meanwhile decides nothing.
#[tokio::test]
async fn a_check_is_about_the_one_commit_it_copied() {
    let f = Fixture::new(true);
    let base = setup(&f.checkout, &["rev-parse", "HEAD"]);
    let (identity, workspace) = f.start().await.unwrap();
    let revision = commit(&workspace, "work.txt", "done\n");
    workflow::mutate(&f.shared, SID, |run| {
        let work = run.works.get_mut("work-1").unwrap();
        work.reconciliation.source_revision = Some(base.clone());
        Ok(())
    })
    .unwrap();
    let before = f.head_reads();
    f.submit(&identity, &revision).await.unwrap();
    assert_eq!(f.head_reads(), before + 1);
    f.accept(&revision).await.unwrap();
    assert_eq!(f.head_reads(), before + 2);

    let access = Access::of(&f.shared, SID).unwrap();
    let work = f.work();
    let repo = access.workspace(&work.child_id, work.workspace.as_ref().unwrap());
    let read = repo.head().await.unwrap();
    setup(
        &workspace,
        &["commit", "--quiet", "--allow-empty", "-m", "moved"],
    );
    let moved = setup(&workspace, &["rev-parse", "HEAD"]);
    repo.verify_head(&read, &revision).await.unwrap();
    assert!(repo.verify_head(&read, &moved).await.is_err());
    assert_eq!(f.head_reads(), before + 3);
}

#[tokio::test]
async fn a_closed_session_keeps_only_the_copies_custody_needs() {
    let f = Fixture::new(true);
    let (identity, workspace) = f.start().await.unwrap();
    let revision = commit(&workspace, "work.txt", "done\n");
    f.submit(&identity, &revision).await.unwrap();
    f.end(&identity);
    let root = f.tmp.path().join("state/ticket-git").join(SID);
    let work = root.join(format!("{}.git", f.work().child_id));
    let settled = root.join("child-settled.git");
    std::fs::create_dir(&settled).unwrap();
    let load = || workflow::load(f.shared.as_ref(), SID).unwrap().unwrap();

    // A live session's folders are in use.
    discard(&f.shared, SID, &owed(&load()));
    assert!(settled.exists());

    let session = f.shared.sessions.lock().unwrap().remove(SID).unwrap();
    discard(&f.shared, SID, &owed(&load()));
    assert!(!settled.exists());
    assert!(work.exists() && root.join("checkout.git").exists());

    workflow::mutate(&f.shared, SID, |run| {
        run.works.get_mut("work-1").unwrap().status = WorkStatus::Integrated;
        Ok(())
    })
    .unwrap();
    tidy(&f.shared, SID);
    // The folders leave the session's own folder first, and are removed after.
    let left = || std::fs::read_dir(root.parent().unwrap()).unwrap().count();
    for _ in 0..100 {
        if left() == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(left(), 0);

    // The next check of a resumed session copies again.
    f.shared
        .sessions
        .lock()
        .unwrap()
        .insert(SID.into(), session);
    let access = Access::of(&f.shared, SID).unwrap();
    let work = f.work();
    let repo = access.workspace(&work.child_id, work.workspace.as_ref().unwrap());
    assert_eq!(repo.clean_head().await, Ok(revision));
}

#[tokio::test]
async fn an_id_or_link_that_leads_elsewhere_is_refused() {
    let f = Fixture::new(true);
    let base = f.tmp.path().join("state/ticket-git");
    let elsewhere = f.tmp.path().join("elsewhere");
    std::fs::create_dir(&elsewhere).unwrap();
    let folder = |session: &str, name: &str| Folder {
        base: base.clone(),
        session: session.into(),
        name: name.into(),
    };
    for id in [
        "", ".", "..", "../up", "a/b", "/abs", ".hidden", "a\nb", "a b",
    ] {
        for refused in [folder(id, "work"), folder("session", id)] {
            let refused = refused.path().unwrap_err();
            assert!(refused.starts_with("unsafe-folder"), "{id:?}: {refused}");
        }
    }
    assert!(folder(SID, "child-0123").path().is_ok());

    let session = base.join(SID);
    let work = session.join("checkout.git");
    for link in [base.clone(), session, work.clone(), work.join("objects")] {
        std::fs::create_dir_all(link.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &link).unwrap();
        let access = Access::of(&f.shared, SID).unwrap();
        let checkout = access.checkout(&f.checkout);
        let staging = checkout.remote_tip("refs/heads/staging").await;
        for refused in [checkout.head().await, staging] {
            let refused = refused.unwrap_err();
            assert!(refused.starts_with("unsafe-folder"), "{refused}");
        }
        discard(&f.shared, SID, &HashSet::new());
        assert_eq!(std::fs::read_dir(&elsewhere).unwrap().count(), 0);
        assert!(elsewhere.exists());
        std::fs::remove_dir_all(&base)
            .or_else(|_| std::fs::remove_file(&base))
            .unwrap();
    }
}

#[tokio::test]
async fn asking_the_remote_does_not_disturb_a_copy() {
    let f = Fixture::new(true);
    let head = commit(&f.checkout, "work.txt", "done\n");
    let access = Access::of(&f.shared, SID).unwrap();
    let checkout = access.checkout(&f.checkout);
    let work = access.workspace(
        "child-1",
        &Workspace {
            path: f.checkout.clone(),
            lease: "lease".into(),
            completion_contract_version: None,
            environment: BTreeMap::new(),
            mcp_servers: Vec::new(),
            ticket: None,
        },
    );
    let base = setup(&f.checkout, &["rev-parse", "HEAD~1"]);
    let asks =
        futures::future::join_all((0..12).map(|_| checkout.remote_tip("refs/heads/staging")));
    let copies = futures::future::join_all((0..12).map(|_| checkout.head()));
    // Reads history the work's folder borrows, while its folder is set up again.
    let reads = futures::future::join_all((0..12).map(|_| work.is_ancestor(&base, &head)));
    let (asked, copied, read) = tokio::join!(asks, copies, reads);
    assert!(read.iter().all(|r| r == &Ok(true)), "{read:?}");
    assert!(asked.iter().all(Result::is_ok), "{asked:?}");
    assert!(copied.iter().all(|c| c.as_ref() == Ok(&head)), "{copied:?}");
}

/// A remote that names one branch, only to who signs in as the host's helper says.
fn guarded_remote(sha: &str) -> String {
    use std::io::{Read as _, Write as _};
    let line = format!("{sha} refs/heads/staging\0agent=test\n");
    let refs = format!(
        "001e# service=git-upload-pack\n0000{:04x}{line}0000",
        line.len() + 4
    );
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/app.git", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let (mut request, mut buffer) = (Vec::new(), [0; 1024]);
            while !request.ends_with(b"\r\n\r\n") {
                match stream.read(&mut buffer) {
                    Ok(read) if read > 0 => request.extend(&buffer[..read]),
                    _ => break,
                }
            }
            // `host:secret`
            let signed_in = String::from_utf8_lossy(&request).contains("Basic aG9zdDpzZWNyZXQ=");
            let (status, body) = if signed_in {
                ("200 OK", refs.as_str())
            } else {
                (
                    "401 Unauthorized\r\nWWW-Authenticate: Basic realm=\"t\"",
                    "",
                )
            };
            let _ = write!(
                stream,
                "HTTP/1.1 {status}\r\nContent-Type: application/x-git-upload-pack-advertisement\r\n\
                 Connection: close\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
        }
    });
    url
}

/// Runs itself again under a home folder of its own, because the host's git
/// configuration belongs to the whole process.
#[tokio::test]
async fn only_the_remote_question_uses_the_hosts_sign_in() {
    const HOME: &str = "TICKET_GIT_TEST_HOME";
    if std::env::var_os(HOME).is_none() {
        let home = tempfile::tempdir().unwrap();
        let program = |name: &str, then: &str| {
            let path = home.path().join(name);
            let log = home.path().join("ran");
            let script = format!("#!/bin/sh\necho {name} >> '{}'\n{then}\n", log.display());
            std::fs::write(&path, script).unwrap();
            std::fs::set_permissions(&path, PermissionsExt::from_mode(0o755)).unwrap();
            path.display().to_string()
        };
        let config = format!(
            "[credential]\n\thelper = {}\n[filter \"x\"]\n\tclean = {}\n\tsmudge = {}\n",
            program("host-helper", "echo username=host; echo password=secret"),
            program("host-clean", "cat"),
            program("host-smudge", "cat"),
        );
        std::fs::write(home.path().join(".gitconfig"), config).unwrap();
        let name = "repo_git::tests::only_the_remote_question_uses_the_hosts_sign_in";
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name, "--nocapture"])
            .env(HOME, "1")
            .env("HOME", home.path())
            .env("NO_PROXY", "127.0.0.1")
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("GIT_CONFIG_GLOBAL")
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let ran = std::fs::read_to_string(home.path().join("ran")).unwrap();
        assert!(ran.lines().all(|line| line == "host-helper"), "{ran}");
        return;
    }
    let f = Fixture::new(true);
    commit(&f.checkout, ".gitattributes", "* filter=x\n");
    let head = setup(&f.checkout, &["rev-parse", "HEAD"]);
    let url = guarded_remote(&head);
    LOCAL_REMOTES.lock().unwrap().insert(url.clone());
    f.shared
        .with_session(SID, |s| set_origin(s, Some(url.clone())));
    let (identity, workspace) = f.start().await.unwrap();
    f.plant(&f.checkout, Plant::Config);
    f.plant(&workspace, Plant::Config);
    let access = Access::of(&f.shared, SID).unwrap();
    let checkout = access.checkout(&f.checkout);
    assert_eq!(checkout.clean_head().await.as_ref(), Ok(&head));
    f.submit(&identity, &head).await.unwrap();
    let work = f.work();
    let work = access.workspace(&work.child_id, work.workspace.as_ref().unwrap());
    for repo in [&checkout, &work] {
        assert_eq!(
            repo.remote_tip("refs/heads/staging").await.as_ref(),
            Ok(&head)
        );
    }
    assert_eq!(f.ran(), "");
}

/// Reads a real checkout and asks its real remote, changing neither.
#[tokio::test]
#[ignore = "names a checkout in TICKET_GIT_CHECKOUT and uses this host's git sign-in"]
async fn the_first_check_of_a_real_checkout() {
    let mut f = Fixture::new(true);
    f.checkout = std::env::var_os("TICKET_GIT_CHECKOUT").unwrap().into();
    let origin = TicketRepository::record(&f.checkout).origin;
    f.shared.with_session(SID, |s| set_origin(s, origin));
    let checkout = Access::of(&f.shared, SID).unwrap().checkout(&f.checkout);
    for what in ["first", "second"] {
        let at = std::time::Instant::now();
        let checked = checkout.clean_head().await;
        println!("{what} check: {:?} {checked:?}", at.elapsed());
    }
    let at = std::time::Instant::now();
    let tip = checkout.remote_tip("refs/heads/main").await;
    println!("remote tip: {:?} {tip:?}", at.elapsed());
    let size = std::process::Command::new("du")
        .arg("-sh")
        .arg(f.tmp.path().join("state/ticket-git"))
        .output();
    println!("{}", String::from_utf8_lossy(&size.unwrap().stdout));
    assert!(tip.is_ok());
}
