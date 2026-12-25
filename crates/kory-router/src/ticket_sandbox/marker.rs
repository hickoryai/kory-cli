//! The two records a launch leaves outside the sandbox: which checkout a ticket
//! session has used, and which session a router process serves.

use std::fs::{DirBuilder, File, OpenOptions};
use std::io::{ErrorKind, Read as _, Write as _};
use std::os::fd::AsRawFd as _;
use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};

use anyhow::{Context as _, bail, ensure};
use serde_json::{Value, json};

/// The mark of a checkout. A launch that made it holds it locked until its
/// agent starts, so another launch of the same session cannot rely on a mark
/// that is about to be taken back.
pub(super) struct Marker {
    path: PathBuf,
    file: File,
    take_back: bool,
}

impl Marker {
    pub(super) fn set(
        path: PathBuf,
        checkout: &Path,
        session: &str,
        claim_id: &str,
        launch_id: &str,
    ) -> anyhow::Result<Self> {
        let mark = json!({
            "version": 1,
            "path": checkout,
            "session": session,
            "claim_id": claim_id,
            "launch_id": launch_id,
            "marked_at": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        });
        loop {
            if let Some(file) = create(&path, &mark, launch_id)? {
                return Ok(Self {
                    path,
                    file,
                    take_back: true,
                });
            }
            let mut file = match File::open(&path) {
                Err(e) if e.kind() == ErrorKind::NotFound => continue,
                opened => opened.with_context(|| path.display().to_string())?,
            };
            // Waits for the launch that made it. The router's timeout bounds this.
            lock(&file, libc::LOCK_SH)?;
            let same = std::fs::symlink_metadata(&path)
                .is_ok_and(|now| file.metadata().is_ok_and(|held| held.ino() == now.ino()));
            if !same {
                continue;
            }
            let found = read(&mut file).with_context(|| path.display().to_string())?;
            ensure!(
                found["path"] == mark["path"] && found["session"] == session,
                "{} is marked for another session or path",
                checkout.display()
            );
            lock(&file, libc::LOCK_UN)?;
            return Ok(Self {
                path,
                file,
                take_back: false,
            });
        }
    }

    /// The agent started: the mark stays.
    pub(super) fn keep(mut self) {
        self.take_back = false;
    }
}

impl Drop for Marker {
    fn drop(&mut self) {
        if self.take_back {
            let _ = std::fs::remove_file(&self.path);
        }
        // Explicit, because the sandbox's first process shares this descriptor.
        let _ = lock(&self.file, libc::LOCK_UN);
    }
}

/// A router process serves the first session it launched for, and no other.
pub(super) fn bind_router(
    dir: &Path,
    router: &str,
    session: &str,
    launch_id: &str,
) -> anyhow::Result<()> {
    let path = dir.join("routers").join(router);
    if create(&path, &json!({"version": 1, "session": session}), launch_id)?.is_some() {
        return Ok(());
    }
    let found = read(&mut File::open(&path)?).with_context(|| path.display().to_string())?;
    if found["session"] != session {
        bail!("this router process already serves another session");
    }
    Ok(())
}

/// Write `value` at `path` in one step and return the file, locked. `None` when
/// the path is taken.
fn create(path: &Path, value: &Value, launch_id: &str) -> anyhow::Result<Option<File>> {
    let dir = path.parent().context("no marker folder")?;
    DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    let draft = dir.join(format!(".{launch_id}"));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&draft)
        .with_context(|| draft.display().to_string())?;
    let linked = (|| {
        writeln!(file, "{value}")?;
        file.sync_all()?;
        lock(&file, libc::LOCK_EX)?;
        std::fs::hard_link(&draft, path)
    })();
    let _ = std::fs::remove_file(&draft);
    match linked {
        Ok(()) => Ok(Some(file)),
        Err(e) if e.kind() == ErrorKind::AlreadyExists => Ok(None),
        Err(e) => Err(e).with_context(|| path.display().to_string()),
    }
}

fn read(file: &mut File) -> anyhow::Result<Value> {
    let mut text = String::new();
    file.read_to_string(&mut text)?;
    Ok(serde_json::from_str(&text)?)
}

fn lock(file: &File, operation: libc::c_int) -> std::io::Result<()> {
    super::sys::check(unsafe { libc::flock(file.as_raw_fd(), operation) }).map(drop)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(dir: &Path, session: &str, launch: &str) -> anyhow::Result<Marker> {
        Marker::set(
            dir.join("box1.json"),
            Path::new("/checkouts/box1"),
            session,
            "claim-1",
            launch,
        )
    }

    #[test]
    fn a_mark_is_private_exact_and_kept_for_the_first_launch() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        set(dir.path(), "rtr-1", "launch-1").unwrap().keep();
        set(dir.path(), "rtr-1", "launch-2").unwrap();
        let path = dir.path().join("box1.json");
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        let mark = read(&mut File::open(&path).unwrap()).unwrap();
        assert_eq!(
            mark,
            json!({"version": 1, "path": "/checkouts/box1", "session": "rtr-1",
                "claim_id": "claim-1", "launch_id": "launch-1", "marked_at": mark["marked_at"]})
        );
        assert!(chrono::DateTime::parse_from_rfc3339(mark["marked_at"].as_str().unwrap()).is_ok());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);

        let refused = set(dir.path(), "rtr-2", "launch-3").err().unwrap();
        assert!(refused.to_string().contains("another session"), "{refused}");
        assert_eq!(read(&mut File::open(&path).unwrap()).unwrap(), mark);
    }

    #[test]
    fn a_launch_whose_agent_never_started_takes_its_mark_back() {
        let dir = tempfile::tempdir().unwrap();
        drop(set(dir.path(), "rtr-1", "launch-1").unwrap());
        assert!(!dir.path().join("box1.json").exists());
        set(dir.path(), "rtr-2", "launch-2").unwrap().keep();
    }

    #[test]
    fn a_second_launch_never_relies_on_a_mark_that_is_taken_back() {
        let dir = tempfile::tempdir().unwrap();
        let first = set(dir.path(), "rtr-1", "launch-1").unwrap();
        let at = dir.path().to_path_buf();
        let second = std::thread::spawn(move || set(&at, "rtr-1", "launch-2").unwrap().keep());
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert!(!second.is_finished(), "it waits for the first launch");
        drop(first);
        second.join().unwrap();
        let mark = read(&mut File::open(dir.path().join("box1.json")).unwrap()).unwrap();
        assert_eq!(mark["launch_id"], "launch-2");
    }

    #[test]
    fn an_unreadable_mark_refuses() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("box1.json"), "").unwrap();
        assert!(set(dir.path(), "rtr-1", "launch-1").is_err());
        assert!(dir.path().join("box1.json").exists());
    }

    #[test]
    fn a_router_process_serves_one_session() {
        let dir = tempfile::tempdir().unwrap();
        bind_router(dir.path(), "7-42", "rtr-1", "launch-1").unwrap();
        bind_router(dir.path(), "7-42", "rtr-1", "launch-2").unwrap();
        assert!(bind_router(dir.path(), "7-42", "rtr-2", "launch-3").is_err());
        bind_router(dir.path(), "7-43", "rtr-2", "launch-4").unwrap();
    }
}
