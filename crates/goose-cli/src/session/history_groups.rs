use console::{measure_text_width, style};
use goose::conversation::message::ToolNameParts;
use rmcp::model::JsonObject;
use serde_json::Value;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::Path;

use super::output::{kory_red, kory_yellow, sanitize_terminal_line};
use super::source_links;
use super::tool_calls::CallStatus;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GroupKind {
    Thinking,
    Command,
    Explore,
    Edit,
    Route,
    Web,
    Other,
    ExternalMessage,
    Reply,
}

impl GroupKind {
    pub fn emoji(self) -> &'static str {
        match self {
            Self::Thinking => "🤔",
            Self::Command => "💻",
            Self::Explore => "🔍",
            Self::Edit => "📝",
            Self::Route => "🔀",
            Self::Web => "🌐",
            Self::Other => "🔧",
            Self::ExternalMessage => "🤖",
            Self::Reply => "🌱",
        }
    }

    pub fn coalesces_consecutive(self) -> bool {
        matches!(self, Self::Command | Self::Explore | Self::Edit | Self::Web)
    }

    pub fn detail_header(self, count: usize) -> String {
        match self {
            Self::Thinking => "── thought ".to_string(),
            Self::ExternalMessage => "── external message ".to_string(),
            Self::Reply => "── message ".to_string(),
            Self::Route => "── routing ".to_string(),
            _ if count > 1 => format!("── history group ({count} items) "),
            _ => "── tool call ".to_string(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct GroupItem {
    pub id: String,
    pub detail: String,
    /// What the agent said the call is for (a shell tool's `description` argument).
    pub description: Option<String>,
    pub status: CallStatus,
}

/// The agent's own one-line account of a call, when its arguments carry one.
pub fn call_description(args: Option<&JsonObject>) -> Option<String> {
    let text = args?.get("description")?.as_str()?;
    let line = sanitize_terminal_line(text.trim().lines().next()?);
    let line = line.trim().trim_end_matches('.');
    (!line.is_empty()).then(|| console::truncate_str(line, 100, "…").into_owned())
}

pub fn thought_hash_id(text: &str) -> String {
    let normalized: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut hasher = DefaultHasher::new();
    normalized.hash(&mut hasher);
    format!("thought-{:016x}", hasher.finish())
}

pub fn reply_prefix_key(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_whitespace())
        .take(24)
        .collect::<String>()
        .to_ascii_lowercase()
}

pub fn reply_id_from_text(text: &str) -> String {
    let key = reply_prefix_key(text);
    let mut hasher = DefaultHasher::new();
    key.hash(&mut hasher);
    format!("reply-{:016x}", hasher.finish())
}

pub fn one_line_preview(text: &str, max_chars: usize) -> Option<String> {
    let joined: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let clean = sanitize_terminal_line(joined.trim());
    if clean.is_empty() {
        return None;
    }
    let chars: Vec<char> = clean.chars().collect();
    if chars.len() <= max_chars {
        Some(clean)
    } else {
        let head: String = chars[..max_chars.saturating_sub(1)].iter().collect();
        Some(format!("{head}…"))
    }
}

/// `one_line_preview` with Kory Source references as titles, cut only after they are drawn.
/// Text still arriving neither waits for titles nor shows a partial reference.
fn linked_preview(text: &str, max_chars: usize, finished: bool) -> Option<String> {
    let whole = one_line_preview(text, usize::MAX)?;
    let end = if finished {
        whole.len()
    } else {
        source_links::unfinished(&whole)
    };
    let settled = whole.get(..end).unwrap_or(&whole);
    let shown = source_links::row(settled, finished);
    if shown == whole {
        return one_line_preview(text, max_chars);
    }
    Some(console::truncate_str(shown.trim_end(), max_chars, "…").into_owned())
        .filter(|line| !line.is_empty())
}

pub fn classify_tool_call(
    acp_kind: Option<&str>,
    name: &str,
    args: Option<&JsonObject>,
    raw_summary: &str,
) -> (GroupKind, String) {
    let clean_summary = sanitize_terminal_line(raw_summary.trim());
    if clean_summary.starts_with("kory · ") {
        return (GroupKind::Route, clean_summary);
    }

    let str_arg = |keys: &[&str]| -> Option<String> {
        let map = args?;
        keys.iter().find_map(|k| {
            map.get(*k)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(sanitize_terminal_line)
        })
    };

    if let Some(kind) = acp_kind {
        match kind {
            "execute" => {
                return (
                    GroupKind::Command,
                    command_detail(name, &str_arg, &clean_summary),
                );
            }
            "read" | "search" => {
                return (
                    GroupKind::Explore,
                    file_or_search_detail(name, &str_arg, &clean_summary),
                );
            }
            "edit" | "delete" | "move" => {
                return (
                    GroupKind::Edit,
                    file_or_search_detail(name, &str_arg, &clean_summary),
                );
            }
            "fetch" => {
                let detail = str_arg(&["url", "query"]).unwrap_or_else(|| clean_summary.clone());
                return (GroupKind::Web, detail);
            }
            _ => {}
        }
    }

    let trimmed_name = name.trim();
    let parts = ToolNameParts::from(trimmed_name);
    let tool_lower = parts.tool_name.to_ascii_lowercase();

    if matches!(tool_lower.as_str(), "delegate" | "subagent") {
        return (GroupKind::Route, clean_summary);
    }

    if tool_lower == "text_editor" || tool_lower == "str_replace_editor" {
        if str_arg(&["command"]).as_deref() == Some("view") {
            return (
                GroupKind::Explore,
                file_or_search_detail(name, &str_arg, &clean_summary),
            );
        }
        return (
            GroupKind::Edit,
            file_or_search_detail(name, &str_arg, &clean_summary),
        );
    }

    if matches!(
        tool_lower.as_str(),
        "shell"
            | "terminal"
            | "bash"
            | "sh"
            | "zsh"
            | "exec"
            | "run_command"
            | "execute"
            | "execute_code"
            | "execute_javascript"
            | "execute_typescript"
            | "mount"
    ) || trimmed_name.starts_with("Run ")
        || trimmed_name.starts_with("Bash")
        || trimmed_name.starts_with("Terminal")
    {
        return (
            GroupKind::Command,
            command_detail(name, &str_arg, &clean_summary),
        );
    }

    if matches!(
        tool_lower.as_str(),
        "read"
            | "read_file"
            | "view"
            | "view_file"
            | "cat"
            | "grep"
            | "rg"
            | "glob"
            | "find"
            | "find_by_name"
            | "grep_search"
            | "list"
            | "list_dir"
            | "ls"
    ) || trimmed_name.starts_with("File ")
        || trimmed_name.starts_with("Read ")
        || trimmed_name.starts_with("cat ")
        || trimmed_name.starts_with("Grep")
        || trimmed_name.starts_with("Glob")
        || trimmed_name.starts_with("Search ")
        || trimmed_name.starts_with("List ")
    {
        return (
            GroupKind::Explore,
            file_or_search_detail(name, &str_arg, &clean_summary),
        );
    }

    if matches!(
        tool_lower.as_str(),
        "write"
            | "write_file"
            | "edit"
            | "edit_file"
            | "replace"
            | "multi_edit"
            | "create_file"
            | "patch"
    ) || trimmed_name.starts_with("Edit ")
        || trimmed_name.starts_with("Write ")
        || trimmed_name.starts_with("Update ")
        || trimmed_name.starts_with("Create ")
    {
        return (
            GroupKind::Edit,
            file_or_search_detail(name, &str_arg, &clean_summary),
        );
    }

    if matches!(
        tool_lower.as_str(),
        "web_search" | "search_web" | "webfetch" | "web_fetch" | "fetch" | "read_url_content"
    ) || trimmed_name.starts_with("Fetch ")
    {
        let detail = str_arg(&["url", "query"]).unwrap_or(clean_summary);
        return (GroupKind::Web, detail);
    }

    (GroupKind::Other, clean_summary)
}

fn command_detail(
    name: &str,
    str_arg: &dyn Fn(&[&str]) -> Option<String>,
    clean_summary: &str,
) -> String {
    if let Some(cmd) = str_arg(&["command", "cmd", "CommandLine"]) {
        let first = cmd.lines().next().unwrap_or_default().trim();
        if !first.is_empty() {
            return first.to_string();
        }
    }
    for prefix in ["shell ", "Run ", "Bash ", "Terminal "] {
        if let Some(rest) = clean_summary.strip_prefix(prefix) {
            let trimmed = rest.trim();
            if !trimmed.is_empty() && trimmed != "developer" {
                return trimmed.to_string();
            }
        }
    }
    let trimmed = name.trim();
    if trimmed.is_empty() {
        clean_summary.to_string()
    } else {
        sanitize_terminal_line(trimmed)
    }
}

fn file_or_search_detail(
    name: &str,
    str_arg: &dyn Fn(&[&str]) -> Option<String>,
    clean_summary: &str,
) -> String {
    if let Some(path) = str_arg(&["path", "file_path", "file", "TargetFile", "SearchPath"]) {
        return compact_path_label(&path);
    }
    if let Some(query) = str_arg(&["pattern", "query", "Query", "Pattern"]) {
        return query;
    }
    for prefix in [
        "File ", "Read ", "cat ", "Edit ", "Write ", "Update ", "Create ", "List ", "Search ",
    ] {
        if let Some(rest) = clean_summary
            .strip_prefix(prefix)
            .or_else(|| name.trim().strip_prefix(prefix))
        {
            let trimmed = rest.trim();
            if !trimmed.is_empty() {
                return compact_path_label(trimmed);
            }
        }
    }
    for prefix in ["write ", "edit ", "read "] {
        if let Some(rest) = clean_summary.strip_prefix(prefix) {
            let trimmed = rest.trim();
            if !trimmed.is_empty() {
                return compact_path_label(trimmed);
            }
        }
    }
    clean_summary.to_string()
}

fn compact_path_label(raw: &str) -> String {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return raw.trim().to_string();
    }
    Path::new(trimmed)
        .file_name()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| trimmed.to_string())
}

pub fn aggregate_status(items: &[GroupItem]) -> CallStatus {
    if items.iter().any(|i| i.status == CallStatus::Failed) {
        CallStatus::Failed
    } else if items.iter().any(|i| i.status == CallStatus::Running) {
        CallStatus::Running
    } else {
        CallStatus::Done
    }
}

pub fn format_group_parts(
    kind: GroupKind,
    items: &[GroupItem],
    intent: Option<&str>,
) -> (&'static str, String, Option<String>, CallStatus) {
    let emoji = kind.emoji();
    let status = aggregate_status(items);
    let running = status == CallStatus::Running;

    match kind {
        GroupKind::Thinking => {
            // The emoji already says it is thinking, so the thought itself is the headline.
            let headline = items
                .first()
                .and_then(|i| linked_preview(&i.detail, 140, !running))
                .unwrap_or_else(|| "Thinking…".to_string());
            (emoji, headline, None, status)
        }
        GroupKind::Command => {
            let headline = command_headline(items, running, intent);
            (emoji, headline, command_group_preview(items), status)
        }
        GroupKind::Explore => {
            let unique = unique_labels(items);
            let n = unique.len().max(1);
            let verb = if running { "Exploring" } else { "Explored" };
            let headline = if n == 1 {
                format!("{verb} 1 file")
            } else {
                format!("{verb} {n} files")
            };
            (emoji, headline, join_labels(&unique), status)
        }
        GroupKind::Edit => {
            let unique = unique_labels(items);
            let n = unique.len().max(1);
            let verb = if running { "Editing" } else { "Edited" };
            let headline = if n == 1 {
                format!("{verb} 1 file")
            } else {
                format!("{verb} {n} files")
            };
            (emoji, headline, join_labels(&unique), status)
        }
        GroupKind::Web => {
            let unique = unique_labels(items);
            let n = unique.len().max(1);
            let verb = if running { "Fetching" } else { "Fetched" };
            let headline = if n == 1 {
                format!("{verb} 1 resource")
            } else {
                format!("{verb} {n} resources")
            };
            (emoji, headline, join_labels(&unique), status)
        }
        GroupKind::Route => {
            let headline = items
                .last()
                .map(|i| i.detail.clone())
                .unwrap_or_else(|| "kory".to_string());
            (emoji, headline, None, status)
        }
        GroupKind::ExternalMessage => {
            let sender = items
                .first()
                .map(|i| i.id.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or("agent");
            let preview = items
                .first()
                .and_then(|i| linked_preview(&i.detail, 120, true));
            (emoji, format!("Message from {sender}"), preview, status)
        }
        GroupKind::Reply => {
            let preview = items
                .first()
                .and_then(|i| linked_preview(&i.detail, 120, true));
            (emoji, "Assistant response".to_string(), preview, status)
        }
        GroupKind::Other => {
            let headline = items
                .last()
                .map(|i| i.detail.clone())
                .unwrap_or_else(|| "Tool call".to_string());
            (emoji, headline, None, status)
        }
    }
}

/// CLIs whose subcommand says what ran (`git status`, `aws s3`), not just the program.
const SUBCOMMAND_CLIS: &[&str] = &[
    "aws", "brew", "cargo", "docker", "gcloud", "gh", "git", "go", "just", "kory", "kubectl",
    "npm", "pnpm", "yarn",
];

/// What a command line runs, in a word or two: `cd x && FOO=1 git -C y status` is `git`
/// with its subcommand where one is given.
pub fn command_label(command: &str) -> String {
    let segments = command.split(['|', ';', '&']).map(str::trim);
    for segment in segments {
        let mut words = segment
            .split_whitespace()
            .map(|w| w.trim_matches(['"', '\'', '(', ')']))
            .filter(|w| !w.is_empty())
            .skip_while(|w| {
                let program = w.rsplit('/').next().unwrap_or(w);
                w.contains('=') && !w.starts_with('-')
                    || matches!(
                        program,
                        "sudo" | "env" | "time" | "nohup" | "exec" | "command"
                    )
            });
        let Some(first) = words.next() else {
            continue;
        };
        if matches!(
            first,
            "cd" | "export" | "source" | "." | "set" | "pushd" | "popd"
        ) {
            continue;
        }
        let program = first.rsplit('/').next().unwrap_or(first).to_string();
        if SUBCOMMAND_CLIS.contains(&program.as_str()) {
            let mut rest = words.peekable();
            while let Some(word) = rest.next() {
                if word.starts_with('-') {
                    // `git -C dir status`: a flag's value is not the subcommand.
                    if matches!(word, "-C" | "-c" | "--profile" | "--region" | "-p" | "-R") {
                        rest.next();
                    }
                    continue;
                }
                return format!("{program} {word}");
            }
        }
        return program;
    }
    command.trim().to_string()
}

fn command_group_preview(items: &[GroupItem]) -> Option<String> {
    // One command with nothing saying what it is for: the command line says the most.
    if let [item] = items {
        let label = command_label(&item.detail);
        if item.description.is_none()
            && command_purpose(&item.detail).is_none()
            && label != item.detail.trim()
        {
            let line = one_line_preview(&item.detail, 80)?;
            return Some(match item.status {
                CallStatus::Failed => format!("`{line}` failed"),
                _ => format!("`{line}`"),
            });
        }
    }
    // Several commands: each by what the agent said it is for, else by its program.
    let described = items.len() > 1;
    let mut labels: Vec<(String, bool)> = Vec::new();
    for item in items {
        let label = match &item.description {
            Some(description) if described => description.clone(),
            _ => format!("`{}`", command_label(&item.detail)),
        };
        let failed = item.status == CallStatus::Failed;
        match labels.iter_mut().find(|(l, _)| *l == label) {
            Some(existing) => existing.1 |= failed,
            None => labels.push((label, failed)),
        }
    }
    let shown: Vec<String> = labels
        .iter()
        .map(|(label, failed)| {
            if *failed {
                format!("{label} failed")
            } else {
                label.clone()
            }
        })
        .collect();
    match shown.as_slice() {
        [] => None,
        [one] => Some(one.clone()),
        [init @ .., last] if shown.len() <= 3 => Some(format!("{} and {last}", init.join(", "))),
        _ => Some(format!(
            "{} and {} more",
            shown[..3].join(", "),
            shown.len() - 3
        )),
    }
}

fn unique_labels(items: &[GroupItem]) -> Vec<(String, bool)> {
    let mut out: Vec<(String, bool)> = Vec::new();
    for item in items {
        let failed = item.status == CallStatus::Failed;
        if let Some(existing) = out.iter_mut().find(|(d, _)| d == &item.detail) {
            existing.1 |= failed;
        } else {
            out.push((item.detail.clone(), failed));
        }
    }
    out
}

fn join_labels(unique: &[(String, bool)]) -> Option<String> {
    if unique.is_empty() {
        return None;
    }
    let formatted: Vec<String> = unique
        .iter()
        .map(|(label, failed)| {
            if *failed {
                format!("{label}: failed")
            } else {
                label.clone()
            }
        })
        .collect();
    if formatted.len() <= 3 {
        Some(formatted.join(", "))
    } else {
        let extra = formatted.len() - 3;
        Some(format!("{}, +{extra} more", formatted[..3].join(", ")))
    }
}

pub fn render_group_line(kind: GroupKind, items: &[GroupItem], width: Option<usize>) -> String {
    render_group_line_with_intent(kind, items, width, None)
}

/// `render_group_line` for a message or thought that will not be drawn again, with the address
/// of each Kory Source item it names where the terminal cannot link the title.
pub fn render_finished_line(kind: GroupKind, items: &[GroupItem], width: Option<usize>) -> String {
    let line = render_group_line(kind, items, width);
    match items
        .first()
        .and_then(|item| one_line_preview(&item.detail, usize::MAX))
    {
        Some(text) => source_links::with_addresses(line, &text, width),
        None => line,
    }
}

/// `render_group_line`, headlining a command group with the assistant's stated intent when no
/// command says what it is for.
pub fn render_group_line_with_intent(
    kind: GroupKind,
    items: &[GroupItem],
    width: Option<usize>,
    intent: Option<&str>,
) -> String {
    let (emoji, headline, detail, status) = format_group_parts(kind, items, intent);
    // A running command trails "...", so leave it room.
    let ellipsis = if kind == GroupKind::Command && status == CallStatus::Running {
        "..."
    } else {
        ""
    };
    let max_cols = width
        .and_then(|w| (w > 2).then_some(w - 1))
        .map(|limit| limit.saturating_sub(ellipsis.len()).max(1));
    let line = group_line_parts(emoji, &headline, detail, status, max_cols);
    format!("{line}{ellipsis}")
}

fn group_line_parts(
    emoji: &str,
    headline: &str,
    detail: Option<String>,
    status: CallStatus,
    max_cols: Option<usize>,
) -> String {
    let gap = " ";
    let prefix_plain = format!("{emoji}{gap}");
    let prefix_w = measure_text_width(&prefix_plain);
    let headline_shown = match max_cols {
        Some(limit) if prefix_w < limit => {
            console::truncate_str(headline, limit - prefix_w, "…").into_owned()
        }
        _ => headline.to_string(),
    };

    let colored_headline = match status {
        CallStatus::Done => style(&headline_shown).white().bright().to_string(),
        CallStatus::Running => kory_yellow(&headline_shown),
        CallStatus::Failed => kory_red(&headline_shown),
    };

    let Some(detail) = detail.filter(|d| !d.is_empty()) else {
        return format!("{emoji}{gap}{colored_headline}");
    };

    let used = prefix_w + measure_text_width(&headline_shown);
    match max_cols {
        Some(limit) if used + 4 >= limit => format!("{emoji}{gap}{colored_headline}"),
        Some(limit) => {
            let avail_inner = limit - used - 3; // " (" + ")"
            let inner = if measure_text_width(&detail) > avail_inner {
                console::truncate_str(&detail, avail_inner, "…").into_owned()
            } else {
                detail
            };
            format!(
                "{emoji}{gap}{colored_headline} {}",
                style(format!("({inner})")).dim()
            )
        }
        None => format!(
            "{emoji}{gap}{colored_headline} {}",
            style(format!("({detail})")).dim()
        ),
    }
}

/// What a command is for, keyed by [`command_label`]: its present and past phrasing.
const COMMAND_PURPOSES: &[(&str, &str, &str)] = &[
    ("cargo install", "installing binary", "installed binary"),
    ("cargo test", "running tests", "ran tests"),
    ("cargo nextest", "running tests", "ran tests"),
    ("cargo clippy", "linting", "linted"),
    ("cargo fmt", "formatting", "formatted"),
    ("cargo build", "building", "built"),
    ("cargo check", "checking build", "checked build"),
    ("npm test", "running tests", "ran tests"),
    ("pnpm test", "running tests", "ran tests"),
    ("pytest", "running tests", "ran tests"),
    ("git push", "pushing", "pushed"),
    ("git pull", "pulling", "pulled"),
    ("git fetch", "fetching", "fetched"),
    ("git commit", "committing", "committed"),
    ("git merge", "merging", "merged"),
    ("git rebase", "rebasing", "rebased"),
    ("git status", "checking git status", "checked git status"),
    ("git diff", "reviewing changes", "reviewed changes"),
    ("git log", "reading history", "read history"),
    ("gh pr create", "opening PR", "opened PR"),
    ("gh pr merge", "merging PR", "merged PR"),
    ("gh pr comment", "commenting on PR", "commented on PR"),
    ("gh pr checks", "checking PR", "checked PR"),
    ("gh pr view", "reading PR", "read PR"),
    ("gh pr list", "listing PRs", "listed PRs"),
    ("gh issue view", "reading issue", "read issue"),
    ("brew update", "updating Homebrew", "updated Homebrew"),
    ("brew upgrade", "updating Homebrew", "updated Homebrew"),
    (
        "brew install",
        "installing with Homebrew",
        "installed with Homebrew",
    ),
    ("rg", "searching code", "searched code"),
    ("grep", "searching code", "searched code"),
    ("find", "searching files", "searched files"),
    ("fd", "searching files", "searched files"),
    ("cat", "reading files", "read files"),
    ("head", "reading files", "read files"),
    ("tail", "reading files", "read files"),
    ("ls", "listing files", "listed files"),
    ("tree", "listing files", "listed files"),
    ("curl", "fetching URL", "fetched URL"),
    ("wget", "fetching URL", "fetched URL"),
    ("ssh", "connecting to host", "connected to host"),
    ("kill", "stopping process", "stopped process"),
    ("pkill", "stopping process", "stopped process"),
    ("mkdir", "creating directory", "created directory"),
    ("cp", "copying files", "copied files"),
    ("mv", "moving files", "moved files"),
    ("rm", "deleting files", "deleted files"),
    ("chmod", "changing permissions", "changed permissions"),
    ("codesign", "signing binary", "signed binary"),
];

/// The phrasing of a command's purpose for a running or finished group, if the command has one.
fn command_purpose(command: &str) -> Option<(&'static str, &'static str)> {
    let label = command_label(command);
    COMMAND_PURPOSES
        .iter()
        .find(|(known, _, _)| *known == label)
        .map(|(_, doing, done)| (*doing, *done))
}

fn capitalized(text: &str) -> String {
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

/// The last sentence the assistant wrote before a command group, as the group's intent.
pub fn narration_intent(text: &str) -> Option<String> {
    let last_line = text
        .lines()
        .rev()
        .map(str::trim)
        .find(|line| !line.is_empty())?;
    let sentence = last_line.rsplit(". ").next()?.trim().trim_end_matches('.');
    one_line_preview(sentence, 72)
}

/// A command group's headline: what the agent said a single command is for, else what that
/// command is known to do, else what the assistant said it was doing, else the command itself.
fn command_headline(items: &[GroupItem], running: bool, intent: Option<&str>) -> String {
    let verb = if running { "Running" } else { "Ran" };
    if let [item] = items {
        if let Some(description) = &item.description {
            return description.clone();
        }
        if let Some((doing, done)) = command_purpose(&item.detail) {
            return capitalized(if running { doing } else { done });
        }
    }
    if let (true, Some(intent)) = (items.len() <= 1, intent) {
        return intent.to_string();
    }
    if let [item] = items {
        let label = command_label(&item.detail);
        if label != item.detail.trim() {
            return format!("{verb} {label}");
        }
    }
    match items.len() {
        0 | 1 => format!("{verb} 1 command"),
        n => format!("{verb} {n} commands"),
    }
}

pub fn plain_group_summary(kind: GroupKind, items: &[GroupItem]) -> String {
    let (emoji, headline, detail, _) = format_group_parts(kind, items, None);
    match detail.filter(|d| !d.is_empty()) {
        Some(d) => format!("{emoji} {headline} ({d})"),
        None => format!("{emoji} {headline}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn command(detail: &str, status: CallStatus) -> GroupItem {
        GroupItem {
            description: None,
            id: detail.to_string(),
            detail: detail.to_string(),
            status,
        }
    }

    #[test]
    fn command_labels_name_the_program_and_its_subcommand() {
        assert_eq!(command_label("grep -rn foo src"), "grep");
        assert_eq!(
            command_label("cd repo && FOO=1 git -C x status"),
            "git status"
        );
        assert_eq!(command_label("AWS_PROFILE=dev aws s3 ls"), "aws s3");
        assert_eq!(command_label("/usr/bin/env python3 -I x.py"), "python3");
        assert_eq!(command_label("sudo cargo --locked test -p x"), "cargo test");
        assert_eq!(command_label("rg foo | head -5"), "rg");
    }

    #[test]
    fn running_commands_say_what_runs_and_finished_ones_are_white() {
        let running = [
            command("grep -rn foo", CallStatus::Done),
            command("aws s3 ls", CallStatus::Running),
        ];
        assert_eq!(
            console::strip_ansi_codes(&render_group_line(GroupKind::Command, &running, None)),
            "💻 Running 2 commands (`grep` and `aws s3`)..."
        );
        let many: Vec<GroupItem> = ["ls", "cat a", "git log", "jq .", "rg x"]
            .into_iter()
            .map(|c| command(c, CallStatus::Done))
            .collect();
        assert_eq!(
            plain_group_summary(GroupKind::Command, &many),
            "💻 Ran 5 commands (`ls`, `cat`, `git log` and 2 more)"
        );
        console::set_colors_enabled(true);
        let done = render_group_line(GroupKind::Command, &many[..1], None);
        console::set_colors_enabled(false);
        assert!(
            done.contains("Listed files") && !done.contains("129;199;132"),
            "{done:?}"
        );
    }

    #[test]
    fn a_known_command_names_its_purpose_and_unknown_ones_fall_back_to_the_narration() {
        let install = [command(
            "cargo --locked install --path crates/goose-cli",
            CallStatus::Running,
        )];
        assert_eq!(command_headline(&install, true, None), "Installing binary");
        assert_eq!(
            command_headline(&[], false, Some("I'll check the branch")),
            "I'll check the branch"
        );
        let unknown = [command("./scripts/whatever.sh", CallStatus::Done)];
        assert_eq!(
            command_headline(&unknown, false, Some("Pulled the new commits")),
            "Pulled the new commits"
        );
        assert_eq!(command_headline(&unknown, false, None), "Ran whatever.sh");
        let described = [GroupItem {
            description: Some("Rebuild the search index".to_string()),
            ..command("./scripts/whatever.sh --all", CallStatus::Done)
        }];
        assert_eq!(
            plain_group_summary(GroupKind::Command, &described),
            "💻 Rebuild the search index (`whatever.sh`)"
        );
        let argued = [command("./scripts/whatever.sh --all", CallStatus::Done)];
        assert_eq!(
            plain_group_summary(GroupKind::Command, &argued),
            "💻 Ran whatever.sh (`./scripts/whatever.sh --all`)"
        );
        let two = [
            command("rg foo", CallStatus::Done),
            command("rg bar", CallStatus::Done),
        ];
        assert_eq!(
            command_headline(&two, false, Some("Searching")),
            "Ran 2 commands"
        );
    }

    #[test]
    fn the_narration_is_the_last_sentence_the_assistant_wrote() {
        assert_eq!(
            narration_intent(
                "The pull fast-forwarded cleanly. Next I'll find the install recipe.\n"
            ),
            Some("Next I'll find the install recipe".to_string())
        );
        assert_eq!(
            narration_intent("First line.\n\nI'll read the build recipes.\n\n"),
            Some("I'll read the build recipes".to_string())
        );
        assert_eq!(narration_intent("  \n\n"), None);
    }
}
