//! Person evidence the broker attaches to the Kory gateway's `put_decision`.
//!
//! Kory Source labels a decision human when a span it quotes appears in a
//! person event of the record's session or of a session that spawned it. The
//! transcripts live only on this box (`$KORY_CODE_ROOT/sessions`), so the
//! broker reads them and sends the person events as reserved JSON-RPC
//! metadata, `params._meta["hickory/decisionEvidence"]`:
//! `{"session": <owning Kory Code session>, "events": [{"session","event","text"}]}`.
//!
//! The model never supplies it: every request through the broker loses any
//! `hickory/` metadata, whatever the server or tool. The broker adds it only to
//! `tools/call put_decision` sent to a first-party Kory gateway URL, for the
//! Kory Code session that owns the calling router session. The gateway adds the
//! box owner's subject itself.
//!
//! The walk goes from the owning session up its parent chain. A missing or
//! unreadable file, ambiguous owner, cycle, or oversized evidence omits the
//! chain. Kory Source records an agent decision. Transcript text is never logged.
//!
//! A person event is exactly one of:
//! - a `user` event with `origin: "human"` and an `inputId`, except the first
//!   `user` event of a spawned session (the spawning agent's brief);
//! - an `elicitation_answered` event with `action: "accept"`,
//!   `origin: "human"`, an `id`, and non-empty answer text.

use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Map, Value, json};

pub const META_KEY: &str = "hickory/decisionEvidence";
const RESERVED_PREFIX: &str = "hickory/";
const TOOL: &str = "put_decision";
/// The production and dev Kory MCP gateways, as `reqwest::Url` serializes them.
const GATEWAYS: [&str; 2] = [
    "https://kory.hickory.ai/mcp",
    "https://kory.dev.hickory.ai/mcp",
];
const MAX_CHAIN: usize = 32;
const MAX_EVENTS: usize = 4096;
/// All event fields together. The gateway refuses over 2 MiB.
const MAX_BYTES: usize = 1024 * 1024;
const MAX_META_BYTES: u64 = 16 * 1024 * 1024;
pub const READ_TIMEOUT: Duration = Duration::from_secs(20);
const PERSON_TYPES: [&[u8]; 2] = [
    b"{\"type\":\"user\",",
    b"{\"type\":\"elicitation_answered\",",
];

pub fn sessions_dir() -> PathBuf {
    std::env::var_os("KORY_CODE_ROOT")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/opt/dev/kory-code"))
        .join("sessions")
}

/// Whether `url` is exactly a first-party Kory gateway. Transcript text goes
/// nowhere else, including engineer-run hosts under `dev.hickory.ai`.
pub fn is_kory_gateway(url: &str) -> bool {
    reqwest::Url::parse(url).is_ok_and(|url| GATEWAYS.contains(&url.as_str()))
}

/// Remove every `hickory/` key from `params._meta` (each message of a batch).
pub fn strip_reserved(message: &mut Value) -> bool {
    match message {
        Value::Array(batch) => batch.iter_mut().fold(false, |s, m| strip_reserved(m) | s),
        Value::Object(object) => {
            let Some(Value::Object(params)) = object.get_mut("params") else {
                return false;
            };
            let Some(Value::Object(meta)) = params.get_mut("_meta") else {
                return false;
            };
            let before = meta.len();
            meta.retain(|key, _| !key.starts_with(RESERVED_PREFIX));
            meta.len() != before
        }
        _ => false,
    }
}

pub fn is_put_decision(message: &Value) -> bool {
    message.get("method").and_then(Value::as_str) == Some("tools/call")
        && message.pointer("/params/name").and_then(Value::as_str) == Some(TOOL)
}

/// Whether the message, or any message of a batch, calls `put_decision`.
pub fn mentions_put_decision(message: &Value) -> bool {
    match message {
        Value::Array(batch) => batch.iter().any(is_put_decision),
        other => is_put_decision(other),
    }
}

pub fn attach(message: &mut Value, evidence: Value) {
    let Some(params) = message.get_mut("params").and_then(Value::as_object_mut) else {
        return;
    };
    let meta = params
        .entry("_meta")
        .or_insert_with(|| Value::Object(Map::new()));
    if !meta.is_object() {
        *meta = Value::Object(Map::new());
    }
    if let Some(meta) = meta.as_object_mut() {
        meta.insert(META_KEY.to_string(), evidence);
    }
}

/// The evidence for router session `router_sid`, or why there is none.
pub fn collect(dir: &Path, router_sid: &str) -> Result<Value, &'static str> {
    let owner = owning_session(dir, router_sid)?;
    let (mut events, mut bytes, mut seen) = (Vec::new(), 0usize, Vec::<String>::new());
    let mut next = Some(owner.clone());
    while let Some(id) = next.take() {
        if seen.contains(&id) {
            return Err("session chain has a cycle");
        }
        if seen.len() >= MAX_CHAIN {
            return Err("session chain too long");
        }
        let meta = read_meta(dir, &id)?;
        let parent = match meta.get("spawnedBy") {
            None | Some(Value::Null) => None,
            Some(Value::String(p)) if is_session_id(p) => Some(p.clone()),
            Some(_) => return Err("unreadable spawnedBy"),
        };
        person_events(dir, &id, parent.is_some(), &mut events, &mut bytes)?;
        seen.push(id);
        next = parent;
    }
    Ok(json!({"session": owner, "events": events}))
}

fn owning_session(dir: &Path, router_sid: &str) -> Result<String, &'static str> {
    if router_sid.is_empty() {
        return Err("no router session");
    }
    let needle = serde_json::to_string(router_sid).map_err(|_| "no router session")?;
    let mut owner: Option<String> = None;
    for entry in fs::read_dir(dir)
        .map_err(|_| "no sessions directory")?
        .flatten()
    {
        let name = entry.file_name();
        let Some(id) = name.to_str().and_then(|n| n.strip_suffix(".meta.json")) else {
            continue;
        };
        if !is_session_id(id) {
            continue;
        }
        let Ok(raw) = read_regular(&entry.path(), MAX_META_BYTES) else {
            continue;
        };
        if !contains(&raw, needle.as_bytes()) {
            continue;
        }
        let Ok(meta) = serde_json::from_slice::<Value>(&raw) else {
            continue;
        };
        let listed = meta
            .get("routerIds")
            .and_then(Value::as_array)
            .is_some_and(|ids| ids.iter().any(|v| v.as_str() == Some(router_sid)));
        if !listed || meta.get("id").and_then(Value::as_str) != Some(id) {
            continue;
        }
        if owner.replace(id.to_string()).is_some() {
            return Err("router session claimed by two sessions");
        }
    }
    owner.ok_or("no owning session")
}

fn read_meta(dir: &Path, id: &str) -> Result<Value, &'static str> {
    let raw = read_regular(&dir.join(format!("{id}.meta.json")), MAX_META_BYTES)
        .map_err(|_| "session sidecar unreadable")?;
    let meta: Value = serde_json::from_slice(&raw).map_err(|_| "session sidecar unreadable")?;
    if meta.get("id").and_then(Value::as_str) != Some(id) {
        return Err("session sidecar names another session");
    }
    Ok(meta)
}

fn person_events(
    dir: &Path,
    id: &str,
    spawned: bool,
    out: &mut Vec<Value>,
    bytes: &mut usize,
) -> Result<(), &'static str> {
    let file =
        open_regular(&dir.join(format!("{id}.jsonl"))).map_err(|_| "transcript unreadable")?;
    let mut reader = BufReader::new(file);
    let (mut line, mut first_user) = (Vec::new(), true);
    let mut answers: Vec<(String, String)> = Vec::new();
    let mut answer_bytes = 0;
    loop {
        line.clear();
        if reader
            .read_until(b'\n', &mut line)
            .map_err(|_| "transcript unreadable")?
            == 0
        {
            break;
        }
        // The relay writes `type` first. Skipping every other line keeps a
        // transcript of hundreds of megabytes of tool output cheap to read.
        if !PERSON_TYPES.iter().any(|prefix| line.starts_with(prefix)) {
            continue;
        }
        // A torn line can only hide an event (reads as agent), never add one.
        let Ok(event) = serde_json::from_slice::<Value>(&line) else {
            continue;
        };
        if event.get("type").and_then(Value::as_str) == Some("elicitation_answered") {
            let Some(event_id) = non_empty(event.get("id")) else {
                continue;
            };
            let position = answers.iter().position(|(id, _)| *id == event_id);
            let answer = person_event(&event, spawned, &mut first_user);
            answer_bytes -=
                position.map_or(0, |index| answers[index].0.len() + answers[index].1.len());
            answer_bytes += answer
                .as_ref()
                .map_or(0, |(key, text)| key.len() + text.len());
            if answer_bytes > MAX_BYTES {
                return Err("person evidence too large");
            }
            match (position, answer) {
                (Some(index), Some(answer)) => answers[index] = answer,
                (Some(index), None) => {
                    answers.remove(index);
                }
                (None, Some(answer)) => {
                    if answers.len() >= MAX_EVENTS {
                        return Err("person evidence too large");
                    }
                    answers.push(answer);
                }
                (None, None) => {}
            }
        } else if let Some((event_id, text)) = person_event(&event, spawned, &mut first_user) {
            push_event(out, bytes, id, event_id, text)?;
        }
    }
    for (event_id, text) in answers {
        push_event(out, bytes, id, event_id, text)?;
    }
    Ok(())
}

fn push_event(
    out: &mut Vec<Value>,
    bytes: &mut usize,
    session: &str,
    event: String,
    text: String,
) -> Result<(), &'static str> {
    *bytes += session.len() + event.len() + text.len();
    if out.len() >= MAX_EVENTS || *bytes > MAX_BYTES {
        return Err("person evidence too large");
    }
    out.push(json!({"session": session, "event": event, "text": text}));
    Ok(())
}

fn person_event(event: &Value, spawned: bool, first_user: &mut bool) -> Option<(String, String)> {
    let origin = event.get("origin").and_then(Value::as_str);
    match event.get("type").and_then(Value::as_str)? {
        "user" => {
            let brief = std::mem::replace(first_user, false) && spawned;
            if brief || origin != Some("human") {
                return None;
            }
            Some((
                non_empty(event.get("inputId"))?,
                non_empty(event.get("content"))?,
            ))
        }
        "elicitation_answered" => {
            if origin != Some("human")
                || event.get("action").and_then(Value::as_str) != Some("accept")
                || event
                    .get("superseded")
                    .is_some_and(|value| !value.is_null() && value != &Value::Bool(false))
            {
                return None;
            }
            let id = non_empty(event.get("id"))?;
            let text = answer_text(event.get("answers")?);
            (!text.trim().is_empty()).then_some((id, text))
        }
        _ => None,
    }
}

fn answer_text(answers: &Value) -> String {
    let values: Box<dyn Iterator<Item = &Value>> = match answers {
        Value::Object(map) => Box::new(map.values()),
        Value::Array(values) => Box::new(values.iter()),
        _ => return String::new(),
    };
    values
        .filter_map(Value::as_str)
        .filter(|text| !text.trim().is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

fn non_empty(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(String::from)
}

fn is_session_id(id: &str) -> bool {
    id.len() == 36
        && id.char_indices().all(|(i, c)| match i {
            8 | 13 | 18 | 23 => c == '-',
            _ => c.is_ascii_digit() || ('a'..='f').contains(&c),
        })
}

fn open_regular(path: &Path) -> std::io::Result<fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::other("not a regular file"));
    }
    Ok(file)
}

fn read_regular(path: &Path, max: u64) -> std::io::Result<Vec<u8>> {
    let file = open_regular(path)?;
    let mut raw = Vec::new();
    file.take(max + 1).read_to_end(&mut raw)?;
    if raw.len() as u64 > max {
        return Err(std::io::Error::other("too large"));
    }
    Ok(raw)
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && haystack.windows(needle.len()).any(|w| w == needle)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Synthetic coordinator and child sessions.
    pub(crate) const PARENT: &str = "00000000-0000-4000-8000-000000000001";
    pub(crate) const CHILD: &str = "00000000-0000-4000-8000-000000000002";
    pub(crate) const ROUTER: &str = "rtr-abc-0001";
    pub(crate) const PICK: &str = "Use the reviewed option";

    pub(crate) fn write_session(
        dir: &Path,
        id: &str,
        spawned_by: Option<&str>,
        router_ids: &[&str],
        events: &[Value],
    ) {
        fs::write(
            dir.join(format!("{id}.meta.json")),
            json!({"id": id, "spawnedBy": spawned_by, "routerIds": router_ids}).to_string(),
        )
        .unwrap();
        // `type` first, as the relay writes it.
        let lines: String = events
            .iter()
            .map(|e| {
                let mut rest = e.as_object().unwrap().clone();
                let kind = rest.remove("type").unwrap();
                let rest = Value::Object(rest).to_string();
                format!("{{\"type\":{kind},{}\n", &rest[1..])
            })
            .collect();
        fs::write(dir.join(format!("{id}.jsonl")), lines).unwrap();
    }

    /// An example session chain: the child's brief and its own agent noise,
    /// the parent's human pick plus every look-alike that must not count.
    pub(crate) fn fixture(dir: &Path) {
        write_session(
            dir,
            PARENT,
            None,
            &["rtr-parent"],
            &[
                json!({"type":"user","origin":"human","inputId":"in-root","content":"Build the attribution plan."}),
                json!({"type":"text","content":PICK}),
                json!({"type":"tool_result","content":PICK}),
                json!({"type":"tool_update","content":PICK}),
                json!({"type":"user","origin":"relay","inputId":"in-relay","content":PICK}),
                json!({"type":"elicitation_answered","id":"el-relay","action":"accept","origin":"relay","answers":{"q":PICK}}),
                json!({"type":"elicitation_answered","id":"el-decline","action":"decline","origin":"human","answers":null}),
                json!({"type":"elicitation_answered","id":"el-blank","action":"accept","origin":"human","answers":{"q":"  "}}),
                json!({"type":"user","origin":"human","content":"no input id"}),
                json!({"type":"elicitation_answered","id":"el-pick","action":"accept","origin":"human","answers":{"q":PICK,"multi":["a",""]}}),
            ],
        );
        write_session(
            dir,
            CHILD,
            Some(PARENT),
            &[ROUTER],
            &[
                json!({"type":"user","origin":"human","inputId":"in-brief","content":"Spawn brief quoting a choice"}),
                json!({"type":"text","content":"Recorded the decision."}),
                json!({"type":"user","origin":"human","inputId":"in-child","content":"Keep it."}),
            ],
        );
    }

    fn events(evidence: &Value) -> Vec<(String, String, String)> {
        evidence["events"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| {
                let field = |k: &str| e[k].as_str().unwrap().to_string();
                (field("session"), field("event"), field("text"))
            })
            .collect()
    }

    #[test]
    fn the_chain_yields_only_person_events_from_owner_to_root() {
        let dir = tempfile::tempdir().unwrap();
        fixture(dir.path());
        let evidence = collect(dir.path(), ROUTER).unwrap();
        assert_eq!(evidence["session"], CHILD);
        assert_eq!(
            events(&evidence),
            vec![
                (CHILD.into(), "in-child".into(), "Keep it.".into()),
                (
                    PARENT.into(),
                    "in-root".into(),
                    "Build the attribution plan.".into()
                ),
                (PARENT.into(), "el-pick".into(), PICK.to_owned()),
            ]
        );
    }

    #[test]
    fn a_missing_parent_invalidates_the_chain() {
        let dir = tempfile::tempdir().unwrap();
        fixture(dir.path());
        fs::remove_file(dir.path().join(format!("{PARENT}.meta.json"))).unwrap();
        assert_eq!(
            collect(dir.path(), ROUTER),
            Err("session sidecar unreadable")
        );
    }

    #[test]
    fn a_later_unverified_answer_invalidates_the_previous_pick() {
        let dir = tempfile::tempdir().unwrap();
        write_session(
            dir.path(),
            CHILD,
            None,
            &[ROUTER],
            &[
                json!({"type":"elicitation_answered","id":"pick","origin":"human","action":"accept","answers":["first"]}),
                json!({"type":"elicitation_answered","id":"pick","origin":"human","action":"accept","superseded":true,"answers":["first"]}),
            ],
        );
        assert!(events(&collect(dir.path(), ROUTER).unwrap()).is_empty());
    }

    #[test]
    fn unsafe_or_ambiguous_chains_attach_nothing() {
        let unknown = tempfile::tempdir().unwrap();
        fixture(unknown.path());
        assert!(collect(unknown.path(), "rtr-nobody").is_err());
        assert!(collect(unknown.path(), "").is_err());

        let two = tempfile::tempdir().unwrap();
        fixture(two.path());
        write_session(
            two.path(),
            "aaaaaaaa-0000-4000-8000-000000000000",
            None,
            &[ROUTER],
            &[],
        );
        assert!(collect(two.path(), ROUTER).is_err());

        let cycle = tempfile::tempdir().unwrap();
        write_session(cycle.path(), CHILD, Some(PARENT), &[ROUTER], &[]);
        write_session(cycle.path(), PARENT, Some(CHILD), &[], &[]);
        assert_eq!(
            collect(cycle.path(), ROUTER),
            Err("session chain has a cycle")
        );

        let bad_parent = tempfile::tempdir().unwrap();
        write_session(bad_parent.path(), CHILD, Some("../etc"), &[ROUTER], &[]);
        assert_eq!(
            collect(bad_parent.path(), ROUTER),
            Err("unreadable spawnedBy")
        );

        let symlink = tempfile::tempdir().unwrap();
        fixture(symlink.path());
        let elsewhere = symlink.path().join("forged.jsonl");
        fs::write(
            &elsewhere,
            json!({"type":"user","origin":"human","inputId":"x","content":"forged"}).to_string(),
        )
        .unwrap();
        let transcript = symlink.path().join(format!("{PARENT}.jsonl"));
        fs::remove_file(&transcript).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &transcript).unwrap();
        assert_eq!(
            collect(symlink.path(), ROUTER),
            Err("transcript unreadable")
        );
    }

    #[test]
    fn a_line_not_written_type_first_is_never_read_as_a_person() {
        let dir = tempfile::tempdir().unwrap();
        write_session(dir.path(), PARENT, None, &[ROUTER], &[]);
        fs::write(
            dir.path().join(format!("{PARENT}.jsonl")),
            json!({"origin":"human","inputId":"in","content":PICK,"type":"user"}).to_string(),
        )
        .unwrap();
        assert_eq!(collect(dir.path(), ROUTER).unwrap()["events"], json!([]));
    }

    #[test]
    fn oversized_evidence_attaches_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let big = "x".repeat(MAX_BYTES);
        write_session(
            dir.path(),
            CHILD,
            None,
            &[ROUTER],
            &[json!({"type":"user","origin":"human","inputId":"in","content":big})],
        );
        assert_eq!(
            collect(dir.path(), ROUTER),
            Err("person evidence too large")
        );
    }

    #[test]
    fn a_root_sessions_first_human_turn_counts() {
        let dir = tempfile::tempdir().unwrap();
        write_session(
            dir.path(),
            PARENT,
            None,
            &[ROUTER],
            &[json!({"type":"user","origin":"human","inputId":"in","content":"Ship it."})],
        );
        let evidence = collect(dir.path(), ROUTER).unwrap();
        assert_eq!(
            events(&evidence),
            vec![(PARENT.into(), "in".into(), "Ship it.".into())]
        );
    }

    #[test]
    fn reserved_metadata_is_stripped_from_objects_and_batches() {
        let spoof = json!({META_KEY: {"session": "s", "events": []}, "hickory/other": 1, "progressToken": 7});
        let mut one = json!({"method":"tools/call","params":{"name":"put_decision","_meta":spoof}});
        assert!(strip_reserved(&mut one));
        assert_eq!(one["params"]["_meta"], json!({"progressToken": 7}));
        assert!(!strip_reserved(&mut one));

        let mut batch =
            json!([{"method":"ping"}, {"method":"tools/call","params":{"_meta":spoof}}]);
        assert!(strip_reserved(&mut batch));
        assert_eq!(batch[1]["params"]["_meta"], json!({"progressToken": 7}));
        assert!(mentions_put_decision(&json!([{"method":"ping"}, one])));
    }

    #[test]
    fn attach_replaces_a_non_object_meta() {
        let mut message =
            json!({"method":"tools/call","params":{"name":"put_decision","_meta":"x"}});
        attach(&mut message, json!({"session": CHILD, "events": []}));
        assert_eq!(message["params"]["_meta"][META_KEY]["session"], CHILD);
    }

    #[test]
    fn only_the_exact_first_party_gateways_qualify() {
        for url in [
            "https://kory.hickory.ai/mcp",
            "https://kory.dev.hickory.ai/mcp",
            "https://KORY.hickory.ai:443/mcp",
        ] {
            assert!(is_kory_gateway(url), "{url}");
        }
        for url in [
            "http://kory.hickory.ai/mcp",
            "https://kory.hickory.ai/mcp/",
            "https://kory.hickory.ai/mcp?x=1",
            "https://kory.hickory.ai:8443/mcp",
            "https://user@kory.hickory.ai/mcp",
            "https://go.someone.dev.hickory.ai/mcp",
            "https://kory.hickory.ai.evil.com/mcp",
            "https://evilhickory.ai/mcp",
            "https://127.0.0.1/mcp",
            "not a url",
        ] {
            assert!(!is_kory_gateway(url), "{url}");
        }
    }
}
