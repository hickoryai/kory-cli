//! Kory Source references shown to a person as the item's title, linked to its page.
//!
//! A decision id (`dec_…`, legacy `reg_…`), a work id (`eng-42`) or a Kory Source address in
//! human-visible text becomes an author icon and the verified title. Authored labels are never
//! trusted. Only what is drawn changes: messages, history, answers and piped or JSON output
//! keep the original text.
//!
//! Titles come from the Kory Source server of the checkout's agent network
//! (`agent_networks` in the router configuration), over the sign-in the router already holds.
//! The page address comes from the `url` Kory Source puts on its own search rows, so no
//! address is compiled in. A checkout without that server looks nothing up: its ids read
//! "Kory Source item", and its addresses stay as written.
//!
//! A decision Kory Source has not answered for, or could not be read, also reads "Kory Source
//! item", but opens its page once the site is known: the id is exact, and the page says when
//! the reader cannot see it. One it answered it has no record of opens nothing.
//!
//! An owner statement (`own_…`) has no page, so it always reads "Kory Source item".
//!
//! `eng-42` and `/work/eng-42` are common elsewhere, so while Kory Source cannot be read they
//! change only when something marks them as its own: a result it gave the agent in this session,
//! its product name as the host, or "Kory Source item" written before the id. Such a mark only
//! hides the id behind the neutral label; a title or a link still needs a confirmed record.

use std::collections::{HashMap, HashSet, VecDeque};
use std::future::Future;
use std::io::IsTerminal;
use std::ops::Range;
use std::path::Path;
use std::sync::{Arc, Condvar, LazyLock, Mutex};
use std::time::{Duration, Instant};

use futures::future::BoxFuture;
use goose::conversation::message::ToolResponse;
use goose::utils::safe_truncate;
use kory_router::agent_network::{holds_grant, remote_source, Source};
use regex::Regex;
use serde_json::{json, Value};
use tokio::sync::Semaphore;

const ITEM: &str = "Kory Source item";
/// Printed terminal text cannot be corrected later, so a reference waits this long for its title.
const WAIT: Duration = Duration::from_secs(4);
const IDS_PER_CALL: usize = 50;
/// Text from anyone can name ids, so a turn looks up no more than this. The rest stay neutral.
const IDS_PER_TURN: usize = 200;
/// Each legacy id costs a request of its own.
const LEGACY_IDS_PER_TURN: usize = 20;
const REQUESTS_AT_ONCE: usize = 4;
/// The Kory Source tools whose rows name its own records.
const READS: [&str; 2] = ["get_live_decisions", "search_decisions"];

const DECISION: &str = "(?:dec|reg)_[a-f0-9]{12}";
/// An owner statement, which has no page and cannot be looked up.
const STATEMENT: &str = "own_[a-f0-9]{8}";
const WORK: &str = r"[a-z][a-z0-9]*-\d+";
const NOUN: &str = "(?:work|items?|tickets?|issues?|tasks?|records?|references?|ids?)";

static REFERENCE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"(?P<link>!?\[(?P<label>[^\]\n]*)\]\((?P<dest>[^)\s]*)[^)\n]*\))|(?P<url>https?://[^\s<>]+)|\b(?P<id>{DECISION}|{STATEMENT}|{WORK})\b"
    ))
    .expect("reference pattern")
});
static ADDRESS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"^(?P<site>https?://[^\s<>?#]+)/(?:decisions/(?P<decision>{DECISION}|{STATEMENT})|work/(?P<work>{WORK}))/?(?:[?#]\S*)?$"
    ))
    .expect("address pattern")
});
/// The gap between two words, which may hold one line break of the same paragraph.
const GAP: &str = r"(?:[ \t]+(?:\n[ \t>]*)?|\n[ \t>]*)";
const OPENING: &str = r#"[`*"'(\[]*"#;
const CLOSING: &str = r#"[`*"')\]]*"#;

/// Work ids the text itself calls Kory Source's: "Kory Source item eng-42 and eng-43".
static NAMED_WORK: LazyLock<Regex> = LazyLock::new(|| {
    let next = format!("{CLOSING}(?:,{GAP}?(?:(?:and|or){GAP})?|{GAP}(?:and|or|&){GAP}){OPENING}");
    Regex::new(&format!(
        r"(?i:\bkory{GAP}source(?:{GAP}{NOUN})+){CLOSING}:?{CLOSING}{GAP}?{OPENING}(?P<ids>{WORK}(?:{next}{WORK})*)"
    ))
    .expect("named work pattern")
});
/// The start of `NAMED_WORK` at the end of streamed text, whose next id may still follow.
static NAMED_WORK_OPEN: LazyLock<Regex> = LazyLock::new(|| {
    let next =
        format!("{CLOSING}(?:,{GAP}?(?:(?:and|or){GAP})?|{GAP}(?:(?:and|or|&){GAP})?){OPENING}");
    Regex::new(&format!(
        r"(?i)\bkory(?:{GAP}(?:source(?:{GAP}{NOUN})*{CLOSING}:?{CLOSING}{GAP}?{OPENING}(?:{WORK}{next})*(?:{WORK}{CLOSING}(?:{GAP}&)?)?)?)?$"
    ))
    .expect("open named work pattern")
});
static DECISION_ID: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(&format!("^{DECISION}$")).expect("decision pattern"));
static STATEMENT_ID: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(&format!("^{STATEMENT}$")).expect("statement pattern"));
static WORK_ID: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(&format!("^{WORK}$")).expect("work pattern"));
static RAW_ID: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(r"(?i)\b(?:{DECISION}|{STATEMENT})\b")).expect("id pattern")
});

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Author {
    Person,
    Agent,
    Other,
}

impl Author {
    fn icon(self) -> &'static str {
        match self {
            Self::Person => "⚖️",
            Self::Agent => "🤖",
            Self::Other => "🌿",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Item {
    /// Kory Source's current id, which a legacy id resolves to.
    id: String,
    title: String,
    author: Author,
}

enum Answer {
    /// What each asked id resolved to; an id missing here is one the reader cannot see.
    Items {
        asked: Vec<String>,
        found: HashMap<String, Item>,
    },
    /// The part of a record's address before `/decisions/`, when Kory Source reports one.
    Site(Option<String>),
    Failed {
        asked: Vec<String>,
    },
}

trait Lookup: Send + Sync {
    /// Starts reading `ids` (and the site); the answers arrive through `Links::arrived`.
    fn start(&self, links: &Arc<Links>, ids: Vec<String>, site: bool);
}

#[derive(Default)]
struct State {
    /// The router session being shown.
    session: Option<String>,
    /// That session holds a messaging grant, so nothing the workstation's sign-in read may
    /// show in it.
    granted: bool,
    /// What Kory Source answered: `None` for an id the reader has no record of.
    items: HashMap<String, Option<Item>>,
    /// `Some(None)` once Kory Source answered without an address.
    site: Option<Option<String>>,
    asked: HashSet<String>,
    asked_site: bool,
    /// Lookups this turn started: every id, and the legacy ones among them.
    turn_ids: usize,
    turn_legacy_ids: usize,
    /// A lookup failed or ran out of time, so the rest of the turn does not wait.
    failed: bool,
    /// The site could not be read, so the rest of the turn does without it.
    site_failed: bool,
    /// Work ids and sites marked as Kory Source's without a read of our own. They never make
    /// a title or a link.
    marked_work: HashSet<String>,
    marked_sites: HashSet<String>,
    /// The agent's own reads of Kory Source still waiting for their results.
    reads: HashSet<String>,
}

impl State {
    /// Whether the caller must start reading the site; true once per read.
    fn needs_site(&mut self) -> bool {
        let needed = self.site.is_none() && !self.asked_site && !self.site_failed;
        self.asked_site |= needed;
        needed
    }

    /// Those of `ids` to ask for now. Decisions go first: an ordinary word can look like a
    /// work id. Ids still unanswered from earlier turns count, so a server that never answers
    /// does not collect them.
    fn take_missing(&mut self, ids: &[String]) -> Vec<String> {
        let (work, decisions): (Vec<_>, Vec<_>) = ids.iter().partition(|id| WORK_ID.is_match(id));
        let mut missing = Vec::new();
        for id in decisions.into_iter().chain(work) {
            let legacy = is_legacy(id);
            if self.items.contains_key(id)
                || self.asked.contains(id)
                || self.turn_ids.max(self.asked.len()) >= IDS_PER_TURN
                || (legacy && self.legacy_ids() >= LEGACY_IDS_PER_TURN)
            {
                continue;
            }
            self.turn_ids += 1;
            self.turn_legacy_ids += usize::from(legacy);
            self.asked.insert(id.clone());
            missing.push(id.clone());
        }
        missing
    }

    fn legacy_ids(&self) -> usize {
        let waiting = self.asked.iter().filter(|id| is_legacy(id)).count();
        self.turn_legacy_ids.max(waiting)
    }
}

type HoldsGrant = Box<dyn Fn(&str, Option<&Path>) -> bool + Send + Sync>;

/// The checkout's Kory Source server.
struct Network {
    /// The name the project gives the server, which its tool calls carry.
    server: String,
    lookup: Box<dyn Lookup>,
    /// Whether a router session working in a directory holds a messaging grant. The lookups
    /// use the workstation's sign-in, which must not read for it.
    holds_grant: HoldsGrant,
}

struct Links {
    /// None in a checkout that joins no network: ids are hidden there, never looked up.
    network: Option<Network>,
    labeled: bool,
    underline: bool,
    wait: Duration,
    state: Mutex<State>,
    changed: Condvar,
}

/// A reference ready to draw.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Shown {
    text: String,
    url: Option<String>,
    labeled: bool,
    underline: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Form {
    /// A labeled link, or the title and its address where the terminal has none.
    Full,
    /// The title and its address, for a view that wraps text itself.
    Plain,
    /// A row that is cut to fit: a labeled link or the title alone, never part of an address.
    /// `with_addresses` adds the whole address once the row is final.
    Row,
}

impl Shown {
    fn hyperlink(&self) -> Option<&str> {
        self.url.as_deref().filter(|_| self.labeled)
    }

    /// Whether the title itself opens the page.
    pub fn is_link(&self) -> bool {
        self.hyperlink().is_some()
    }

    /// The title, as a labeled link where the terminal has them.
    pub fn title(&self) -> String {
        match self.hyperlink() {
            Some(url) => hyperlink(url, &self.text),
            None => self.text.clone(),
        }
    }

    /// `title` for a view that breaks lines at spaces: each word is a whole link, so a break
    /// never leaves one open.
    pub fn title_words(&self) -> String {
        match self.hyperlink() {
            Some(url) => self
                .text
                .split(' ')
                .map(|word| hyperlink(url, word))
                .collect::<Vec<_>>()
                .join(" "),
            None => self.text.clone(),
        }
    }

    /// The address to print after the title when the title itself cannot be a link.
    pub fn address(&self) -> Option<&str> {
        self.url.as_deref().filter(|_| !self.labeled)
    }

    fn draw(&self, form: Form) -> String {
        let shown = Self {
            labeled: self.labeled && form != Form::Plain,
            ..self.clone()
        };
        let mut title = shown.title();
        // 4/24 leaves the color and weight of the line around it alone.
        if self.underline && form != Form::Plain && shown.hyperlink().is_some() {
            title = format!("\x1b[4m{title}\x1b[24m");
        }
        match shown.address().filter(|_| form != Form::Row) {
            Some(address) => format!("{title} ({address})"),
            None => title,
        }
    }
}

fn hyperlink(url: &str, text: &str) -> String {
    format!("\x1b]8;;{url}\x1b\\{text}\x1b]8;;\x1b\\")
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Reference {
    id: String,
    /// The site of the address as written, for a reference that is an address.
    site: Option<String>,
    /// Left as written, the reference would show a person an id outside a real address.
    bare: bool,
}

impl Reference {
    fn from_address(address: &str) -> Option<Self> {
        let parts = ADDRESS.captures(address)?;
        let id = parts.name("decision").or_else(|| parts.name("work"))?;
        Some(Self {
            id: id.as_str().to_string(),
            site: Some(parts["site"].to_string()),
            bare: STATEMENT_ID.is_match(id.as_str()),
        })
    }

    fn from_link(label: &str, dest: &str) -> Option<Self> {
        let label = label.trim_matches(['`', ' ']);
        if let Some(address) = Self::from_address(dest) {
            let bare = address.bare || RAW_ID.is_match(label);
            return Some(Self { bare, ..address });
        }
        (DECISION_ID.is_match(label) || STATEMENT_ID.is_match(label)).then(|| Self {
            id: label.to_string(),
            site: None,
            bare: true,
        })
    }

    /// `eng-42` may be ordinary text, so it changes only once Kory Source knows it.
    fn is_candidate(&self) -> bool {
        self.site.is_none() && WORK_ID.is_match(&self.id)
    }
}

/// The references in one run of text, in order.
#[allow(clippy::string_slice)]
fn references(text: &str) -> Vec<(Range<usize>, Reference)> {
    let mut found = Vec::new();
    for captures in REFERENCE.captures_iter(text) {
        let whole = captures.get(0).expect("whole match");
        if captures.name("link").is_some() {
            if let Some(reference) = Reference::from_link(&captures["label"], &captures["dest"]) {
                found.push((whole.range(), reference));
                continue;
            }
            let label = captures.name("label").expect("a link's label");
            found.extend(RAW_ID.find_iter(label.as_str()).map(|id| {
                let reference = Reference {
                    id: id.as_str().to_string(),
                    site: None,
                    bare: true,
                };
                (
                    label.start() + id.start()..label.start() + id.end(),
                    reference,
                )
            }));
        } else if let Some(url) = captures.name("url") {
            let address = url.as_str().trim_end_matches([
                '.', ',', ';', ':', '!', '?', ')', ']', '}', '"', '\'', '`', '*', '_',
            ]);
            if let Some(reference) = Reference::from_address(address) {
                found.push((url.start()..url.start() + address.len(), reference));
            }
        } else if let Some(id) = captures.name("id") {
            let reference = Reference {
                id: id.as_str().to_string(),
                site: None,
                bare: true,
            };
            if !reference.is_candidate() || stands_alone(text, id.range()) {
                found.push((id.range(), reference));
            }
        }
    }
    found
}

/// Whether a work id is its own word, not part of a path, a branch or a file name.
#[allow(clippy::string_slice)]
fn stands_alone(text: &str, range: Range<usize>) -> bool {
    let before = text[..range.start].chars().next_back();
    let mut after = text[range.end..].chars();
    let joins = |c: char| c.is_alphanumeric() || matches!(c, '_' | '/' | '-' | '#' | '@');
    !before.is_some_and(|c| joins(c) || c == '.')
        && match after.next() {
            Some('.') => !after.next().is_some_and(char::is_alphanumeric),
            Some(c) => !joins(c),
            None => true,
        }
}

/// The lines of `text`, each with whether a Markdown fence holds it.
fn fenced_lines(text: &str) -> Vec<(&str, bool)> {
    let mut fence: Option<(char, usize)> = None;
    text.split_inclusive('\n')
        .map(|raw| {
            let trimmed = raw.trim_start();
            let mark = trimmed.chars().next().filter(|c| matches!(c, '`' | '~'));
            let run = mark.map_or(0, |mark| trimmed.chars().take_while(|c| *c == mark).count());
            match (fence, mark) {
                (None, Some(mark)) if run >= 3 => fence = Some((mark, run)),
                (Some((open, len)), Some(mark))
                    if mark == open && run >= len && trimmed.trim_end().chars().count() == run =>
                {
                    fence = None;
                }
                (None, _) => return (raw, false),
                _ => {}
            }
            (raw, true)
        })
        .collect()
}

impl Links {
    fn new(network: Option<Network>, labeled: bool, underline: bool, wait: Duration) -> Arc<Self> {
        Arc::new(Self {
            network,
            labeled,
            underline,
            wait,
            state: Mutex::default(),
            changed: Condvar::new(),
        })
    }

    fn arrived(&self, answer: Answer) {
        let mut state = self.state.lock().unwrap();
        match answer {
            Answer::Items { asked, mut found } => {
                for id in asked {
                    state.asked.remove(&id);
                    let item = found.remove(&id);
                    state.items.insert(id, item);
                }
            }
            Answer::Site(site) => state.site = Some(site),
            Answer::Failed { asked } => {
                if asked.is_empty() {
                    state.asked_site = false;
                    state.site_failed = true;
                } else {
                    state.failed = true;
                }
                for id in asked {
                    state.asked.remove(&id);
                }
            }
        }
        self.changed.notify_all();
    }

    /// The ids `content` refers to, keeping the work ids it calls Kory Source's.
    fn read(&self, content: &str) -> Vec<String> {
        let mut ids = Vec::new();
        for run in fenced_lines(content).chunk_by(|a, b| a.1 == b.1) {
            if run[0].1 {
                continue;
            }
            let prose: String = run.iter().map(|(line, _)| *line).collect();
            let found = references(&prose);
            let named = work_named_in(&prose, &found);
            if !named.is_empty() {
                self.state.lock().unwrap().marked_work.extend(named);
            }
            ids.extend(found.into_iter().map(|(_, reference)| reference.id));
        }
        ids
    }

    fn call(&self, id: &str, title: &str) {
        let Some(network) = &self.network else {
            return;
        };
        // Claude and Codex over ACP, goose, and Claude's own tool name.
        let read = READS.iter().any(|tool| {
            [": ", "__"].iter().any(|join| {
                title.trim_start_matches("mcp__") == format!("{}{join}{tool}", network.server)
            })
        });
        if read {
            self.state.lock().unwrap().reads.insert(id.to_string());
        }
    }

    fn result(&self, response: &ToolResponse) {
        let mut state = self.state.lock().unwrap();
        if !state.reads.remove(&response.id) {
            return;
        }
        let Ok(result) = &response.tool_result else {
            return;
        };
        if result.is_error == Some(true) {
            return;
        }
        let texts = result.content.iter().filter_map(|block| block.as_text());
        let texts = texts.map(|text| Value::String(text.text.clone()));
        for payload in texts.chain(result.structured_content.clone()) {
            records(&payload, &mut |record| {
                let id = record.get("id").and_then(Value::as_str);
                state
                    .marked_work
                    .extend(id.filter(|id| WORK_ID.is_match(id)).map(String::from));
                state.marked_sites.extend(row_site(record));
            });
        }
    }

    /// Whether the session shown may read Kory Source with the workstation's sign-in.
    fn may_read(&self, network: &Network) -> bool {
        let session = self.state.lock().unwrap().session.clone();
        let granted = session.is_some_and(|session| (network.holds_grant)(&session, None));
        self.state.lock().unwrap().granted = granted;
        !granted
    }

    /// Reads the site ahead of the first reference, so a slow title can still be a link.
    fn begin_turn(self: &Arc<Self>, session: Option<String>) {
        {
            let mut state = self.state.lock().unwrap();
            state.session = session;
            state.failed = false;
            state.site_failed = false;
            state.turn_ids = 0;
            state.turn_legacy_ids = 0;
        }
        let Some(network) = &self.network else {
            return;
        };
        if self.may_read(network) && self.state.lock().unwrap().needs_site() {
            network.lookup.start(self, Vec::new(), true);
        }
    }

    /// Looks up what `ids` still need and, when `wait`, gives the answers time to arrive.
    fn settle(self: &Arc<Self>, mut ids: Vec<String>, wait: bool) {
        let Some(network) = &self.network else {
            return;
        };
        ids.retain(|id| !STATEMENT_ID.is_match(id));
        if ids.is_empty() {
            return;
        }
        if !self.may_read(network) {
            return;
        }
        let (missing, site) = {
            let mut state = self.state.lock().unwrap();
            if state.failed {
                return;
            }
            (state.take_missing(&ids), state.needs_site())
        };
        if site || !missing.is_empty() {
            network.lookup.start(self, missing, site);
        }
        if !wait {
            return;
        }
        let deadline = Instant::now() + self.wait;
        let mut state = self.state.lock().unwrap();
        // One failed read does not cut the other short: either answer still helps.
        while (state.site.is_none() && state.asked_site)
            || ids.iter().any(|id| state.asked.contains(id))
        {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                state.failed = true;
                break;
            }
            state = self.changed.wait_timeout(state, left).unwrap().0;
        }
    }

    /// How `reference` reads now, or `None` when its text stays as written. `readable` is
    /// false for text of a session that may not show what the workstation's sign-in read.
    fn shown(&self, reference: &Reference, readable: bool) -> Option<Shown> {
        let state = self.state.lock().unwrap();
        let readable = readable && !state.granted;
        let item = state.items.get(&reference.id).filter(|_| readable);
        let item = item.and_then(Option::as_ref);
        let site = state.site.as_ref().filter(|_| readable);
        let site = site.and_then(Option::as_deref);
        let shown = |icon: &str, title: &str, url: Option<String>, labeled: bool| Shown {
            text: format!("{icon} {title}"),
            url,
            labeled,
            underline: self.underline,
        };
        let unverified = || shown(Author::Other.icon(), ITEM, None, false);
        if let Some(written) = &reference.site {
            match site {
                Some(site) if site != written => return reference.bare.then(unverified),
                Some(_) => {}
                // Nothing here can name the record, and the address is the way to it.
                None if self.network.is_none() => return reference.bare.then(unverified),
                // Nothing vouches for the address, so neither it nor its label is shown as
                // Kory Source's. Other trackers use `/work/` and the same ids, so knowing the
                // item does not make the address Kory Source's either.
                None if WORK_ID.is_match(&reference.id)
                    && !state.marked_sites.contains(written)
                    && !names_kory_source(written) =>
                {
                    return reference.bare.then(unverified)
                }
                None => return Some(unverified()),
            }
        }
        match item {
            Some(item) => Some(shown(
                item.author.icon(),
                &item.title,
                site.map(|site| page(site, &item.id)),
                self.labeled,
            )),
            None if reference.is_candidate() && !state.marked_work.contains(&reference.id) => None,
            None => {
                let unanswered =
                    DECISION_ID.is_match(&reference.id) && !state.items.contains_key(&reference.id);
                let url = site
                    .filter(|_| unanswered)
                    .map(|site| page(site, &reference.id));
                Some(shown(Author::Other.icon(), ITEM, url, self.labeled))
            }
        }
    }

    fn replace(self: &Arc<Self>, text: &str, form: Form, wait: bool, readable: bool) -> String {
        let ids = self.read(text);
        if ids.is_empty() {
            return text.to_string();
        }
        if readable {
            self.settle(ids, wait);
        }
        fenced_lines(text)
            .into_iter()
            .map(|(line, fenced)| {
                if fenced {
                    return line.to_string();
                }
                self.pieces(line, readable)
                    .into_iter()
                    .map(|(raw, shown)| shown.map_or(raw, |shown| shown.draw(form)))
                    .collect()
            })
            .collect()
    }

    #[allow(clippy::string_slice)]
    fn pieces(&self, text: &str, readable: bool) -> Vec<(String, Option<Shown>)> {
        let mut pieces = Vec::new();
        let mut at = 0;
        for (range, reference) in references(text) {
            let Some(shown) = self.shown(&reference, readable) else {
                continue;
            };
            if range.start > at {
                pieces.push((text[at..range.start].to_string(), None));
            }
            pieces.push((text[range.clone()].to_string(), Some(shown)));
            at = range.end;
        }
        if at < text.len() {
            pieces.push((text[at..].to_string(), None));
        }
        pieces
    }
}

/// The work ids among the `found` references of `prose` that it calls Kory Source's.
fn work_named_in(prose: &str, found: &[(Range<usize>, Reference)]) -> Vec<String> {
    NAMED_WORK
        .captures_iter(prose)
        .flat_map(|captures| {
            let list = captures.name("ids").expect("ids").range();
            let first = found.partition_point(|(at, _)| at.start < list.start);
            found[first..]
                .iter()
                .take_while(move |(at, _)| at.start < list.end)
        })
        .filter(|(_, reference)| reference.is_candidate())
        .map(|(_, reference)| reference.id.clone())
        .collect()
}

/// Whether an address carries Kory Source's product name, wherever it is deployed.
fn names_kory_source(site: &str) -> bool {
    url::Url::parse(site).is_ok_and(|url| {
        url.host_str()
            .is_some_and(|host| host.starts_with("kory-source."))
    })
}

/// Every Kory Source record in a tool result, through the envelopes each agent wraps it in.
fn records(value: &Value, record: &mut impl FnMut(&Value)) {
    let listed = |fields: &Value, name: &str| {
        let rows = fields.get(name).and_then(Value::as_array);
        rows.cloned().unwrap_or_default()
    };
    match value {
        Value::String(text) if text.trim_start().starts_with(['{', '[']) => {
            if let Ok(inner) = serde_json::from_str::<Value>(text) {
                records(&inner, record);
            }
        }
        Value::Array(blocks) => blocks.iter().for_each(|block| records(block, record)),
        Value::Object(fields) if fields.get("isError") == Some(&Value::Bool(true)) => {}
        Value::Object(fields) if fields.contains_key("items") || fields.contains_key("groups") => {
            listed(value, "items").iter().for_each(&mut *record);
            for group in listed(value, "groups") {
                group
                    .get("representative")
                    .into_iter()
                    .for_each(&mut *record);
                listed(&group, "members").iter().for_each(&mut *record);
            }
        }
        Value::Object(fields) => ["result", "content", "text", "structuredContent"]
            .iter()
            .filter_map(|envelope| fields.get(*envelope))
            .for_each(|inner| records(inner, record)),
        _ => {}
    }
}

fn page(site: &str, id: &str) -> String {
    let kind = if WORK_ID.is_match(id) {
        "work"
    } else {
        "decisions"
    };
    format!("{site}/{kind}/{id}")
}

// ----------------------------------------------------------------------
// What the session's output calls
// ----------------------------------------------------------------------

/// `text` as a person reads it. Fenced code is untouched.
pub fn text(text: &str) -> String {
    draw(text, Form::Full, true)
}

/// `text` for a view that wraps lines itself.
pub fn plain_text(text: &str) -> String {
    draw(text, Form::Plain, true)
}

/// `text` for a row that is cut to fit. A row still being repainted does not wait for titles.
pub fn row(text: &str, wait: bool) -> String {
    draw(text, Form::Row, wait)
}

/// Whether a list row of `text` shows anything `row_readable` decides on.
pub fn names_items(text: &str) -> bool {
    current().is_some() && !references(text).is_empty()
}

/// Whether a list row of a stored session, which ran as the router sessions `ids` in `dir`,
/// may show what the workstation's sign-in reads.
pub fn row_readable(ids: &[String], dir: &Path) -> bool {
    current().is_some_and(|links| {
        links
            .network
            .as_ref()
            .is_some_and(|network| !ids.iter().any(|id| (network.holds_grant)(id, Some(dir))))
    })
}

/// `text` for the list row of a stored session.
pub fn row_text(text: &str, readable: bool) -> String {
    match current() {
        Some(links) => links.replace(text, Form::Full, true, readable),
        None => text.to_string(),
    }
}

/// `text` cut to `max` characters for the list row of a stored session, with each reference
/// whole.
pub fn row_label(text: &str, max: usize, readable: bool) -> String {
    let Some(links) = current() else {
        return safe_truncate(text, max);
    };
    let ids = links.read(text);
    if readable {
        links.settle(ids, true);
    }
    let pieces = links.pieces(text, readable);
    if pieces.iter().all(|(_, shown)| shown.is_none()) {
        return safe_truncate(text, max);
    }
    let mut label = String::new();
    let mut left = max;
    for (raw, shown) in pieces {
        let size = match &shown {
            Some(shown) => shown.text.chars().count(),
            None => raw.chars().count(),
        };
        match shown {
            Some(shown) => label.push_str(&shown.draw(Form::Full)),
            None => label.push_str(&safe_truncate(&raw, left.max(3))),
        }
        left = left.saturating_sub(size);
        if left == 0 {
            break;
        }
    }
    label
}

/// A finished `row` of `text` with the address of each title it shows, where titles cannot be
/// links: in the row when everything fits, else each on a line below it, never cut.
#[allow(clippy::string_slice)]
pub fn with_addresses(row: String, text: &str, width: Option<usize>) -> String {
    let shown: Vec<Shown> = references_shown(text);
    if !shown.iter().any(|shown| shown.address().is_some()) {
        return row;
    }
    let mut inline = String::new();
    let mut rest = row.as_str();
    let mut below = Vec::new();
    let mut whole = true;
    for shown in shown {
        let Some(at) = rest.find(&shown.text) else {
            whole = false;
            // The row was cut inside this title, or before it.
            let icon = shown.text.split(' ').next().unwrap_or_default();
            if rest.contains(icon) {
                below.push(shown);
            }
            break;
        };
        let end = at + shown.text.len();
        inline.push_str(&rest[..end]);
        if let Some(address) = shown.address() {
            inline.push_str(&format!(" ({address})"));
        }
        rest = &rest[end..];
        below.push(shown);
    }
    inline.push_str(rest);
    if whole && width.is_none_or(|width| console::measure_text_width(&inline) < width) {
        return inline;
    }
    below.retain(|shown| shown.address().is_some());
    std::iter::once(row)
        .chain(listed(below))
        .collect::<Vec<_>>()
        .join("\n")
}

/// The references in `text`, each on a line of its own as a link or a title and its address,
/// for a view that shows the text itself without links.
pub fn list(text: &str) -> Vec<String> {
    let mut shown = references_shown(text);
    shown.retain(|shown| shown.url.is_some());
    listed(shown)
}

fn listed(mut shown: Vec<Shown>) -> Vec<String> {
    let mut seen = HashSet::new();
    shown.retain(|shown| seen.insert(shown.url.clone()));
    shown
        .iter()
        .map(|shown| format!("   ↳ {}", shown.draw(Form::Full)))
        .collect()
}

fn references_shown(text: &str) -> Vec<Shown> {
    pieces(text)
        .into_iter()
        .filter_map(|(_, shown)| shown)
        .collect()
}

fn draw(text: &str, form: Form, wait: bool) -> String {
    match current() {
        Some(links) => links.replace(text, form, wait, true),
        None => text.to_string(),
    }
}

/// Notes a tool call that reads Kory Source, so its result can mark what is Kory Source's.
pub fn call(id: &str, title: &str) {
    if let Some(links) = current() {
        links.call(id, title);
    }
}

pub fn result(response: &ToolResponse) {
    if let Some(links) = current() {
        links.result(response);
    }
}

/// Looks up the references in `content` together, before it is drawn piece by piece.
pub fn settle(content: &str) {
    settle_all([content]);
}

/// Looks up the references in separate texts together, so a list waits for one answer.
pub fn settle_all<T: AsRef<str>>(texts: impl IntoIterator<Item = T>) {
    if let Some(links) = current() {
        let ids = texts.into_iter().flat_map(|text| links.read(text.as_ref()));
        links.settle(ids.collect(), true);
    }
}

/// `text` split into plain runs and references, each with its original text.
pub fn pieces(text: &str) -> Vec<(String, Option<Shown>)> {
    match current() {
        Some(links) => links.pieces(text, true),
        None => vec![(text.to_string(), None)],
    }
}

pub fn is_work_id(text: &str) -> bool {
    WORK_ID.is_match(text)
}

/// A Markdown link whose target, or whole label, is a Kory Source item.
pub fn link(raw: &str, dest: &str) -> Option<Shown> {
    let links = current()?;
    let label = REFERENCE
        .captures(raw)
        .and_then(|captures| captures.name("label"))
        .map_or("", |label| label.as_str());
    let reference = Reference::from_link(label, dest)?;
    links.settle(vec![reference.id.clone()], true);
    links.shown(&reference, true)
}

/// Where the last word of streamed `text` starts when more of a reference may follow it.
pub fn unfinished(text: &str) -> usize {
    if current().is_none() {
        return text.len();
    }
    unfinished_word(text)
}

#[allow(clippy::string_slice)]
fn unfinished_word(text: &str) -> usize {
    let start = text
        .char_indices()
        .rev()
        .find(|(_, c)| c.is_whitespace())
        .map_or(0, |(at, c)| at + c.len_utf8());
    let word = &text[start..];
    let open = word.contains("://")
        || word
            .chars()
            .next_back()
            .is_some_and(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '/' | '-' | '#' | ':'));
    let end = if open { start } else { text.len() };
    NAMED_WORK_OPEN
        .find(&text[..end])
        .map_or(end, |named| named.start())
}

/// A new turn of router session `session` waits for titles again after an earlier one gave
/// up on them.
pub fn begin_turn(session: Option<String>) {
    if let Some(links) = current() {
        links.begin_turn(session);
    }
}

fn current() -> Option<Arc<Links>> {
    #[cfg(test)]
    {
        testing::LINKS.with(|links| links.borrow().clone())
    }
    #[cfg(not(test))]
    {
        static LINKS: std::sync::OnceLock<Option<Arc<Links>>> = std::sync::OnceLock::new();
        LINKS.get_or_init(connect).clone()
    }
}

// ----------------------------------------------------------------------
// The terminal
// ----------------------------------------------------------------------

/// Whether the terminal is known to draw labeled links (OSC 8). A multiplexer may drop them,
/// so inside one, as in an unknown terminal, the address is printed.
fn labels_links(env: impl Fn(&str) -> Option<String>) -> bool {
    let var = |name: &str| env(name).filter(|value| !value.is_empty());
    let term = var("TERM").unwrap_or_default();
    if let Some(forced) = var("FORCE_HYPERLINK") {
        return forced != "0";
    }
    if var("TMUX").is_some()
        || var("STY").is_some()
        || term.starts_with("tmux")
        || term.starts_with("screen")
        || term == "dumb"
    {
        return false;
    }
    let version = |name: &str| -> Vec<u32> {
        var(name)
            .unwrap_or_default()
            .split('.')
            .map_while(|part| part.parse().ok())
            .collect()
    };
    match var("TERM_PROGRAM").as_deref() {
        Some("WezTerm" | "ghostty") => return true,
        Some("iTerm.app") => return version("TERM_PROGRAM_VERSION") >= vec![3, 1],
        Some("vscode") => return version("TERM_PROGRAM_VERSION") >= vec![1, 72],
        _ => {}
    }
    var("WT_SESSION").is_some()
        || var("VTE_VERSION")
            .and_then(|v| v.parse::<u32>().ok())
            .is_some_and(|v| v > 5000)
        || var("KONSOLE_VERSION")
            .and_then(|v| v.parse::<u32>().ok())
            .is_some_and(|v| v >= 201_200)
        || matches!(
            term.as_str(),
            "xterm-kitty" | "xterm-ghostty" | "wezterm" | "alacritty" | "alacritty-direct"
        )
        || term.starts_with("foot")
}

// ----------------------------------------------------------------------
// Kory Source
// ----------------------------------------------------------------------

#[cfg_attr(test, allow(dead_code))]
fn connect() -> Option<Arc<Links>> {
    let stdout = std::io::stdout();
    if !stdout.is_terminal() {
        return None;
    }
    // With color off the output layer removes every escape sequence, links included.
    let escapes = anstream::AutoStream::choice(&stdout) != anstream::ColorChoice::Never;
    Some(Links::new(
        network(),
        escapes && labels_links(|name| std::env::var(name).ok()),
        escapes,
        WAIT,
    ))
}

#[cfg_attr(test, allow(dead_code))]
fn network() -> Option<Network> {
    use goose::providers::router_acp::{load_router_config, resolve_router_config};

    let cwd = std::env::current_dir().ok()?;
    let (path, explicit) = resolve_router_config(goose::config::Config::global(), &cwd).ok()?;
    let config = load_router_config(&path, explicit).ok()?;
    let source = remote_source(&config, &cwd).ok()?;
    let server = source.server_name().to_string();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .thread_name("kory-source-links")
        .enable_all()
        .build()
        .ok()?;
    Some(Network {
        server,
        lookup: Box::new(Remote {
            source: Arc::new(source),
            queue: Queue::new(runtime),
        }),
        holds_grant: Box::new(move |session, dir| {
            // A checkout that is gone names no network, so this one's counts for it too.
            [dir, Some(&cwd)]
                .into_iter()
                .flatten()
                .any(|dir| holds_grant(&config, &config.state_file, session, dir))
        }),
    })
}

/// What a free slot takes first.
#[derive(Clone, Copy)]
enum Priority {
    /// The site turns every other answer into a link.
    Site,
    Batch,
    /// One request per id, so a turn that names many must not hold up the next one.
    Legacy,
}

type Waiting = [VecDeque<BoxFuture<'static, ()>>; 3];

/// Runs lookups in the background, a few at a time.
struct Queue {
    runtime: tokio::runtime::Runtime,
    slots: Arc<Semaphore>,
    waiting: Arc<Mutex<Waiting>>,
}

impl Queue {
    fn new(runtime: tokio::runtime::Runtime) -> Self {
        Self {
            runtime,
            slots: Arc::new(Semaphore::new(REQUESTS_AT_ONCE)),
            waiting: Arc::default(),
        }
    }

    fn run(&self, priority: Priority, lookup: impl Future<Output = ()> + Send + 'static) {
        self.waiting.lock().unwrap()[priority as usize].push_back(Box::pin(lookup));
        let (slots, waiting) = (self.slots.clone(), self.waiting.clone());
        // Each task runs one lookup, but the first in line rather than the one that spawned it.
        self.runtime.spawn(async move {
            let _slot = slots.acquire_owned().await;
            let next = waiting
                .lock()
                .unwrap()
                .iter_mut()
                .find_map(VecDeque::pop_front);
            if let Some(lookup) = next {
                lookup.await;
            }
        });
    }
}

struct Remote {
    source: Arc<Source>,
    queue: Queue,
}

fn is_legacy(id: &str) -> bool {
    id.starts_with("reg_")
}

impl Lookup for Remote {
    fn start(&self, links: &Arc<Links>, ids: Vec<String>, site: bool) {
        // A legacy id answers as its current record, so each is asked alone to tell which.
        let (legacy, current): (Vec<_>, Vec<_>) = ids.into_iter().partition(|id| is_legacy(id));
        let batches = current
            .chunks(IDS_PER_CALL)
            .map(|ids| (Priority::Batch, ids.to_vec()))
            .chain(legacy.into_iter().map(|id| (Priority::Legacy, vec![id])));
        if site {
            let (source, links) = (self.source.clone(), links.clone());
            self.queue.run(Priority::Site, async move {
                // Any row names the site. Kory Source ranks every match of a query, so none is sent.
                let answer = source.call("search_decisions", json!({"limit": 1})).await;
                links.arrived(match answer {
                    Ok(payload) => Answer::Site(site_of(&payload)),
                    Err(_) => Answer::Failed { asked: Vec::new() },
                });
            });
        }
        for (priority, asked) in batches {
            let (source, links) = (self.source.clone(), links.clone());
            self.queue.run(priority, async move {
                let answer = source
                    .call("get_live_decisions", json!({ "ids": asked }))
                    .await
                    .ok()
                    .and_then(|payload| found_items(&payload, &asked));
                links.arrived(match answer {
                    Some(found) => Answer::Items { asked, found },
                    None => Answer::Failed { asked },
                });
            });
        }
    }
}

/// The records an exact read returned, by the id each was asked for.
fn found_items(payload: &Value, asked: &[String]) -> Option<HashMap<String, Item>> {
    if payload.get("scoped_by").and_then(Value::as_str) != Some("ids") {
        return None;
    }
    let list = |value: &Value, key: &str| -> Vec<Value> {
        value
            .get(key)
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
    };
    let mut items = Vec::new();
    for group in list(payload, "groups") {
        let Some(representative) = group.get("representative") else {
            continue;
        };
        items.extend(item(representative, representative));
        // Records with the same text share one representative; each keeps its own author.
        items.extend(
            list(&group, "members")
                .iter()
                .filter_map(|member| item(representative, member)),
        );
    }
    items.extend(
        list(payload, "history")
            .iter()
            .filter_map(|row| item(row, row)),
    );

    if let [legacy] = asked {
        if is_legacy(legacy) {
            items.dedup();
            return Some(match <[Item; 1]>::try_from(items) {
                Ok([item]) => HashMap::from([(legacy.clone(), item)]),
                Err(_) => HashMap::new(),
            });
        }
    }
    Some(
        items
            .into_iter()
            .filter(|item| asked.contains(&item.id))
            .map(|item| (item.id.clone(), item))
            .collect(),
    )
}

/// `text` supplies the kind and title, `row` the identity and author.
fn item(text: &Value, row: &Value) -> Option<Item> {
    let field = |value: &Value, key: &str| -> Option<String> {
        // Line breaks become spaces before the control characters go.
        let words = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
        let line = super::output::sanitize_terminal_line(&words(value.get(key)?.as_str()?));
        let line = line
            .chars()
            .filter(|c| !matches!(c, '\u{61c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'))
            .collect::<String>();
        let line = words(&line);
        (!line.is_empty()).then_some(line)
    };
    let id = field(row, "id")?;
    let author = match field(text, "kind")?.as_str() {
        "work" if WORK_ID.is_match(&id) => Author::Other,
        "decision" if DECISION_ID.is_match(&id) => match field(row, "author_kind").as_deref() {
            Some("human") => Author::Person,
            Some("agent") => Author::Agent,
            _ => Author::Other,
        },
        _ => return None,
    };
    let title = field(text, "plain_title").or_else(|| field(text, "title"))?;
    let names_itself = references(&title.to_ascii_lowercase())
        .iter()
        .any(|(_, reference)| reference.id == id);
    if names_itself || RAW_ID.is_match(&title) {
        // The record is real and opens its page, but its title would show an id.
        return Some(Item {
            id,
            title: ITEM.to_string(),
            author: Author::Other,
        });
    }
    Some(Item { id, title, author })
}

fn site_of(payload: &Value) -> Option<String> {
    row_site(payload.get("items")?.as_array()?.first()?)
}

/// The site of Kory Source's own page address, taken only from a row whose address names it.
fn row_site(row: &Value) -> Option<String> {
    let id = row.get("id")?.as_str()?;
    let site = row.get("url")?.as_str()?.strip_suffix(&page("", id))?;
    let parsed = url::Url::parse(site).ok()?;
    let loopback = matches!(parsed.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
    let safe = site
        .chars()
        .all(|c| c.is_ascii_graphic() && !matches!(c, ';' | '<' | '>' | '(' | ')' | '?' | '#'));
    let trusted = parsed.scheme() == "https" || (parsed.scheme() == "http" && loopback);
    (safe && trusted && parsed.username().is_empty() && parsed.password().is_none())
        .then(|| site.to_string())
}

#[cfg(test)]
#[path = "source_links_tests.rs"]
pub(crate) mod testing;
