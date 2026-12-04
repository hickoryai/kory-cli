//! The session's task list (the model's own todo list), drawn by the relay on the right of
//! the transcript, the same way for the session and for a child shown in its place.

use console::style;
use goose::providers::base::{PlanTask, PlanTaskStatus};
use serde_json::Value;

use super::super::output::{kory_red, kory_yellow, sanitize_terminal_line};
use super::super::tool_calls::ToolCall;

/// The panel's lines: a heading, then one line per task. None once every task is done, unless
/// the turn that did them is still running.
pub fn panel_lines(tasks: &[PlanTask], turn_active: bool) -> Vec<String> {
    let done = tasks
        .iter()
        .filter(|t| t.status == PlanTaskStatus::Completed)
        .count();
    if tasks.is_empty() || (done == tasks.len() && !turn_active) {
        return Vec::new();
    }
    let mut lines = vec![style(format!("Tasks {done}/{}", tasks.len()))
        .bold()
        .to_string()];
    lines.extend(tasks.iter().map(task_line));
    lines
}

fn task_line(task: &PlanTask) -> String {
    let title = sanitize_terminal_line(task.title.lines().next().unwrap_or_default().trim());
    match task.status {
        PlanTaskStatus::Completed => style(format!("● {title}")).white().bright().to_string(),
        PlanTaskStatus::InProgress => kory_yellow(format!("◐ {title}")),
        PlanTaskStatus::Failed => kory_red(format!("✗ {title}")),
        PlanTaskStatus::Pending => style(format!("○ {title}")).dim().to_string(),
    }
}

/// A child's task list: what its latest todo tool call published.
pub fn latest_tasks(calls: &[ToolCall]) -> Vec<PlanTask> {
    calls
        .iter()
        .rev()
        .find_map(|call| {
            let input = Value::Object(call.arguments.clone()?);
            goose::acp::plan_tasks_from_tool_input(&call.name, &input)
                .or_else(|| goose::acp::plan_tasks_from_tool_input(&call.summary, &input))
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn task(title: &str, status: PlanTaskStatus) -> PlanTask {
        PlanTask {
            id: title.into(),
            title: title.into(),
            status,
            details: None,
        }
    }

    #[test]
    fn the_panel_lists_every_task_until_all_are_done() {
        let tasks = [
            task("Read the code", PlanTaskStatus::Completed),
            task("Fix it", PlanTaskStatus::InProgress),
            task("Install", PlanTaskStatus::Pending),
        ];
        let lines: Vec<String> = panel_lines(&tasks, false)
            .iter()
            .map(|l| console::strip_ansi_codes(l).into_owned())
            .collect();
        assert_eq!(
            lines,
            ["Tasks 1/3", "● Read the code", "◐ Fix it", "○ Install"]
        );
        let finished = [task("Read the code", PlanTaskStatus::Completed)];
        assert!(panel_lines(&finished, false).is_empty());
        assert_eq!(panel_lines(&finished, true).len(), 2);
    }

    #[test]
    fn a_childs_tasks_are_its_latest_todo_call() {
        let call = |name: &str, args: Value| ToolCall {
            id: name.into(),
            name: name.into(),
            summary: name.into(),
            kind: None,
            arguments: args.as_object().cloned(),
            output: Vec::new(),
            error: None,
            status: super::super::super::tool_calls::CallStatus::Done,
            notice: false,
            group_kind: None,
            children: Vec::new(),
            match_ids: Vec::new(),
        };
        let calls = [
            call(
                "TodoWrite",
                serde_json::json!({"todos": [{"content": "old", "status": "pending"}]}),
            ),
            call(
                "TodoWrite",
                serde_json::json!({"todos": [
                    {"content": "Read", "status": "completed"},
                    {"content": "Fix", "status": "in_progress"}
                ]}),
            ),
            call(
                "shell",
                serde_json::json!({"command": "ls", "steps": [{"step": "x"}]}),
            ),
        ];
        let tasks = latest_tasks(&calls);
        assert_eq!(
            tasks.iter().map(|t| t.title.as_str()).collect::<Vec<_>>(),
            ["Read", "Fix"]
        );
    }
}
