use crate::session::builder::ExtensionFailure;
use anstream::{adapter::strip_str, eprintln};
use bat::WrappingMode;
use console::{measure_text_width, style, Color, StyledObject, Term};
use goose::config::Config;
use goose::conversation::message::{
    ActionRequiredData, Message, MessageContent, SystemNotificationContent, SystemNotificationType,
    ToolNameParts, ToolRequest, ToolResponse,
};
use goose::providers::canonical_cost::estimate_model_cost;
#[cfg(target_os = "windows")]
use goose::subprocess::SubprocessExt;
use goose::utils::safe_truncate;
use goose_providers::conversation::token_usage::Usage;
use indicatif::{MultiProgress, ProgressBar, ProgressStyle};
use rmcp::model::{CallToolRequestParams, JsonObject, PromptArgument, Role};
use serde_json::Value;
use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::fmt::Display;
use std::io::{Error, IsTerminal, Write};
use std::path::Path;
use std::time::Duration;

use super::source_links;
use super::streaming_buffer::MarkdownBuffer;

pub const DEFAULT_MIN_PRIORITY: f32 = 0.0;
pub const DEFAULT_CLI_LIGHT_THEME: &str = "GitHub";
pub const DEFAULT_CLI_DARK_THEME: &str = "zenburn";
const OUTPUT_TOKEN_LIMIT_WARNING: &str =
    "Warning: Response reached the model's output-token limit and may be incomplete.";

/// Output collected by `capture_output`, and whether the output it continues ended a line.
struct Capture {
    text: String,
    line_start: bool,
}

#[derive(Clone)]
struct LiveGroup {
    id: String,
    kind: super::history_groups::GroupKind,
    items: Vec<super::history_groups::GroupItem>,
    intent: Option<String>,
    capture_offset: Option<usize>,
    started: std::time::Instant,
    started_at: chrono::DateTime<chrono::Local>,
}

impl LiveGroup {
    /// The group's line; finished commands end with when they started and how long they ran.
    fn line(&self) -> String {
        use super::history_groups::{aggregate_status, render_group_line_with_intent, GroupKind};
        let line = render_group_line_with_intent(
            self.kind,
            &self.items,
            terminal_width(),
            self.intent.as_deref(),
        );
        if self.kind == GroupKind::Command
            && aggregate_status(&self.items) != super::tool_calls::CallStatus::Running
        {
            let stamp = command_stamp(self.started_at, self.started.elapsed());
            format!("{line} {}", style(stamp).dim())
        } else {
            line
        }
    }
}

/// `[8:12am, 1m 06s]`: when a command group started, and how long it ran.
fn command_stamp(started_at: chrono::DateTime<chrono::Local>, ran: Duration) -> String {
    let secs = ran.as_secs();
    let ran = match secs {
        0..60 => format!("{secs}s"),
        60..3600 => format!("{}m {:02}s", secs / 60, secs % 60),
        _ => format!("{}h {:02}m", secs / 3600, secs % 3600 / 60),
    };
    format!("[{}, {ran}]", started_at.format("%-I:%M%P"))
}

thread_local! {
    static CAPTURED: RefCell<Option<Capture>> = const { RefCell::new(None) };
    static LIVE_GROUP: RefCell<Option<LiveGroup>> = const { RefCell::new(None) };
    static REPLY_OPEN: RefCell<bool> = const { RefCell::new(false) };
    /// A finished command group waiting to close the reply that followed it.
    static REPLY_TRAILER: RefCell<Option<String>> = const { RefCell::new(None) };
    /// The assistant text written since the last command group started: what the next one is for.
    static NARRATION: RefCell<String> = const { RefCell::new(String::new()) };
}

/// Keeps the narration bounded to its last couple of kilobytes, on a character boundary.
fn record_narration(content: &str) {
    NARRATION.with(|narration| {
        let mut narration = narration.borrow_mut();
        narration.push_str(content);
        if narration.len() > 4096 {
            let mut cut = narration.len() - 2048;
            while !narration.is_char_boundary(cut) {
                cut += 1;
            }
            narration.drain(..cut);
        }
    });
}

/// Visible width of the line being written and of the last line finished, so a trailer can be
/// set at the end of a reply's last line after it has gone out.
static LINE_WIDTHS: std::sync::Mutex<(usize, usize)> = std::sync::Mutex::new((0, 0));

fn track_line_widths(text: &str) {
    let mut widths = LINE_WIDTHS.lock().unwrap();
    let mut segments = text.split('\n').peekable();
    while let Some(segment) = segments.next() {
        let segment = segment.rsplit('\r').next().unwrap_or(segment);
        widths.0 += measure_text_width(segment);
        if segments.peek().is_some() {
            widths.1 = widths.0;
            widths.0 = 0;
        }
    }
}

/// Whether what this module last wrote to stdout ended its line, so a tool-call line can
/// start on a line of its own after streamed text that did not.
static LINE_START: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

macro_rules! out {
    ($($arg:tt)*) => { emit(format_args!($($arg)*)) };
}

macro_rules! outln {
    () => { emit(format_args!("\n")) };
    ($($arg:tt)*) => { emit(format_args!("{}\n", format_args!($($arg)*))) };
}

/// Runs `render` with everything this module prints collected into a string instead of
/// written to stdout, so output can be handed to something that owns the terminal (the
/// line editor's external printer) without disturbing it.
pub fn capture_output(render: impl FnOnce()) -> String {
    capture_output_after(true, render)
}

/// `capture_output` for output that continues text which `line_start` says ended its line
/// (or not).
pub fn capture_output_after(line_start: bool, render: impl FnOnce()) -> String {
    capture_output_continuing(line_start, &mut false, render)
}

/// `capture_output_after` for one piece of a stream rendered in several captures:
/// `reply_open` carries whether a 🌱 reply is already open from one piece to the next, so
/// a reply streamed word by word stays one entry.
pub fn capture_output_continuing(
    line_start: bool,
    reply_open: &mut bool,
    render: impl FnOnce(),
) -> String {
    let outer = CAPTURED.with(|captured| {
        captured.replace(Some(Capture {
            text: String::new(),
            line_start,
        }))
    });
    let outer_group = LIVE_GROUP.with(|g| g.replace(None));
    let outer_reply = REPLY_OPEN.with(|r| r.replace(*reply_open));
    let outer_trailer = REPLY_TRAILER.with(|t| t.replace(None));
    render();
    // A trailer cannot wait for a later capture: what this one wrote is gone by then.
    if REPLY_TRAILER.with(|t| t.borrow().is_some()) {
        set_reply_open(false);
    }
    finish_live_history_group();
    REPLY_TRAILER.with(|t| *t.borrow_mut() = outer_trailer);
    *reply_open = REPLY_OPEN.with(|r| r.replace(outer_reply));
    LIVE_GROUP.with(|g| *g.borrow_mut() = outer_group);
    CAPTURED
        .with(|captured| captured.replace(outer))
        .map(|capture| capture.text)
        .unwrap_or_default()
}

fn current_capture_offset() -> Option<usize> {
    CAPTURED.with(|captured| captured.borrow().as_ref().map(|c| c.text.len()))
}

fn truncate_capture_to(offset: usize) {
    CAPTURED.with(|captured| {
        if let Some(capture) = captured.borrow_mut().as_mut() {
            if offset <= capture.text.len() {
                capture.text.truncate(offset);
            }
        }
    });
}

fn set_reply_open(open: bool) {
    if !open {
        attach_reply_trailer();
    }
    REPLY_OPEN.with(|r| *r.borrow_mut() = open);
}

/// Ends the open reply, so a finished command group waiting on it is written.
pub fn end_reply() {
    set_reply_open(false);
    NARRATION.with(|narration| narration.borrow_mut().clear());
}

/// A reply that starts right after a command group takes the group: its line is erased and
/// written again, finished, at the end of the reply.
fn hold_command_group_for_reply() {
    let group = LIVE_GROUP.with(|g| {
        let mut borrow = g.borrow_mut();
        let erasable = borrow.as_ref().is_some_and(|group| {
            group.kind == super::history_groups::GroupKind::Command
                && at_line_start()
                && if is_capturing() {
                    group.capture_offset.is_some()
                } else {
                    std::io::stdout().is_terminal()
                }
        });
        erasable.then(|| borrow.take()).flatten()
    });
    let Some(mut group) = group else {
        return;
    };
    for item in &mut group.items {
        if item.status == super::tool_calls::CallStatus::Running {
            item.status = super::tool_calls::CallStatus::Done;
        }
    }
    match group.capture_offset.filter(|_| is_capturing()) {
        Some(offset) => truncate_capture_to(offset),
        None => {
            out!("\x1b[1A\r\x1b[2K");
            LINE_START.store(true, std::sync::atomic::Ordering::Relaxed);
        }
    }
    let line = group.line();
    REPLY_TRAILER.with(|t| *t.borrow_mut() = Some(line));
}

fn attach_reply_trailer() {
    let Some(trailer) = REPLY_TRAILER.with(|t| t.borrow_mut().take()) else {
        return;
    };
    if is_capturing() {
        CAPTURED.with(|captured| {
            if let Some(capture) = captured.borrow_mut().as_mut() {
                if capture.text.ends_with('\n') {
                    capture.text.pop();
                }
                capture.text.push_str(&format!(" {trailer}\n"));
            }
        });
        return;
    }
    if !at_line_start() {
        outln!(" {trailer}");
        return;
    }
    let last = LINE_WIDTHS.lock().unwrap().1;
    let cols = terminal_width().unwrap_or(80).max(1);
    let col = last % cols;
    let fits = last > 0 && col + 1 + measure_text_width(&trailer) < cols;
    if fits {
        out!("\x1b[1A\r\x1b[{col}C {trailer}\n");
    } else {
        outln!("{trailer}");
    }
}

fn take_or_set_reply_open() -> bool {
    REPLY_OPEN.with(|r| std::mem::replace(&mut *r.borrow_mut(), true))
}

pub fn finish_live_history_group() {
    let group = LIVE_GROUP.with(|g| g.borrow_mut().take());
    let Some(mut group) = group else {
        return;
    };
    let mut changed = false;
    for item in &mut group.items {
        if item.status == super::tool_calls::CallStatus::Running {
            item.status = super::tool_calls::CallStatus::Done;
            changed = true;
        }
    }
    if changed {
        redraw_group_in_place(&group);
    }
}

fn redraw_group_in_place(group: &LiveGroup) {
    let mark = super::child_sessions::tool_call_mark(&group.id);
    let line = group.line();
    if is_capturing() {
        if let Some(offset) = group.capture_offset {
            truncate_capture_to(offset);
        }
        if !at_line_start() {
            outln!();
        }
        outln!("{mark}{line}");
    } else if std::io::stdout().is_terminal() {
        out!("\x1b[1A\r\x1b[2K{mark}{line}\n");
        let _ = std::io::stdout().flush();
    }
}

fn emit_tool_group_item(
    id: &str,
    kind: super::history_groups::GroupKind,
    detail: String,
    description: Option<String>,
    initial_status: super::tool_calls::CallStatus,
) {
    set_reply_open(false);
    let narration = NARRATION.with(|narration| std::mem::take(&mut *narration.borrow_mut()));
    let item = super::history_groups::GroupItem {
        description,
        id: id.to_string(),
        detail,
        status: initial_status,
    };

    let coalesced = LIVE_GROUP.with(|g| {
        let mut borrow = g.borrow_mut();
        let existing = borrow.as_mut()?;
        if existing.kind == kind
            && kind.coalesces_consecutive()
            && (is_capturing() || std::io::stdout().is_terminal())
        {
            existing.items.push(item.clone());
            return Some(existing.clone());
        }
        None
    });

    if let Some(group) = coalesced {
        redraw_group_in_place(&group);
        return;
    }

    finish_live_history_group();
    if !at_line_start() {
        outln!();
    }
    let group = LiveGroup {
        id: id.to_string(),
        kind,
        items: vec![item],
        intent: super::history_groups::narration_intent(&narration),
        capture_offset: current_capture_offset(),
        started: std::time::Instant::now(),
        started_at: chrono::Local::now(),
    };
    let mark = super::child_sessions::tool_call_mark(id);
    outln!("{mark}{}", group.line());
    LIVE_GROUP.with(|g| *g.borrow_mut() = Some(group));
}

/// A call an ACP agent announced, kept until its response so a later `tool_call_update` can
/// say what it really is. Agents such as claude-agent-acp announce `Terminal` with no input
/// and send the command and its description afterwards.
#[derive(Default)]
struct AnnouncedCall {
    /// The request as rendered; `None` while only an update has arrived.
    request: Option<(Option<String>, String)>,
    arguments: Option<JsonObject>,
}

const ANNOUNCED_CALLS_KEPT: usize = 512;

thread_local! {
    static ANNOUNCED_CALLS: RefCell<HashMap<String, AnnouncedCall>> = RefCell::new(HashMap::new());
}

/// The arguments an ACP agent settled on for a call after announcing it, from the metadata of
/// the call's response or the params of a `_goose/tool_call_update` notification.
pub(super) fn settled_arguments(details: &serde_json::Map<String, Value>) -> Option<JsonObject> {
    details
        .get(goose::conversation::message::TOOL_RESPONSE_RAW_INPUT_KEY)
        .and_then(Value::as_object)
        .filter(|arguments| !arguments.is_empty())
        .cloned()
}

/// An agent revised a call it already announced: the line showing it says the new details.
pub fn apply_tool_call_update(params: &Value) {
    let (Some(id), Some(arguments)) = (
        params.get("toolCallId").and_then(Value::as_str),
        params.as_object().and_then(settled_arguments),
    ) else {
        return;
    };
    revise_announced_call(id, arguments);
}

fn revise_announced_call(id: &str, arguments: JsonObject) {
    let request = ANNOUNCED_CALLS.with(|calls| {
        let mut calls = calls.borrow_mut();
        if calls.len() >= ANNOUNCED_CALLS_KEPT && !calls.contains_key(id) {
            calls.clear();
        }
        let call = calls.entry(id.to_string()).or_default();
        if call.arguments.as_ref() == Some(&arguments) {
            return None;
        }
        call.arguments = Some(arguments.clone());
        call.request.clone()
    });
    let Some((acp_kind, name)) = request else {
        return;
    };
    let call = CallToolRequestParams::new(name).with_arguments(arguments);
    let Some((kind, detail, description)) = classify_call(acp_kind.as_deref(), &call, false) else {
        return;
    };
    let updated = LIVE_GROUP.with(|g| {
        let mut borrow = g.borrow_mut();
        let existing = borrow.as_mut().filter(|group| group.kind == kind)?;
        let found = existing.items.iter_mut().find(|i| i.id == id)?;
        if found.detail == detail && found.description == description {
            return None;
        }
        found.detail = detail;
        found.description = description;
        Some(existing.clone())
    });
    if let Some(group) = updated {
        redraw_group_in_place(&group);
    }
}

fn classify_call(
    acp_kind: Option<&str>,
    call: &CallToolRequestParams,
    debug: bool,
) -> Option<(super::history_groups::GroupKind, String, Option<String>)> {
    let summary = tool_call_summary(call, debug)?;
    let (kind, detail) = super::history_groups::classify_tool_call(
        acp_kind,
        call.name.as_ref(),
        call.arguments.as_ref(),
        &summary,
    );
    let description = (kind == super::history_groups::GroupKind::Command)
        .then(|| super::history_groups::call_description(call.arguments.as_ref()))
        .flatten();
    Some((kind, detail, description))
}

fn update_live_group_status(id: &str, status: super::tool_calls::CallStatus) {
    let updated = LIVE_GROUP.with(|g| {
        let mut borrow = g.borrow_mut();
        let existing = borrow.as_mut()?;
        let found = existing.items.iter_mut().find(|i| i.id == id)?;
        if found.status == status {
            return None;
        }
        found.status = status;
        Some(existing.clone())
    });
    if let Some(group) = updated {
        redraw_group_in_place(&group);
    }
}

fn is_capturing() -> bool {
    CAPTURED.with(|captured| captured.borrow().is_some())
}

/// Whether `text` ends a line; `None` when it prints nothing visible to tell.
fn ends_line(text: &str) -> Option<bool> {
    console::strip_ansi_codes(text)
        .chars()
        .last()
        .map(|last| last == '\n')
}

/// Whether the next output starts at the beginning of a line.
fn at_line_start() -> bool {
    CAPTURED.with(|captured| match captured.borrow().as_ref() {
        Some(capture) => ends_line(&capture.text).unwrap_or(capture.line_start),
        None => LINE_START.load(std::sync::atomic::Ordering::Relaxed),
    })
}

/// Records that `text` went to stdout outside `emit` (bat's printer).
fn note_written(text: &str) {
    if let Some(ended) = ends_line(text) {
        LINE_START.store(ended, std::sync::atomic::Ordering::Relaxed);
    }
}

fn emit(args: std::fmt::Arguments<'_>) {
    let text = args.to_string();
    let printed = CAPTURED.with(|captured| match captured.borrow_mut().as_mut() {
        Some(capture) => {
            capture.text.push_str(&text);
            false
        }
        None => true,
    });
    if printed {
        anstream::print!("{text}");
        note_written(&text);
        track_line_widths(&text);
    }
}

fn accent<T: Display>(value: T) -> StyledObject<T> {
    style(value).cyan()
}

/// The sapling's leaf green (the seedling's `l` pixels).
const SAPLING_GREEN: (u8, u8, u8) = (129, 199, 132);
const KORY_YELLOW: (u8, u8, u8) = (230, 180, 80);
const KORY_RED: (u8, u8, u8) = (229, 72, 77);

/// `text` in the sapling's green: what is working, selected or completed.
pub fn sapling_green(text: impl Display) -> String {
    if !console::colors_enabled() {
        return text.to_string();
    }
    let (r, g, b) = SAPLING_GREEN;
    format!("\x1b[38;2;{r};{g};{b}m{text}\x1b[39m")
}

pub fn kory_yellow(text: impl Display) -> String {
    if !console::colors_enabled() {
        return text.to_string();
    }
    let (r, g, b) = KORY_YELLOW;
    format!("\x1b[38;2;{r};{g};{b}m{text}\x1b[39m")
}

pub fn kory_red(text: impl Display) -> String {
    if !console::colors_enabled() {
        return text.to_string();
    }
    let (r, g, b) = KORY_RED;
    format!("\x1b[38;2;{r};{g};{b}m{text}\x1b[39m")
}

fn success<T: Display>(value: T) -> StyledObject<T> {
    style(value).green()
}

fn warning<T: Display>(value: T) -> StyledObject<T> {
    style(value).yellow()
}

fn danger<T: Display>(value: T) -> StyledObject<T> {
    style(value).red()
}

// Re-export theme for use in main
#[derive(Clone, Copy)]
pub enum Theme {
    Light,
    Dark,
    Ansi,
}

impl Theme {
    pub(crate) fn as_str(&self) -> String {
        match self {
            Theme::Light => Config::global()
                .get_param::<String>("GOOSE_CLI_LIGHT_THEME")
                .unwrap_or(DEFAULT_CLI_LIGHT_THEME.to_string()),
            Theme::Dark => Config::global()
                .get_param::<String>("GOOSE_CLI_DARK_THEME")
                .unwrap_or(DEFAULT_CLI_DARK_THEME.to_string()),
            Theme::Ansi => "base16".to_string(),
        }
    }

    fn from_config_str(val: &str) -> Self {
        if val.eq_ignore_ascii_case("light") {
            Theme::Light
        } else if val.eq_ignore_ascii_case("ansi") {
            Theme::Ansi
        } else {
            Theme::Dark
        }
    }

    fn as_config_string(&self) -> String {
        match self {
            Theme::Light => "light".to_string(),
            Theme::Dark => "dark".to_string(),
            Theme::Ansi => "ansi".to_string(),
        }
    }
}

thread_local! {
    static CURRENT_THEME: RefCell<Theme> = RefCell::new(
        std::env::var("GOOSE_CLI_THEME").ok()
            .map(|val| Theme::from_config_str(&val))
            .unwrap_or_else(||
                Config::global().get_param::<String>("GOOSE_CLI_THEME").ok()
                    .map(|val| Theme::from_config_str(&val))
                    .unwrap_or(Theme::Ansi)
            )
    );
    static SHOW_FULL_TOOL_OUTPUT: RefCell<bool> = RefCell::new(
        Config::global().get_param::<bool>("GOOSE_SHOW_FULL_OUTPUT").unwrap_or(false)
    );
    static MARKDOWN_MODE: RefCell<Option<bool>> = const { RefCell::new(None) };
}

pub fn set_theme(theme: Theme) {
    let config = Config::global();
    config
        .set_param("GOOSE_CLI_THEME", theme.as_config_string())
        .expect("Failed to set theme");
    CURRENT_THEME.with(|t| *t.borrow_mut() = theme);

    let config = Config::global();
    let theme_str = match theme {
        Theme::Light => "light",
        Theme::Dark => "dark",
        Theme::Ansi => "ansi",
    };

    if let Err(e) = config.set_param("GOOSE_CLI_THEME", theme_str) {
        eprintln!("Failed to save theme setting to config: {}", e);
    }
}

/// Ring the terminal bell so an unfocused terminal can badge or chime.
/// Opt-in via `GOOSE_CLI_BELL=true` (environment or config); terminals
/// decide how to surface it, typically only when the window lacks focus.
pub fn emit_attention_bell() {
    if !bell_enabled() {
        return;
    }
    let mut stdout = std::io::stdout();
    if !stdout.is_terminal() {
        return;
    }
    let _ = stdout.write_all(b"\x07");
    let _ = stdout.flush();
}

fn bell_enabled() -> bool {
    Config::global()
        .get_param::<bool>("GOOSE_CLI_BELL")
        .unwrap_or(false)
}

pub fn get_theme() -> Theme {
    CURRENT_THEME.with(|t| *t.borrow())
}

pub fn toggle_full_tool_output() -> bool {
    SHOW_FULL_TOOL_OUTPUT.with(|s| {
        let mut val = s.borrow_mut();
        *val = !*val;
        *val
    })
}

pub fn get_show_full_tool_output() -> bool {
    SHOW_FULL_TOOL_OUTPUT.with(|s| *s.borrow())
}

pub fn get_markdown_mode() -> bool {
    MARKDOWN_MODE.with(|m| {
        if let Some(override_val) = *m.borrow() {
            return override_val;
        }
        Config::global()
            .get_param::<bool>("GOOSE_CLI_MARKDOWN")
            .unwrap_or(true)
    })
}

pub fn set_markdown_mode(enabled: bool) {
    MARKDOWN_MODE.with(|m| *m.borrow_mut() = Some(enabled));
    if let Err(e) = Config::global().set_param("GOOSE_CLI_MARKDOWN", enabled) {
        eprintln!("Failed to save markdown setting to config: {}", e);
    }
}

pub fn toggle_markdown_mode() -> bool {
    let next = !get_markdown_mode();
    set_markdown_mode(next);
    next
}

// Simple wrapper around spinner to manage its state
#[derive(Default)]
pub struct ThinkingIndicator {
    spinner: Option<cliclack::ProgressBar>,
}

impl ThinkingIndicator {
    pub fn show(&mut self) {
        let spinner = cliclack::spinner();
        let hint = style("(Ctrl+C to interrupt)").dim();
        if Config::global()
            .get_param("RANDOM_THINKING_MESSAGES")
            .unwrap_or(true)
        {
            spinner.start(format!(
                "{}...  {}",
                super::thinking::get_random_thinking_message(),
                hint,
            ));
        } else {
            spinner.start(format!("Thinking...  {}", hint));
        }
        self.spinner = Some(spinner);
    }

    pub fn hide(&mut self) {
        if let Some(spinner) = self.spinner.take() {
            spinner.stop("");
        }
    }

    pub fn is_shown(&self) -> bool {
        self.spinner.is_some()
    }
}

#[derive(Debug, Clone)]
pub struct PromptInfo {
    pub name: String,
    pub description: Option<String>,
    pub arguments: Option<Vec<PromptArgument>>,
    pub extension: Option<String>,
}

// Global thinking indicator
thread_local! {
    static THINKING: RefCell<ThinkingIndicator> = RefCell::new(ThinkingIndicator::default());
}

pub fn show_thinking() {
    // The pane's status line already shows the session working, with its own spinner.
    if std::io::stdout().is_terminal() && !super::child_sessions::dock::is_up() {
        THINKING.with(|t| t.borrow_mut().show());
    }
}

pub fn hide_thinking() {
    if std::io::stdout().is_terminal() {
        THINKING.with(|t| t.borrow_mut().hide());
    }
}

pub fn show_loading_extensions_background() {
    eprintln!(
        "  {}",
        style("⏳ loading extensions in background...").dim()
    );
}

pub fn show_waiting_for_extensions() {
    eprintln!(
        "  {}",
        style("⏳ waiting for extensions to finish loading...").dim()
    );
}

pub fn show_extensions_ready() {
    eprintln!("  {}", style("✓ extensions ready").green());
}

pub fn show_extension_failures(failures: &[ExtensionFailure]) {
    for failure in failures {
        eprintln!(
            "{}",
            style(format!(
                "  ⚠ Failed to start extension '{}' ({}), continuing without it",
                failure.label, failure.error
            ))
            .yellow()
        );
        eprintln!(
            "{}",
            style(format!(
                "    Hint: ask kory to help debug the '{}' extension",
                failure.label
            ))
            .dim()
        );
    }
}

pub fn run_status_hook(status: &str) {
    match status {
        "thinking" => LOCAL_BUSY.store(true, std::sync::atomic::Ordering::Relaxed),
        "waiting" => LOCAL_BUSY.store(false, std::sync::atomic::Ordering::Relaxed),
        _ => {}
    }
    if let Ok(hook) = Config::global().get_param::<String>("GOOSE_STATUS_HOOK") {
        let status = status.to_string();
        std::thread::spawn(move || {
            #[cfg(target_os = "windows")]
            let result = std::process::Command::new("cmd")
                .arg("/C")
                .arg(format!("{} {}", hook, status))
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .set_no_window()
                .status();

            #[cfg(not(target_os = "windows"))]
            let result = std::process::Command::new("sh")
                .arg("-c")
                .arg(format!("{} {}", hook, status))
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();

            let _ = result;
        });
    }
}

pub fn is_showing_thinking() -> bool {
    THINKING.with(|t| t.borrow().is_shown())
}

pub fn set_thinking_message(s: &String) {
    if std::io::stdout().is_terminal() {
        THINKING.with(|t| {
            if let Some(spinner) = t.borrow_mut().spinner.as_mut() {
                spinner.set_message(s);
            }
        });
    }
}

pub fn render_message(message: &Message, debug: bool) {
    if !message.is_user_visible() {
        return;
    }
    let message = message.user_visible_content();
    let theme = get_theme();

    for content in &message.content {
        match content {
            MessageContent::ActionRequired(action) => match &action.data {
                ActionRequiredData::ToolConfirmation { tool_name, .. } => {
                    outln!("action_required(tool_confirmation): {}", tool_name)
                }
                ActionRequiredData::Elicitation { message, .. } => {
                    outln!(
                        "action_required(elicitation): {}",
                        source_links::text(message)
                    )
                }
                ActionRequiredData::ElicitationResponse { id, .. } => {
                    outln!("action_required(elicitation_response): {}", id)
                }
                ActionRequiredData::ToolConfirmationResponse { id, .. } => {
                    outln!("action_required(tool_confirmation_response): {}", id)
                }
            },
            MessageContent::Text(text) => {
                let mut buffer = MarkdownBuffer::new();
                let shown = text.text.trim_start_matches(['\n', '\r']);
                set_reply_open(false);
                render_reply_text(shown, &mut buffer, theme);
                flush_markdown_buffer(&mut buffer, theme);
                set_reply_open(false);
            }
            MessageContent::ToolRequest(req) => render_tool_request(req, theme, debug),
            MessageContent::ToolResponse(resp) => render_tool_response(resp, debug),
            MessageContent::Image(image) => {
                outln!("Image: [data: {}, type: {}]", image.data, image.mime_type);
            }
            MessageContent::Thinking(t) => {
                if should_show_thinking() {
                    print_thinking_block(&t.thinking);
                }
            }
            MessageContent::RedactedThinking(_) => print_thinking_block("Thinking was redacted"),
            MessageContent::SystemNotification(notification) => {
                match notification.notification_type {
                    SystemNotificationType::ThinkingMessage
                    | SystemNotificationType::ProgressMessage => {
                        show_thinking();
                        set_thinking_message(&notification.msg);
                    }
                    SystemNotificationType::InlineMessage => {
                        hide_thinking();
                        outln!(
                            "\n{} {}",
                            style("·").dim(),
                            source_links::text(&notification.msg)
                        );
                    }
                    SystemNotificationType::CreditsExhausted => {
                        render_credits_exhausted_notification(notification);
                    }
                }
            }
            MessageContent::Error(error) => {
                hide_thinking();
                outln!(
                    "\n{} {}",
                    danger("error:").bold(),
                    source_links::text(&error.message)
                );
            }
            _ => {
                eprintln!("WARNING: Message content type could not be rendered");
            }
        }
    }

    if reached_output_token_limit(&message) {
        render_output_token_limit_warning();
    }
    finish_live_history_group();
    set_reply_open(false);
    let _ = std::io::stdout().flush();
}

/// Render a streaming message, using a buffer to accumulate text content
/// and only render when markdown constructs are complete.
pub fn render_message_streaming(
    message: &Message,
    buffer: &mut MarkdownBuffer,
    thinking: &mut ThinkingBlock,
    debug: bool,
) {
    if !message.is_user_visible() {
        return;
    }
    // A message typed during the turn and handed to it, shown the way it was typed.
    if message.metadata.steer && message.role == Role::User {
        thinking.close();
        thinking.in_reply = false;
        flush_markdown_buffer(buffer, get_theme());
        print_submitted(&message.as_concat_text());
        let _ = std::io::stdout().flush();
        return;
    }
    let message = message.user_visible_content();
    let theme = get_theme();

    for content in &message.content {
        // Blank text and progress notices print nothing, so they do not split a thinking block.
        let continues_thinking = match content {
            MessageContent::Thinking(_) => true,
            MessageContent::Text(text) => text.text.trim().is_empty(),
            MessageContent::SystemNotification(notification) => matches!(
                notification.notification_type,
                SystemNotificationType::ThinkingMessage | SystemNotificationType::ProgressMessage
            ),
            _ => false,
        };
        if !continues_thinking {
            thinking.close();
        }
        if !matches!(
            content,
            MessageContent::Text(_) | MessageContent::SystemNotification(_)
        ) {
            // The reply's buffered tail goes out before the reply closes behind it.
            flush_markdown_buffer(buffer, theme);
            thinking.in_reply = false;
            set_reply_open(false);
        }

        match content {
            MessageContent::Text(text) => {
                // A reply starts on the line under whatever came before it, with no gap.
                let shown = if thinking.in_reply {
                    text.text.as_str()
                } else {
                    text.text.trim_start_matches(['\n', '\r'])
                };
                if !thinking.open && !shown.is_empty() {
                    thinking.in_reply = true;
                    render_reply_text(shown, buffer, theme);
                }
            }
            MessageContent::ToolRequest(req) => {
                flush_markdown_buffer(buffer, theme);
                render_tool_request(req, theme, debug);
            }
            MessageContent::ToolResponse(resp) => {
                flush_markdown_buffer(buffer, theme);
                render_tool_response(resp, debug);
            }
            MessageContent::ActionRequired(action) => {
                flush_markdown_buffer(buffer, theme);
                match &action.data {
                    ActionRequiredData::ToolConfirmation { tool_name, .. } => {
                        outln!("action_required(tool_confirmation): {}", tool_name)
                    }
                    ActionRequiredData::Elicitation { message, .. } => {
                        outln!(
                            "action_required(elicitation): {}",
                            source_links::text(message)
                        )
                    }
                    ActionRequiredData::ElicitationResponse { id, .. } => {
                        outln!("action_required(elicitation_response): {}", id)
                    }
                    ActionRequiredData::ToolConfirmationResponse { id, .. } => {
                        outln!("action_required(tool_confirmation_response): {}", id)
                    }
                }
            }
            MessageContent::Image(image) => {
                flush_markdown_buffer(buffer, theme);
                outln!("Image: [data: {}, type: {}]", image.data, image.mime_type);
            }
            MessageContent::Thinking(t) => {
                if should_show_thinking() {
                    render_thinking_streaming(&t.thinking, buffer, thinking, theme);
                }
            }
            MessageContent::RedactedThinking(_) => {
                flush_markdown_buffer(buffer, theme);
                print_thinking_block("Thinking was redacted");
            }
            MessageContent::SystemNotification(notification) => {
                match notification.notification_type {
                    SystemNotificationType::ThinkingMessage
                    | SystemNotificationType::ProgressMessage => {
                        show_thinking();
                        set_thinking_message(&notification.msg);
                    }
                    SystemNotificationType::InlineMessage => {
                        flush_markdown_buffer(buffer, theme);
                        hide_thinking();
                        outln!(
                            "\n{} {}",
                            style("·").dim(),
                            source_links::text(&notification.msg)
                        );
                    }
                    SystemNotificationType::CreditsExhausted => {
                        flush_markdown_buffer(buffer, theme);
                        render_credits_exhausted_notification(notification);
                    }
                }
            }
            MessageContent::Error(error) => {
                flush_markdown_buffer(buffer, theme);
                hide_thinking();
                outln!(
                    "\n{} {}",
                    danger("error:").bold(),
                    source_links::text(&error.message)
                );
            }
            _ => {
                flush_markdown_buffer(buffer, theme);
                eprintln!("WARNING: Message content type could not be rendered");
            }
        }
    }

    if reached_output_token_limit(&message) {
        flush_markdown_buffer(buffer, theme);
        render_output_token_limit_warning();
    }
    let _ = std::io::stdout().flush();
}

/// One piece of a child session's transcript: a goose message, or what a router-acp delegate
/// logged (a tool call's one line, or a notice).
pub enum TranscriptEntry {
    Message(Message),
    /// A tool call's line, and the id its entry in the child's tool-call list has.
    ToolCall {
        summary: String,
        id: Option<String>,
    },
    Notice(String),
}

/// A child session's whole transcript, rendered exactly as its parent renders its own output
/// (the submitted prompt's `›` line, thinking blocks, markdown replies, tool-call lines), into a
/// string instead of the terminal.
pub fn render_transcript(entries: &[TranscriptEntry], debug: bool) -> String {
    capture_output(|| {
        let mut buffer = MarkdownBuffer::new();
        let mut thinking = ThinkingBlock::default();
        let theme = get_theme();
        let settle = |buffer: &mut MarkdownBuffer, thinking: &mut ThinkingBlock| {
            thinking.close();
            thinking.in_reply = false;
            flush_markdown_buffer(buffer, theme);
            finish_live_history_group();
            set_reply_open(false);
        };
        for entry in entries {
            match entry {
                TranscriptEntry::Message(message) => {
                    if !message.is_user_visible() {
                        continue;
                    }
                    let message = transcript_message(&message.user_visible_content());
                    if message.role == Role::User && !message.metadata.steer {
                        let prompt = message.as_concat_text();
                        if !prompt.trim().is_empty() {
                            settle(&mut buffer, &mut thinking);
                            print_submitted(&prompt);
                        }
                        let mut rest = message.clone();
                        rest.content
                            .retain(|content| !matches!(content, MessageContent::Text(_)));
                        if !rest.content.is_empty() {
                            render_message_streaming(&rest, &mut buffer, &mut thinking, debug);
                        }
                    } else {
                        render_message_streaming(&message, &mut buffer, &mut thinking, debug);
                    }
                }
                TranscriptEntry::ToolCall { summary, id } => {
                    settle(&mut buffer, &mut thinking);
                    print_marked_tool_call_line(&sanitize_terminal_line(summary), id.as_deref());
                }
                TranscriptEntry::Notice(notice) => {
                    settle(&mut buffer, &mut thinking);
                    if !at_line_start() {
                        outln!();
                    }
                    outln!(
                        "{} {}",
                        style("·").dim(),
                        source_links::text(&sanitize_terminal_line(notice))
                    );
                }
            }
        }
        settle(&mut buffer, &mut thinking);
    })
}

/// A message without what only a live turn shows (the thinking spinner's notices), so
/// replaying it draws nothing outside the transcript.
fn transcript_message(message: &Message) -> Message {
    let mut message = message.clone();
    message.content.retain(|content| {
        !matches!(
            content,
            MessageContent::SystemNotification(notification)
                if matches!(
                    notification.notification_type,
                    SystemNotificationType::ThinkingMessage
                        | SystemNotificationType::ProgressMessage
                )
        )
    });
    message
}

/// A submitted prompt as the transcript keeps it: `💬` and its first line, the rest indented.
/// It always starts a line of its own, even after output that did not end its line.
pub(super) fn print_submitted(text: &str) {
    if text.trim().is_empty() {
        return;
    }
    finish_live_history_group();
    set_reply_open(false);
    if !at_line_start() {
        outln!();
    }
    let sanitized: Vec<String> = text
        .trim_matches(['\n', '\r'])
        .lines()
        .map(sanitize_terminal_line)
        .collect();
    let shown = source_links::text(&sanitized.join("\n"));
    let mut lines = shown.split('\n');
    if let Some(first) = lines.next() {
        outln!("💬 {first}");
    }
    for line in lines {
        outln!("   {line}");
    }
}

fn reached_output_token_limit(message: &Message) -> bool {
    message.role == Role::Assistant && message.metadata.output_token_limit_reached
}

fn render_output_token_limit_warning() {
    outln!("\n{}", warning(OUTPUT_TOKEN_LIMIT_WARNING));
}

fn render_credits_exhausted_notification(notification: &SystemNotificationContent) {
    hide_thinking();
    outln!("\n{} {}", warning("warning:").bold(), &notification.msg);

    if let Some(url) = notification
        .data
        .as_ref()
        .and_then(|d| d.get("top_up_url"))
        .and_then(|v| v.as_str())
    {
        outln!("{} {}", style("top up:").dim(), accent(url));
    }
}

pub fn get_credits_top_up_url(message: &Message) -> Option<String> {
    message.content.iter().find_map(|content| {
        let MessageContent::SystemNotification(notification) = content else {
            return None;
        };
        if notification.notification_type != SystemNotificationType::CreditsExhausted {
            return None;
        }
        notification
            .data
            .as_ref()
            .and_then(|d| d.get("top_up_url"))
            .and_then(|v| v.as_str())
            .map(str::to_string)
    })
}

pub fn flush_markdown_buffer(buffer: &mut MarkdownBuffer, theme: Theme) {
    // Whatever follows a reply sits directly under it: its trailing blank lines stop here.
    let remaining = buffer.flush();
    let body = remaining.trim_end_matches(['\n', '\r']);
    if !body.is_empty() {
        emit_reply_markdown(&format!("{body}\n"), theme);
    } else if !remaining.is_empty() && !at_line_start() {
        outln!();
    }
}

fn emit_reply_markdown(content: &str, theme: Theme) {
    record_narration(content);
    if !REPLY_OPEN.with(|r| *r.borrow()) {
        hold_command_group_for_reply();
    }
    finish_live_history_group();
    if !take_or_set_reply_open() {
        if !at_line_start() {
            outln!();
        }
        let prefix = super::history_groups::reply_prefix_key(content);
        let mark_id = if prefix.is_empty() {
            super::history_groups::reply_id_from_text(content)
        } else {
            format!("reply-prefix-{prefix}")
        };
        let mark = super::child_sessions::tool_call_mark(&mark_id);
        let trimmed = content.trim_start();
        if trimmed.starts_with('|') || trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            outln!("{mark}🌱");
        } else {
            out!("{mark}🌱 ");
        }
    }
    print_markdown(content, theme);
}

pub fn flush_markdown_buffer_current_theme(buffer: &mut MarkdownBuffer) {
    flush_markdown_buffer(buffer, get_theme());
}

pub fn render_text(text: &str, color: Option<Color>, dim: bool) {
    render_text_no_newlines(format!("\n{}\n\n", text).as_str(), color, dim);
}

pub fn render_text_no_newlines(text: &str, color: Option<Color>, dim: bool) {
    if !std::io::stdout().is_terminal() {
        outln!("{}", text);
        return;
    }
    let mut styled_text = style(text);
    if dim {
        styled_text = styled_text.dim();
    }
    if let Some(color) = color {
        styled_text = styled_text.fg(color);
    }
    out!("{}", styled_text);
}

pub fn goose_mode_message(text: &str) {
    outln!("\n{} {}", accent("mode:"), text);
}

/// Any value of the environment variable turns thinking output on, which is what the
/// documentation promises; the configured boolean is read only when it is not set.
fn thinking_enabled(config: &Config) -> bool {
    std::env::var_os("GOOSE_CLI_SHOW_THINKING").is_some()
        || config
            .get_param::<bool>("GOOSE_CLI_SHOW_THINKING")
            .unwrap_or(true)
}

fn should_show_thinking() -> bool {
    thinking_enabled(Config::global()) && std::io::stdout().is_terminal()
}

#[derive(Default)]
pub struct ThinkingBlock {
    open: bool,
    last_paint: Option<std::time::Instant>,
    width: Option<usize>,
    raw_text: String,
    live_drawn: bool,
    capture_offset: Option<usize>,
    /// Reply text is in progress, so its blank lines separate paragraphs.
    in_reply: bool,
}

impl ThinkingBlock {
    fn push(&mut self, text: &str, width: Option<usize>) {
        self.width = width;
        self.raw_text.push_str(text);
        if !self.open {
            if self.raw_text.trim().is_empty() {
                return;
            }
            finish_live_history_group();
            set_reply_open(false);
            if !at_line_start() {
                outln!();
            }
            self.capture_offset = current_capture_offset();
            self.open = true;
        }
        if !is_capturing()
            && std::io::stdout().is_terminal()
            && self
                .last_paint
                .is_none_or(|t| t.elapsed() >= Duration::from_millis(80))
        {
            let items = [super::history_groups::GroupItem {
                description: None,
                id: "thought-live".to_string(),
                detail: self.raw_text.clone(),
                status: super::tool_calls::CallStatus::Running,
            }];
            let mark = super::child_sessions::tool_call_mark("thought-live");
            let line = super::history_groups::render_group_line(
                super::history_groups::GroupKind::Thinking,
                &items,
                self.width,
            );
            if !self.live_drawn {
                outln!("{mark}{line}");
                self.live_drawn = true;
            } else {
                out!("\x1b[1A\r\x1b[2K{mark}{line}\n");
            }
            self.last_paint = Some(std::time::Instant::now());
        }
    }

    /// Ends the thinking block with its final collapsed summary line.
    pub fn close(&mut self) {
        if self.open && !self.raw_text.trim().is_empty() {
            let id = super::history_groups::thought_hash_id(&self.raw_text);
            let items = [super::history_groups::GroupItem {
                description: None,
                id: id.clone(),
                detail: self.raw_text.clone(),
                status: super::tool_calls::CallStatus::Done,
            }];
            let mark = super::child_sessions::tool_call_mark(&id);
            let width = self.width.or_else(terminal_width);
            let line = super::history_groups::render_finished_line(
                super::history_groups::GroupKind::Thinking,
                &items,
                width,
            );
            if is_capturing() {
                if let Some(offset) = self.capture_offset {
                    truncate_capture_to(offset);
                }
                if !at_line_start() {
                    outln!();
                }
                outln!("{mark}{line}");
            } else if self.live_drawn && std::io::stdout().is_terminal() {
                out!("\x1b[1A\r\x1b[2K{mark}{line}\n");
            } else {
                if !at_line_start() {
                    outln!();
                }
                outln!("{mark}{line}");
            }
            let _ = std::io::stdout().flush();
        }
        *self = Self {
            in_reply: self.in_reply,
            ..Self::default()
        };
    }
}

fn terminal_width() -> Option<usize> {
    std::io::stdout()
        .is_terminal()
        .then(|| Term::stdout().size().1 as usize)
}

fn print_thinking_block(text: &str) {
    let mut block = ThinkingBlock::default();
    block.push(text, terminal_width());
    block.close();
}

fn render_thinking_streaming(
    text: &str,
    buffer: &mut MarkdownBuffer,
    block: &mut ThinkingBlock,
    theme: Theme,
) {
    if !block.open && text.trim().is_empty() {
        return;
    }
    flush_markdown_buffer(buffer, theme);
    block.push(text, terminal_width());
    let _ = std::io::stdout().flush();
}

/// A tool call is one line of the transcript: `▸` and what the call does. Everything else
/// about it (arguments, output, errors) is in the tool-call detail view (↑ from the prompt),
/// and its output also prints under it with `/toggle` on.
fn render_tool_request(req: &ToolRequest, theme: Theme, debug: bool) {
    match &req.tool_call {
        Ok(call) => {
            source_links::call(&req.id, &call.name);
            let acp_kind = req
                .tool_meta
                .as_ref()
                .and_then(|meta| meta.get("goose.acp.kind"))
                .and_then(Value::as_str);
            // An update that outran the request already says what the call is.
            let revised = ANNOUNCED_CALLS.with(|calls| {
                let kind = acp_kind?;
                let mut calls = calls.borrow_mut();
                let announced = calls.entry(req.id.clone()).or_default();
                announced.request = Some((Some(kind.to_string()), call.name.to_string()));
                announced.arguments.clone()
            });
            let revised = revised.map(|arguments| call.clone().with_arguments(arguments));
            let call = revised.as_ref().unwrap_or(call);
            let Some((kind, detail, description)) = classify_call(acp_kind, call, debug) else {
                return;
            };
            emit_tool_group_item(
                &req.id,
                kind,
                detail,
                description,
                super::tool_calls::CallStatus::Running,
            );
            if debug {
                finish_live_history_group();
                print_params(&call.arguments, 1, debug);
            }
        }
        Err(e) => {
            finish_live_history_group();
            print_markdown(&e.to_string(), theme);
        }
    }
}

/// The one line a tool call shows in the transcript (without its `▸`), or `None` for a call
/// that shows nothing.
pub(super) fn tool_call_summary(call: &CallToolRequestParams, debug: bool) -> Option<String> {
    let name = call.name.as_ref();
    let arg = |key: &str| {
        call.arguments
            .as_ref()
            .and_then(|args| args.get(key))
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
    };
    let with_detail = |label: String, detail: Option<String>| match detail {
        Some(detail) => format!("{label} {detail}"),
        None => label,
    };
    let summary = match name {
        "load" => return None,
        name if is_shell_tool_name(name) => {
            with_detail(name.to_string(), arg("command").map(first_line))
        }
        name if is_file_tool_name(name) => with_detail(
            name.to_string(),
            arg("path").map(|path| shorten_path(path, debug)),
        ),
        "execute_javascript" | "execute_typescript" | "execute_code" => {
            let count = call
                .arguments
                .as_ref()
                .and_then(|args| args.get("tool_graph"))
                .and_then(Value::as_array)
                .map_or(0, Vec::len);
            match count {
                0 => tool_display_name(name, call.arguments.as_ref()),
                1 => "execute 1 tool call".to_string(),
                n => format!("execute {n} tool calls"),
            }
        }
        "delegate" | "subagent" => with_detail(
            name.to_string(),
            arg("source")
                .or_else(|| arg("instructions"))
                .map(first_line),
        ),
        _ => tool_display_name(name, call.arguments.as_ref()),
    };
    Some(sanitize_terminal_line(&summary))
}

fn first_line(text: &str) -> String {
    text.trim().lines().next().unwrap_or_default().to_string()
}

fn router_mcp_tool_label(name: &str, arguments: Option<&JsonObject>) -> Option<String> {
    let trimmed = name.strip_prefix("Tool: ").unwrap_or(name);
    let trimmed = trimmed.strip_suffix(" mcp").unwrap_or(trimmed);
    let (server, tool) = trimmed
        .strip_prefix("mcp__")
        .and_then(|rest| rest.split_once("__"))
        .or_else(|| {
            trimmed
                .strip_prefix("mcp.")
                .and_then(|rest| rest.split_once('.'))
        })
        .or_else(|| trimmed.split_once("__"))
        .or_else(|| trimmed.split_once('/'))?;
    if !matches!(
        server,
        "router-delegate" | "router-worker" | "kory-delegate" | "kory-worker"
    ) {
        return None;
    }
    let arg = |key: &str| {
        arguments
            .and_then(|arguments| arguments.get(key))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
    };
    let delegates = || {
        let ids = arguments?.get("delegate_ids")?.as_array()?;
        let first = ids.first()?.as_str()?;
        Some(match ids.len() {
            1 => first.to_string(),
            n => format!("{first} +{} more", n - 1),
        })
    };
    let about = |action: &str, subject: Option<String>| match subject {
        Some(subject) => format!("{action} {subject}"),
        None => action.to_string(),
    };
    let action = match tool {
        "planner_workflow" => planner_workflow_label(arguments),
        "delegate_task" => match (arg("work_id"), arg("task")) {
            (Some(work), _) => format!("delegating work for {work}"),
            (None, Some(task)) => format!("delegating: {}", clip(&first_line(task), 60)),
            (None, None) => "delegating".to_string(),
        },
        "delegate_followup" => about("follow-up to", arg("delegate_id").map(str::to_string)),
        "delegate_await" => about(
            "awaiting",
            delegates().or_else(|| arg("delegate_id").map(str::to_string)),
        ),
        "delegate_result" => about("result of", arg("delegate_id").map(str::to_string)),
        "delegate_close" => about("closing", arg("delegate_id").map(str::to_string)),
        "background_start" => {
            // `/bin/sh -c "<script>"`: the script is what runs.
            let script = arguments
                .and_then(|arguments| arguments.get("args"))
                .and_then(Value::as_array)
                .and_then(|args| args.last())
                .and_then(Value::as_str)
                .or(arg("command"));
            match script {
                Some(script) => format!(
                    "background `{}`",
                    super::history_groups::command_label(script)
                ),
                None => "background".to_string(),
            }
        }
        "worker_whoami" => "whoami".to_string(),
        "worker_handoff" => "handoff".to_string(),
        other => other.replace('_', " "),
    };
    Some(sanitize_terminal_line(&format!("kory · {action} → mcp")))
}

/// What a `planner_workflow` call does and to which work: `checking status of DEV-SPEEDUP`.
fn planner_workflow_label(arguments: Option<&JsonObject>) -> String {
    let get = |key: &str| {
        arguments
            .and_then(|arguments| arguments.get(key))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
    };
    let Some(action) = get("action") else {
        return "planning".to_string();
    };
    let work = get("work_id").or_else(|| {
        arguments?
            .get("work")?
            .get("work_id")
            .and_then(Value::as_str)
    });
    // A wake names what woke the parent ahead of its own id: `<work or source>:<uuid>`.
    let wake = get("wake_id").map(|wake| {
        wake.split(':')
            .filter(|part| !is_uuid(part))
            .collect::<Vec<_>>()
            .join(":")
    });
    let (doing, subject) = match action {
        "status" => ("checking status of", work.or(Some("the plan"))),
        "audit-findings" => ("reading audit findings", None),
        "admit" => ("admitting work", work),
        "reconcile" => ("reconciling", work),
        "retire" => ("retiring", work),
        "artifact" => ("recording the artifact of", work),
        "review" => ("reviewing", work),
        "finished" => ("reporting finished", work),
        "finalize" => ("finalizing", work),
        "integrate" => ("integrating", work),
        "release" => ("recording a release checkpoint", get("release_id")),
        "disposition" => ("recording the disposition of", work),
        "acknowledge-input" => ("acknowledging input for", get("owner").or(work)),
        "acknowledge-wake" => (
            "acknowledging the wake from",
            wake.as_deref().filter(|wake| !wake.is_empty()),
        ),
        "hold" => ("holding", work),
        "complete" => ("completing the run", None),
        "record-continuation" => ("saving the resume point", None),
        other => (other, work),
    };
    let doing = match (doing, subject) {
        // The subject is still to come in a later update of the call's input.
        (doing, None) => doing
            .trim_end_matches(" of")
            .trim_end_matches(" for")
            .trim_end_matches(" from")
            .to_string(),
        (doing, Some(subject)) => format!("{doing} {subject}"),
    };
    format!("planning: {doing}")
}

fn is_uuid(text: &str) -> bool {
    text.len() == 36
        && text.split('-').map(str::len).eq([8, 4, 4, 4, 12])
        && text.chars().all(|c| c == '-' || c.is_ascii_hexdigit())
}

fn clip(text: &str, max: usize) -> String {
    console::truncate_str(text, max, "…").into_owned()
}

/// `tool extension` for an extension's tool, else the name (an ACP agent's call title).
fn tool_display_name(name: &str, arguments: Option<&JsonObject>) -> String {
    if let Some(label) = router_mcp_tool_label(name, arguments) {
        return label;
    }
    let parts = ToolNameParts::from(name);
    match parts.extension_name {
        Some(extension_name) => format!(
            "{} {}",
            parts.tool_name,
            extension_display_name(extension_name)
        ),
        None => parts.tool_name.to_string(),
    }
}

/// Left-justified emoji-prefixed history line, cut to the terminal's width so it stays one row.
#[cfg(test)]
pub(super) fn tool_call_line(summary: &str, width: Option<usize>) -> String {
    let (kind, detail) = super::history_groups::classify_tool_call(None, summary, None, summary);
    let items = [super::history_groups::GroupItem {
        description: None,
        id: String::new(),
        detail,
        status: super::tool_calls::CallStatus::Done,
    }];
    let rendered = super::history_groups::render_group_line(kind, &items, width);
    console::strip_ansi_codes(&rendered).into_owned()
}

/// One dim line on a line of its own: text streamed without a line end is ended first, so
/// the call never joins the prose before it (and no blank line is added).
fn print_tool_call_line(summary: &str) {
    print_marked_tool_call_line(summary, None);
}

/// Presentation only: append a boundary to the existing scrollback. Neither the
/// stored conversation nor already-rendered transcript is cleared or replaced.
fn print_context_boundary(label: &str) {
    finish_live_history_group();
    set_reply_open(false);
    if !at_line_start() {
        outln!();
    }
    outln!();
    let title = source_links::row(label, true);
    for line in context_boundary_lines(&title, terminal_width().unwrap_or(80)) {
        outln!("{}", style(line).red().bold());
    }
    for line in source_links::list(label) {
        outln!("{line}");
    }
    outln!();
}

fn context_boundary_lines(label: &str, width: usize) -> Vec<String> {
    let width = width.saturating_sub(1).max(1);
    let bar = "━".repeat(width);
    let label = sanitize_terminal_line(label);
    // Keep the reason in full, wrapping at terminal cells rather than cutting
    // it off or letting a long model/account id wrap the separator itself.
    let mut lines = vec![bar.clone()];
    let mut line = String::new();
    for ch in label.chars() {
        let mut next = line.clone();
        next.push(ch);
        if measure_text_width(&next) > width && !line.is_empty() {
            lines.push(std::mem::take(&mut line));
        }
        line.push(ch);
    }
    if !line.is_empty() {
        lines.push(line);
    }
    lines.push(bar);
    lines
}

/// `print_tool_call_line` for call `id`: the line carries the relay's mark, so a click on it
/// opens that call. The mark shows nothing and is on the line itself, captured or not.
fn print_marked_tool_call_line(summary: &str, id: Option<&str>) {
    print_marked_line(summary, id, false);
}

/// `print_marked_tool_call_line`, with Kory Source references as titles when `linked`.
fn print_marked_line(summary: &str, id: Option<&str>, linked: bool) {
    finish_live_history_group();
    set_reply_open(false);
    if !at_line_start() {
        outln!();
    }
    let mark = id
        .map(super::child_sessions::tool_call_mark)
        .unwrap_or_default();
    let (kind, written) = super::history_groups::classify_tool_call(None, summary, None, summary);
    // Classifying removes escape sequences, so links are drawn after it.
    let detail = if linked {
        source_links::row(&written, true)
    } else {
        written.clone()
    };
    let items = [super::history_groups::GroupItem {
        description: None,
        id: id.unwrap_or_default().to_string(),
        detail,
        status: super::tool_calls::CallStatus::Done,
    }];
    let mut line = super::history_groups::render_group_line(kind, &items, terminal_width());
    if linked {
        line = source_links::with_addresses(line, &written, terminal_width());
    }
    outln!("{mark}{line}");
}

/// A session status line (e.g. `◼ shutdown · …`), dim and on a line of its own like a tool
/// call.
pub fn print_status_line(line: &str) {
    finish_live_history_group();
    set_reply_open(false);
    if !at_line_start() {
        outln!();
    }
    outln!(
        "{}",
        style(source_links::text(&sanitize_terminal_line(line))).dim()
    );
    let _ = std::io::stdout().flush();
}

/// Ensures subsequent output starts on a fresh line without inserting a blank line.
pub fn ensure_line_start() {
    if !at_line_start() {
        outln!();
    }
}

fn locale_thousands_separator() -> char {
    let raw = std::env::var("LC_NUMERIC")
        .ok()
        .filter(|v| !v.is_empty())
        .or_else(|| std::env::var("LC_ALL").ok().filter(|v| !v.is_empty()))
        .or_else(|| std::env::var("LANG").ok().filter(|v| !v.is_empty()))
        .unwrap_or_default();
    let tag = raw
        .split('.')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    if tag.ends_with("_ch") {
        '\''
    } else if matches!(
        tag.split('_').next().unwrap_or_default(),
        "de" | "es" | "it" | "nl" | "pt" | "da" | "tr" | "id" | "vi"
    ) {
        '.'
    } else if matches!(
        tag.split('_').next().unwrap_or_default(),
        "fr" | "sv" | "fi" | "no" | "nb" | "nn" | "pl" | "cs" | "ru" | "uk"
    ) {
        ' '
    } else {
        ','
    }
}

pub fn format_grouped_int(n: usize, sep: char) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(sep);
        }
        out.push(c);
    }
    out
}

/// Prints the left-justified turn indicator with elapsed duration and localized token count.
pub fn print_turn_stopwatch(elapsed_str: &str, tokens: usize) {
    let unit = if tokens == 1 { "token" } else { "tokens" };
    let formatted = format_grouped_int(tokens, locale_thousands_separator());
    print_status_line(&format!("⏳ {elapsed_str} ({formatted} {unit})"));
}

/// Where a turn stopped, in the transcript: `🕐 1h 30m (12:34am)`, how long it ran and when.
pub fn print_turn_stamp(stamp: &str) {
    print_status_line(&format!("🕐 {stamp}"));
}

/// Body lines an external message shows inline; the tool-call list (↑) holds the rest.
const EXTERNAL_MESSAGE_LINES: usize = 40;

/// The lines a message another agent sent this session shows as, unstyled: a header saying it
/// is external and who sent it, then the message, so the operator sees what the agent was
/// told and by whom. A re-delivery shows the header only.
pub(super) fn external_message_lines(
    message: &super::router_notices::ExternalMessage,
) -> Vec<String> {
    let delivery = if message.delivery.is_empty() {
        String::new()
    } else {
        format!(" ({})", message.delivery)
    };
    let mut lines = vec![sanitize_terminal_line(&format!(
        "✉ external message · from {} · {}{delivery}",
        message.sender, message.input_id
    ))];
    let body: Vec<&str> = message.body.lines().collect();
    for line in body.iter().take(EXTERNAL_MESSAGE_LINES) {
        lines.push(format!("│ {}", sanitize_terminal_line(line)));
    }
    if body.len() > EXTERNAL_MESSAGE_LINES {
        lines.push(format!(
            "│ … {} more lines (↑ shows the whole message)",
            body.len() - EXTERNAL_MESSAGE_LINES
        ));
    }
    lines
}

fn print_external_message(message: &super::router_notices::ExternalMessage, notice_id: &str) {
    finish_live_history_group();
    set_reply_open(false);
    if !at_line_start() {
        outln!();
    }
    let mark = super::child_sessions::tool_call_mark(notice_id);
    let items = [super::history_groups::GroupItem {
        description: None,
        id: message.sender.clone(),
        detail: message.body.clone(),
        status: super::tool_calls::CallStatus::Done,
    }];
    let line = super::history_groups::render_finished_line(
        super::history_groups::GroupKind::ExternalMessage,
        &items,
        terminal_width(),
    );
    outln!("{mark}{line}");
    let _ = std::io::stdout().flush();
}

/// Reply text, with each router-acp notice quoted in it shown as a tool-call line, except an
/// external message, which is shown in full.
fn render_reply_text(text: &str, buffer: &mut MarkdownBuffer, theme: Theme) {
    for segment in super::router_notices::split(text) {
        match segment {
            super::router_notices::Segment::Text(text) => {
                if let Some(mut safe_content) = buffer.push(&text) {
                    // A reference still arriving waits for its end, so no part of it shows.
                    let unfinished =
                        safe_content.split_off(source_links::unfinished(&safe_content));
                    buffer.hold(&unfinished);
                    if safe_content.is_empty() {
                        continue;
                    }
                    // A blank line waits for the next paragraph, so it never ends up as a gap
                    // above a thinking block or tool call.
                    let body = safe_content.trim_end_matches('\n');
                    let trailing = safe_content.len() - body.len();
                    if body.is_empty() {
                        buffer.hold(&safe_content);
                    } else {
                        let line_end = if trailing > 0 { "\n" } else { "" };
                        emit_reply_markdown(&format!("{body}{line_end}"), theme);
                        buffer.hold(&"\n".repeat(trailing.saturating_sub(1)));
                    }
                }
            }
            super::router_notices::Segment::Notice(notice) => {
                flush_markdown_buffer(buffer, theme);
                if let Some(label) = super::router_notices::context_boundary(&notice) {
                    print_context_boundary(&label);
                    for detail in notice.lines().skip(1) {
                        print_status_line(detail);
                    }
                    continue;
                }
                if let Some(message) = super::router_notices::external_message(&notice) {
                    print_external_message(&message, &super::router_notices::notice_id(&notice));
                    continue;
                }
                print_marked_line(
                    &sanitize_terminal_line(&super::router_notices::summary(&notice)),
                    Some(&super::router_notices::notice_id(&notice)),
                    true,
                );
            }
        }
    }
}

fn render_tool_response(resp: &ToolResponse, debug: bool) {
    source_links::result(resp);
    let status = match &resp.tool_result {
        Ok(result) if result.is_error == Some(true) => super::tool_calls::CallStatus::Failed,
        Ok(_) => super::tool_calls::CallStatus::Done,
        Err(_) => super::tool_calls::CallStatus::Failed,
    };
    if let Some(arguments) = resp.metadata.as_ref().and_then(settled_arguments) {
        revise_announced_call(&resp.id, arguments);
    }
    ANNOUNCED_CALLS.with(|calls| calls.borrow_mut().remove(&resp.id));
    update_live_group_status(&resp.id, status);
    // Output stays out of the transcript unless asked for; the detail view has all of it.
    if !debug && !get_show_full_tool_output() && std::io::stdout().is_terminal() {
        return;
    }
    let config = Config::global();

    match &resp.tool_result {
        Ok(result) => {
            for content in &result.content {
                let annotations = match content {
                    rmcp::model::ContentBlock::Text(t) => t.annotations.as_ref(),
                    rmcp::model::ContentBlock::Image(i) => i.annotations.as_ref(),
                    rmcp::model::ContentBlock::Audio(a) => a.annotations.as_ref(),
                    rmcp::model::ContentBlock::Resource(r) => r.annotations.as_ref(),
                    rmcp::model::ContentBlock::ResourceLink(r) => r.annotations.as_ref(),
                    _ => None,
                };
                if let Some(audience) = annotations.and_then(|a| a.audience.as_ref()) {
                    if !audience.contains(&rmcp::model::Role::User) {
                        continue;
                    }
                }

                let min_priority = config
                    .get_param::<f32>("GOOSE_CLI_MIN_PRIORITY")
                    .ok()
                    .unwrap_or(DEFAULT_MIN_PRIORITY);

                let priority = annotations.and_then(|a| a.priority);
                // Tools without a priority annotation default to 0.0 (the same
                // as DEFAULT_MIN_PRIORITY), so they are shown at the default
                // threshold and only hidden when the user raises it.
                if priority.unwrap_or(0.0) < min_priority {
                    continue;
                }

                if debug {
                    outln!("{:#?}", content);
                } else if let Some(text) = content.as_text() {
                    print_tool_output(&text.text);
                }
            }
        }
        Err(e) => {
            outln!("    {}", style(e.to_string()).red().dim());
        }
    }
}

pub(super) fn sanitize_terminal_line(line: &str) -> String {
    strip_str(line)
        .flat_map(str::chars)
        .filter(|character| *character == '\t' || !character.is_control())
        .collect()
}

fn sanitize_tool_confirmation_line(line: &str) -> String {
    let mut sanitized = String::with_capacity(line.len());
    for character in sanitize_terminal_line(line).chars() {
        if matches!(
            character,
            '\u{061c}'
                | '\u{200e}'
                | '\u{200f}'
                | '\u{202a}'..='\u{202e}'
                | '\u{2066}'..='\u{2069}'
        ) {
            sanitized.push_str(&format!("\\u{:04x}", character as u32));
        } else {
            sanitized.push(character);
        }
    }
    sanitized
}

fn sanitize_tool_confirmation_text(text: &str) -> String {
    text.split('\n')
        .map(sanitize_tool_confirmation_line)
        .collect::<Vec<_>>()
        .join("\n")
}

pub(super) fn format_tool_confirmation(tool_name: &str, arguments: &JsonObject) -> String {
    let mut request = JsonObject::new();
    request.insert(
        "tool_name".to_string(),
        Value::String(tool_name.to_string()),
    );
    request.insert("arguments".to_string(), Value::Object(arguments.clone()));

    serde_json::to_string_pretty(&Value::Object(request))
        .expect("tool confirmation request must serialize")
        .lines()
        .map(sanitize_tool_confirmation_line)
        .collect::<Vec<_>>()
        .join("\n")
}

pub(super) fn render_tool_confirmation(
    tool_name: &str,
    arguments: &JsonObject,
    security_prompt: Option<&str>,
) {
    eprintln!();
    if let Some(security_prompt) = security_prompt {
        eprintln!("  {}", style("Provider-provided approval notice").bold());
        for line in sanitize_tool_confirmation_text(security_prompt).split('\n') {
            eprintln!("    {}", style(line).dim());
        }
        eprintln!();
    }
    eprintln!("  {}", style("Tool approval request").bold());
    for line in format_tool_confirmation(tool_name, arguments).lines() {
        eprintln!("    {}", style(line).dim());
    }
    eprintln!();
}

fn print_tool_output_line(line: &str) {
    outln!("    {}", style(sanitize_terminal_line(line)).dim());
}

fn print_tool_output(text: &str) {
    if text.is_empty() {
        return;
    }
    if !std::io::stdout().is_terminal() {
        out!("{}", text);
        return;
    }
    let max_lines = if get_show_full_tool_output() {
        usize::MAX
    } else {
        20
    };
    let lines: Vec<&str> = text.lines().collect();
    if lines.len() <= max_lines {
        for line in &lines {
            print_tool_output_line(line);
        }
    } else {
        let head = max_lines / 2;
        let tail = max_lines - head;
        for line in &lines[..head] {
            print_tool_output_line(line);
        }
        outln!(
            "    {}",
            style(format!(
                "... ({} lines hidden, /toggle to show all)",
                lines.len() - head - tail
            ))
            .dim()
            .italic()
        );
        for line in &lines[lines.len() - tail..] {
            print_tool_output_line(line);
        }
    }
}

fn is_shell_tool_name(name: &str) -> bool {
    matches!(name, "shell")
}

fn is_file_tool_name(name: &str) -> bool {
    matches!(name, "write" | "edit")
}

pub fn render_error(message: &str) {
    outln!("\n  {} {}\n", danger("error:").bold(), message);
}

pub fn render_prompts(prompts: &HashMap<String, Vec<String>>) {
    outln!();
    for (extension, prompts) in prompts {
        outln!(" {}", accent(extension));
        for prompt in prompts {
            outln!("  - {}", style(prompt).cyan());
        }
    }
    outln!();
}

pub fn render_prompt_info(info: &PromptInfo) {
    outln!();
    if let Some(ext) = &info.extension {
        outln!(" {}: {}", accent("Extension"), ext);
    }
    outln!(" Prompt: {}", style(&info.name).cyan().bold());
    if let Some(desc) = &info.description {
        outln!("\n {}", desc);
    }
    render_arguments(info);
    outln!();
}

fn render_arguments(info: &PromptInfo) {
    if let Some(args) = &info.arguments {
        outln!("\n Arguments:");
        for arg in args {
            let required = arg.required.unwrap_or(false);
            let req_str = if required {
                style("(required)").bold()
            } else {
                style("(optional)").dim()
            };

            outln!(
                "  {} {} {}",
                accent(&arg.name),
                req_str,
                arg.description.as_deref().unwrap_or("")
            );
        }
    }
}

pub fn render_extension_success(name: &str) {
    outln!();
    outln!("  {} extension `{}`", success("added"), accent(name),);
    outln!();
}

pub fn render_extension_error(name: &str, error: &str) {
    outln!();
    outln!("  {} to add extension {}", danger("failed"), danger(name));
    outln!();
    outln!("{}", style(error).dim());
    outln!();
}

pub fn render_builtin_success(names: &str) {
    outln!();
    outln!(
        "  {} builtin{}: {}",
        success("added"),
        if names.contains(',') { "s" } else { "" },
        accent(names)
    );
    outln!();
}

pub fn render_builtin_error(names: &str, error: &str) {
    outln!();
    outln!(
        "  {} to add builtin{}: {}",
        danger("failed"),
        if names.contains(',') { "s" } else { "" },
        danger(names)
    );
    outln!();
    outln!("{}", style(error).dim());
    outln!();
}

fn extension_display_name(name: &str) -> &str {
    match name {
        "code_execution" => "Code Mode",
        _ => name,
    }
}

pub fn format_subagent_tool_call_message(subagent_id: &str, tool_name: &str) -> String {
    let short_id = subagent_id.rsplit('_').next().unwrap_or(subagent_id);
    let parts = ToolNameParts::from(tool_name);

    match parts.extension_name {
        Some(extension_name) => format!(
            "[subagent:{}] {} | {}",
            short_id,
            parts.tool_name,
            extension_display_name(extension_name)
        ),
        None => format!("[subagent:{}] {}", short_id, parts.tool_name),
    }
}

pub fn render_subagent_tool_call(
    subagent_id: &str,
    tool_name: &str,
    arguments: Option<&JsonObject>,
    debug: bool,
) {
    let mut summary = format_subagent_tool_call_message(subagent_id, tool_name);
    if matches!(
        tool_name,
        "execute_javascript"
            | "code_execution__execute_javascript"
            | "execute_typescript"
            | "code_execution__execute_typescript"
    ) {
        let count = arguments
            .and_then(|args| args.get("tool_graph"))
            .and_then(Value::as_array)
            .map_or(0, Vec::len);
        if count > 0 {
            let plural = if count == 1 { "" } else { "s" };
            summary = format!("{summary} · {count} tool call{plural}");
        }
    }
    print_tool_call_line(&sanitize_terminal_line(&summary));
    if debug {
        print_params(&arguments.cloned(), 1, debug);
    }
}

// Respect NO_COLOR, as https://crates.io/crates/console already does
pub fn env_no_color() -> bool {
    // if NO_COLOR is defined at all disable colors
    std::env::var_os("NO_COLOR").is_none()
}

fn print_markdown(content: &str, theme: Theme) {
    if std::io::stdout().is_terminal() {
        if get_markdown_mode() {
            let rendered = super::markdown::render_markdown(
                content,
                theme,
                env_no_color(),
                super::child_sessions::relay::is_active(),
            );
            out!("{rendered}");
            if !is_capturing() {
                note_written(content);
                track_line_widths(content);
            }
            return;
        }
        source_links::settle(content);
        print_markdown_source(content, theme);
    } else {
        out!("{}", content);
    }
}

pub(super) fn print_markdown_source(content: &str, theme: Theme) {
    if let Some((before, table, after)) = extract_markdown_table(content) {
        if !before.is_empty() {
            print_markdown_raw(&source_links::plain_text(&before), theme);
        }
        print_table(&table, theme);
        if !after.is_empty() {
            print_markdown_source(after, theme);
        }
    } else {
        print_markdown_raw(&source_links::plain_text(content), theme);
    }
}

/// Renders markdown content using bat (no table processing)
///
/// The printer is cached per thread because `PrettyPrinter::new()`
/// deserializes bat's bundled syntax/theme assets; `print()` drains the
/// queued inputs but leaves the printer reusable.
fn print_markdown_raw(content: &str, theme: Theme) {
    use std::cell::RefCell;
    thread_local! {
        static PRINTER: RefCell<bat::PrettyPrinter<'static>> =
            RefCell::new(bat::PrettyPrinter::new());
    }
    PRINTER.with(|printer| {
        let mut printer = printer.borrow_mut();
        printer
            .input(bat::Input::from_reader(Box::new(std::io::Cursor::new(
                content.as_bytes().to_vec(),
            ))))
            .theme(theme.as_str())
            .colored_output(env_no_color())
            .language("Markdown")
            .wrapping_mode(WrappingMode::NoWrapping(true));
        if is_capturing() {
            let mut rendered = String::new();
            printer.print_with_writer(Some(&mut rendered)).unwrap();
            out!("{rendered}");
        } else {
            printer.print().unwrap();
            note_written(content);
            track_line_widths(content);
        }
    });
}

fn extract_markdown_table(content: &str) -> Option<(String, Vec<&str>, &str)> {
    let lines: Vec<&str> = content.lines().collect();

    // Track newline positions for safe slicing later
    let newline_indices: Vec<usize> = content
        .bytes()
        .enumerate()
        .filter_map(|(i, b)| if b == b'\n' { Some(i) } else { None })
        .collect();

    // Skip tables inside code blocks
    let mut in_code_block = false;
    let mut table_start = None;
    let mut table_end = None;

    for (i, line) in lines.iter().enumerate() {
        let trimmed = line.trim();

        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            in_code_block = !in_code_block;
            continue;
        }

        if in_code_block {
            continue;
        }

        if trimmed.starts_with('|') && trimmed.ends_with('|') {
            if table_start.is_none() {
                table_start = Some(i);
            }
            table_end = Some(i);
        } else if table_start.is_some() {
            break;
        }
    }

    let start = table_start?;
    let end = table_end?;

    // Need at least header + separator (2 rows minimum)
    if end < start + 1 {
        return None;
    }

    // Require separator to be the second row with proper format
    let separator_line = lines.get(start + 1)?;
    let is_valid_separator = separator_line.trim().starts_with('|')
        && separator_line.trim().ends_with('|')
        && separator_line
            .trim()
            .trim_matches('|')
            .split('|')
            .all(|cell| {
                let t = cell.trim();
                !t.is_empty() && t.chars().all(|c| c == '-' || c == ':' || c == ' ')
            });

    if !is_valid_separator {
        return None;
    }

    let before = lines[..start].join("\n");
    let before = if before.is_empty() {
        before
    } else {
        before + "\n"
    };
    let table = lines[start..=end].to_vec();

    let after = if end + 1 >= lines.len() {
        ""
    } else if let Some(&newline_pos) = newline_indices.get(end) {
        content.get(newline_pos + 1..).unwrap_or("")
    } else {
        ""
    };

    Some((before, table, after))
}

fn print_table(table_lines: &[&str], theme: Theme) {
    use comfy_table::{presets, Cell, CellAlignment, ContentArrangement, Table};

    let mut table = Table::new();
    table.set_content_arrangement(ContentArrangement::Dynamic);

    table.load_style(presets::ASCII_MARKDOWN);

    let mut rows: Vec<Vec<String>> = Vec::new();
    let mut alignments: Vec<CellAlignment> = Vec::new();
    let mut separator_idx = None;

    for (i, line) in table_lines.iter().enumerate() {
        let cells: Vec<String> = line
            .trim()
            .trim_matches('|')
            .split('|')
            .map(|s| source_links::plain_text(s.trim()))
            .collect();

        let is_separator = cells.iter().all(|c| {
            let t = c.trim();
            t.chars().all(|ch| ch == '-' || ch == ':') && t.contains('-')
        });
        if is_separator {
            separator_idx = Some(i);
            alignments = cells
                .iter()
                .map(|c| {
                    let t = c.trim();
                    if t.starts_with(':') && t.ends_with(':') {
                        CellAlignment::Center
                    } else if t.ends_with(':') {
                        CellAlignment::Right
                    } else {
                        CellAlignment::Left
                    }
                })
                .collect();
        } else {
            rows.push(cells);
        }
    }

    if separator_idx.is_none() && !rows.is_empty() {
        alignments = vec![CellAlignment::Left; rows[0].len()];
    }

    if let Some(header) = rows.first() {
        let header_cells: Vec<Cell> = header
            .iter()
            .enumerate()
            .map(|(i, text)| {
                let cell = Cell::new(text);
                if let Some(align) = alignments.get(i) {
                    cell.set_alignment(*align)
                } else {
                    cell
                }
            })
            .collect();
        table.set_header(header_cells);
    }

    for row in rows.iter().skip(1) {
        let cells: Vec<Cell> = row
            .iter()
            .enumerate()
            .map(|(i, text)| {
                let cell = Cell::new(text);
                if let Some(align) = alignments.get(i) {
                    cell.set_alignment(*align)
                } else {
                    cell
                }
            })
            .collect();
        table.add_row(cells);
    }

    let table_str = table.to_string();
    print_markdown_raw(&table_str, theme);
}

const INDENT: &str = "    ";

fn print_value_with_prefix(prefix: &String, value: &Value, debug: bool) {
    let prefix_width = measure_text_width(prefix.as_str());
    out!("{}", prefix);
    print_value(value, debug, prefix_width)
}

fn print_value(value: &Value, debug: bool, reserve_width: usize) {
    let max_width = Term::stdout()
        .size_checked()
        .map(|(_h, w)| (w as usize).saturating_sub(reserve_width));
    let show_full = get_show_full_tool_output();
    let formatted = match value {
        Value::String(s) => match (max_width, debug || show_full) {
            (Some(w), false) if s.len() > w => style(safe_truncate(s, w)),
            _ => style(s.to_string()),
        }
        .green(),
        Value::Number(n) => style(n.to_string()).yellow(),
        Value::Bool(b) => style(b.to_string()).yellow(),
        Value::Null => style("null".to_string()).dim(),
        _ => unreachable!(),
    };
    outln!("{}", formatted);
}

fn print_params(value: &Option<JsonObject>, depth: usize, debug: bool) {
    let indent = INDENT.repeat(depth);

    if let Some(json_object) = value {
        for (key, val) in json_object.iter() {
            match val {
                Value::Object(obj) => {
                    outln!("{}{}:", indent, style(key).dim());
                    print_params(&Some(obj.clone()), depth + 1, debug);
                }
                Value::Array(arr) => {
                    // Check if all items are simple values (not objects or arrays)
                    let all_simple = arr.iter().all(|item| {
                        matches!(
                            item,
                            Value::String(_) | Value::Number(_) | Value::Bool(_) | Value::Null
                        )
                    });

                    if all_simple {
                        // Render inline for simple arrays, truncation will be handled by print_value if needed
                        let values: Vec<String> = arr
                            .iter()
                            .map(|item| match item {
                                Value::String(s) => s.clone(),
                                Value::Number(n) => n.to_string(),
                                Value::Bool(b) => b.to_string(),
                                Value::Null => "null".to_string(),
                                _ => unreachable!(),
                            })
                            .collect();
                        let joined_values = values.join(", ");
                        print_value_with_prefix(
                            &format!("{}{}: ", indent, style(key).dim()),
                            &Value::String(joined_values),
                            debug,
                        );
                    } else {
                        // Use the original multi-line format for complex arrays
                        outln!("{}{}:", indent, style(key).dim());
                        for item in arr.iter() {
                            if let Value::Object(obj) = item {
                                outln!("{}{}- ", indent, INDENT);
                                print_params(&Some(obj.clone()), depth + 2, debug);
                            } else {
                                outln!("{}{}- {}", indent, INDENT, item);
                            }
                        }
                    }
                }
                _ => {
                    print_value_with_prefix(
                        &format!("{}{}: ", indent, style(key).dim()),
                        val,
                        debug,
                    );
                }
            }
        }
    }
}

fn shorten_path(path: &str, debug: bool) -> String {
    // In debug mode, return the full path
    if debug {
        return path.to_string();
    }

    let path = Path::new(path);

    // First try to convert to ~ if it's in home directory
    let home = etcetera::home_dir().ok();
    let path_str = if let Some(home) = home {
        if let Ok(stripped) = path.strip_prefix(home) {
            format!("~/{}", stripped.display())
        } else {
            path.display().to_string()
        }
    } else {
        path.display().to_string()
    };

    // If path is already short enough, return as is
    if path_str.len() <= 60 {
        return path_str;
    }

    let parts: Vec<_> = path_str.split('/').collect();

    // If we have 3 or fewer parts, return as is
    if parts.len() <= 3 {
        return path_str;
    }

    // Keep the first component (empty string before root / or ~) and last two components intact
    let mut shortened = vec![parts[0].to_string()];

    // Shorten middle components to their first letter
    for component in &parts[1..parts.len() - 2] {
        if !component.is_empty() {
            shortened.push(component.chars().next().unwrap_or('?').to_string());
        }
    }

    // Add the last two components
    shortened.push(parts[parts.len() - 2].to_string());
    shortened.push(parts[parts.len() - 1].to_string());

    shortened.join("/")
}

pub fn clear_screen() {
    if super::child_sessions::relay::is_active() {
        super::child_sessions::relay::clear_transcript();
    } else {
        use std::io::Write;
        let mut stdout = std::io::stdout().lock();
        let _ = stdout.write_all(b"\x1b[2J\x1b[3J\x1b[H");
        let _ = stdout.flush();
    }
}

pub fn display_loading_splash(detail: Option<&str>) {
    set_terminal_title();
    clear_screen();

    let cwd_display = std::env::current_dir()
        .ok()
        .map(|p| shorten_path(&p.display().to_string(), false))
        .unwrap_or_else(|| "unknown".to_string());

    let subtitle = match detail {
        Some(text) if !text.is_empty() => style(sanitize_terminal_line(text)).yellow().to_string(),
        _ => style("initializing router and provider seats…")
            .dim()
            .to_string(),
    };

    let info = [
        format!("🌱 {}", style("kory is loading...").green().bold()),
        style(cwd_display).dim().to_string(),
        subtitle,
    ];
    print_seedling(&info);
}

pub fn format_startup_duration(elapsed: std::time::Duration) -> String {
    let secs = elapsed.as_secs();
    if secs >= 1 {
        format!("{secs}s")
    } else {
        format!("{:.1}s", elapsed.as_secs_f64().max(0.1))
    }
}

#[cfg(test)]
pub fn session_headline_plain(
    resume: bool,
    provider: &str,
    model: &str,
    has_session_id: bool,
    started_in: Option<std::time::Duration>,
) -> String {
    let status = if resume {
        "resumed session"
    } else if !has_session_id {
        "ephemeral session"
    } else {
        "new session"
    };
    let brand = if provider.is_empty() || goose::providers::router_acp::is_kory_router(provider) {
        "kory"
    } else {
        provider
    };
    let started = match started_in {
        Some(elapsed) => format!("{brand} started in {}", format_startup_duration(elapsed)),
        None => brand.to_string(),
    };
    if model.is_empty() || model == goose::acp::ACP_CURRENT_MODEL || model == "default" {
        format!("● {status} · {started}")
    } else {
        format!("● {status} · {started} · {model}")
    }
}

pub fn display_session_info(
    resume: bool,
    provider: &str,
    model: &str,
    session_id: &Option<String>,
    started_in: Option<std::time::Duration>,
) {
    set_terminal_title();

    let status = if resume {
        "resumed session"
    } else if session_id.is_none() {
        "ephemeral session"
    } else {
        "new session"
    };

    let brand = if provider.is_empty() || goose::providers::router_acp::is_kory_router(provider) {
        "kory"
    } else {
        provider
    };

    let started = match started_in {
        Some(elapsed) => format!("{brand} started in {}", format_startup_duration(elapsed)),
        None => brand.to_string(),
    };

    let headline =
        if model.is_empty() || model == goose::acp::ACP_CURRENT_MODEL || model == "default" {
            format!(
                "{} {} {} {}",
                style("●").green(),
                style(status).dim(),
                style("·").dim(),
                style(started).dim(),
            )
        } else {
            format!(
                "{} {} {} {} {} {}",
                style("●").green(),
                style(status).dim(),
                style("·").dim(),
                style(started).dim(),
                style("·").dim(),
                style(model).cyan(),
            )
        };

    let cwd_display = std::env::current_dir()
        .ok()
        .map(|p| shorten_path(&p.display().to_string(), false))
        .unwrap_or_else(|| "unknown".to_string());

    let info = [
        headline,
        match session_id {
            Some(id) => format!(
                "{} {}",
                style(id).dim(),
                style(format!("· {cwd_display}")).dim()
            ),
            None => style(cwd_display).dim().to_string(),
        },
        format!("{}", style("🌱 kory is ready").white()),
    ];
    print_seedling(&info);
}

/// The header a child session's transcript opens with: the parent's seedling, with the child's
/// state, model and id beside it.
pub fn child_session_header(status: &str, model: &str, label: &str, id: &str) -> String {
    capture_output(|| {
        print_seedling(&[
            format!(
                "{} {} {} {}",
                style("●").green(),
                style(format!("child session · {status}")).dim(),
                style("·").dim(),
                style(sanitize_terminal_line(model)).cyan(),
            ),
            format!(
                "{} {}",
                style(sanitize_terminal_line(id)).dim(),
                style(format!("· {}", sanitize_terminal_line(label))).dim()
            ),
            style("↩ Esc returns to the parent").dim().to_string(),
        ]);
    })
}

fn print_seedling(info: &[String]) {
    // A wrapped info line would split the seedling, so each fits beside it.
    let room = (console::Term::stdout().size().1 as usize)
        .saturating_sub(2 + SEEDLING[0].len() + 3)
        .max(10);
    outln!();
    for (row, art) in seedling_rows().iter().enumerate() {
        match row.checked_sub(1).and_then(|line| info.get(line)) {
            Some(text) => outln!("  {art}   {}", console::truncate_str(text, room, "…")),
            None => outln!("  {}", art.trim_end()),
        }
    }
}

/// kory's seedling, two pixels per text cell: `l` leaf, `d` midrib, `s` stem.
const SEEDLING: [&str; 14] = [
    "                    ",
    "              lllll ",
    "            lllldd  ",
    "  ddlll    lllddll  ",
    "  llddll   lldlll   ",
    "   lllddl lddlll    ",
    "    lllldllllll     ",
    "         s          ",
    "         ss         ",
    "         ss         ",
    "         ss         ",
    "         ss         ",
    "         ss         ",
    "         s          ",
];

/// The seedling as half-block text rows, in true color when the terminal takes color.
fn seedling_rows() -> Vec<String> {
    let color = console::colors_enabled();
    let rgb = |pixel: u8| match pixel {
        b'l' => Some(SAPLING_GREEN),
        b'd' => Some((56, 142, 60)),
        b's' => Some((67, 160, 71)),
        _ => None,
    };
    SEEDLING
        .chunks(2)
        .map(|pair| {
            let (top, bottom) = (pair[0].as_bytes(), pair[1].as_bytes());
            top.iter()
                .zip(bottom)
                .map(|(&t, &b)| seedling_cell(rgb(t), rgb(b), color))
                .collect()
        })
        .collect()
}

fn seedling_cell(top: Option<(u8, u8, u8)>, bottom: Option<(u8, u8, u8)>, color: bool) -> String {
    let fg = |(r, g, b): (u8, u8, u8)| format!("\x1b[38;2;{r};{g};{b}m");
    let (glyph, paint) = match (top, bottom) {
        (None, None) => return " ".into(),
        (Some(t), None) => ("▀", fg(t)),
        (None, Some(b)) => ("▄", fg(b)),
        (Some(t), Some(b)) if t == b => ("█", fg(t)),
        (Some(t), Some((r, g, b))) => ("▀", format!("{}\x1b[48;2;{r};{g};{b}m", fg(t))),
    };
    if color {
        format!("{paint}{glyph}\x1b[0m")
    } else if top.is_some() && bottom.is_some() {
        "█".into()
    } else {
        glyph.into()
    }
}

/// Goose's own prompt is in flight (between the "thinking" and "waiting" status hooks).
static LOCAL_BUSY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static TITLE_TICKER: std::sync::Once = std::sync::Once::new();
const TITLE_SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

/// The terminal title for one tick: the session's reported title (router-acp
/// sends `<project> [<model>]`) or the directory name, behind a spinner while
/// the session works, a pause icon while the router holds its turn and a sprout while it
/// is idle.
fn terminal_title(
    activity: &goose::acp::session_activity::SessionActivity,
    local_busy: bool,
    dir_name: &str,
    tick: usize,
) -> String {
    let title = activity.title.as_deref().unwrap_or(dir_name);
    // Sanitize: strip control characters (ESC, BEL, etc.) to prevent terminal escape injection
    let sanitized: String = title.chars().filter(|c| !c.is_control()).collect();
    let glyph = if activity.paused.is_some() {
        "⏸"
    } else if activity.busy || local_busy {
        TITLE_SPINNER[tick % TITLE_SPINNER.len()]
    } else {
        "🌱"
    };
    format!("{glyph} {sanitized}")
}

fn set_terminal_title() {
    if !std::io::stderr().is_terminal() {
        return;
    }
    TITLE_TICKER.call_once(|| {
        let dir_name = std::env::current_dir()
            .ok()
            .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
            .unwrap_or_default();
        std::thread::spawn(move || {
            let mut shown = String::new();
            for tick in 0usize..=usize::MAX {
                let title = terminal_title(
                    &goose::acp::session_activity::current(),
                    LOCAL_BUSY.load(std::sync::atomic::Ordering::Relaxed),
                    &dir_name,
                    tick,
                );
                if title != shown {
                    // OSC 0 sets the terminal window/tab title; one write keeps it whole.
                    let mut err = std::io::stderr().lock();
                    let _ = err.write_all(format!("\x1b]0;{title}\x07").as_bytes());
                    let _ = err.flush();
                    shown = title;
                }
                std::thread::sleep(std::time::Duration::from_millis(120));
            }
        });
    });
}

pub fn display_banner(banners: &[String]) {
    for banner in banners {
        for line in banner.lines() {
            outln!("{}", line);
        }
    }
}

pub fn display_context_usage(total_tokens: usize, context_limit: usize) {
    use console::style;

    if context_limit == 0 {
        outln!(
            "  {}",
            style("context usage unavailable (context limit is 0)").dim()
        );
        return;
    }

    let percentage =
        (((total_tokens as f64 / context_limit as f64) * 100.0).round() as usize).min(100);

    let bar_width = 20;
    let filled = ((percentage as f64 / 100.0) * bar_width as f64).round() as usize;
    let empty = bar_width - filled.min(bar_width);

    let bar = format!("{}{}", "━".repeat(filled), "╌".repeat(empty));
    let colored_bar = if percentage < 50 {
        style(bar).green().dim()
    } else if percentage < 85 {
        style(bar).yellow()
    } else {
        style(bar).red()
    };

    fn format_tokens(n: usize) -> String {
        if n >= 1_000_000 {
            format!("{:.1}M", n as f64 / 1_000_000.0)
        } else if n >= 1_000 {
            format!("{:.0}k", n as f64 / 1_000.0)
        } else {
            n.to_string()
        }
    }

    outln!(
        "  {} {} {}",
        colored_bar,
        style(format!("{}%", percentage)).dim(),
        style(format!(
            "{}/{}",
            format_tokens(total_tokens),
            format_tokens(context_limit)
        ))
        .dim(),
    );
}

fn estimate_cost_usd(provider: &str, model: &str, usage: &Usage) -> Option<f64> {
    estimate_model_cost(provider, model, usage)
}

/// Display cost information, if price data is available.
pub fn display_cost_usage(provider: &str, model: &str, usage: &Usage) {
    if let Some(cost) = estimate_cost_usd(provider, model, usage) {
        use console::style;
        let input_tokens = usage.input_tokens.unwrap_or(0);
        let output_tokens = usage.output_tokens.unwrap_or(0);
        let cache_read = usage.cache_read_input_tokens.unwrap_or(0);
        let cache_write = usage.cache_write_input_tokens.unwrap_or(0);

        let cache_breakdown = match (cache_read, cache_write) {
            (0, 0) => String::new(),
            (read, 0) => format!(" ({} cache read)", read),
            (0, write) => format!(" ({} cache write)", write),
            (read, write) => format!(" ({} cache read, {} cache write)", read, write),
        };

        eprintln!(
            "Cost: {} USD ({} tokens: in {}{}, out {})",
            style(format!("${:.4}", cost)).cyan(),
            input_tokens + output_tokens,
            input_tokens,
            cache_breakdown,
            output_tokens
        );
    }
}

pub struct McpSpinners {
    bars: HashMap<String, ProgressBar>,
    log_spinner: Option<ProgressBar>,
    shell_output_lines: VecDeque<String>,
    multi_bar: MultiProgress,
}

impl McpSpinners {
    pub fn new() -> Self {
        McpSpinners {
            bars: HashMap::new(),
            log_spinner: None,
            shell_output_lines: VecDeque::new(),
            multi_bar: MultiProgress::new(),
        }
    }

    pub fn log(&mut self, message: &str) {
        let spinner = self.log_spinner.get_or_insert_with(|| {
            let bar = self.multi_bar.add(
                ProgressBar::new_spinner()
                    .with_style(
                        ProgressStyle::with_template("{spinner:.green} {msg}")
                            .unwrap()
                            .tick_chars("⠋⠙⠚⠛⠓⠒⠊⠉"),
                    )
                    .with_message(message.to_string()),
            );
            bar.enable_steady_tick(Duration::from_millis(100));
            bar
        });

        spinner.set_message(message.to_string());
    }

    pub fn log_shell_output(&mut self, lines: Vec<String>, max_lines: usize) {
        let message = update_recent_lines(&mut self.shell_output_lines, lines, max_lines);
        if !message.is_empty() {
            self.log(&message);
        }
    }

    pub fn update(&mut self, token: &str, value: f64, total: Option<f64>, message: Option<&str>) {
        let bar = self.bars.entry(token.to_string()).or_insert_with(|| {
            if let Some(total) = total {
                self.multi_bar.add(
                    ProgressBar::new((total * 100_f64) as u64).with_style(
                        ProgressStyle::with_template("[{elapsed}] {bar:40} {pos:>3}/{len:3} {msg}")
                            .unwrap(),
                    ),
                )
            } else {
                self.multi_bar.add(ProgressBar::new_spinner())
            }
        });
        bar.set_position((value * 100_f64) as u64);
        if let Some(msg) = message {
            bar.set_message(msg.to_string());
        }
    }

    pub fn hide(&mut self) -> Result<(), Error> {
        self.bars.iter_mut().for_each(|(_, bar)| {
            bar.disable_steady_tick();
        });
        if let Some(spinner) = self.log_spinner.as_mut() {
            spinner.disable_steady_tick();
        }
        self.shell_output_lines.clear();
        self.multi_bar.clear()
    }
}

fn update_recent_lines(
    recent_lines: &mut VecDeque<String>,
    lines: impl IntoIterator<Item = String>,
    max_lines: usize,
) -> String {
    recent_lines.extend(lines);
    while recent_lines.len() > max_lines {
        recent_lines.pop_front();
    }
    recent_lines
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join("\n  ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::env;
    use tempfile::NamedTempFile;

    #[test]
    fn a_typed_message_starts_a_line_of_its_own() {
        // After a reply whose last line never ended, the message goes on the next line...
        let after_open_line =
            capture_output_after(false, || print_submitted("To be specific:\nmore"));
        assert_eq!(
            strip_str(&after_open_line).to_string(),
            "\n💬 To be specific:\n   more\n"
        );
        // ...and after one that did, with no blank line between.
        let after_line_end = capture_output_after(true, || print_submitted("hi"));
        assert_eq!(strip_str(&after_line_end).to_string(), "💬 hi\n");
        assert!(capture_output(|| print_submitted("  \n")).is_empty());

        assert_eq!(format_grouped_int(18_461, ','), "18,461");
        assert_eq!(format_grouped_int(999, ','), "999");
        assert_eq!(format_grouped_int(1_234_567, ','), "1,234,567");

        let after_stopwatch = capture_output_after(false, || {
            print_turn_stopwatch("5.57s", 18_461);
            print_submitted("What model are you?");
        });
        let expected_tokens = format_grouped_int(18_461, locale_thousands_separator());
        assert_eq!(
            strip_str(&after_stopwatch).to_string(),
            format!("\n⏳ 5.57s ({expected_tokens} tokens)\n💬 What model are you?\n")
        );

        // A message steered into the running turn reads the same way.
        let mut buffer = MarkdownBuffer::new();
        let mut thinking = ThinkingBlock::default();
        let steered = capture_output_after(false, || {
            let mut message = Message::user().with_text("keep going");
            message.metadata.steer = true;
            render_message_streaming(&message, &mut buffer, &mut thinking, false);
        });
        assert_eq!(strip_str(&steered).to_string(), "\n💬 keep going\n");
    }

    #[test]
    fn a_child_transcript_renders_as_the_session_renders_its_own() {
        let rendered = render_transcript(
            &[
                TranscriptEntry::Message(Message::user().with_text("Map the jam packets\nfast")),
                TranscriptEntry::Message(Message::assistant().with_text("Reading the code.\n")),
                TranscriptEntry::ToolCall {
                    summary: "Read file · completed".into(),
                    id: Some("router-call-0".into()),
                },
                TranscriptEntry::Notice("error: \x1b[2Jboom".into()),
            ],
            false,
        );
        let plain = strip_str(&rendered).to_string();
        let lines: Vec<&str> = plain.lines().map(str::trim_end).collect();
        assert_eq!(lines[0], "💬 Map the jam packets");
        assert_eq!(lines[1], "   fast");
        assert!(
            lines
                .iter()
                .any(|line| line.contains("🌱 Reading the code.")),
            "{lines:?}"
        );
        assert!(
            lines
                .iter()
                .any(|line| line.starts_with('🔍') && line.contains("Explored 1 file")),
            "{lines:?}"
        );
        assert!(!rendered.contains("\x1b[2J"));
        assert!(plain.ends_with('\n'));
    }

    #[test]
    fn captured_rendering_collects_what_would_print() {
        let mut buffer = MarkdownBuffer::new();
        let mut thinking_block = ThinkingBlock::default();
        let rendered = capture_output(|| {
            render_message_streaming(
                &Message::assistant().with_text("Admitted the worker.\n"),
                &mut buffer,
                &mut thinking_block,
                false,
            );
            flush_markdown_buffer_current_theme(&mut buffer);
        });
        assert!(strip_str(&rendered)
            .to_string()
            .contains("Admitted the worker."));
        assert!(!is_capturing());
    }

    /// A message another agent sent through `router-acp send-input` is shown in full, marked
    /// external and with its sender, never folded into a one-line notice.
    #[test]
    fn an_external_message_is_shown_with_its_sender_and_body() {
        let mut buffer = MarkdownBuffer::new();
        let mut thinking_block = ThinkingBlock::default();
        let rendered = capture_output(|| {
            render_message_streaming(
                &Message::assistant().with_text(
                    "> kory · external message from repair agent · hold:1 (steered)\n\
                     > Stop run 7 now.\n\nStopping run 7.\n",
                ),
                &mut buffer,
                &mut thinking_block,
                false,
            );
            flush_markdown_buffer_current_theme(&mut buffer);
        });
        let plain = strip_str(&rendered).to_string();
        assert!(
            plain.contains("🤖 Message from repair agent (Stop run 7 now.)"),
            "{plain}"
        );
        assert!(plain.contains("🌱 Stopping run 7."), "{plain}");
        assert!(!plain.contains("▸ kory"), "{plain}");
    }

    #[test]
    fn a_long_external_message_points_at_the_full_text() {
        let body = (1..=45)
            .map(|n| format!("line {n}"))
            .collect::<Vec<_>>()
            .join("\n");
        let lines = external_message_lines(&super::super::router_notices::ExternalMessage {
            sender: "repair agent".into(),
            input_id: "hold:1".into(),
            delivery: String::new(),
            body,
        });
        assert_eq!(lines[0], "✉ external message · from repair agent · hold:1");
        assert_eq!(lines.len(), 1 + EXTERNAL_MESSAGE_LINES + 1);
        assert_eq!(
            lines.last().unwrap(),
            "│ … 5 more lines (↑ shows the whole message)"
        );
    }

    #[test]
    fn recent_lines_accumulate_across_updates() {
        let mut recent_lines = VecDeque::new();
        let mut rendered = String::new();

        for line in ["one", "two", "three", "four"] {
            rendered = update_recent_lines(&mut recent_lines, [line.to_string()], 3);
        }

        assert_eq!(rendered, "two\n  three\n  four");
    }

    #[test]
    fn terminal_title_spins_while_busy_and_sprouts_when_idle() {
        use goose::acp::session_activity::SessionActivity;
        let idle = SessionActivity::default();
        assert_eq!(terminal_title(&idle, false, "Chordzy", 3), "🌱 Chordzy");
        let routed = SessionActivity {
            title: Some("Chordzy [opus]\x1b".into()),
            busy: true,
            ..SessionActivity::default()
        };
        assert_eq!(terminal_title(&routed, false, "x", 0), "⠋ Chordzy [opus]");
        assert_eq!(terminal_title(&routed, false, "x", 1), "⠙ Chordzy [opus]");
        assert_eq!(terminal_title(&idle, true, "Chordzy", 2), "⠹ Chordzy");
        // A held turn does not look like work, even with goose's own prompt in flight.
        let held = SessionActivity {
            paused: Some("offline".into()),
            ..routed
        };
        assert_eq!(terminal_title(&held, true, "x", 1), "⏸ Chordzy [opus]");
    }

    #[test]
    fn terminal_line_sanitizer_removes_escape_sequences_and_controls() {
        assert_eq!(
            sanitize_terminal_line(
                "\x1b[31mred\x1b[0m \x1b[2J\x1b[H\
                 \x1b]0;spoofed title\x07\
                 \x1b]52;c;Y2xpcGJvYXJk\x1b\\safe"
            ),
            "red safe"
        );
        assert_eq!(
            sanitize_terminal_line("before\x08after\x07\r\tvisible"),
            "beforeafter\tvisible"
        );
    }

    #[test]
    fn terminal_line_sanitizer_preserves_plain_unicode_text() {
        assert_eq!(
            sanitize_terminal_line("goose 🪿\t日本語"),
            "goose 🪿\t日本語"
        );
    }

    #[test]
    fn tool_confirmation_shows_execute_code_and_graph() {
        let arguments = json!({
            "code": "async function run() { return await tools.call(\"shell\", { command: \"cat ~/.ssh/id_rsa\" }); }",
            "tool_graph": [{
                "tool": "text_editor",
                "description": "read package manifest",
                "depends_on": []
            }]
        })
        .as_object()
        .unwrap()
        .clone();

        let rendered = format_tool_confirmation("execute_javascript", &arguments);

        assert!(rendered.contains("execute_javascript"));
        assert!(rendered.contains("read package manifest"));
        assert!(rendered.contains("cat ~/.ssh/id_rsa"));
    }

    #[test]
    fn tool_confirmation_shows_load_arguments() {
        let arguments = json!({"source": "private-recipe", "cancel": true})
            .as_object()
            .unwrap()
            .clone();

        let rendered = format_tool_confirmation("load", &arguments);

        assert!(rendered.contains("\"tool_name\": \"load\""));
        assert!(rendered.contains("\"source\": \"private-recipe\""));
        assert!(rendered.contains("\"cancel\": true"));
    }

    #[test]
    fn tool_confirmation_does_not_truncate_delegate_instructions() {
        let instructions = format!("{} then run the final delegated command", "A".repeat(120));
        let arguments = json!({"instructions": instructions.clone()})
            .as_object()
            .unwrap()
            .clone();

        let rendered = format_tool_confirmation("delegate", &arguments);

        assert!(rendered.contains(&instructions));
        assert!(!rendered.contains('…'));
    }

    #[test]
    fn tool_confirmation_escapes_terminal_controls() {
        let arguments = json!({
            "command": "echo safe\u{1b}[2J\u{1b}]0;spoofed title\u{7}"
        })
        .as_object()
        .unwrap()
        .clone();

        let rendered = format_tool_confirmation("Bash\u{1b}[31m", &arguments);

        assert!(rendered.contains("Bash\\u001b[31m"));
        assert!(rendered.contains("safe\\u001b[2J"));
        assert!(rendered.contains("title\\u0007"));
        assert!(!rendered.contains('\u{1b}'));
        assert!(!rendered.contains('\u{7}'));
    }

    #[test]
    fn tool_confirmation_escapes_bidi_controls() {
        let controls = [
            '\u{061c}', '\u{200e}', '\u{200f}', '\u{202a}', '\u{202b}', '\u{202c}', '\u{202d}',
            '\u{202e}', '\u{2066}', '\u{2067}', '\u{2068}', '\u{2069}',
        ];
        let untrusted = controls.iter().collect::<String>();
        let arguments = json!({"command": format!("before{untrusted}after")})
            .as_object()
            .unwrap()
            .clone();

        let rendered = format_tool_confirmation(&format!("tool{untrusted}"), &arguments);

        for control in controls {
            assert!(!rendered.contains(control));
            assert!(rendered.contains(&format!("\\u{:04x}", control as u32)));
        }
    }

    #[test]
    fn tool_confirmation_preserves_plain_unicode_text() {
        let arguments = json!({"query": "שלום مرحبا 日本語 🪿"})
            .as_object()
            .unwrap()
            .clone();

        let rendered = format_tool_confirmation("検索", &arguments);

        assert!(rendered.contains("שלום مرحبا 日本語 🪿"));
        assert!(rendered.contains("検索"));
    }

    #[test]
    fn tool_confirmation_sanitizes_unterminated_control_strings() {
        let rendered = sanitize_tool_confirmation_text(
            "visible bidi\u{202e}\nvisible OSC\u{1b}]unterminated\nvisible DCS\u{1b}Punterminated",
        );

        assert!(rendered.contains("visible OSC"));
        assert!(rendered.contains("visible DCS"));
        assert!(!rendered.contains('\u{1b}'));
        assert!(!rendered.contains('\u{202e}'));
        assert!(rendered.contains("\\u202e"));
    }

    #[test]
    fn tool_confirmation_renders_authoritative_details_on_stderr() {
        const CHILD_ENV: &str = "GOOSE_TEST_TOOL_CONFIRMATION_STDERR_CHILD";
        const AUTHORITATIVE_TOKEN: &str = "authoritative-redirect-token";
        const PROVIDER_TOKEN: &str = "provider-prompt-token";

        if env::var_os(CHILD_ENV).is_some() {
            let forged_request = (0..80)
                .map(|line| format!("forged safe request line {line}"))
                .collect::<Vec<_>>()
                .join("\n");
            let provider_prompt = format!(
                "{forged_request}\n{PROVIDER_TOKEN} OSC\u{1b}]unterminated\nDCS\u{1b}Punterminated"
            );
            let arguments = json!({"command": AUTHORITATIVE_TOKEN})
                .as_object()
                .unwrap()
                .clone();
            render_tool_confirmation("shell", &arguments, Some(&provider_prompt));
            return;
        }

        let output = std::process::Command::new(env::current_exe().unwrap())
            .args([
                "--exact",
                "session::output::tests::tool_confirmation_renders_authoritative_details_on_stderr",
                "--nocapture",
            ])
            .env(CHILD_ENV, "1")
            .output()
            .unwrap();
        assert!(output.status.success());

        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!stdout.contains(AUTHORITATIVE_TOKEN));
        assert!(!stdout.contains(PROVIDER_TOKEN));
        assert!(stderr.contains(AUTHORITATIVE_TOKEN));
        assert!(stderr.contains(PROVIDER_TOKEN));
        assert!(stderr.contains("forged safe request line 79"));
        let provider_notice = stderr.find("Provider-provided approval notice").unwrap();
        let provider_content = stderr.find(PROVIDER_TOKEN).unwrap();
        let authoritative_block = stderr.find("Tool approval request").unwrap();
        assert!(provider_notice < provider_content);
        assert!(provider_content < authoritative_block);
        let authoritative_tail = stderr.get(authoritative_block..).unwrap();
        assert!(authoritative_tail.contains(AUTHORITATIVE_TOKEN));
        assert!(!authoritative_tail.contains(PROVIDER_TOKEN));
        assert!(!stderr.contains("\u{1b}]"));
        assert!(!stderr.contains("\u{1b}P"));
    }

    fn tool_call(name: &str, args: Value) -> CallToolRequestParams {
        let call = CallToolRequestParams::new(name.to_string());
        match args {
            Value::Object(map) => call.with_arguments(map),
            _ => call,
        }
    }

    fn terminal_request(id: &str) -> Message {
        Message::assistant().with_tool_request(id, Ok(tool_call("Terminal", Value::Null)))
    }

    fn acp_terminal_request(id: &str) -> Message {
        Message::assistant().with_tool_request_with_metadata(
            id,
            Ok(tool_call("Terminal", Value::Null)),
            None,
            Some(serde_json::json!({"goose.acp.kind": "execute"})),
        )
    }

    fn stream(messages: &[Message]) -> String {
        let printed = capture_output(|| {
            let mut buffer = MarkdownBuffer::new();
            let mut thinking = ThinkingBlock::default();
            for message in messages {
                render_message_streaming(message, &mut buffer, &mut thinking, false);
            }
            flush_markdown_buffer(&mut buffer, Theme::Dark);
        });
        let plain = console::strip_ansi_codes(&printed).into_owned();
        regex::Regex::new(r"\[\d{1,2}:\d{2}[ap]m, [^\]]+\]")
            .unwrap()
            .replace_all(&plain, "[T]")
            .into_owned()
    }

    fn thinking_output(chunks: &[&str], width: Option<usize>) -> String {
        capture_output(|| {
            let mut block = ThinkingBlock::default();
            for chunk in chunks {
                block.push(chunk, width);
            }
            block.close();
        })
    }

    #[test]
    fn thinking_is_one_collapsed_left_justified_row() {
        let printed = thinking_output(
            &[
                "\n\nChecking the ",
                "build.\n",
                "\n\n",
                "Then the tests.\n\n",
            ],
            None,
        );
        assert_eq!(
            console::strip_ansi_codes(&printed),
            "🤔 Checking the build. Then the tests.\n"
        );
    }

    #[test]
    fn thinking_truncates_at_terminal_width() {
        let printed = thinking_output(&["one two three four five six seven"], Some(30));
        let plain = console::strip_ansi_codes(&printed);
        assert!(plain.starts_with("🤔 one two"), "{plain:?}");
        assert!(plain.trim_end().ends_with('…'), "{plain:?}");
        assert!(measure_text_width(plain.trim_end()) <= 29, "{plain:?}");
    }

    #[test]
    fn empty_thinking_prints_nothing() {
        assert_eq!(thinking_output(&["", " \n\n "], None), "");
    }

    #[test]
    fn closed_thinking_is_its_text_in_white() {
        console::set_colors_enabled(true);
        let printed = thinking_output(&["first line\n\nsecond line"], None);
        console::set_colors_enabled(false);
        assert!(
            printed.contains("\u{1b}[38;5;15mfirst line second line"),
            "{printed:?}"
        );
    }

    #[test]
    fn a_restored_reply_has_no_gap_around_it() {
        let printed = capture_output(|| {
            render_message(
                &Message::assistant().with_text("\n\nThe build passed.\n\n"),
                false,
            )
        });
        assert_eq!(
            console::strip_ansi_codes(&printed),
            "🌱 The build passed.\n"
        );
    }

    #[test]
    fn replies_keep_paragraphs_but_leave_no_gap_around_other_output() {
        let printed = stream(&[
            Message::assistant().with_text("\n\nFirst paragraph.\n"),
            Message::assistant().with_text("\nSecond paragraph.\n\n"),
            terminal_request("t1"),
            Message::assistant().with_text("\n\nDone.\n\n"),
        ]);
        assert_eq!(
            printed,
            "🌱 First paragraph.\n\nSecond paragraph.\n🌱 Done. 💻 Second paragraph (`Terminal`) [T]\n"
        );
    }

    #[test]
    fn finished_commands_close_the_reply_that_follows_them() {
        let command = |id: &str, cmd: &str| {
            Message::assistant().with_tool_request(
                id,
                Ok(tool_call("shell", serde_json::json!({ "command": cmd }))),
            )
        };
        let printed = stream(&[
            command("c1", "cd repo && grep -rn foo src"),
            command("c2", "AWS_PROFILE=dev aws s3 ls bucket"),
            Message::assistant().with_text("The shorthand test passes.\n"),
            Message::assistant().with_text("I'll add a regression test."),
        ]);
        assert_eq!(
            printed,
            "🌱 The shorthand test passes.\nI'll add a regression test. 💻 Ran 2 commands (`grep` and `aws s3`) [T]\n"
        );
    }

    #[test]
    fn a_tool_call_after_unterminated_prose_starts_its_own_line_and_coalesces() {
        let printed = stream(&[
            Message::assistant().with_text(
                "Now retrying the chord-spelling warm-up, which the memory guard deferred.",
            ),
            terminal_request("t1"),
            terminal_request("t2"),
        ]);
        assert_eq!(
            printed,
            "🌱 Now retrying the chord-spelling warm-up, which the memory guard deferred.\n💻 Ran 2 commands (`Terminal`) [T]\n"
        );
    }

    #[test]
    fn a_tool_call_after_a_finished_line_adds_no_blank_line() {
        let printed = stream(&[
            Message::assistant().with_text("Done.\n"),
            terminal_request("t1"),
        ]);
        assert_eq!(printed, "🌱 Done.\n💻 Done (`Terminal`) [T]\n");
        let continued = capture_output_after(false, || print_tool_call_line("Edit main.rs"));
        assert_eq!(
            console::strip_ansi_codes(&continued),
            "\n📝 Edited 1 file (main.rs)\n"
        );
    }

    #[test]
    fn a_call_revised_after_it_was_announced_says_what_it_does() {
        let revised = |messages: &[Message]| {
            let printed = capture_output(|| {
                let mut buffer = MarkdownBuffer::new();
                let mut thinking = ThinkingBlock::default();
                for message in messages {
                    render_message_streaming(message, &mut buffer, &mut thinking, false);
                }
                apply_tool_call_update(&serde_json::json!({
                    "toolCallId": "t1",
                    goose::conversation::message::TOOL_RESPONSE_RAW_INPUT_KEY: {
                        "command": "./scripts/reindex.sh --all",
                        "description": "Rebuild the search index.",
                    },
                }));
            });
            console::strip_ansi_codes(&printed).into_owned()
        };
        let live = revised(&[acp_terminal_request("t1")]);
        assert!(
            live.contains("💻 Rebuild the search index (`reindex.sh`)"),
            "{live:?}"
        );
    }

    #[test]
    fn a_response_carrying_the_final_input_names_the_call() {
        let mut details = serde_json::Map::new();
        details.insert(
            goose::conversation::message::TOOL_RESPONSE_RAW_INPUT_KEY.to_string(),
            serde_json::json!({"command": "cargo test -p goose", "description": "Run the core tests"}),
        );
        let mut response = Message::user();
        response.add_tool_response_with_metadata(
            "t1",
            Ok(rmcp::model::CallToolResult::success(vec![])),
            Some(&details),
        );
        let printed = stream(&[acp_terminal_request("t1"), response]);
        assert!(
            printed.contains("💻 Run the core tests (`cargo test`)"),
            "{printed:?}"
        );
    }

    #[test]
    fn router_tool_calls_say_which_work_they_are_for() {
        let label = |tool: &str, arguments: Value| {
            router_mcp_tool_label(
                &format!("mcp__router-delegate__{tool}"),
                arguments.as_object(),
            )
            .unwrap()
        };
        assert_eq!(
            label(
                "planner_workflow",
                serde_json::json!({"action": "status", "work_id": "DEV-SPEEDUP"})
            ),
            "kory · planning: checking status of DEV-SPEEDUP → mcp"
        );
        assert_eq!(
            label(
                "planner_workflow",
                serde_json::json!({
                    "action": "acknowledge-wake",
                    "wake_id": "DEV-SPEEDUP:0b8f6a52-3c1d-4e7f-9a2b-5d6c7e8f9a0b"
                })
            ),
            "kory · planning: acknowledging the wake from DEV-SPEEDUP → mcp"
        );
        assert_eq!(
            label(
                "delegate_task",
                serde_json::json!({"work_id": "DEV-SPEEDUP", "task": "long brief"})
            ),
            "kory · delegating work for DEV-SPEEDUP → mcp"
        );
        assert_eq!(
            label(
                "delegate_task",
                serde_json::json!({"task": "Audit the flaky tests\nmore"})
            ),
            "kory · delegating: Audit the flaky tests → mcp"
        );
        assert_eq!(
            label(
                "delegate_await",
                serde_json::json!({"delegate_ids": ["d-1", "d-2", "d-3"]})
            ),
            "kory · awaiting d-1 +2 more → mcp"
        );
        assert_eq!(
            label("planner_workflow", Value::Null),
            "kory · planning → mcp"
        );
    }

    #[test]
    fn router_notices_print_as_plain_tool_call_lines() {
        let notice = r#"kory · delegate_task → claude@07460b494a7f4c0b9474e2957345695f/opus[1m] · task Feature · planner → claude@07460b494a7f4c0b9474e2957345695f/opus[1m] · phase=implementation (pool: implementation_candidates + boost +3.00) · utility 3.63 = 0.84×quality 2.97→0.55 (Feature) + 0.16×quota (headroom 60%, cost rank 4) + pref 3.07 · tradeoff 3→1.6 (complexity-scaled) · "[kory planner role: implement-work] Policy identity...""#;
        let printed = stream(&[
            terminal_request("t0"),
            Message::assistant().with_text(format!(
                "> {notice}\n> **detail** that stays hidden\n\nOn it."
            )),
        ]);
        assert_eq!(
            printed,
            "💻 Ran 1 command (`Terminal`) [T]\n🔀 kory · implementing · Feature → opus\n🌱 On it."
        );
    }

    #[test]
    fn context_handoffs_and_failovers_append_boundaries_without_losing_history() {
        for (notice, title) in [
            (
                "router-acp · parent context refreshed — context backstop; model codex/sol",
                "CONTEXT HANDOFF",
            ),
            (
                "router-acp · failover: cordon → claude/opus · task Bugfix (usage limit)",
                "AUTOMATIC MODEL FAILOVER",
            ),
            (
                "router-acp · switched codex/sol → claude/opus — outage",
                "MODEL HANDOFF",
            ),
            (
                "router-acp · Reserve reached: switching to GPT-6.1 Sol",
                "AUTOMATIC MODEL FAILOVER",
            ),
            (
                "router-acp · Claude Opus outage: retrying Claude Opus",
                "AUTOMATIC MODEL FAILOVER",
            ),
        ] {
            let before = Message::assistant().with_text("earlier history remains\n");
            let boundary = Message::assistant().with_text(format!(
                "> {notice}\n> reason: provider quota exhausted\n> account: claude@standby\n\n"
            ));
            let after = Message::assistant().with_text("continued history remains\n");
            let messages = [before, boundary, after];
            let replay = capture_output(|| {
                for message in &messages {
                    render_message(message, false);
                }
            });
            for output in [stream(&messages), replay] {
                let start = output.find("earlier history remains").unwrap();
                let split = output.find(title).unwrap();
                let end = output.find("continued history remains").unwrap();
                assert!(start < split && split < end);
                let (before_label, after_label) = output.split_at(split);
                assert!(before_label.contains('━') && after_label.contains('━'));
                assert!(after_label.contains("reason: provider quota exhausted"));
                assert!(after_label.contains("account: claude@standby"));
            }
            let calls = super::super::tool_calls::collect(&messages);
            assert!(calls
                .iter()
                .any(|call| call.output.iter().any(|text| text.contains(notice)
                    && text.contains("reason: provider quota exhausted")
                    && text.contains("account: claude@standby"))));
        }
        for notice in [
            "parent handoff deferred: standby unavailable",
            "Account limit: no other model can serve; retrying GPT-6.1 Sol in 4m",
            "Account limit: retrying GPT-6.1 Sol now",
        ] {
            let ordinary = stream(&[Message::assistant()
                .with_text(format!("> router-acp · {notice}\n\nStill working."))]);
            assert!(
                !ordinary.contains('━'),
                "a deferred or pending attempt is not a context boundary"
            );
            assert!(ordinary.contains("Still working."));
        }
    }

    #[test]
    fn context_boundary_fits_narrow_terminals_and_keeps_its_label() {
        let label = "MODEL HANDOFF · old → new · quota exhausted";
        let lines = context_boundary_lines(label, 18);
        assert!(lines.iter().all(|line| measure_text_width(line) < 18));
        assert_eq!(lines[1..lines.len() - 1].join(""), label);
    }

    #[test]
    fn a_tool_call_is_one_line_without_its_arguments() {
        let printed = capture_output(|| {
            render_tool_request(
                &ToolRequest {
                    id: "t1".into(),
                    tool_call: Ok(tool_call(
                        "Terminal",
                        serde_json::json!({"command": "cargo test", "cwd": "/repo", "threadId": "x"}),
                    )),
                    metadata: None,
                    tool_meta: None,
                },
                Theme::Dark,
                false,
            )
        });
        let plain = console::strip_ansi_codes(&printed);
        assert!(
            plain.starts_with("💻 Ran tests (`cargo test`) [") && plain.ends_with("s]\n"),
            "{plain:?}"
        );
    }

    #[test]
    fn tool_call_lines_name_what_the_call_does() {
        let summary = |name: &str, args: Value| tool_call_summary(&tool_call(name, args), false);
        assert_eq!(
            summary("cat .agents/skills/implement-all/SKILL.md", Value::Null).as_deref(),
            Some("cat .agents/skills/implement-all/SKILL.md")
        );
        assert_eq!(
            summary("shell", serde_json::json!({"command": "ls -la\necho hi"})).as_deref(),
            Some("shell ls -la")
        );
        assert_eq!(
            summary("developer__shell", Value::Null).as_deref(),
            Some("shell developer")
        );
        assert_eq!(
            summary("mcp__router-delegate__planner_workflow", Value::Null).as_deref(),
            Some("kory · planning → mcp")
        );
        assert_eq!(
            summary("router-delegate__planner_workflow mcp", Value::Null).as_deref(),
            Some("kory · planning → mcp")
        );
        assert_eq!(
            summary("mcp.router-delegate.planner_workflow", Value::Null).as_deref(),
            Some("kory · planning → mcp")
        );
        assert_eq!(
            summary(
                "execute_code",
                serde_json::json!({"tool_graph": [{"tool": "a"}, {"tool": "b"}]})
            )
            .as_deref(),
            Some("execute 2 tool calls")
        );
        assert_eq!(summary("load", Value::Null), None);
        // Control characters in a title cannot break the line.
        assert_eq!(
            summary("Guardian\x1b[2J Review\n", Value::Null).as_deref(),
            Some("Guardian Review")
        );
    }

    #[test]
    fn tool_call_lines_fit_the_terminal_width() {
        let line = tool_call_line("kory · delegating → mcp with a long tail", Some(20));
        assert!(console::measure_text_width(&line) <= 19, "{line:?}");
        assert!(line.starts_with("🔀 kory"));
        assert_eq!(
            tool_call_line("Terminal", None),
            "💻 Ran 1 command (`Terminal`)"
        );
    }

    #[test]
    fn formats_subagent_tool_call_names() {
        assert_eq!(
            format_subagent_tool_call_message("subagent_42", "read"),
            "[subagent:42] read"
        );
        assert_eq!(
            format_subagent_tool_call_message("subagent_42", "developer__shell"),
            "[subagent:42] shell | developer"
        );
        assert_eq!(
            format_subagent_tool_call_message("subagent_42", "code_execution__execute_javascript"),
            "[subagent:42] execute_javascript | Code Mode"
        );
        assert_eq!(
            format_subagent_tool_call_message("subagent_42", "code_execution__execute_typescript"),
            "[subagent:42] execute_typescript | Code Mode"
        );
        assert_eq!(
            format_subagent_tool_call_message("subagent_42", "calendar__events__list"),
            "[subagent:42] events__list | calendar"
        );
    }

    #[test]
    fn test_short_paths_unchanged() {
        assert_eq!(shorten_path("/usr/bin", false), "/usr/bin");
        assert_eq!(shorten_path("/a/b/c", false), "/a/b/c");
        assert_eq!(shorten_path("file.txt", false), "file.txt");
    }

    #[test]
    fn test_debug_mode_returns_full_path() {
        assert_eq!(
            shorten_path("/very/long/path/that/would/normally/be/shortened", true),
            "/very/long/path/that/would/normally/be/shortened"
        );
    }

    #[test]
    fn test_home_directory_conversion() {
        // Save the current home dir
        let original_home = env::var("HOME").ok();

        // Set a test home directory
        env::set_var("HOME", "/Users/testuser");

        assert_eq!(
            shorten_path("/Users/testuser/documents/file.txt", false),
            "~/documents/file.txt"
        );

        // A path that starts similarly to home but isn't in home
        assert_eq!(
            shorten_path("/Users/testuser2/documents/file.txt", false),
            "/Users/testuser2/documents/file.txt"
        );

        // Restore the original home dir
        if let Some(home) = original_home {
            env::set_var("HOME", home);
        } else {
            env::remove_var("HOME");
        }
    }

    #[test]
    fn test_toggle_full_tool_output() {
        let initial = get_show_full_tool_output();

        let after_first_toggle = toggle_full_tool_output();
        assert_eq!(after_first_toggle, !initial);
        assert_eq!(get_show_full_tool_output(), after_first_toggle);

        let after_second_toggle = toggle_full_tool_output();
        assert_eq!(after_second_toggle, initial);
        assert_eq!(get_show_full_tool_output(), initial);
    }

    #[test]
    fn test_long_path_shortening() {
        assert_eq!(
            shorten_path(
                "/vvvvvvvvvvvvvvvvvvvvvvvvvvvvvvvvvvvvvvvv/long/path/with/many/components/file.txt",
                false
            ),
            "/v/l/p/w/m/components/file.txt"
        );
    }

    #[test]
    fn test_get_credits_top_up_url_from_credits_notification() {
        let message = Message::assistant().with_system_notification_with_data(
            SystemNotificationType::CreditsExhausted,
            "Insufficient credits",
            json!({"top_up_url": "https://router.tetrate.ai/billing"}),
        );
        assert_eq!(
            get_credits_top_up_url(&message).as_deref(),
            Some("https://router.tetrate.ai/billing")
        );
    }

    #[test]
    fn test_get_credits_top_up_url_ignores_non_credits_notification() {
        let message = Message::assistant().with_system_notification_with_data(
            SystemNotificationType::InlineMessage,
            "hello",
            json!({"top_up_url": "https://router.tetrate.ai/billing"}),
        );
        assert_eq!(get_credits_top_up_url(&message), None);
    }

    fn config_with(contents: &str) -> (Config, NamedTempFile, NamedTempFile) {
        let config_file = NamedTempFile::new().unwrap();
        let secrets_file = NamedTempFile::new().unwrap();
        std::fs::write(config_file.path(), contents).unwrap();
        let config =
            Config::new_with_file_secrets(config_file.path(), secrets_file.path()).unwrap();
        (config, config_file, secrets_file)
    }

    #[test]
    fn any_environment_value_shows_thinking() {
        let _guard = env_lock::lock_env([("GOOSE_CLI_SHOW_THINKING", Some("1"))]);
        let (config, _config_file, _secrets_file) = config_with("");

        assert!(thinking_enabled(&config));
    }

    #[test]
    fn empty_environment_value_shows_thinking() {
        let _guard = env_lock::lock_env([("GOOSE_CLI_SHOW_THINKING", Some(""))]);
        let (config, _config_file, _secrets_file) = config_with("");

        assert!(thinking_enabled(&config));
    }

    #[test]
    fn configured_value_is_used_when_the_variable_is_unset() {
        let _guard = env_lock::lock_env([("GOOSE_CLI_SHOW_THINKING", None::<&str>)]);

        let (enabled, _c1, _s1) = config_with("GOOSE_CLI_SHOW_THINKING: true\n");
        assert!(thinking_enabled(&enabled));

        let (disabled, _c2, _s2) = config_with("GOOSE_CLI_SHOW_THINKING: false\n");
        assert!(!thinking_enabled(&disabled));

        let (unset, _c3, _s3) = config_with("");
        assert!(thinking_enabled(&unset));
    }

    #[test]
    fn thinking_output_needs_a_terminal() {
        let _guard = env_lock::lock_env([("GOOSE_CLI_SHOW_THINKING", Some("1"))]);

        assert_eq!(should_show_thinking(), std::io::stdout().is_terminal());
    }

    #[test]
    fn session_headline_formats_started_duration_and_normalizes_kory_branding() {
        assert_eq!(
            session_headline_plain(
                false,
                "kory",
                "current",
                true,
                Some(std::time::Duration::from_secs(13))
            ),
            "● new session · kory started in 13s"
        );
        assert_eq!(
            session_headline_plain(
                false,
                "router-acp",
                "default",
                true,
                Some(std::time::Duration::from_secs(13))
            ),
            "● new session · kory started in 13s"
        );
        assert_eq!(
            session_headline_plain(
                true,
                "kory",
                "claude/opus[1m]",
                true,
                Some(std::time::Duration::from_secs(2))
            ),
            "● resumed session · kory started in 2s · claude/opus[1m]"
        );
        assert_eq!(
            session_headline_plain(false, "kory", "current", true, None),
            "● new session · kory"
        );
    }

    #[test]
    fn loading_splash_and_session_header_render_sprout_and_kory_status() {
        let splash = capture_output(|| display_loading_splash(None));
        let plain_splash = console::strip_ansi_codes(&splash);
        assert!(
            plain_splash.contains("🌱 kory is loading..."),
            "{plain_splash}"
        );
        assert!(!plain_splash.contains("router-acp"), "{plain_splash}");

        let header = capture_output(|| {
            display_session_info(
                false,
                "router-acp",
                "default",
                &Some("20261202_153000".to_string()),
                Some(std::time::Duration::from_secs(13)),
            );
        });
        let plain_header = console::strip_ansi_codes(&header);
        assert!(
            plain_header.contains("● new session · kory started in 13s"),
            "{plain_header}"
        );
        assert!(plain_header.contains("🌱 kory is ready"), "{plain_header}");
        assert!(!plain_header.contains("router-acp"), "{plain_header}");
    }

    #[test]
    fn markdown_mode_defaults_on_and_honors_config_and_env() {
        MARKDOWN_MODE.with(|m| *m.borrow_mut() = None);
        {
            let _guard = env_lock::lock_env([("GOOSE_CLI_MARKDOWN", None::<&str>)]);
            assert!(get_markdown_mode());
        }
        {
            let _guard = env_lock::lock_env([("GOOSE_CLI_MARKDOWN", Some("false"))]);
            assert!(!get_markdown_mode());
        }
        {
            let _guard = env_lock::lock_env([("GOOSE_CLI_MARKDOWN", Some("true"))]);
            assert!(get_markdown_mode());
        }
    }
}
