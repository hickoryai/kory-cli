//! No pane off unix: the session keeps its plain output and line editor.

use std::sync::Arc;

pub type Painter = Arc<dyn Fn(usize, usize) -> Vec<String> + Send + Sync>;

pub fn install(_painter: Painter) -> bool {
    false
}

pub fn begin() -> bool {
    false
}

pub fn remove_painter() {}

pub fn set_header(_header: Option<Painter>) {}

pub fn show_child(
    _source: &Arc<str>,
    _painter: Painter,
    _header: Option<Painter>,
    _tasks: Vec<String>,
) -> bool {
    false
}

pub fn set_tasks(_tasks: Vec<String>) {}

pub fn hide_child() {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    ToolCall(String),
}

pub fn take_activation() -> Option<Target> {
    None
}

pub fn tool_call_mark(_id: &str) -> String {
    String::new()
}

pub(crate) fn md_span_begin_osc(_raw: &str) -> String {
    String::new()
}

pub(crate) fn md_span_end_osc() -> String {
    String::new()
}

pub fn is_active() -> bool {
    false
}

pub fn clear_transcript() {}

pub fn repaint() {}

pub fn suspend() {}

pub fn resume() {}
