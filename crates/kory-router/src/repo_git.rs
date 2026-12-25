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
//! before any agent ran, and only the command that asks it reads the host's git
//! configuration, for its sign-in. Ordinary sessions run git in their repository.
//!
//! Those agents can also make their git files name another repository, so each
//! git process that reads their folders is confined to them (`confine`), and does
//! not run where it cannot be.

use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::io::{ErrorKind, Read as _};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};

#[cfg(target_os = "linux")]
mod landlock;

use crate::planner_adopt::RunStore as _;
use crate::planner_workflow::{PlannerRun, WorkStatus, Workspace};
use crate::session::{RouterSession, Shared};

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
const UNSUPPORTED_REMOTE: &str = "unsupported-remote: the origin URL saved for this ticket session \
     is not an https or ssh address";
const CLOSED: &str = "the session is closed, so the router runs no git for it";
const UNSAFE_FOLDER: &str = "unsafe-folder";
const HEAD_CHANGED: &str = "workspace HEAD changed; submit its current artifact for fresh review";
const DIRTY: &str =
    "workspace has uncommitted changes; reviewed artifact is not the current workspace";

/// The private folder for the session's own checkout.
const CHECKOUT: &str = "checkout";
const HEAD_REF: &str = "refs/ticket/head";

/// Saved with a workspace allocated for a ticket session, so its repository stays
/// untrusted when another session adopts the work.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TicketSource {
    origin: Option<String>,
    /// HEAD before the worker first ran. Only its submodules are expected.
    base: Option<String>,
}

/// The repository a ticket's agents could write, recorded before the first of them
/// ran. Kept by the ticket, and by a session or run that took over its checkout.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TicketRepository {
    folder: PathBuf,
    /// Holds the configuration every worktree of the repository obeys.
    common_dir: Option<PathBuf>,
    pub(crate) origin: Option<String>,
}

impl TicketRepository {
    pub(crate) fn record(checkout: &Path) -> Self {
        let recorded = Self {
            folder: real(checkout),
            common_dir: common_dir(checkout),
            origin: None,
        };
        let trust = Trust::Ticket(recorded.folders());
        Self {
            origin: read(checkout, Read::OriginUrl, trust),
            ..recorded
        }
    }

    /// Where all of its git data is.
    fn folders(&self) -> Vec<PathBuf> {
        let folder = std::iter::once(&self.folder);
        folder.chain(&self.common_dir).cloned().collect()
    }

    /// For a ticket of a router that recorded nothing. Asking now would ask its agents.
    pub(crate) fn unrecorded(checkout: &Path) -> Self {
        Self {
            folder: real(checkout),
            common_dir: None,
            origin: None,
        }
    }

    pub(crate) fn of(shared: &Shared, session: &RouterSession) -> Option<Self> {
        let ticket = || crate::dispatch_authorization::protected(shared, session);
        let recorded = session.ticket_repository.clone();
        recorded.or_else(|| ticket().then(|| Self::unrecorded(&session.cwd)))
    }

    /// What a session in `to` keeps of this when it continues one in `from`. `None`
    /// only when `to` is surely another repository. The origin stays only when it
    /// is surely this one: workers push there.
    pub(crate) fn continued(self, from: &Path, to: &Path) -> Option<Self> {
        let (from, to) = (real(from), real(to));
        if from == to {
            return Some(self);
        }
        let found = git_dirs(&to);
        let same = match (&self.common_dir, found.first()) {
            (Some(ours), Some((_, Some(dir)))) => {
                dir == ours || dir.starts_with(ours.join("worktrees"))
            }
            _ => false,
        };
        if same {
            return Some(self);
        }
        // `status` in an outer repository also runs in the ones it holds, so a
        // repository around any of these counts as much as one inside.
        let mut written = vec![&self.folder, &from];
        written.extend(&self.common_dir);
        let overlaps = |path: &PathBuf| {
            let mut written = written.iter();
            written.any(|ours| path.starts_with(ours) || ours.starts_with(path))
        };
        let related = |(root, dir): &(PathBuf, Option<PathBuf>)| {
            overlaps(root) || dir.as_ref().is_none_or(overlaps)
        };
        let unsure = written.iter().any(|ours| to.starts_with(ours))
            || (self.common_dir.is_none() && !found.is_empty())
            || found.iter().any(related);
        unsure.then_some(Self {
            origin: None,
            ..self
        })
    }
}

fn real(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_owned())
}

/// Each folder with a `.git`, from `path` upwards, and where that leads; `None` for
/// one that cannot be followed. Starts no git: broken configuration would silence it
/// and a planted FIFO would hang it.
fn git_dirs(path: &Path) -> Vec<(PathBuf, Option<PathBuf>)> {
    let present =
        path.ancestors()
            .filter(|root| match std::fs::symlink_metadata(root.join(".git")) {
                Ok(_) => true,
                Err(e) => !matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory),
            });
    present
        .map(|root| (root.to_owned(), git_dir_of(root)))
        .collect()
}

/// The folder every worktree of the repository at `path` shares.
fn common_dir(path: &Path) -> Option<PathBuf> {
    let git = git_dirs(path).into_iter().next()?.1?;
    match one_path(&git.join("commondir")) {
        Some(shared) => std::fs::canonicalize(git.join(shared.trim())).ok(),
        None => Some(git),
    }
}

/// The file holds one path. An agent can make it any size.
const GIT_FILE_LIMIT: u64 = 16 * 1024;

fn git_dir_of(root: &Path) -> Option<PathBuf> {
    let entry = root.join(".git");
    if entry.is_dir() {
        return std::fs::canonicalize(entry).ok();
    }
    let text = one_path(&entry)?;
    let target = text.strip_prefix("gitdir:")?.trim();
    std::fs::canonicalize(root.join(target)).ok()
}

fn one_path(file: &Path) -> Option<String> {
    let file = std::fs::File::options()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(file)
        .ok()?;
    let found = file.metadata().ok()?;
    if !found.is_file() || found.len() > GIT_FILE_LIMIT {
        return None;
    }
    // It can grow after the check.
    let mut text = String::new();
    file.take(GIT_FILE_LIMIT + 1)
        .read_to_string(&mut text)
        .ok()?;
    (text.len() as u64 <= GIT_FILE_LIMIT).then_some(text)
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

/// One value of a git configuration file, which git only parses. The ticket
/// launcher calls this before it forks, so it must start no thread.
#[cfg(target_os = "linux")]
pub(crate) fn config_value(file: &Path, key: &str) -> Option<String> {
    let args = ["config", "--file"].map(OsStr::new).into_iter();
    let output = command(args.chain([file.as_os_str(), "--get".as_ref(), key.as_ref()]))
        .current_dir("/")
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let value = String::from_utf8(output.stdout).ok()?.trim().to_owned();
    (!value.is_empty()).then_some(value)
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

/// Whether git may read the host's own configuration as well. Never in a folder a
/// ticket's agents write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Trust {
    Host,
    /// Git may read only the folder it is asked about and these, the ticket's
    /// repository as it was recorded.
    Ticket(Vec<PathBuf>),
}

impl Trust {
    /// How the router may treat the folder where session or delegate `sid` works.
    /// An ordinary session can hold a ticket's checkout or workspaces.
    pub(crate) fn of(shared: &Shared, sid: &str) -> Self {
        let owner = crate::session_input::delegate_parent(sid).unwrap_or(sid);
        Self::in_checkout(written_checkout(shared, owner))
    }

    /// `of` for a command that runs beside the router and has only its saved state.
    pub(crate) fn saved(cfg: &crate::config::Config, state_file: &Path, sid: &str) -> Self {
        use crate::state::StateStore;
        if StateStore::state_absent(state_file) {
            return Self::Host;
        }
        let owner = crate::session_input::delegate_parent(sid).unwrap_or(sid);
        let store = StateStore::open_readonly(state_file, cfg.retention());
        let store = store.map_err(|e| e.to_string());
        Self::in_checkout(store.and_then(|store| saved_checkout(&store, owner)))
    }

    /// `saved` for a person's command, which has a folder and no session.
    pub(crate) fn saved_folder(cfg: &crate::config::Config, state_file: &Path, cwd: &Path) -> Self {
        use crate::state::StateStore;
        if StateStore::state_absent(state_file) {
            return Self::Host;
        }
        let store = StateStore::open_readonly(state_file, cfg.retention());
        let written = store.map_err(|e| e.to_string()).and_then(|store| {
            for sid in store.ticket_folder_holders(cwd)? {
                if let Some(repository) = saved_checkout(&store, &sid)? {
                    return Ok(Some(repository));
                }
            }
            Ok(None)
        });
        Self::in_checkout(written)
    }

    fn in_checkout(written: Result<Option<TicketRepository>, String>) -> Self {
        match written {
            Ok(None) => Self::Host,
            Ok(Some(repository)) => Self::Ticket(repository.folders()),
            Err(_) => Self::Ticket(Vec::new()),
        }
    }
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

pub(crate) fn read(cwd: &Path, what: Read, trust: Trust) -> Option<String> {
    let mut command = in_repository(cwd, what.args());
    command.stderr(Stdio::null());
    let output = match trust {
        Trust::Host => command.output().ok()?,
        Trust::Ticket(folders) => {
            confine(&mut command, &reach(cwd, &folders), None).ok()?;
            bounded(command, CHECKOUT_TIMEOUT)?
        }
    };
    let text = String::from_utf8(output.stdout).ok()?.trim().to_string();
    (output.status.success() && !text.is_empty()).then_some(text)
}

/// `contained` for a caller that cannot wait on a future.
fn bounded(mut command: std::process::Command, limit: Duration) -> Option<std::process::Output> {
    use std::os::unix::process::CommandExt as _;
    let child = command
        .process_group(0)
        .stdout(Stdio::piped())
        .spawn()
        .ok()?;
    let _process = crate::transport::DownstreamPidGuard::new(Some(child.id()));
    let (done, ended) = std::sync::mpsc::channel();
    // Reads what git writes, and reaps it, also after the limit.
    std::thread::spawn(move || done.send(child.wait_with_output()));
    ended.recv_timeout(limit).ok()?.ok()
}

/// Set when a ticket's agents could write the checkout of the live session `sid`:
/// it is a ticket, continues one, or adopted a run that carries the mark.
fn written_checkout(shared: &Shared, sid: &str) -> Result<Option<TicketRepository>, String> {
    let own = shared
        .with_session(sid, |s| TicketRepository::of(shared, s))
        .ok_or(CLOSED)?;
    if own.is_some() {
        return Ok(own);
    }
    let run = crate::planner_workflow::load(shared, sid)?;
    Ok(run.and_then(|run| run.ticket_repository))
}

/// `written_checkout` of a saved session.
fn saved_checkout(
    store: &crate::state::StateStore,
    sid: &str,
) -> Result<Option<TicketRepository>, String> {
    let own = store.ticket_repository(sid)?;
    if own.is_some() {
        return Ok(own);
    }
    Ok(store.load(sid)?.and_then(|run| run.ticket_repository))
}

/// How the router may use the repositories of one session.
pub(crate) struct Access {
    /// `<state dir>/ticket-git`
    base: PathBuf,
    session: String,
    cwd: PathBuf,
    /// A ticket's agents could write the checkout. A workspace made from it may
    /// share its configuration, so that is no safer.
    written: bool,
    origin: Option<String>,
    /// The ticket's repository as recorded. Its workspaces may share its git data.
    folders: Vec<PathBuf>,
}

impl Access {
    #[cfg(test)]
    pub(crate) fn ordinary() -> Self {
        Self {
            base: PathBuf::new(),
            session: String::new(),
            cwd: PathBuf::new(),
            written: false,
            origin: None,
            folders: Vec::new(),
        }
    }

    /// Refuses a session that is not live: nothing then shows whether it was a ticket.
    pub(crate) fn of(shared: &Shared, sid: &str) -> Result<Self, String> {
        let checkout = written_checkout(shared, sid)?;
        let cwd = shared.with_session(sid, |s| s.cwd.clone());
        Ok(Self {
            base: private_base(shared)?,
            session: sid.to_owned(),
            cwd: cwd.ok_or(CLOSED)?,
            written: checkout.is_some(),
            folders: checkout
                .as_ref()
                .map(TicketRepository::folders)
                .unwrap_or_default(),
            origin: checkout.and_then(|checkout| checkout.origin),
        })
    }

    fn folder(&self, name: &str) -> Folder {
        Folder {
            base: self.base.clone(),
            session: self.session.clone(),
            name: name.to_owned(),
        }
    }

    fn lender(&self) -> Option<Lender> {
        Some(Lender {
            folder: self.folder(CHECKOUT),
            checkout: self.cwd.clone(),
        })
    }

    pub(crate) fn workspace(&self, child_id: &str, workspace: &Workspace) -> Repo {
        let source = workspace.ticket.as_ref();
        let private = (self.written || source.is_some()).then(|| Private {
            folder: self.folder(child_id),
            lender: self.lender(),
            folders: self.folders.clone(),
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
            private: self.written.then(|| Private {
                folder: self.folder(CHECKOUT),
                lender: None,
                folders: self.folders.clone(),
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
        if !self.written && known.is_none() {
            host(path, &["rev-parse", "--show-toplevel"], None).await?;
            return Ok(None);
        }
        if self.written {
            // Brings the lender up to date, so each work copies only its own
            // commits. A work that finds nothing to borrow copies everything.
            let _ = self.checkout(checkout).head().await;
        }
        let private = Private {
            folder: self.folder(child_id),
            lender: self.lender(),
            folders: self.folders.clone(),
            origin: None,
            base: None,
        };
        let head = private.head(path).await?;
        Ok(Some(known.unwrap_or_else(|| TicketSource {
            origin: self.origin.clone(),
            base: previous.is_none().then_some(head),
        })))
    }

    /// The commit a worktree is on, by its own account. `adopted`: a ticket's
    /// workspace, whichever session holds it now.
    pub(crate) async fn named_head(&self, path: &Path, adopted: bool) -> Result<String, String> {
        if !self.written && !adopted {
            return host(path, &["rev-parse", "--verify", "HEAD"], None).await;
        }
        let listed = list_workspace_head(path, &self.folders).await?;
        listed
            .lines()
            .find_map(|line| line.strip_suffix("\tHEAD").filter(|sha| full_sha(sha)))
            .map(str::to_owned)
            .ok_or_else(|| "workspace HEAD names no commit".into())
    }
}

impl Access {
    /// Clone a session's checkout for a worker that has not started, and give it the
    /// checkout's upstream: pushing must never target the parent's non-bare checkout.
    /// The caller reuses whatever is at `path`, so only a finished clone gets there.
    pub(crate) async fn clone(&self, cwd: &Path, path: &Path) -> Result<(), String> {
        let parent = path.parent().ok_or("a workspace needs a parent folder")?;
        let new = Unfinished(parent.join(format!(".new-{}", uuid::Uuid::new_v4())));
        self.prepare(cwd, &new.0).await?;
        std::fs::rename(&new.0, path).map_err(|e| e.to_string())
    }

    async fn prepare(&self, cwd: &Path, path: &Path) -> Result<(), String> {
        let args: [&OsStr; 5] = [
            "clone".as_ref(),
            "--no-hardlinks".as_ref(),
            "--quiet".as_ref(),
            cwd.as_ref(),
            path.as_ref(),
        ];
        let mut command = command(args);
        let output = if self.written {
            // Made here, because the rules can only name a folder that exists.
            std::fs::create_dir(path).map_err(|e| e.to_string())?;
            confine(&mut command, &reach(cwd, &self.folders), Some(path))?;
            command.current_dir("/");
            contained(command, PRIVATE_TIMEOUT, &["clone"]).await?
        } else {
            let mut command = tokio::process::Command::from(command);
            command.output().await.map_err(|e| e.to_string())?
        };
        if !output.status.success() {
            return Err(format!(
                "cannot allocate isolated clone: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            ));
        }
        let origin = if self.written {
            self.origin.clone()
        } else {
            host(cwd, &["remote", "get-url", "origin"], None).await.ok()
        };
        let args = match &origin {
            Some(origin) => vec!["remote", "set-url", "--", "origin", origin],
            None => vec!["remote", "remove", "origin"],
        };
        if self.written {
            let mut command = in_repository(path, &args);
            confine(&mut command, &[], Some(path))?;
            text(&args, contained(command, PRIVATE_TIMEOUT, &args).await?)?;
        } else {
            host(path, &args, None).await?;
        }
        Ok(())
    }
}

/// A clone in the making, removed unless it was moved into place.
struct Unfinished(PathBuf);

impl Drop for Unfinished {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn private_base(shared: &Shared) -> Result<PathBuf, String> {
    let state = std::path::absolute(&shared.cfg.state_file).map_err(|e| e.to_string())?;
    let parent = state
        .parent()
        .ok_or("state DB requires a parent directory")?;
    Ok(parent.join("ticket-git"))
}

/// A folder of the router's own: `<base>/<session>/<name>.git`.
#[derive(Clone)]
struct Folder {
    base: PathBuf,
    session: String,
    name: String,
}

impl Folder {
    /// Its path, once no id and no link in it can lead git elsewhere.
    fn path(&self) -> Result<PathBuf, String> {
        let mut path = session_folder(&self.base, &self.session)?;
        if !is_path_part(&self.name) {
            return Err(unsafe_folder("the work id is not a plain name"));
        }
        path.push(format!("{}.git", self.name));
        own_directory(&path)?;
        own_directory(&path.join("objects"))?;
        Ok(path)
    }
}

fn session_folder(base: &Path, sid: &str) -> Result<PathBuf, String> {
    if !is_path_part(sid) {
        return Err(unsafe_folder("the session id is not a plain name"));
    }
    own_directory(base)?;
    let path = base.join(sid);
    own_directory(&path)?;
    Ok(path)
}

/// Never `.`, `..`, hidden, nested or absolute.
fn is_path_part(id: &str) -> bool {
    let plain = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.');
    (1..=128).contains(&id.len()) && !id.starts_with('.') && id.bytes().all(plain)
}

/// A real directory, or nothing yet.
fn own_directory(path: &Path) -> Result<(), String> {
    match std::fs::symlink_metadata(path) {
        Ok(found) if found.is_dir() => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        _ => Err(unsafe_folder(&format!(
            "{} is not a directory of the router's own",
            path.display()
        ))),
    }
}

fn unsafe_folder(why: &str) -> String {
    format!("{UNSAFE_FOLDER}: {why}")
}

/// What a session that is no longer live still needs: the copies of work whose
/// custody is owed, and the history they borrow. Everything else is rebuilt by
/// the next check.
fn owed(run: &PlannerRun) -> HashSet<String> {
    let mut owed: HashSet<String> = run
        .works
        .values()
        .filter(|work| {
            !matches!(work.status, WorkStatus::Integrated | WorkStatus::Retired)
                || work.reconciliation.required
                || work.attempt.as_ref().is_some_and(|attempt| !attempt.ended)
        })
        .map(|work| format!("{}.git", work.child_id))
        .collect();
    let releasing = run.releases.values();
    if !owed.is_empty()
        || releasing
            .into_iter()
            .any(crate::planner_adopt::release_in_flight)
    {
        owed.insert(format!("{CHECKOUT}.git"));
    }
    owed
}

/// Remove the private folders a closed session owes nobody.
pub(crate) fn tidy(shared: &Arc<Shared>, sid: &str) {
    let (shared, sid) = (shared.clone(), sid.to_owned());
    tokio::task::spawn_blocking(move || {
        let live = || shared.sessions.lock().unwrap().contains_key(&sid);
        if live() {
            return;
        }
        match crate::planner_workflow::load(shared.as_ref(), &sid) {
            Ok(run) => discard(&shared, &sid, &run.as_ref().map(owed).unwrap_or_default()),
            Err(error) => tracing::warn!(%error, "kept a closed ticket session's git folders"),
        }
    });
}

/// Remove a deleted session's private folders.
pub(crate) fn forget(shared: &Arc<Shared>, sid: &str) {
    let (shared, sid) = (shared.clone(), sid.to_owned());
    tokio::task::spawn_blocking(move || discard(&shared, &sid, &HashSet::new()));
}

fn discard(shared: &Shared, sid: &str, keep: &HashSet<String>) {
    if let Err(error) = try_discard(shared, sid, keep) {
        tracing::warn!(%error, "cannot remove a ticket session's git folders");
    }
}

fn try_discard(shared: &Shared, sid: &str, keep: &HashSet<String>) -> Result<(), String> {
    const REMOVED: &str = ".removed-";
    let base = private_base(shared)?;
    let root = session_folder(&base, sid)?;
    if !root.exists() {
        return Ok(());
    }
    let error = |e: std::io::Error| e.to_string();
    {
        // Moved first, under the lock a resume needs: a resumed session finds a
        // whole folder or none.
        let sessions = shared.sessions.lock().unwrap();
        if !sessions.contains_key(sid) {
            for entry in std::fs::read_dir(&root).map_err(error)?.flatten() {
                if !entry.file_name().to_str().is_some_and(|n| keep.contains(n)) {
                    // A name of its own: another removal may sweep at any time.
                    let removed = base.join(format!("{REMOVED}{}", uuid::Uuid::new_v4()));
                    std::fs::rename(entry.path(), removed).map_err(error)?;
                }
            }
            // Refused while something is kept.
            let _ = std::fs::remove_dir(&root);
        }
    }
    // Also what a router that ended during its removal left.
    for entry in std::fs::read_dir(&base).map_err(error)?.flatten() {
        let left = entry.file_name().to_string_lossy().starts_with(REMOVED);
        if left && let Err(error) = std::fs::remove_dir_all(entry.path()) {
            tracing::debug!(%error, "a removed git folder is left for the next removal");
        }
    }
    Ok(())
}

/// The protocols git may use for the recorded origin, which must be an https or
/// ssh address. Git also takes a path, an option or `ext::<command>` there.
fn remote_protocols(url: &str) -> Result<&'static str, String> {
    #[cfg(test)]
    if tests::LOCAL_REMOTES.lock().unwrap().contains(url) {
        return Ok("file:http");
    }
    if is_remote_address(url) {
        Ok("https:ssh")
    } else {
        Err(UNSUPPORTED_REMOTE.into())
    }
}

fn is_remote_address(url: &str) -> bool {
    if url.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return false;
    }
    let scheme = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("ssh://"));
    let host = match (scheme, url.split_once(':')) {
        (Some(rest), _) => rest.split('/').next().unwrap_or_default(),
        // `user@host:path`. A slash before the colon makes it a path.
        (None, Some((host, path)))
            if !host.contains('/') && !path.starts_with(':') && !path.starts_with("//") =>
        {
            host
        }
        _ => return false,
    };
    let name = host.rsplit('@').next().unwrap_or_default();
    !name.is_empty() && !name.starts_with([':', '-']) && !host.starts_with('-')
}

/// One repository, asked in the way its session allows.
pub(crate) struct Repo {
    path: PathBuf,
    limit: Option<Duration>,
    private: Option<Private>,
}

struct Private {
    folder: Folder,
    lender: Option<Lender>,
    /// The ticket's recorded repository, which the source may share data with.
    folders: Vec<PathBuf>,
    origin: Option<String>,
    base: Option<String>,
}

/// Another folder of the router's own, to read objects from, and the checkout
/// whose history it holds.
struct Lender {
    folder: Folder,
    checkout: PathBuf,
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
        let head = self.head().await?;
        self.verify_head(&head, revision).await
    }

    /// `verify_revision` for a HEAD already read. The agent can move HEAD at any
    /// time, so everything one check decides must be about one reading of it.
    pub(crate) async fn verify_head(&self, head: &str, revision: &str) -> Result<(), String> {
        if head != revision {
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
            Some(private) => list_workspace_head(&self.path, &private.folders)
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

/// Why copying `what` failed. A fault of the router's own folder is not a missing
/// object: the reader would look for it in the wrong repository.
fn fetch_failure(what: &str, stderr: &[u8]) -> String {
    const OWN_FOLDER: [&str; 8] = [
        "No space left on device",
        "Disk quota exceeded",
        "Read-only file system",
        "insufficient permission for adding an object",
        "unable to create",
        "unable to write",
        "cannot lock ref",
        "cannot update ref",
    ];
    let stderr = String::from_utf8_lossy(stderr);
    let said: String = stderr.trim().chars().take(500).collect();
    // Git always names a missing object. Silence means it was killed.
    if said.is_empty() || OWN_FOLDER.iter().any(|fault| stderr.contains(fault)) {
        format!("git fetch failed: {said}")
    } else {
        format!("{}: {said}", missing(what))
    }
}

fn timed_out(args: &[&str]) -> String {
    format!("git {} timed out", args.first().unwrap_or(&""))
}

fn missing(what: &str) -> String {
    format!("{MISSING_OBJECT}: {what} and its history cannot be copied from the repository")
}

/// Whether the error is a ticket session's own refusal.
pub(crate) fn is_named(error: &str) -> bool {
    [
        MISSING_OBJECT,
        NESTED_REPOSITORY,
        NO_RECORDED_REMOTE,
        UNSUPPORTED_REMOTE,
        UNSAFE_FOLDER,
    ]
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

/// `isolate`, and keep git from every file but the system's, those in `read` and
/// those in `write`. There is no other way to read a ticket's folder.
fn confine(
    command: &mut std::process::Command,
    read: &[PathBuf],
    write: Option<&Path>,
) -> Result<(), String> {
    isolate(command);
    let write = write.map(own).transpose()?;
    #[cfg(target_os = "linux")]
    let confined = landlock::confine(command, read, &host_patterns(), write.as_deref());
    #[cfg(not(target_os = "linux"))]
    let confined = {
        let _ = (read, write);
        Err::<(), _>(std::io::Error::from(ErrorKind::Unsupported))
    };
    confined.map_err(|e| format!("cannot confine git to the ticket's folders: {e}"))
}

/// What git reads of the host's when no configuration names it, for `status`.
#[cfg(target_os = "linux")]
fn host_patterns() -> Vec<PathBuf> {
    let set = |name| std::env::var_os(name).filter(|value| !value.is_empty());
    let home = || Some(PathBuf::from(set("HOME")?).join(".config"));
    let config = set("XDG_CONFIG_HOME").map(PathBuf::from).or_else(home);
    let file = |name| config.as_ref().map(|dir| dir.join("git").join(name));
    ["ignore", "attributes"]
        .into_iter()
        .filter_map(file)
        .collect()
}

/// `source` and `folders`, as `confine` takes them: without a link in any path.
fn reach(source: &Path, folders: &[PathBuf]) -> Vec<PathBuf> {
    let source = std::iter::once(unlinked(source, folders));
    source.chain(folders.iter().cloned()).collect()
}

/// A host may name a checkout by a link. That is followed only into `folders`,
/// which were resolved before an agent ran: anywhere else an agent may have made it.
fn unlinked(source: &Path, folders: &[PathBuf]) -> PathBuf {
    let found = real(source);
    if folders.iter().any(|folder| found.starts_with(folder)) {
        found
    } else {
        source.to_owned()
    }
}

/// A folder of the router's own. Only the host can have linked its parents.
fn own(path: &Path) -> Result<PathBuf, String> {
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        return Err(unsafe_folder("it has no parent folder"));
    };
    let parent = parent.canonicalize().map_err(|e| e.to_string())?;
    Ok(parent.join(name))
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
async fn list_workspace_head(path: &Path, folders: &[PathBuf]) -> Result<String, String> {
    let args: [&OsStr; 5] = [
        "ls-remote".as_ref(),
        "--symref".as_ref(),
        "--".as_ref(),
        path.as_ref(),
        "HEAD".as_ref(),
    ];
    let mut command = command(args);
    confine(&mut command, &reach(path, folders), None)?;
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
    fn command<S: AsRef<OsStr>>(&self, args: &[S]) -> Result<std::process::Command, String> {
        let dir = self.folder.path()?;
        let mut all = vec![OsStr::new("--git-dir"), dir.as_os_str()];
        all.extend(args.iter().map(AsRef::as_ref));
        let mut command = command(all);
        isolate(&mut command);
        command.current_dir(&dir);
        Ok(command)
    }

    /// Let a command on this folder also read `source`, and what this one borrows.
    fn reading(
        &self,
        command: &mut std::process::Command,
        mut source: Vec<PathBuf>,
    ) -> Result<(), String> {
        if let Some(lender) = &self.lender {
            source.extend(own(&lender.folder.path()?));
        }
        confine(command, &source, Some(&self.folder.path()?))
    }

    async fn output(&self, args: &[&str]) -> Result<std::process::Output, String> {
        contained(self.command(args)?, PRIVATE_TIMEOUT, args).await
    }

    async fn text(&self, args: &[&str]) -> Result<String, String> {
        text(args, self.output(args).await?)
    }

    /// Under the folder's lock: `init` and the lender's line collide with a fetch.
    async fn create(&self) -> Result<(), String> {
        let dir = self.folder.path()?;
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder.create(&dir).map_err(|e| e.to_string())?;
        self.text(&["init", "--quiet", "--bare", "--template="])
            .await?;
        if let Some(lender) = &self.lender
            && let objects = lender.folder.path()?.join("objects")
            && objects.is_dir()
        {
            let info = dir.join("objects/info");
            std::fs::create_dir_all(&info).map_err(|e| e.to_string())?;
            let line = [objects.as_os_str().as_encoded_bytes(), b"\n"].concat();
            let alternates = info.join("alternates");
            // Reads run outside the lock, so they must never see half a file.
            if std::fs::read(&alternates).ok().as_ref() != Some(&line) {
                let new = info.join("alternates.new");
                std::fs::write(&new, line).map_err(|e| e.to_string())?;
                std::fs::rename(&new, alternates).map_err(|e| e.to_string())?;
            }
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
        let mut command = self.command(&args)?;
        // `fetch_failure` reads what git says.
        command.env("LC_ALL", "C");
        self.reading(&mut command, reach(source, &self.folders))?;
        let output = contained(command, PRIVATE_TIMEOUT, &["fetch"]).await?;
        if !output.status.success() {
            return Err(fetch_failure(what, &output.stderr));
        }
        Ok(())
    }

    /// Before this folder is first filled, make sure there is history to borrow. A
    /// session that adopted works has allocated none, so nothing filled the lender.
    async fn fill_lender(&self) -> Result<(), String> {
        let Some(lender) = &self.lender else {
            return Ok(());
        };
        if self.folder.path()?.join("objects").exists() {
            return Ok(());
        }
        let checkout = Private {
            folder: lender.folder.clone(),
            lender: None,
            folders: self.folders.clone(),
            origin: None,
            base: None,
        };
        let filled = ["rev-parse", "--verify", "--quiet", HEAD_REF];
        if !checkout.folder.path()?.exists() || checkout.text(&filled).await.is_err() {
            // Without it the work copies everything, which is slow but right.
            let _ = checkout.copy_head(&lender.checkout).await;
        }
        Ok(())
    }

    async fn head(&self, source: &Path) -> Result<String, String> {
        self.fill_lender().await?;
        self.copy_head(source).await
    }

    async fn copy_head(&self, source: &Path) -> Result<String, String> {
        let lock = folder_lock(&self.folder.path()?);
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
        self.fill_lender().await?;
        let lock = folder_lock(&self.folder.path()?);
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
        let lock = folder_lock(&self.folder.path()?);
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
        let mut command = self.command(&args)?;
        self.reading(&mut command, vec![unlinked(tree, &self.folders)])?;
        let output = contained(command, PRIVATE_TIMEOUT, &name).await?;
        text(&name, output)?;
        let args: [&OsStr; 5] = [
            &work_tree,
            "status".as_ref(),
            "--porcelain".as_ref(),
            "--untracked-files=normal".as_ref(),
            "--ignore-submodules=all".as_ref(),
        ];
        let name = ["status"];
        let mut command = self.command(&args)?;
        self.reading(&mut command, vec![unlinked(tree, &self.folders)])?;
        let output = contained(command, PRIVATE_TIMEOUT, &name).await?;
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
        let protocols = remote_protocols(origin)?;
        let dir = self.folder.path()?;
        {
            let lock = folder_lock(&dir);
            let _held = lock.lock().await;
            self.create().await?;
        }
        let mut command = command([
            OsStr::new("--git-dir"),
            dir.as_os_str(),
            "ls-remote".as_ref(),
            "--exit-code".as_ref(),
            "--refs".as_ref(),
            "--".as_ref(),
            origin.as_ref(),
            branch.as_ref(),
        ]);
        command
            .current_dir(&dir)
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_ALLOW_PROTOCOL", protocols);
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
