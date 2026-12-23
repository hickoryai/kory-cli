use std::fs::{File, OpenOptions, TryLockError};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tempfile::{Builder, NamedTempFile};

use super::{AddressBook, Lease};
use crate::config::Config;

const FRESH_SECONDS: f64 = 40.0;
const OWNER_PREFIX: &str = ".registration-owner-";

#[derive(Serialize, Deserialize, PartialEq)]
struct Record {
    generation: String,
    network: String,
    network_key: String,
    cwd: Option<PathBuf>,
    /// The session's identity comes from a messaging grant.
    #[serde(default)]
    granted: bool,
    proof: Option<Proof>,
}

#[derive(Serialize, Deserialize, PartialEq)]
struct Proof {
    address: String,
    workstation_id: String,
    epoch: u64,
    checked_at: f64,
    expires_at: f64,
}

fn now() -> f64 {
    chrono::Utc::now().timestamp_millis() as f64 / 1000.0
}

fn read(path: &Path) -> Option<Record> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

fn save(path: &Path, record: &Record) -> io::Result<()> {
    let mut tmp = NamedTempFile::new_in(path.parent().unwrap_or(Path::new(".")))?;
    serde_json::to_writer(&mut tmp, record)?;
    tmp.flush()?;
    tmp.as_file().sync_all()?;
    tmp.persist(path)?;
    Ok(())
}

fn writer(path: &Path) -> io::Result<File> {
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path.with_extension("lock"))?;
    lock.lock()?;
    Ok(lock)
}

fn path_for(book: &AddressBook, sid: &str) -> PathBuf {
    book.file(sid).with_extension("registration")
}

pub(super) struct Registration {
    path: PathBuf,
    record: Record,
    owner: NamedTempFile,
    epoch: Option<u64>,
}

impl Registration {
    pub(super) fn begin(
        book: &AddressBook,
        sid: &str,
        network: &str,
        cwd: Option<&Path>,
        granted: bool,
    ) -> io::Result<Self> {
        let proof_book = proof_book(book);
        std::fs::create_dir_all(&proof_book.dir)?;
        let path = path_for(&proof_book, sid);
        let _lock = writer(&path)?;
        let owner = Builder::new()
            .prefix(OWNER_PREFIX)
            .tempfile_in(&proof_book.dir)?;
        owner.as_file().lock()?;
        let record = Record {
            generation: owner
                .path()
                .file_name()
                .unwrap()
                .to_string_lossy()
                .into_owned(),
            network: network.to_owned(),
            network_key: book.dir.file_name().unwrap().to_string_lossy().into_owned(),
            cwd: cwd.map(Path::to_path_buf),
            granted,
            proof: None,
        };
        save(&path, &record)?;
        Ok(Self {
            path,
            record,
            owner,
            epoch: None,
        })
    }

    pub(super) fn observe(&mut self, lease: &Lease, reply: &Value, checked_at: f64, initial: bool) {
        let epoch = reply
            .get("epoch")
            .and_then(Value::as_u64)
            .filter(|epoch| *epoch > 0);
        if initial {
            self.epoch = epoch;
        }
        self.record.proof = (|| {
            let epoch = epoch.filter(|epoch| Some(*epoch) == self.epoch)?;
            let address =
                field(reply, "session_id").filter(|address| *address == lease.session_id)?;
            let workstation_id = match self.record.granted {
                true => "",
                false => field(reply, "workstation_id")?,
            };
            let expires_at = reply
                .get("expires_at")?
                .as_f64()?
                .min(checked_at + FRESH_SECONDS);
            (expires_at > now()).then(|| Proof {
                address: address.to_owned(),
                workstation_id: workstation_id.to_owned(),
                epoch,
                checked_at,
                expires_at,
            })
        })();
        self.publish();
    }

    pub(super) fn invalidate(&mut self) {
        self.record.proof = None;
        self.publish();
    }

    fn publish(&self) {
        let result = writer(&self.path).and_then(|_lock| {
            // A different registration may have started while the Source call
            // was in flight. Only the current generation may publish.
            if read(&self.path).is_some_and(|record| record.generation == self.record.generation) {
                save(&self.path, &self.record)?;
            }
            Ok(())
        });
        if let Err(error) = result {
            // A previous proof on disk must stop answering if this write failed.
            let _ = self.owner.as_file().unlock();
            tracing::warn!(%error, "cannot persist agent registration proof");
        }
    }
}

fn field<'a>(reply: &'a Value, key: &str) -> Option<&'a str> {
    reply
        .get(key)?
        .as_str()
        .filter(|text| !text.trim().is_empty())
}

pub(super) fn checked_at() -> f64 {
    now()
}

fn proof_book(book: &AddressBook) -> AddressBook {
    AddressBook {
        dir: book.dir.with_file_name("registration-proofs"),
    }
}

fn lookup(book: &AddressBook, sid: &str, network: &str) -> Option<Record> {
    let path = path_for(book, sid);
    let record = read(&path)?;
    let proof = record.proof.as_ref()?;
    let current = now();
    if record.network != network || !(proof.checked_at..proof.expires_at).contains(&current) {
        return None;
    }
    let suffix = record.generation.strip_prefix(OWNER_PREFIX)?;
    if suffix.is_empty() || !suffix.bytes().all(|byte| byte.is_ascii_alphanumeric()) {
        return None;
    }
    // Only the live link holds this exclusive lock. A process exit releases it
    // even when the proof and its owner file were left on disk.
    let owner = File::open(book.dir.join(&record.generation)).ok()?;
    if !matches!(owner.try_lock_shared(), Err(TryLockError::WouldBlock)) || read(&path)? != record {
        return None;
    }
    Some(record)
}

#[cfg(test)]
pub(super) fn has_proof(book: &AddressBook, sid: &str, network: &str) -> bool {
    lookup(&proof_book(book), sid, network).is_some()
}

/// Whether the session's latest link used a messaging grant.
pub(super) fn granted(state_file: &Path, sid: &str) -> bool {
    let book = AddressBook::new(state_file, "registration-proofs");
    read(&path_for(&book, sid)).is_some_and(|record| record.granted)
}

pub(crate) fn query(cfg: &Config, sid: &str, network: &str) -> Value {
    let proof = (|| {
        let book = AddressBook::new(&cfg.state_file, "registration-proofs");
        let record = read(&path_for(&book, sid))?;
        let (selected, server, _) = super::resolve(&cfg.agent_networks, record.cwd.as_deref()?)?;
        let current = lookup(&book, sid, network)?;
        let key = server.store_key();
        let key = match current.granted {
            true => super::granted_key(&key),
            false => key,
        };
        if selected.server != network || current.cwd != record.cwd || key != current.network_key {
            return None;
        }
        Some((current.granted, current.proof?))
    })();
    match proof {
        // Source verified no workstation here, so the answer names none.
        Some((true, proof)) => json!({
            "status": "registered",
            "source_session_id": proof.address,
        }),
        Some((false, proof)) => json!({
            "status": "verified",
            "source_session_id": proof.address,
            "workstation_id": proof.workstation_id,
        }),
        None => json!({"status": "unknown"}),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registration_proof_requires_a_live_current_generation_and_matching_source_reply() {
        let dir = tempfile::tempdir().unwrap();
        let book = AddressBook::new(&dir.path().join("state.db"), "source-key");
        let proofs = proof_book(&book);
        let mut old = Registration::begin(&book, "sid", "source", None, false).unwrap();
        let lease = Lease {
            session_id: "source-address".into(),
            lease: "secret-lease".into(),
        };
        let reply = json!({
            "session_id": "source-address", "epoch": 1, "workstation_id": "w-1",
            "expires_at": now() + 90.0,
            "lease": "secret-lease", "workstation_association": "secret-association",
        });
        let proof = || lookup(&proofs, "sid", "source").and_then(|row| row.proof);
        assert!(proof().is_none());
        old.observe(&lease, &reply, now(), true);
        assert_eq!(proof().unwrap().address, "source-address");
        assert!(lookup(&proofs, "sid", "different-network").is_none());
        assert!(lookup(&proofs, "different-session", "source").is_none());
        let persisted = std::fs::read_to_string(path_for(&proofs, "sid")).unwrap();
        assert!(!persisted.contains("secret"));

        let mut newer = Registration::begin(&book, "sid", "source", None, false).unwrap();
        old.observe(&lease, &reply, now(), false);
        assert!(
            proof().is_none(),
            "a delayed reply cannot publish over its replacement"
        );
        let mut next_reply = reply.clone();
        next_reply["epoch"] = json!(2);
        newer.observe(&lease, &next_reply, now(), true);
        old.invalidate();
        assert_eq!(proof().unwrap().epoch, 2);
        newer.observe(&lease, &reply, now(), false);
        assert!(proof().is_none(), "a different Source epoch is ambiguous");
        next_reply["session_id"] = json!("unrelated-address");
        newer.observe(&lease, &next_reply, now(), false);
        assert!(proof().is_none());
        next_reply["session_id"] = json!("source-address");
        newer.observe(&lease, &next_reply, now() - FRESH_SECONDS - 1.0, false);
        assert!(proof().is_none());
        next_reply["workstation_id"] = json!("");
        newer.observe(&lease, &next_reply, now(), false);
        assert!(proof().is_none());
        next_reply["workstation_id"] = json!("w-2");
        newer.observe(&lease, &next_reply, now(), false);
        assert_eq!(proof().unwrap().workstation_id, "w-2");
        let owner = newer.owner.path().to_owned();
        // Simulate a process exit that leaves the owner file and proof present.
        newer.owner.as_file().unlock().unwrap();
        assert!(owner.exists());
        assert!(proof().is_none());
    }

    #[test]
    fn registration_query_uses_the_configured_checkout_network() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("project");
        std::fs::create_dir(&cwd).unwrap();
        for args in [
            &["init", "--quiet"][..],
            &[
                "remote",
                "add",
                "origin",
                "https://github.com/example/project.git",
            ],
        ] {
            assert!(
                std::process::Command::new("git")
                    .args(args)
                    .current_dir(&cwd)
                    .status()
                    .unwrap()
                    .success()
            );
        }
        let cfg = Config::from_yaml(&format!(
            "state_file: {}\nagent_networks:\n  - server: source\n    repositories: [example/*]\n    gateway_url: 'https://source.example/mcp'\nagents:\n  - name: mock\n    command: {{ type: stdio, command: mock-agent }}\n    model_selection: {{ type: config-option }}\n    models:\n      - {{ id: m1, cost_rank: 1 }}",
            dir.path().join("state.db").display(),
        ))
        .unwrap();
        let (_, server, _) = super::super::resolve(&cfg.agent_networks, &cwd).unwrap();
        let book = AddressBook::new(&cfg.state_file, &server.store_key());
        let mut binding = Registration::begin(&book, "sid", "source", Some(&cwd), false).unwrap();
        let lease = Lease {
            session_id: "registered-address".into(),
            lease: "secret".into(),
        };
        binding.observe(
            &lease,
            &json!({
                "session_id": "registered-address", "epoch": 1,
                "workstation_id": "w-1", "expires_at": now() + 90.0,
            }),
            now(),
            true,
        );
        assert_eq!(
            query(&cfg, "sid", "source"),
            json!({
                "status": "verified", "source_session_id": "registered-address", "workstation_id": "w-1",
            })
        );
        assert_eq!(query(&cfg, "sid", "wrong"), json!({"status": "unknown"}));
        drop(binding);
        assert_eq!(query(&cfg, "sid", "source"), json!({"status": "unknown"}));
        assert!(!cfg.state_file.exists());
    }
}
