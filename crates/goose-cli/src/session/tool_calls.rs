//! The session's tool calls. The transcript shows each as one `▸` line; ↑ from an empty
//! prompt (or, during a turn, from the input line when nothing is queued) moves into them.
//! They are listed full screen, oldest at the top and the newest selected just above where
//! the input was: ↑/↓ move, ↓ past the newest goes back to the input, Enter shows everything
//! about one call (title, arguments, command, output, status, error), and Esc, Enter or q
//! closes that again.

use super::child_sessions::{Key, Screen};
use super::history::{History, Older};
use super::history_groups::{
    self, aggregate_status, classify_tool_call, plain_group_summary, reply_id_from_text,
    reply_prefix_key, thought_hash_id, GroupItem, GroupKind,
};
use super::output::{external_message_lines, sanitize_terminal_line, tool_call_summary};
use super::router_notices::{self, Segment};
use console::style;
use goose::conversation::message::{Message, MessageContent, ToolResponse};
use rmcp::model::{JsonObject, Role};
use serde_json::Value;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio_util::task::AbortOnDropHandle;

/// Whether the session has tool calls to move into, for the line editor's ↑ handler.
static AVAILABLE: AtomicBool = AtomicBool::new(false);
static REQUESTED: AtomicBool = AtomicBool::new(false);

/// Stored messages read at once when searching older history for a clicked call.
const OLDER_MESSAGES: usize = 2_000;
/// Pages of them read looking for a clicked call.
const OLDER_PAGES: usize = 10;

pub fn set_available(available: bool) {
    AVAILABLE.store(available, Ordering::Relaxed);
}

/// From the line editor's ↑ handler: true when there are tool calls to move into.
pub fn request_focus() -> bool {
    let available = AVAILABLE.load(Ordering::Relaxed);
    REQUESTED.store(available, Ordering::Relaxed);
    available
}

/// The prompt's ↑ asked for the tool calls; taken once the line editor has returned.
pub fn take_focus_request() -> bool {
    REQUESTED.swap(false, Ordering::Relaxed)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallStatus {
    Running,
    Done,
    Failed,
}

impl CallStatus {
    fn label(self) -> &'static str {
        match self {
            CallStatus::Running => "running",
            CallStatus::Done => "done",
            CallStatus::Failed => "failed",
        }
    }
}

#[derive(Debug, Clone)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    /// What the transcript line shows.
    pub summary: String,
    /// ACP's category for the call (`execute`, `read`, …), when the agent sent one.
    pub kind: Option<String>,
    pub arguments: Option<JsonObject>,
    pub output: Vec<String>,
    pub error: Option<String>,
    pub status: CallStatus,
    /// A router notice from the reply text rather than a tool call; `output` holds its
    /// full text.
    pub notice: bool,
    pub group_kind: Option<GroupKind>,
    pub children: Vec<ToolCall>,
    pub match_ids: Vec<String>,
}

impl ToolCall {
    pub fn matches_id(&self, target: &str) -> bool {
        self.id == target
            || self.match_ids.iter().any(|id| id == target)
            || self.children.iter().any(|child| child.id == target)
    }
}

pub fn has_tool_calls(messages: &[Message]) -> bool {
    messages.iter().rev().any(|message| {
        if !message.is_user_visible() {
            return false;
        }
        message.content.iter().any(|content| match content {
            MessageContent::ToolRequest(_)
            | MessageContent::Thinking(_)
            | MessageContent::RedactedThinking(_) => true,
            MessageContent::Text(text) => {
                (message.role == Role::Assistant && !text.text.trim().is_empty())
                    || router_notices::split(&text.text)
                        .iter()
                        .any(|segment| matches!(segment, Segment::Notice(_)))
            }
            _ => false,
        })
    })
}

/// Every tool call in `messages`, in order, with its response when one arrived.
pub fn collect(messages: &[Message]) -> Vec<ToolCall> {
    collect_page(messages, Vec::new()).0
}

/// Grouped history entries (thinking, coalesced tool groups, external messages, replies)
/// matching the collapsed rows rendered in the session transcript.
pub fn collect_groups(messages: &[Message]) -> Vec<ToolCall> {
    collect_groups_page(messages, Vec::new()).0
}

/// `collect` for part of a conversation, given the responses after it without a call there.
/// Also returns the responses whose calls come before it.
fn collect_page(
    messages: &[Message],
    later: Vec<ToolResponse>,
) -> (Vec<ToolCall>, Vec<ToolResponse>) {
    let mut calls: Vec<ToolCall> = Vec::new();
    let mut unmatched = Vec::new();
    for content in messages.iter().flat_map(|message| &message.content) {
        match content {
            MessageContent::ToolRequest(request) => {
                let kind = request
                    .tool_meta
                    .as_ref()
                    .and_then(|meta| meta.get("goose.acp.kind"))
                    .and_then(Value::as_str)
                    .map(str::to_string);
                calls.push(match &request.tool_call {
                    Ok(call) => ToolCall {
                        id: request.id.clone(),
                        name: call.name.to_string(),
                        summary: tool_call_summary(call, false)
                            .unwrap_or_else(|| call.name.to_string()),
                        kind,
                        arguments: call.arguments.clone(),
                        output: Vec::new(),
                        error: None,
                        status: CallStatus::Running,
                        notice: false,
                        group_kind: None,
                        children: Vec::new(),
                        match_ids: Vec::new(),
                    },
                    Err(error) => ToolCall {
                        id: request.id.clone(),
                        name: "invalid tool call".to_string(),
                        summary: "invalid tool call".to_string(),
                        kind,
                        arguments: None,
                        output: Vec::new(),
                        error: Some(error.message.to_string()),
                        status: CallStatus::Failed,
                        notice: false,
                        group_kind: None,
                        children: Vec::new(),
                        match_ids: Vec::new(),
                    },
                });
            }
            MessageContent::ToolResponse(response) => {
                if !answer(&mut calls, response) {
                    unmatched.push(response.clone());
                }
            }
            MessageContent::Text(text) => {
                for segment in router_notices::split(&text.text) {
                    if let Segment::Notice(notice) = segment {
                        let id = router_notices::notice_id(&notice);
                        calls.push(ToolCall {
                            id,
                            name: "kory".to_string(),
                            summary: router_notices::summary(&notice),
                            kind: Some("router notice".to_string()),
                            arguments: None,
                            output: vec![notice],
                            error: None,
                            status: CallStatus::Done,
                            notice: true,
                            group_kind: None,
                            children: Vec::new(),
                            match_ids: Vec::new(),
                        });
                    }
                }
            }
            _ => {}
        }
    }
    unmatched.extend(
        later
            .into_iter()
            .filter(|response| !answer(&mut calls, response)),
    );
    (calls, unmatched)
}

fn collect_groups_page(
    messages: &[Message],
    later: Vec<ToolResponse>,
) -> (Vec<ToolCall>, Vec<ToolResponse>) {
    let mut raw_calls: HashMap<String, ToolCall> = HashMap::new();
    let mut unmatched = Vec::new();
    let mut pending_responses: Vec<ToolResponse> = Vec::new();

    for message in messages {
        for content in &message.content {
            match content {
                MessageContent::ToolRequest(request) => {
                    let kind = request
                        .tool_meta
                        .as_ref()
                        .and_then(|meta| meta.get("goose.acp.kind"))
                        .and_then(Value::as_str)
                        .map(str::to_string);
                    let tc = match &request.tool_call {
                        Ok(call) => ToolCall {
                            id: request.id.clone(),
                            name: call.name.to_string(),
                            summary: tool_call_summary(call, false)
                                .unwrap_or_else(|| call.name.to_string()),
                            kind,
                            arguments: call.arguments.clone(),
                            output: Vec::new(),
                            error: None,
                            status: CallStatus::Running,
                            notice: false,
                            group_kind: None,
                            children: Vec::new(),
                            match_ids: Vec::new(),
                        },
                        Err(error) => ToolCall {
                            id: request.id.clone(),
                            name: "invalid tool call".to_string(),
                            summary: "invalid tool call".to_string(),
                            kind,
                            arguments: None,
                            output: Vec::new(),
                            error: Some(error.message.to_string()),
                            status: CallStatus::Failed,
                            notice: false,
                            group_kind: None,
                            children: Vec::new(),
                            match_ids: Vec::new(),
                        },
                    };
                    raw_calls.insert(request.id.clone(), tc);
                }
                MessageContent::ToolResponse(resp) => pending_responses.push(resp.clone()),
                _ => {}
            }
        }
    }
    pending_responses.extend(later);
    for resp in pending_responses {
        if let Some(call) = raw_calls.get_mut(&resp.id) {
            apply_response_to_call(call, &resp);
        } else {
            unmatched.push(resp);
        }
    }

    let mut groups: Vec<ToolCall> = Vec::new();
    let mut open_thought = String::new();
    let mut open_reply = String::new();
    let mut open_reply_first_chunk = String::new();
    let mut open_tool_group: Option<(GroupKind, Vec<ToolCall>, Vec<GroupItem>)> = None;

    let flush_thought = |thought: &mut String, out: &mut Vec<ToolCall>| {
        if thought.trim().is_empty() {
            thought.clear();
            return;
        }
        let body = std::mem::take(thought);
        let id = thought_hash_id(&body);
        let items = vec![GroupItem {
            description: None,
            id: id.clone(),
            detail: body.clone(),
            status: CallStatus::Done,
        }];
        out.push(ToolCall {
            id: id.clone(),
            name: "thinking".to_string(),
            summary: plain_group_summary(GroupKind::Thinking, &items),
            kind: Some("thinking".to_string()),
            arguments: None,
            output: vec![body],
            error: None,
            status: CallStatus::Done,
            notice: false,
            group_kind: Some(GroupKind::Thinking),
            children: Vec::new(),
            match_ids: vec![id],
        });
    };

    let flush_reply = |reply: &mut String, first_chunk: &mut String, out: &mut Vec<ToolCall>| {
        if reply.trim().is_empty() {
            reply.clear();
            first_chunk.clear();
            return;
        }
        let body = std::mem::take(reply);
        let first = std::mem::take(first_chunk);
        let id = reply_id_from_text(&body);
        let mut match_ids = vec![id.clone()];
        if !first.is_empty() {
            let first_id = reply_id_from_text(&first);
            if first_id != id {
                match_ids.push(first_id);
            }
            let prefix = reply_prefix_key(&first);
            if !prefix.is_empty() {
                match_ids.push(format!("reply-prefix-{prefix}"));
            }
        }
        let full_prefix = reply_prefix_key(&body);
        if !full_prefix.is_empty() {
            match_ids.push(format!("reply-prefix-{full_prefix}"));
        }
        let items = vec![GroupItem {
            description: None,
            id: id.clone(),
            detail: body.clone(),
            status: CallStatus::Done,
        }];
        out.push(ToolCall {
            id,
            name: "assistant".to_string(),
            summary: plain_group_summary(GroupKind::Reply, &items),
            kind: Some("reply".to_string()),
            arguments: None,
            output: vec![body.trim().to_string()],
            error: None,
            status: CallStatus::Done,
            notice: false,
            group_kind: Some(GroupKind::Reply),
            children: Vec::new(),
            match_ids,
        });
    };

    let flush_tools = |tool_group: &mut Option<(GroupKind, Vec<ToolCall>, Vec<GroupItem>)>,
                       out: &mut Vec<ToolCall>| {
        let Some((gkind, mut children, items)) = tool_group.take() else {
            return;
        };
        if children.is_empty() {
            return;
        }
        let status = aggregate_status(&items);
        let summary = plain_group_summary(gkind, &items);
        if children.len() == 1 {
            let mut single = children.remove(0);
            single.group_kind = Some(gkind);
            single.summary = summary;
            out.push(single);
        } else {
            let first_id = children[0].id.clone();
            let match_ids: Vec<String> = children.iter().map(|c| c.id.clone()).collect();
            out.push(ToolCall {
                id: first_id,
                name: format!("{} items", children.len()),
                summary,
                kind: Some(format!("{gkind:?}").to_ascii_lowercase()),
                arguments: None,
                output: Vec::new(),
                error: None,
                status,
                notice: false,
                group_kind: Some(gkind),
                children,
                match_ids,
            });
        }
    };

    for message in messages {
        if !message.is_user_visible() {
            continue;
        }
        let visible = message.user_visible_content();
        if visible.role == Role::User {
            let has_user_text = visible
                .content
                .iter()
                .any(|c| matches!(c, MessageContent::Text(t) if !t.text.trim().is_empty()));
            if has_user_text {
                flush_thought(&mut open_thought, &mut groups);
                flush_reply(&mut open_reply, &mut open_reply_first_chunk, &mut groups);
                flush_tools(&mut open_tool_group, &mut groups);
            }
            continue;
        }

        for content in &visible.content {
            match content {
                MessageContent::Thinking(t) => {
                    if !t.thinking.trim().is_empty() || !open_thought.is_empty() {
                        flush_reply(&mut open_reply, &mut open_reply_first_chunk, &mut groups);
                        flush_tools(&mut open_tool_group, &mut groups);
                        open_thought.push_str(&t.thinking);
                    }
                }
                MessageContent::RedactedThinking(_) => {
                    flush_thought(&mut open_thought, &mut groups);
                    flush_reply(&mut open_reply, &mut open_reply_first_chunk, &mut groups);
                    flush_tools(&mut open_tool_group, &mut groups);
                    open_thought.push_str("Thinking was redacted");
                    flush_thought(&mut open_thought, &mut groups);
                }
                MessageContent::ToolRequest(request) => {
                    flush_thought(&mut open_thought, &mut groups);
                    flush_reply(&mut open_reply, &mut open_reply_first_chunk, &mut groups);
                    let Some(tc) = raw_calls.remove(&request.id) else {
                        continue;
                    };
                    if tc.name == "load" {
                        continue;
                    }
                    let (gkind, detail) = classify_tool_call(
                        tc.kind.as_deref(),
                        &tc.name,
                        tc.arguments.as_ref(),
                        &tc.summary,
                    );
                    let item = GroupItem {
                        description: (gkind == GroupKind::Command)
                            .then(|| history_groups::call_description(tc.arguments.as_ref()))
                            .flatten(),
                        id: tc.id.clone(),
                        detail,
                        status: tc.status,
                    };
                    match open_tool_group.as_mut() {
                        Some((cur_kind, children, items))
                            if *cur_kind == gkind && gkind.coalesces_consecutive() =>
                        {
                            children.push(tc);
                            items.push(item);
                        }
                        _ => {
                            flush_tools(&mut open_tool_group, &mut groups);
                            open_tool_group = Some((gkind, vec![tc], vec![item]));
                        }
                    }
                }
                MessageContent::Text(text) => {
                    for segment in router_notices::split(&text.text) {
                        match segment {
                            Segment::Text(prose) => {
                                if prose.trim().is_empty() && open_reply.is_empty() {
                                    continue;
                                }
                                flush_thought(&mut open_thought, &mut groups);
                                flush_tools(&mut open_tool_group, &mut groups);
                                if open_reply_first_chunk.is_empty() && !prose.trim().is_empty() {
                                    open_reply_first_chunk = prose.clone();
                                }
                                open_reply.push_str(&prose);
                            }
                            Segment::Notice(notice) => {
                                flush_thought(&mut open_thought, &mut groups);
                                flush_reply(
                                    &mut open_reply,
                                    &mut open_reply_first_chunk,
                                    &mut groups,
                                );
                                flush_tools(&mut open_tool_group, &mut groups);
                                let id = router_notices::notice_id(&notice);
                                if let Some(ext) = router_notices::external_message(&notice) {
                                    let items = vec![GroupItem {
                                        description: None,
                                        id: ext.sender.clone(),
                                        detail: ext.body.clone(),
                                        status: CallStatus::Done,
                                    }];
                                    let full = external_message_lines(&ext).join("\n");
                                    groups.push(ToolCall {
                                        id,
                                        name: format!("external message · {}", ext.sender),
                                        summary: plain_group_summary(
                                            GroupKind::ExternalMessage,
                                            &items,
                                        ),
                                        kind: Some("external message".to_string()),
                                        arguments: None,
                                        output: vec![full, String::new(), ext.body],
                                        error: None,
                                        status: CallStatus::Done,
                                        notice: true,
                                        group_kind: Some(GroupKind::ExternalMessage),
                                        children: Vec::new(),
                                        match_ids: Vec::new(),
                                    });
                                } else {
                                    let summary_text = router_notices::summary(&notice);
                                    let items = vec![GroupItem {
                                        description: None,
                                        id: id.clone(),
                                        detail: summary_text,
                                        status: CallStatus::Done,
                                    }];
                                    groups.push(ToolCall {
                                        id,
                                        name: "kory".to_string(),
                                        summary: plain_group_summary(GroupKind::Route, &items),
                                        kind: Some("router notice".to_string()),
                                        arguments: None,
                                        output: vec![notice],
                                        error: None,
                                        status: CallStatus::Done,
                                        notice: true,
                                        group_kind: Some(GroupKind::Route),
                                        children: Vec::new(),
                                        match_ids: Vec::new(),
                                    });
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }

    flush_thought(&mut open_thought, &mut groups);
    flush_reply(&mut open_reply, &mut open_reply_first_chunk, &mut groups);
    flush_tools(&mut open_tool_group, &mut groups);

    if let Some(last_thought) = groups
        .iter_mut()
        .rfind(|g| g.group_kind == Some(GroupKind::Thinking))
    {
        last_thought.match_ids.push("thought-live".to_string());
    }

    (groups, unmatched)
}

use std::collections::HashMap;

/// An ACP agent's call takes the input the agent settled on after announcing it.
fn settle_arguments(call: &mut ToolCall, response: &ToolResponse) {
    let Some(arguments) = response
        .metadata
        .as_ref()
        .and_then(super::output::settled_arguments)
    else {
        return;
    };
    let params =
        rmcp::model::CallToolRequestParams::new(call.name.clone()).with_arguments(arguments);
    if let Some(summary) = tool_call_summary(&params, false) {
        call.summary = summary;
    }
    call.arguments = params.arguments;
}

fn apply_response_to_call(call: &mut ToolCall, response: &ToolResponse) {
    settle_arguments(call, response);
    match &response.tool_result {
        Ok(result) => {
            call.output = result
                .content
                .iter()
                .map(|block| match block.as_text() {
                    Some(text) => text.text.clone(),
                    None => serde_json::to_string(block).unwrap_or_default(),
                })
                .collect();
            call.status = if result.is_error == Some(true) {
                CallStatus::Failed
            } else {
                CallStatus::Done
            };
        }
        Err(error) => {
            call.error = Some(error.message.to_string());
            call.status = CallStatus::Failed;
        }
    }
}

/// Puts a response on its call; false when the call is not among `calls`.
fn answer(calls: &mut [ToolCall], response: &ToolResponse) -> bool {
    let Some(call) = calls.iter_mut().rev().find(|call| call.id == response.id) else {
        return false;
    };
    settle_arguments(call, response);
    match &response.tool_result {
        Ok(result) => {
            call.output = result
                .content
                .iter()
                .map(|block| match block.as_text() {
                    Some(text) => text.text.clone(),
                    None => serde_json::to_string(block).unwrap_or_default(),
                })
                .collect();
            call.status = if result.is_error == Some(true) {
                CallStatus::Failed
            } else {
                CallStatus::Done
            };
        }
        Err(error) => {
            call.error = Some(error.message.to_string());
            call.status = CallStatus::Failed;
        }
    }
    true
}

/// What a key does in a call's detail view: scroll to a new offset, or close it.
#[derive(Debug, PartialEq, Eq)]
enum DetailStep {
    Scroll(usize),
    Close,
    Stay,
}

fn detail_step(scroll: usize, max_scroll: usize, page: usize, key: Key) -> DetailStep {
    match key {
        Key::Escape | Key::Enter | Key::Char('q') | Key::Left => DetailStep::Close,
        Key::Up | Key::WheelUp => DetailStep::Scroll(scroll.saturating_sub(1)),
        Key::Down | Key::WheelDown => DetailStep::Scroll((scroll + 1).min(max_scroll)),
        Key::PageUp => DetailStep::Scroll(scroll.saturating_sub(page.max(1))),
        Key::PageDown | Key::Char(' ') => {
            DetailStep::Scroll((scroll + page.max(1)).min(max_scroll))
        }
        Key::Home => DetailStep::Scroll(0),
        Key::End => DetailStep::Scroll(max_scroll),
        _ => DetailStep::Stay,
    }
}

/// Everything about one call, as plain lines before wrapping.
pub fn detail_lines(call: &ToolCall) -> Vec<String> {
    if matches!(
        call.group_kind,
        Some(GroupKind::Thinking | GroupKind::Reply | GroupKind::ExternalMessage)
    ) {
        let mut lines = vec![call.summary.clone(), String::new()];
        for block in &call.output {
            lines.extend(block.lines().map(str::to_string));
        }
        return linked_lines(&lines);
    }

    if call.children.len() > 1 {
        let mut lines = vec![call.summary.clone(), String::new()];
        let total = call.children.len();
        for (idx, child) in call.children.iter().enumerate() {
            if idx > 0 {
                lines.push(String::new());
            }
            lines.push(format!(
                "── [{}/{}] {} ({}) ──",
                idx + 1,
                total,
                child.summary,
                child.status.label()
            ));
            append_single_tool_lines(&mut lines, child);
        }
        return lines
            .into_iter()
            .map(|line| sanitize_terminal_line(&line))
            .collect();
    }

    let headline =
        if history_groups::GroupKind::Thinking.emoji() == "🤔" && call.group_kind.is_some() {
            call.summary.clone()
        } else {
            format!("▸ {}", call.summary)
        };
    let mut lines = vec![headline, String::new()];
    if call.notice {
        lines.push("kory notice".to_string());
        lines.push(String::new());
        lines.extend(
            call.output
                .iter()
                .flat_map(|text| text.lines())
                .map(str::to_string),
        );
        return linked_lines(&lines);
    }
    append_single_tool_lines(&mut lines, call);
    lines
        .into_iter()
        .map(|line| sanitize_terminal_line(&line))
        .collect()
}

/// `lines` with Kory Source references as titles and addresses.
fn linked_lines(lines: &[String]) -> Vec<String> {
    let sanitized: Vec<String> = lines
        .iter()
        .map(|line| sanitize_terminal_line(line))
        .collect();
    super::source_links::plain_text(&sanitized.join("\n"))
        .split('\n')
        .map(str::to_string)
        .collect()
}

fn append_single_tool_lines(lines: &mut Vec<String>, call: &ToolCall) {
    lines.push(format!("tool     {}", call.name));
    if let Some(kind) = &call.kind {
        lines.push(format!("kind     {kind}"));
    }
    lines.push(format!("status   {}", call.status.label()));
    lines.push(format!("id       {}", call.id));
    let arg = |key: &str| {
        call.arguments
            .as_ref()
            .and_then(|args| args.get(key))
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
    };
    if let Some(command) = arg("command").or_else(|| arg("cmd")) {
        lines.push(String::new());
        lines.push("command".to_string());
        lines.extend(command.lines().map(|line| format!("  {line}")));
    }
    if let Some(cwd) = arg("cwd") {
        lines.push(format!("cwd      {cwd}"));
    }
    if let Some(arguments) = call.arguments.as_ref().filter(|args| !args.is_empty()) {
        lines.push(String::new());
        lines.push("arguments".to_string());
        let pretty =
            serde_json::to_string_pretty(&Value::Object(arguments.clone())).unwrap_or_default();
        lines.extend(pretty.lines().map(|line| format!("  {line}")));
    }
    lines.push(String::new());
    match call.status {
        CallStatus::Running if call.output.is_empty() => lines.push("output   (running)".into()),
        _ if call.output.iter().all(|text| text.trim().is_empty()) => {
            lines.push("output   (none)".into())
        }
        _ => {
            lines.push("output".to_string());
            for text in &call.output {
                lines.extend(text.lines().map(|line| format!("  {line}")));
            }
        }
    }
    if let Some(error) = &call.error {
        lines.push(String::new());
        lines.push("error".to_string());
        lines.extend(error.lines().map(|line| format!("  {line}")));
    }
}

/// `lines` wrapped to `cols` columns.
fn wrap(lines: &[String], cols: usize) -> Vec<String> {
    let cols = cols.max(1);
    let mut wrapped = Vec::new();
    for line in lines {
        let chars: Vec<char> = line.chars().collect();
        if chars.is_empty() {
            wrapped.push(String::new());
            continue;
        }
        let mut row = String::new();
        let mut width = 0;
        for c in chars {
            let w = console::measure_text_width(c.encode_utf8(&mut [0; 4]));
            if width + w > cols && width > 0 {
                wrapped.push(std::mem::take(&mut row));
                width = 0;
            }
            row.push(c);
            width += w;
        }
        wrapped.push(row);
    }
    wrapped
}

fn rule(text: &str, cols: usize) -> String {
    let width = console::measure_text_width(text);
    let line = format!("{text}{}", "─".repeat(cols.saturating_sub(width)));
    style(console::truncate_str(&line, cols, "").into_owned())
        .dim()
        .to_string()
}

/// A call's details: header, the wrapped lines from `scroll`, and the keys at the bottom.
fn detail_frame(call: &ToolCall, scroll: usize, size: (usize, usize)) -> (Vec<String>, usize) {
    let (cols, rows) = size;
    let body = wrap(&detail_lines(call), cols);
    let page = rows.saturating_sub(2);
    let max_scroll = body.len().saturating_sub(page);
    let scroll = scroll.min(max_scroll);
    let header_title = call
        .group_kind
        .map(|gk| gk.detail_header(call.children.len().max(1)))
        .unwrap_or_else(|| {
            if !call.kind.as_deref().unwrap_or_default().is_empty() && call.name == "task" {
                "── task ".to_string()
            } else {
                "── tool call ".to_string()
            }
        });
    let mut frame = vec![rule(&header_title, cols)];
    frame.extend(body.iter().skip(scroll).take(page).cloned());
    frame.resize(rows.saturating_sub(1).max(1), String::new());
    frame.push(rule(
        &format!(
            "── Esc, Enter or q back · ↑↓ PgUp PgDn scroll · {}–{} of {} ",
            (scroll + 1).min(body.len()),
            (scroll + page).min(body.len()),
            body.len()
        ),
        cols,
    ));
    (frame, max_scroll)
}

/// One tool call's details on the alternate screen while open; Esc returns directly to the session.
pub struct ToolCallsView {
    screen: Screen,
    calls: Vec<ToolCall>,
    older_calls: usize,
    older: OlderCalls,
    selected: usize,
    scroll: usize,
}

#[derive(Default)]
struct OlderCalls {
    next: Option<Older>,
    load: Option<AbortOnDropHandle<OlderPage>>,
    unmatched: Vec<ToolResponse>,
    seek: Option<(String, usize)>,
}

struct OlderPage {
    calls: Vec<ToolCall>,
    unmatched: Vec<ToolResponse>,
    next: Option<Older>,
}

impl OlderCalls {
    fn start(&mut self) {
        if self.load.is_some() {
            return;
        }
        let Some(next) = self.next.take() else {
            return;
        };
        let later = std::mem::take(&mut self.unmatched);
        self.load = Some(AbortOnDropHandle::new(tokio::spawn(async move {
            match next.page(OLDER_MESSAGES).await {
                Ok((messages, next)) => {
                    let (calls, unmatched) = collect_groups_page(&messages, later);
                    OlderPage {
                        calls,
                        unmatched,
                        next,
                    }
                }
                Err(error) => {
                    tracing::warn!(%error, "could not read the session's older tool calls");
                    OlderPage {
                        calls: Vec::new(),
                        unmatched: later,
                        next: None,
                    }
                }
            }
        })));
    }

    fn take_loaded(&mut self) -> Option<OlderPage> {
        use futures::FutureExt;
        if !self.load.as_ref()?.is_finished() {
            return None;
        }
        self.load.take()?.now_or_never()?.ok()
    }
}

impl ToolCallsView {
    pub fn open(calls: Vec<ToolCall>) -> Option<Self> {
        Self::open_on(calls, OlderCalls::default(), None)
    }

    pub fn open_at(calls: Vec<ToolCall>, id: &str) -> Option<Self> {
        Self::open_on(calls, OlderCalls::default(), Some(id))
    }

    pub fn open_history(history: &History, older: Option<Older>, id: Option<&str>) -> Option<Self> {
        let (calls, unmatched) = collect_groups_page(history.messages(), Vec::new());
        let older = OlderCalls {
            next: older,
            unmatched,
            ..OlderCalls::default()
        };
        Self::open_on(calls, older, id)
    }

    fn open_on(calls: Vec<ToolCall>, older: OlderCalls, id: Option<&str>) -> Option<Self> {
        if calls.is_empty() {
            return None;
        }
        let found = id.and_then(|id| calls.iter().rposition(|call| call.matches_id(id)));
        let selected = found.unwrap_or(calls.len() - 1);
        let mut view = Self {
            screen: Screen::enter(),
            calls,
            older_calls: 0,
            older,
            selected,
            scroll: 0,
        };
        if let (Some(id), None) = (id, found) {
            view.older.seek = Some((id.to_string(), OLDER_PAGES));
            view.older.start();
        }
        view.draw();
        Some(view)
    }

    /// New calls (or responses) arrived while the view is open.
    pub fn refresh(&mut self, mut calls: Vec<ToolCall>) {
        if calls.is_empty() {
            return;
        }
        let id = self.calls.get(self.selected).map(|call| call.id.clone());
        self.calls.truncate(self.older_calls);
        self.calls.append(&mut calls);
        if self.calls.get(self.selected).map(|call| &call.id) != id.as_ref() {
            self.selected = id
                .and_then(|id| self.calls.iter().rposition(|call| call.id == id))
                .unwrap_or(self.selected)
                .min(self.calls.len() - 1);
        }
        self.draw();
    }

    /// Shows the older calls read since the last call.
    pub fn show_older(&mut self) {
        let Some(page) = self.older.take_loaded() else {
            return;
        };
        let added = page.calls.len();
        self.calls.splice(0..0, page.calls);
        self.older_calls += added;
        self.selected += added;
        self.older.unmatched = page.unmatched;
        self.older.next = page.next;
        if let Some((id, pages)) = self.older.seek.take() {
            if let Some(index) = self.calls.iter().rposition(|call| call.matches_id(&id)) {
                self.selected = index;
                self.scroll = 0;
            } else if pages > 1 {
                self.older.seek = Some((id, pages - 1));
                self.older.start();
            }
        }
        self.draw();
    }

    /// Handles one key; false once the detail view closes directly back to the session page.
    pub fn key(&mut self, key: Key) -> bool {
        self.older.seek = None;
        let (_, rows) = self.screen.size();
        let (_, max_scroll) =
            detail_frame(&self.calls[self.selected], self.scroll, self.screen.size());
        match detail_step(self.scroll, max_scroll, rows.saturating_sub(2), key) {
            DetailStep::Scroll(scroll) => self.scroll = scroll,
            DetailStep::Close => return false,
            DetailStep::Stay => return true,
        }
        self.draw();
        true
    }

    fn draw(&mut self) {
        let size = self.screen.size();
        let (lines, _) = detail_frame(&self.calls[self.selected], self.scroll, size);
        self.screen.draw(&lines);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use goose::conversation::message::Message;
    use rmcp::model::{
        CallToolRequestParams, CallToolResult, ContentBlock as Content, ErrorCode, ErrorData,
    };

    fn call(name: &str, args: Value) -> CallToolRequestParams {
        let params = CallToolRequestParams::new(name.to_string());
        match args {
            Value::Object(map) => params.with_arguments(map),
            _ => params,
        }
    }

    fn conversation() -> Vec<Message> {
        vec![
            Message::assistant().with_tool_request(
                "a",
                Ok(call(
                    "Terminal",
                    serde_json::json!({"command": "cargo test", "cwd": "/repo"}),
                )),
            ),
            Message::user().with_tool_response(
                "a",
                Ok(CallToolResult::success(vec![Content::text("ok\n2 passed")])),
            ),
            Message::assistant().with_tool_request(
                "b",
                Ok(call("mcp.router-delegate.planner_workflow", Value::Null)),
            ),
            Message::user().with_tool_response(
                "b",
                Err(ErrorData::new(
                    ErrorCode::INTERNAL_ERROR,
                    "router timed out",
                    None,
                )),
            ),
            Message::assistant().with_tool_request("c", Ok(call("Guardian Review", Value::Null))),
        ]
    }

    const DELEGATE: &str = r#"kory · delegate_task → claude@07460b494a7f4c0b9474e2957345695f/opus[1m] · task Feature · planner → claude@07460b494a7f4c0b9474e2957345695f/opus[1m] · phase=implementation (pool: implementation_candidates + boost +3.00) · utility 3.63 = 0.84×quality 2.97→0.55 (Feature) + 0.16×quota (headroom 60%, cost rank 4) + pref 3.07 · tradeoff 3→1.6 (complexity-scaled) · "[kory planner role: implement-work] Policy identity...""#;

    #[test]
    fn router_notices_are_listed_with_their_full_text() {
        let mut messages = conversation();
        messages.insert(
            2,
            Message::assistant().with_text(format!(
                "Handing this off.\n\n> {DELEGATE}\n> candidates: claude@07460b494a7f4c0b9474e2957345695f/opus[1m]\n\n"
            )),
        );
        let calls = collect(&messages);
        let summaries: Vec<&str> = calls.iter().map(|call| call.summary.as_str()).collect();
        assert_eq!(
            summaries,
            [
                "Terminal",
                "kory · implementing · Feature → opus",
                "kory · planning → mcp",
                "Guardian Review",
            ]
        );
        assert!(calls[1].notice);
        let detail = detail_lines(&calls[1]).join("\n");
        for expected in [
            "utility 3.63 = 0.84×quality",
            "claude@07460b494a7f4c0b9474e2957345695f/opus[1m]",
            "\"[kory planner role: implement-work] Policy identity...\"",
            "candidates: claude@07460b494a7f4c0b9474e2957345695f/opus[1m]",
        ] {
            assert!(
                detail.contains(expected),
                "missing {expected:?} in\n{detail}"
            );
        }
        assert!(has_tool_calls(&[
            Message::assistant().with_text(format!("> {DELEGATE}\n"))
        ]));
    }

    #[test]
    fn a_response_carrying_the_final_input_names_the_listed_call() {
        let mut details = serde_json::Map::new();
        details.insert(
            goose::conversation::message::TOOL_RESPONSE_RAW_INPUT_KEY.to_string(),
            serde_json::json!({"action": "status", "work_id": "DEV-SPEEDUP"}),
        );
        let mut response = Message::user();
        response.add_tool_response_with_metadata(
            "b",
            Ok(CallToolResult::success(vec![Content::text("ok")])),
            Some(&details),
        );
        let calls = collect(&[
            Message::assistant().with_tool_request(
                "b",
                Ok(call("mcp.router-delegate.planner_workflow", Value::Null)),
            ),
            response,
        ]);
        assert_eq!(
            calls[0].summary,
            "kory · planning: checking status of DEV-SPEEDUP → mcp"
        );
        assert_eq!(
            calls[0].arguments.as_ref().and_then(|a| a.get("work_id")),
            Some(&serde_json::json!("DEV-SPEEDUP"))
        );
    }

    #[test]
    fn collects_calls_with_their_responses_in_order() {
        let calls = collect(&conversation());
        let seen: Vec<(&str, CallStatus)> = calls
            .iter()
            .map(|call| (call.summary.as_str(), call.status))
            .collect();
        assert_eq!(
            seen,
            [
                ("Terminal", CallStatus::Done),
                ("kory · planning → mcp", CallStatus::Failed),
                ("Guardian Review", CallStatus::Running),
            ]
        );
        assert_eq!(calls[0].output, ["ok\n2 passed"]);
        assert_eq!(calls[1].error.as_deref(), Some("router timed out"));
        assert!(has_tool_calls(&conversation()));
        assert!(!has_tool_calls(&[Message::user().with_text("hi")]));
    }

    #[test]
    fn detail_shows_command_arguments_output_and_errors() {
        let calls = collect(&conversation());
        let text = detail_lines(&calls[0]).join("\n");
        for expected in [
            "▸ Terminal",
            "status   done",
            "command\n  cargo test",
            "cwd      /repo",
            "\"cwd\": \"/repo\"",
            "output\n  ok\n  2 passed",
        ] {
            assert!(text.contains(expected), "missing {expected:?} in\n{text}");
        }
        let failed = detail_lines(&calls[1]).join("\n");
        assert!(failed.contains("status   failed"));
        assert!(failed.contains("error\n  router timed out"));
        assert!(detail_lines(&calls[2])
            .join("\n")
            .contains("output   (running)"));
    }

    #[test]
    fn detail_scrolls_and_closes_on_esc_enter_or_q() {
        assert_eq!(detail_step(0, 5, 3, Key::Down), DetailStep::Scroll(1));
        assert_eq!(detail_step(5, 5, 3, Key::Down), DetailStep::Scroll(5));
        assert_eq!(detail_step(4, 5, 3, Key::PageUp), DetailStep::Scroll(1));
        for key in [Key::Escape, Key::Enter, Key::Char('q'), Key::Left] {
            assert_eq!(detail_step(2, 5, 3, key), DetailStep::Close);
        }
    }

    #[test]
    fn a_response_finds_its_call_on_the_page_before() {
        let conversation = conversation();
        // The page boundary falls between call "a" and its response.
        let (held, unmatched) = collect_page(&conversation[1..], Vec::new());
        assert_eq!(held.len(), 2);
        assert_eq!(unmatched.len(), 1);
        let (older, unmatched) = collect_page(&conversation[..1], unmatched);
        assert!(unmatched.is_empty());
        assert_eq!(older[0].status, CallStatus::Done);
        assert_eq!(older[0].output, ["ok\n2 passed"]);
    }

    #[test]
    fn long_lines_wrap_to_the_screen() {
        assert_eq!(
            wrap(&["abcdef".to_string(), String::new()], 4),
            ["abcd", "ef", ""]
        );
    }
}
