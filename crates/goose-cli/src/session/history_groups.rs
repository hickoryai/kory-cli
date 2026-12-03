use console::{measure_text_width, style};
use goose::conversation::message::ToolNameParts;
use rmcp::model::JsonObject;
use serde_json::Value;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::Path;
use std::time::Duration;

use super::output::{kory_red, kory_yellow, sanitize_terminal_line, sapling_green};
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
            Self::Command => "🖥️",
            Self::Explore => "🔍",
            Self::Edit => "✏️",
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
    pub status: CallStatus,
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
    elapsed: Option<Duration>,
) -> (&'static str, String, Option<String>, CallStatus) {
    let emoji = kind.emoji();
    let status = aggregate_status(items);
    let running = status == CallStatus::Running;

    match kind {
        GroupKind::Thinking => {
            let preview = items.first().and_then(|i| one_line_preview(&i.detail, 140));
            let headline = if running {
                "Thinking…".to_string()
            } else if let Some(dur) = elapsed.filter(|d| d.as_millis() >= 100) {
                format!("Thought for {:.1}s", dur.as_secs_f64())
            } else {
                "Thought".to_string()
            };
            (emoji, headline, preview, status)
        }
        GroupKind::Command => {
            let n = items.len().max(1);
            let verb = if running { "Running" } else { "Ran" };
            let noun = if n == 1 { "1 command" } else { "" };
            let headline = if n == 1 {
                format!("{verb} {noun}")
            } else {
                format!("{verb} {n} commands")
            };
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
            let preview = items.first().and_then(|i| one_line_preview(&i.detail, 120));
            (emoji, format!("Message from {sender}"), preview, status)
        }
        GroupKind::Reply => {
            let preview = items.first().and_then(|i| one_line_preview(&i.detail, 120));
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

fn command_group_preview(items: &[GroupItem]) -> Option<String> {
    if items.is_empty() {
        return None;
    }
    let fmt = |item: &GroupItem| {
        if item.status == CallStatus::Failed {
            format!("{}: failed", item.detail)
        } else {
            item.detail.clone()
        }
    };
    if items.len() == 1 {
        return Some(fmt(&items[0]));
    }
    if items.len() == 2 {
        return Some(format!("{} · {}", fmt(&items[0]), fmt(&items[1])));
    }
    let mut chosen_indices: Vec<usize> = items
        .iter()
        .enumerate()
        .filter(|(_, item)| item.status == CallStatus::Failed)
        .map(|(i, _)| i)
        .collect();
    let last_idx = items.len() - 1;
    if !chosen_indices.contains(&last_idx) {
        chosen_indices.push(last_idx);
    }
    if chosen_indices.len() == 1 && items.len() >= 2 {
        chosen_indices.insert(0, items.len() - 2);
    }
    if chosen_indices.len() > 2 {
        let len = chosen_indices.len();
        chosen_indices.drain(0..len - 2);
    }
    let hidden = items.len().saturating_sub(chosen_indices.len());
    let shown = chosen_indices
        .into_iter()
        .map(|idx| fmt(&items[idx]))
        .collect::<Vec<_>>()
        .join(" · ");
    if hidden > 0 {
        Some(format!("+{hidden} · {shown}"))
    } else {
        Some(shown)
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

pub fn render_group_line(
    kind: GroupKind,
    items: &[GroupItem],
    elapsed: Option<Duration>,
    width: Option<usize>,
) -> String {
    let (emoji, headline, detail, status) = format_group_parts(kind, items, elapsed);
    let max_cols = width.and_then(|w| (w > 2).then_some(w - 1));

    let prefix_plain = format!("{emoji} ");
    let prefix_w = measure_text_width(&prefix_plain);
    let headline_shown = match max_cols {
        Some(limit) if prefix_w < limit => {
            console::truncate_str(&headline, limit - prefix_w, "…").into_owned()
        }
        _ => headline.clone(),
    };

    let colored_headline = match status {
        CallStatus::Done => sapling_green(&headline_shown),
        CallStatus::Running => kory_yellow(&headline_shown),
        CallStatus::Failed => kory_red(&headline_shown),
    };

    let Some(detail) = detail.filter(|d| !d.is_empty()) else {
        return format!("{emoji} {colored_headline}");
    };

    let used = prefix_w + measure_text_width(&headline_shown);
    match max_cols {
        Some(limit) if used + 4 >= limit => format!("{emoji} {colored_headline}"),
        Some(limit) => {
            let avail_inner = limit - used - 3; // " (" + ")"
            let inner = if measure_text_width(&detail) > avail_inner {
                console::truncate_str(&detail, avail_inner, "…").into_owned()
            } else {
                detail
            };
            format!(
                "{emoji} {colored_headline} {}",
                style(format!("({inner})")).dim()
            )
        }
        None => format!(
            "{emoji} {colored_headline} {}",
            style(format!("({detail})")).dim()
        ),
    }
}

pub fn plain_group_summary(
    kind: GroupKind,
    items: &[GroupItem],
    elapsed: Option<Duration>,
) -> String {
    let (emoji, headline, detail, _) = format_group_parts(kind, items, elapsed);
    match detail.filter(|d| !d.is_empty()) {
        Some(d) => format!("{emoji} {headline} ({d})"),
        None => format!("{emoji} {headline}"),
    }
}
