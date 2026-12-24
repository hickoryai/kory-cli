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
            session.ticket_origin = ticket;
        }
        let state = self.shared.state.lock().unwrap();
        state.upsert(sid.into(), persisted);
        drop(state);
        let mut sessions = self.shared.sessions.lock().unwrap();
        sessions.insert(sid.into(), session);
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
            assert!(read(&f.checkout, what).is_some(), "{what:?}");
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
async fn a_missing_object_is_refused_by_name_and_never_fetched() {
    let f = Fixture::new(true);
    let (identity, workspace) = f.start().await.unwrap();
    let absent = "1".repeat(40);
    let access = Access::of(&f.shared, SID).unwrap();
    let revision = commit(&workspace, "work.txt", "done\n");
    let last = commit(&workspace, "more.txt", "more\n");
    f.plant(&workspace, Plant::Config);
    let run = workflow::load(&f.shared, SID).unwrap().unwrap();
    let work = &run.works["work-1"];
    let repo = access.workspace(&work.child_id, work.workspace.as_ref().unwrap());
    let refused = repo.is_ancestor(&absent, &last).await.unwrap_err();
    assert!(refused.starts_with("missing-object"), "{refused}");

    let object = format!(".git/objects/{}/{}", &revision[..2], &revision[2..]);
    std::fs::remove_file(workspace.join(object)).unwrap();
    // Not the copy an earlier check already made.
    std::fs::remove_dir_all(&access.root).unwrap();
    let refused = f.submit(&identity, &last).await.unwrap_err();
    assert!(refused.starts_with("missing-object"), "{refused}");
    assert_eq!(f.ran(), "");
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
            "the recorded remote",
        ),
    ] {
        f.shared.with_session(SID, |s| s.ticket_origin = origin);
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
        access.root.join(object).exists()
    };
    assert!(holds(CHECKOUT, &base) && !holds(&work, &base));
    assert!(holds(&work, &revision) && !holds(CHECKOUT, &revision));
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
