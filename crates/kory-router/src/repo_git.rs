//! Every git process the router starts. Nothing else in this crate runs git.
//!
//! The agents of a ticket session can write its checkout and its workers'
//! workspaces, `.git` included, and the router runs outside their isolation. Git
//! run *in* such a repository obeys its configuration, which can name programs:
//! `status` runs a clean filter, a missing object starts a promisor fetch,
//! `ls-remote origin` runs the remote's `uploadpack`. So for a ticket session the
//! router copies the commits into a bare repository of its own
//! (`<state dir>/ticket-git/<session>/<work>.git`) and asks its questions there.
//! The workspace is only a source of objects and, for the clean-tree check, a
//! directory of files. The remote is the URL saved when the session was created,
//! before any agent ran. Ordinary sessions run git in their repository.

use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::planner_workflow::Workspace;
use crate::session::Shared;

/// Every router git call runs without fsmonitor. Chordzy 2026-11-19: a host-wide
/// `core.fsmonitor=true` started a daemon per worktree, and two router git calls on
/// worker trees waited on one for 22 minutes. That hung the parent's `planner_workflow`
/// call and held a worktree's index.lock.
const NO_FSMONITOR: [&str; 2] = ["-c", "core.fsmonitor=false"];

/// An agent can plant a FIFO where git expects a file, so these must end.
const PRIVATE_TIMEOUT: Duration = Duration::from_secs(300);
const REMOTE_TIMEOUT: Duration = Duration::from_secs(10);
const CHECKOUT_TIMEOUT: Duration = Duration::from_secs(5);

const MISSING_OBJECT: &str = "missing-object";
const NESTED_REPOSITORY: &str = "nested-repository";
const NO_RECORDED_REMOTE: &str = "no-recorded-remote: this ticket session has no origin URL \
     saved from before its agent started";
const HEAD_CHANGED: &str = "workspace HEAD changed; submit its current artifact for fresh review";
const DIRTY: &str =
    "workspace has uncommitted changes; reviewed artifact is not the current workspace";

/// The private folder for the session's own checkout.
const CHECKOUT: &str = "checkout.git";
const HEAD_REF: &str = "refs/ticket/head";

/// Saved with a workspace allocated for a ticket session, so its repository stays
/// untrusted when another session adopts the work.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TicketSource {
    origin: Option<String>,
    /// HEAD before the worker first ran. Only its submodules are expected.
    base: Option<String>,
}

#[cfg(test)]
static COMMANDS: Mutex<Vec<Vec<OsString>>> = Mutex::new(Vec::new());

fn command<S: AsRef<OsStr>>(args: impl IntoIterator<Item = S>) -> std::process::Command {
    let mut command = std::process::Command::new("git");
    command.args(NO_FSMONITOR).args(args).stdin(Stdio::null());
    #[cfg(test)]
    COMMANDS
        .lock()
        .unwrap()
        .push(command.get_args().map(OsStr::to_owned).collect());
    command
}

fn in_repository(path: &Path, args: &[&str]) -> std::process::Command {
    let mut all = vec![OsStr::new("-C"), path.as_os_str()];
    all.extend(args.iter().map(OsStr::new));
    command(all)
}

/// The reads that start no program whatever the repository's configuration says,
/// so they may run in any checkout. Keep the regression test with this list.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Read {
    Branch,
    Head,
    Toplevel,
    OriginUrl,
}

impl Read {
    fn args(self) -> &'static [&'static str] {
        match self {
            Self::Branch => &["rev-parse", "--abbrev-ref", "HEAD"],
            Self::Head => &["rev-parse", "HEAD"],
            Self::Toplevel => &["rev-parse", "--show-toplevel"],
            Self::OriginUrl => &["remote", "get-url", "origin"],
        }
    }
}

pub(crate) fn read(cwd: &Path, what: Read) -> Option<String> {
    let output = in_repository(cwd, what.args())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let text = String::from_utf8(output.stdout).ok()?.trim().to_string();
    (output.status.success() && !text.is_empty()).then_some(text)
}

/// How the router may use the repositories of one session.
pub(crate) struct Access {
    root: PathBuf,
    ticket: bool,
    origin: Option<String>,
}

impl Access {
    #[cfg(test)]
    pub(crate) fn ordinary() -> Self {
        Self {
            root: PathBuf::new(),
            ticket: false,
            origin: None,
        }
    }

    /// Refuses a session that is not live: nothing then shows whether it was a ticket.
    pub(crate) fn of(shared: &Shared, sid: &str) -> Result<Self, String> {
        let (ticket, origin) = shared
            .with_session(sid, |s| {
                (
                    crate::dispatch_authorization::protected(shared, s),
                    s.ticket_origin.clone(),
                )
            })
            .ok_or("the session is closed, so the router runs no git for it")?;
        Ok(Self {
            root: private_root(shared, sid)?,
            ticket,
            origin,
        })
    }

    pub(crate) fn workspace(&self, child_id: &str, workspace: &Workspace) -> Repo {
        let source = workspace.ticket.as_ref();
        let private = (self.ticket || source.is_some()).then(|| Private {
            dir: self.root.join(format!("{child_id}.git")),
            lender: Some(self.root.join(CHECKOUT)),
            origin: match source {
                Some(source) => source.origin.clone(),
                None => self.origin.clone(),
            },
            base: source.and_then(|source| source.base.clone()),
        });
        Repo {
            path: workspace.path.clone(),
            limit: None,
            private,
        }
    }

    pub(crate) fn checkout(&self, cwd: &Path) -> Repo {
        Repo {
            path: cwd.to_owned(),
            limit: Some(CHECKOUT_TIMEOUT),
            private: self.ticket.then(|| Private {
                dir: self.root.join(CHECKOUT),
                lender: None,
                origin: self.origin.clone(),
                base: None,
            }),
        }
    }

    /// What to save with a workspace the allocator returned. `previous` keeps the
    /// first base: by a second allocation a worker has already run there.
    pub(crate) async fn allocated(
        &self,
        child_id: &str,
        checkout: &Path,
        path: &Path,
        previous: Option<&Workspace>,
    ) -> Result<Option<TicketSource>, String> {
        let known = previous.and_then(|workspace| workspace.ticket.clone());
        if !self.ticket && known.is_none() {
            host(path, &["rev-parse", "--show-toplevel"], None).await?;
            return Ok(None);
        }
        if self.ticket {
            // Once per session, so each work copies only its own commits. A work
            // that finds nothing to borrow copies everything.
            let _ = self.checkout(checkout).head().await;
        }
        let private = Private {
            dir: self.root.join(format!("{child_id}.git")),
            lender: Some(self.root.join(CHECKOUT)),
            origin: None,
            base: None,
        };
        let head = private.head(path).await?;
        Ok(Some(known.unwrap_or_else(|| TicketSource {
            origin: self.origin.clone(),
            base: previous.is_none().then_some(head),
        })))
    }

    /// The commit a worktree is on, by its own account.
    pub(crate) async fn named_head(&self, path: &Path) -> Result<String, String> {
        if !self.ticket {
            return host(path, &["rev-parse", "--verify", "HEAD"], None).await;
        }
        let listed = list_workspace_head(path).await?;
        listed
            .lines()
            .find_map(|line| line.strip_suffix("\tHEAD").filter(|sha| full_sha(sha)))
            .map(str::to_owned)
            .ok_or_else(|| "workspace HEAD names no commit".into())
    }
}

/// Clone a session's checkout for a worker that has not started, and give it the
/// checkout's upstream: pushing must never target the parent's non-bare checkout.
pub(crate) async fn clone(cwd: &Path, path: &Path) -> Result<(), String> {
    let args: [&OsStr; 5] = [
        "clone".as_ref(),
        "--no-hardlinks".as_ref(),
        "--quiet".as_ref(),
        cwd.as_ref(),
        path.as_ref(),
    ];
    let output = tokio::process::Command::from(command(args))
        .output()
        .await
        .map_err(|e| e.to_string())?;
    if !output.status.success() {
        return Err(format!(
            "cannot allocate isolated clone: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    match host(cwd, &["remote", "get-url", "origin"], None).await {
        Ok(origin) => host(path, &["remote", "set-url", "origin", &origin], None).await?,
        Err(_) => host(path, &["remote", "remove", "origin"], None).await?,
    };
    Ok(())
}

fn private_root(shared: &Shared, sid: &str) -> Result<PathBuf, String> {
    let state = std::path::absolute(&shared.cfg.state_file).map_err(|e| e.to_string())?;
    let parent = state
        .parent()
        .ok_or("state DB requires a parent directory")?;
    Ok(parent.join("ticket-git").join(sid))
}

/// Remove a deleted session's private folders.
pub(crate) fn forget(shared: &Shared, sid: &str) {
    if let Ok(root) = private_root(shared, sid)
        && root.exists()
    {
        tokio::task::spawn_blocking(move || {
            if let Err(error) = std::fs::remove_dir_all(&root) {
                tracing::warn!(%error, "cannot remove a deleted ticket session's git folder");
            }
        });
    }
}

/// One repository, asked in the way its session allows.
pub(crate) struct Repo {
    path: PathBuf,
    limit: Option<Duration>,
    private: Option<Private>,
}

struct Private {
    dir: PathBuf,
    /// Another folder of the router's own, to read objects from.
    lender: Option<PathBuf>,
    origin: Option<String>,
    base: Option<String>,
}

impl Repo {
    /// For the library's path-only release functions, which no session calls.
    pub(crate) fn without_session(path: &Path) -> Self {
        Self {
            path: path.to_owned(),
            limit: Some(CHECKOUT_TIMEOUT),
            private: None,
        }
    }

    async fn host(&self, args: &[&str]) -> Result<String, String> {
        host(&self.path, args, self.limit).await
    }

    pub(crate) async fn head(&self) -> Result<String, String> {
        match &self.private {
            Some(private) => private.head(&self.path).await,
            None => self.host(&["rev-parse", "HEAD"]).await,
        }
    }

    /// HEAD, when nothing in the work tree differs from it.
    pub(crate) async fn clean_head(&self) -> Result<String, String> {
        let head = self.head().await?;
        self.verify_clean(&head).await?;
        Ok(head)
    }

    pub(crate) async fn verify_revision(&self, revision: &str) -> Result<(), String> {
        if self.head().await? != revision {
            return Err(HEAD_CHANGED.into());
        }
        self.verify_clean(revision).await
    }

    async fn verify_clean(&self, head: &str) -> Result<(), String> {
        let changes = match &self.private {
            Some(private) => private.changes(&self.path, head).await?,
            None => {
                self.host(&[
                    "--no-optional-locks",
                    "status",
                    "--porcelain",
                    "--untracked-files=normal",
                ])
                .await?
            }
        };
        if changes.is_empty() {
            Ok(())
        } else {
            Err(DIRTY.into())
        }
    }

    /// An error only when a ticket's repository lacks one of the commits.
    pub(crate) async fn is_ancestor(
        &self,
        ancestor: &str,
        descendant: &str,
    ) -> Result<bool, String> {
        let args = ["merge-base", "--is-ancestor", ancestor, descendant];
        let Some(private) = &self.private else {
            return Ok(self.host(&args).await.is_ok());
        };
        private.import(&self.path, ancestor).await?;
        private.import(&self.path, descendant).await?;
        let output = private.output(&args).await?;
        match output.status.code() {
            Some(0) => Ok(true),
            Some(1) => Ok(false),
            _ => Err(missing(ancestor)),
        }
    }

    pub(crate) async fn head_carries(&self, revision: &str) -> Result<bool, String> {
        match &self.private {
            Some(private) => {
                let head = private.head(&self.path).await?;
                self.is_ancestor(revision, &head).await
            }
            None => self.is_ancestor(revision, "HEAD").await,
        }
    }

    pub(crate) async fn tree(&self, revision: &str) -> Option<String> {
        let args = ["show", "-s", "--format=%T", revision, "--"];
        let tree = match &self.private {
            Some(private) => {
                private.import(&self.path, revision).await.ok()?;
                private.text(&args).await.ok()?
            }
            None => self.host(&args).await.ok()?,
        };
        full_sha(&tree).then_some(tree)
    }

    /// The branch HEAD is on, as `refs/heads/…`.
    pub(crate) async fn branch(&self) -> Option<String> {
        let branch = match &self.private {
            Some(_) => list_workspace_head(&self.path)
                .await
                .ok()?
                .lines()
                .find_map(|line| line.strip_prefix("ref: ")?.strip_suffix("\tHEAD"))?
                .to_owned(),
            None => self.host(&["symbolic-ref", "--quiet", "HEAD"]).await.ok()?,
        };
        branch.starts_with("refs/heads/").then_some(branch)
    }

    /// Where the remote's `branch` is now, read from the remote itself: a stale
    /// tracking ref can hide a changed branch.
    pub(crate) async fn remote_tip(&self, branch: &str) -> Result<String, String> {
        let listed = match &self.private {
            Some(private) => private.list_remote(branch).await?,
            None => {
                let limit = self.limit.or(Some(REMOTE_TIMEOUT));
                let args = ["ls-remote", "--exit-code", "--refs", "origin", branch];
                host(&self.path, &args, limit).await?
            }
        };
        listed
            .split_once('\t')
            .filter(|(sha, name)| full_sha(sha) && *name == branch)
            .map(|(sha, _)| sha.to_owned())
            .ok_or_else(|| "the remote does not name one tip for this branch".into())
    }
}

/// Run git in a repository that no ticket's agent can write.
async fn host(path: &Path, args: &[&str], limit: Option<Duration>) -> Result<String, String> {
    let mut command = tokio::process::Command::from(in_repository(path, args));
    command.kill_on_drop(true);
    if limit.is_some() {
        command.env("GIT_TERMINAL_PROMPT", "0");
    }
    let run = command.output();
    let output = match limit {
        Some(limit) => tokio::time::timeout(limit, run)
            .await
            .map_err(|_| timed_out(args))?,
        None => run.await,
    }
    .map_err(|e| e.to_string())?;
    text(args, output)
}

fn text(args: &[&str], output: std::process::Output) -> Result<String, String> {
    if !output.status.success() {
        return Err(format!(
            "git {} failed: {}",
            args.first().unwrap_or(&""),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

fn timed_out(args: &[&str]) -> String {
    format!("git {} timed out", args.first().unwrap_or(&""))
}

fn missing(what: &str) -> String {
    format!("{MISSING_OBJECT}: {what} and its history cannot be copied from the repository")
}

/// Whether the error is a ticket session's own refusal.
pub(crate) fn is_named(error: &str) -> bool {
    [MISSING_OBJECT, NESTED_REPOSITORY, NO_RECORDED_REMOTE]
        .iter()
        .any(|name| error.starts_with(name))
}

pub(crate) fn full_sha(sha: &str) -> bool {
    sha.len() == 40 && sha.bytes().all(|b| b.is_ascii_hexdigit())
}

/// The router's own environment and the host's configuration must not redirect a
/// private command or give it a program to run.
fn isolate(command: &mut std::process::Command) {
    for (name, _) in std::env::vars_os() {
        let git = name.to_str().is_some_and(|name| name.starts_with("GIT_"));
        if git && name != "GIT_EXEC_PATH" {
            command.env_remove(name);
        }
    }
    command
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_ATTR_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_ALLOW_PROTOCOL", "file");
}

/// Its own process group, killed when it ends or times out: `fetch` starts
/// `upload-pack`, which can outlive it.
async fn contained(
    mut command: std::process::Command,
    limit: Duration,
    name: &[&str],
) -> Result<std::process::Output, String> {
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut command = tokio::process::Command::from(command);
    command.kill_on_drop(true);
    #[cfg(unix)]
    command.process_group(0);
    let child = command.spawn().map_err(|e| e.to_string())?;
    let _process = crate::transport::DownstreamPidGuard::new(child.id());
    tokio::time::timeout(limit, child.wait_with_output())
        .await
        .map_err(|_| timed_out(name))?
        .map_err(|e| e.to_string())
}

/// `upload-pack` reads the repository's configuration but honours no program from
/// it: `uploadpack.packObjectsHook` counts only in the host's own configuration.
async fn list_workspace_head(path: &Path) -> Result<String, String> {
    let args: [&OsStr; 5] = [
        "ls-remote".as_ref(),
        "--symref".as_ref(),
        "--".as_ref(),
        path.as_ref(),
        "HEAD".as_ref(),
    ];
    let mut command = command(args);
    isolate(&mut command);
    command.current_dir("/");
    let name = ["ls-remote"];
    text(&name, contained(command, PRIVATE_TIMEOUT, &name).await?)
}

/// One user of a private folder at a time: they share its refs and index.
fn folder_lock(dir: &Path) -> Arc<tokio::sync::Mutex<()>> {
    static LOCKS: LazyLock<Mutex<HashMap<PathBuf, Arc<tokio::sync::Mutex<()>>>>> =
        LazyLock::new(Mutex::default);
    let mut locks = LOCKS.lock().unwrap();
    locks.retain(|_, lock| Arc::strong_count(lock) > 1);
    locks.entry(dir.to_owned()).or_default().clone()
}

impl Private {
    fn command<S: AsRef<OsStr>>(&self, args: &[S]) -> std::process::Command {
        let mut all = vec![OsStr::new("--git-dir"), self.dir.as_os_str()];
        all.extend(args.iter().map(AsRef::as_ref));
        let mut command = command(all);
        isolate(&mut command);
        command.current_dir(&self.dir);
        command
    }

    async fn output(&self, args: &[&str]) -> Result<std::process::Output, String> {
        contained(self.command(args), PRIVATE_TIMEOUT, args).await
    }

    async fn text(&self, args: &[&str]) -> Result<String, String> {
        text(args, self.output(args).await?)
    }

    async fn create(&self) -> Result<(), String> {
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder.create(&self.dir).map_err(|e| e.to_string())?;
        self.text(&["init", "--quiet", "--bare", "--template="])
            .await?;
        if let Some(objects) = self.lender.as_ref().map(|dir| dir.join("objects"))
            && objects.is_dir()
        {
            let info = self.dir.join("objects/info");
            std::fs::create_dir_all(&info).map_err(|e| e.to_string())?;
            let line = [objects.as_os_str().as_encoded_bytes(), b"\n"].concat();
            std::fs::write(info.join("alternates"), line).map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    /// Copy `what` and its history from `source` to the private ref `to`.
    async fn fetch(&self, source: &Path, what: &str, to: &str) -> Result<(), String> {
        let refspec = format!("+{what}:{to}");
        // Version 2 serves a commit by its id, also one that no ref names.
        let args: [&OsStr; 13] = [
            "-c".as_ref(),
            "protocol.version=2".as_ref(),
            "-c".as_ref(),
            "gc.auto=0".as_ref(),
            "fetch".as_ref(),
            "--quiet".as_ref(),
            "--no-tags".as_ref(),
            "--no-recurse-submodules".as_ref(),
            "--no-write-fetch-head".as_ref(),
            "--no-auto-maintenance".as_ref(),
            "--".as_ref(),
            source.as_ref(),
            refspec.as_ref(),
        ];
        let output = contained(self.command(&args), PRIVATE_TIMEOUT, &["fetch"]).await?;
        if !output.status.success() {
            return Err(missing(what));
        }
        Ok(())
    }

    async fn head(&self, source: &Path) -> Result<String, String> {
        let lock = folder_lock(&self.dir);
        let _held = lock.lock().await;
        self.create().await?;
        self.fetch(source, "HEAD", HEAD_REF).await?;
        let commit = format!("{HEAD_REF}^{{commit}}");
        self.text(&["rev-parse", "--verify", &commit]).await
    }

    async fn import(&self, source: &Path, revision: &str) -> Result<(), String> {
        if !full_sha(revision) {
            return Err(missing("a revision that is not a full commit SHA"));
        }
        let lock = folder_lock(&self.dir);
        let _held = lock.lock().await;
        self.create().await?;
        let commit = format!("{revision}^{{commit}}");
        if self.text(&["cat-file", "-e", &commit]).await.is_ok() {
            return Ok(());
        }
        let to = format!("refs/ticket/commits/{revision}");
        self.fetch(source, revision, &to).await
    }

    /// What differs between `head` and the files in `tree`. The folder's own
    /// configuration defines no filter, so `.gitattributes` has none to start.
    async fn changes(&self, tree: &Path, head: &str) -> Result<String, String> {
        self.refuse_nested(tree, head).await?;
        let lock = folder_lock(&self.dir);
        let _held = lock.lock().await;
        // `status` also compares the index with this folder's HEAD.
        self.text(&["update-ref", "--no-deref", "HEAD", head])
            .await?;
        let mut work_tree = OsString::from("--work-tree=");
        work_tree.push(tree);
        // `--reset` keeps the file times of unchanged entries, so only what
        // changed since the last check is hashed again. Without `-u` it writes
        // the index alone, never the work tree.
        let name = ["read-tree"];
        let args: [&OsStr; 4] = [
            &work_tree,
            "read-tree".as_ref(),
            "--reset".as_ref(),
            head.as_ref(),
        ];
        let output = contained(self.command(&args), PRIVATE_TIMEOUT, &name).await?;
        text(&name, output)?;
        let args: [&OsStr; 5] = [
            &work_tree,
            "status".as_ref(),
            "--porcelain".as_ref(),
            "--untracked-files=normal".as_ref(),
            "--ignore-submodules=all".as_ref(),
        ];
        let name = ["status"];
        let output = contained(self.command(&args), PRIVATE_TIMEOUT, &name).await?;
        text(&name, output)
    }

    /// `status` must not enter a nested repository, because that runs its filters.
    /// So only submodules the base already had are accepted, and only unpopulated.
    async fn refuse_nested(&self, tree: &Path, head: &str) -> Result<(), String> {
        let links = self.gitlinks(head).await?;
        if links.is_empty() {
            return Ok(());
        }
        let expected = match &self.base {
            Some(base) => self.gitlinks(base).await?,
            None => HashMap::new(),
        };
        for (path, commit) in links {
            if expected.get(&path) != Some(&commit) || !unpopulated(&tree.join(&path)) {
                return Err(format!(
                    "{NESTED_REPOSITORY}: {} holds a repository the router does not check",
                    path.display()
                ));
            }
        }
        Ok(())
    }

    async fn gitlinks(&self, commit: &str) -> Result<HashMap<PathBuf, String>, String> {
        let args = ["ls-tree", "-r", "-z", "--full-tree", commit];
        let output = self.output(&args).await?;
        if !output.status.success() {
            return Err(missing(commit));
        }
        let entries = output.stdout.split(|byte| *byte == 0);
        Ok(entries
            .filter_map(|entry| {
                let entry = entry.strip_prefix(b"160000 commit ")?;
                let tab = entry.iter().position(|byte| *byte == b'\t')?;
                let commit = String::from_utf8_lossy(&entry[..tab]).into_owned();
                Some((os_path(&entry[tab + 1..]), commit))
            })
            .collect())
    }

    /// With the host's configuration, which holds its credentials for the remote.
    async fn list_remote(&self, branch: &str) -> Result<String, String> {
        let origin = self.origin.as_deref().ok_or(NO_RECORDED_REMOTE)?;
        self.create().await?;
        let mut command = command([
            OsStr::new("--git-dir"),
            self.dir.as_os_str(),
            "ls-remote".as_ref(),
            "--exit-code".as_ref(),
            "--refs".as_ref(),
            "--".as_ref(),
            origin.as_ref(),
            branch.as_ref(),
        ]);
        command
            .current_dir(&self.dir)
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .env("GIT_TERMINAL_PROMPT", "0")
            // Never `ext::`, which is a command line.
            .env("GIT_ALLOW_PROTOCOL", "file:git:http:https:ssh");
        let output = contained(command, REMOTE_TIMEOUT, &["ls-remote"]).await?;
        if !output.status.success() {
            return Err("the recorded remote did not answer for this branch".into());
        }
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
    }
}

fn unpopulated(path: &Path) -> bool {
    match std::fs::symlink_metadata(path) {
        Ok(found) if found.is_dir() => {
            std::fs::read_dir(path).is_ok_and(|mut entries| entries.next().is_none())
        }
        Ok(_) => false,
        Err(error) => error.kind() == std::io::ErrorKind::NotFound,
    }
}

#[cfg(unix)]
fn os_path(bytes: &[u8]) -> PathBuf {
    PathBuf::from(<OsStr as std::os::unix::ffi::OsStrExt>::from_bytes(bytes))
}

#[cfg(not(unix))]
fn os_path(bytes: &[u8]) -> PathBuf {
    PathBuf::from(String::from_utf8_lossy(bytes).into_owned())
}

#[cfg(test)]
mod tests;
