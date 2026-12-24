use anyhow::{Context, Result};

use crate::session::source_links;
use cliclack::{confirm, multiselect, select};
use etcetera::home_dir;
use goose::agents::provider_manager::provider_name_for;
use goose::providers::router_acp::is_kory_router;
use goose::session::{
    export_session_to_html, export_session_to_markdown, generate_diagnostics, DiagnosticsLevel,
    Session, SessionManager, SessionType,
};
use regex::Regex;
use std::collections::HashSet;
use std::fs;
use std::io::{self, Write};
use std::path::Path;
use std::path::PathBuf;

const TRUNCATED_DESC_LENGTH: usize = 60;

/// The sessions of a list whose rows may show Kory Source titles, looked up together. A session
/// that ran with a messaging grant may not, nor may one whose router session is unknown.
struct ReadableRows(HashSet<String>);

impl ReadableRows {
    async fn settle(
        session_manager: &SessionManager,
        sessions: &[Session],
        name: fn(&Session) -> String,
    ) -> Self {
        let mut readable = HashSet::new();
        let mut names = Vec::new();
        for session in sessions {
            let name = name(session);
            if source_links::names_items(&name) && may_show_titles(session_manager, session).await {
                readable.insert(session.id.clone());
                names.push(name);
            }
        }
        source_links::settle_all(names);
        Self(readable)
    }

    fn text(&self, session: &Session) -> String {
        source_links::row_text(&session.name, self.0.contains(&session.id))
    }

    fn label(&self, session: &Session, name: &str) -> String {
        source_links::row_label(name, TRUNCATED_DESC_LENGTH, self.0.contains(&session.id))
    }
}

async fn may_show_titles(session_manager: &SessionManager, session: &Session) -> bool {
    let Ok(ran_as) = session_manager.provider_sessions(&session.id).await else {
        return false;
    };
    let ids: Vec<String> = ran_as
        .into_iter()
        .filter(|(provider, _)| is_kory_router(provider))
        .map(|(_, id)| id)
        .collect();
    if ids.is_empty() && provider_name_for(session).map_or(true, |name| is_kory_router(&name)) {
        return false;
    }
    source_links::row_readable(&ids, &session.working_dir)
}

fn session_name(session: &Session) -> String {
    session.name.clone()
}

fn display_path_with_tilde(path: &Path) -> String {
    #[cfg(not(target_os = "windows"))]
    if let Ok(home) = home_dir() {
        if let Ok(stripped) = path.strip_prefix(&home) {
            return format!("~/{}", stripped.display());
        }
    }
    path.display().to_string()
}

async fn remove_sessions(session_manager: &SessionManager, sessions: Vec<Session>) -> Result<()> {
    let rows = ReadableRows::settle(session_manager, &sessions, session_name).await;
    println!("The following sessions will be removed:");
    for session in &sessions {
        println!(
            "- {} {} ({})",
            session.id,
            rows.text(session),
            display_path_with_tilde(&session.working_dir)
        );
    }

    let should_delete = confirm("Are you sure you want to delete these sessions?")
        .initial_value(false)
        .interact()?;

    if should_delete {
        for session in sessions {
            session_manager.delete_session(&session.id).await?;
            println!("Session `{}` removed.", session.id);
        }
    } else {
        println!("Skipping deletion of the sessions.");
    }

    Ok(())
}

async fn prompt_interactive_session_removal(
    session_manager: &SessionManager,
    sessions: &[Session],
) -> Result<Vec<Session>> {
    if sessions.is_empty() {
        println!("No sessions to delete.");
        return Ok(vec![]);
    }

    let mut selector = multiselect(
        "Select sessions to delete (use spacebar, Enter to confirm, Ctrl+C to cancel):",
    );

    let rows = ReadableRows::settle(session_manager, sessions, session_name).await;
    let display_map: std::collections::HashMap<String, Session> = sessions
        .iter()
        .map(|s| {
            let desc = if s.name.is_empty() {
                "(no name)"
            } else {
                &s.name
            };
            let truncated_desc = rows.label(s, desc);
            let display_text = format!(
                "{} - {} ({}) - {}",
                session_activity_at(s),
                truncated_desc,
                s.id,
                display_path_with_tilde(&s.working_dir)
            );
            (display_text, s.clone())
        })
        .collect();

    for display_text in display_map.keys() {
        selector = selector.item(display_text.clone(), display_text.clone(), "");
    }

    let selected_display_texts: Vec<String> = selector.interact()?;

    let selected_sessions: Vec<Session> = selected_display_texts
        .into_iter()
        .filter_map(|text| display_map.get(&text).cloned())
        .collect();

    Ok(selected_sessions)
}

pub async fn handle_session_remove(
    session_id: Option<String>,
    name: Option<String>,
    regex_string: Option<String>,
) -> Result<()> {
    let session_manager = SessionManager::instance();

    let matched_sessions: Vec<Session>;

    if let Some(id_val) = session_id {
        match session_manager.get_session(&id_val, false).await {
            Ok(session) => matched_sessions = vec![session],
            Err(_) => return Err(anyhow::anyhow!("Session ID '{}' not found.", id_val)),
        }
    } else if let Some(name_val) = name {
        let all_sessions = session_manager.list_all_sessions().await?;
        if let Some(session) = all_sessions.into_iter().find(|s| s.name == name_val) {
            matched_sessions = vec![session];
        } else {
            return Err(anyhow::anyhow!(
                "Session with name '{}' not found.",
                name_val
            ));
        }
    } else if let Some(regex_val) = regex_string {
        let session_regex = Regex::new(&regex_val)
            .with_context(|| format!("Invalid regex pattern '{}'", regex_val))?;

        let visible_sessions = session_manager.list_sessions().await?;
        matched_sessions = visible_sessions
            .into_iter()
            .filter(|session| session_regex.is_match(&session.id))
            .collect();

        if matched_sessions.is_empty() {
            println!("Regex string '{}' does not match any sessions", regex_val);
            return Ok(());
        }
    } else {
        let visible_sessions = session_manager.list_sessions().await?;
        if visible_sessions.is_empty() {
            return Err(anyhow::anyhow!("No sessions found."));
        }
        matched_sessions =
            prompt_interactive_session_removal(&session_manager, &visible_sessions).await?;
    }

    if matched_sessions.is_empty() {
        return Ok(());
    }

    remove_sessions(&session_manager, matched_sessions).await
}

pub async fn handle_session_rename(session_id: String, new_name: String) -> Result<()> {
    let new_name = new_name.trim();
    if new_name.is_empty() {
        anyhow::bail!("Session name cannot be empty");
    }

    let session_manager = SessionManager::instance();

    session_manager
        .update(&session_id)
        .user_provided_name(new_name)
        .apply()
        .await?;

    println!("Session `{}` renamed to '{}'.", session_id, new_name);
    Ok(())
}

fn write_line_or_broken_pipe_ok<W: Write>(out: &mut W, line: &str) -> Result<bool> {
    match writeln!(out, "{line}") {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Ok(false),
        Err(e) => Err(e.into()),
    }
}

fn session_activity_at(session: &Session) -> chrono::DateTime<chrono::Utc> {
    session.last_message_at.unwrap_or(session.updated_at)
}

fn session_list_limit_if_safe_to_push_down(
    ascending: bool,
    working_dir: Option<&Path>,
    limit: Option<usize>,
) -> Option<usize> {
    if !ascending && working_dir.is_none() {
        limit
    } else {
        None
    }
}

pub async fn handle_session_list(
    format: String,
    ascending: bool,
    working_dir: Option<PathBuf>,
    limit: Option<usize>,
) -> Result<()> {
    let session_manager = SessionManager::instance();
    let mut sessions = if let Some(limit) =
        session_list_limit_if_safe_to_push_down(ascending, working_dir.as_deref(), limit)
    {
        session_manager.list_sessions_with_limit(limit).await?
    } else {
        session_manager.list_sessions().await?
    };

    if let Some(ref pat) = working_dir {
        let pat_lower = pat.to_string_lossy().to_lowercase();
        sessions.retain(|s| {
            s.working_dir
                .to_string_lossy()
                .to_lowercase()
                .contains(&pat_lower)
        });
    }

    if ascending {
        sessions.sort_by_key(session_activity_at);
    } else {
        sessions.sort_by_key(|b| std::cmp::Reverse(session_activity_at(b)));
    }

    if let Some(n) = limit {
        sessions.truncate(n);
    }

    let rows = match format.as_str() {
        "json" => None,
        _ => Some(ReadableRows::settle(&session_manager, &sessions, session_name).await),
    };

    let stdout = io::stdout();
    let mut out = stdout.lock();

    match rows {
        None => {
            let payload = serde_json::to_string(&sessions)?;
            if !write_line_or_broken_pipe_ok(&mut out, &payload)? {
                return Ok(());
            }
        }
        Some(rows) => {
            if sessions.is_empty() {
                if !write_line_or_broken_pipe_ok(&mut out, "No sessions found")? {
                    return Ok(());
                }
                return Ok(());
            }

            if !write_line_or_broken_pipe_ok(&mut out, "Available sessions:")? {
                return Ok(());
            }

            for session in sessions {
                let output = format!(
                    "{} - {} - {} - {}",
                    session.id,
                    rows.text(&session),
                    session_activity_at(&session),
                    display_path_with_tilde(&session.working_dir)
                );
                if !write_line_or_broken_pipe_ok(&mut out, &output)? {
                    return Ok(());
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod session_list_tests {
    use super::*;

    #[test]
    fn pushes_down_only_safe_session_list_limits() {
        assert_eq!(
            session_list_limit_if_safe_to_push_down(false, None, Some(50)),
            Some(50)
        );
        assert_eq!(
            session_list_limit_if_safe_to_push_down(true, None, Some(50)),
            None
        );
        assert_eq!(
            session_list_limit_if_safe_to_push_down(false, Some(Path::new("/tmp")), Some(50)),
            None
        );
        assert_eq!(
            session_list_limit_if_safe_to_push_down(false, None, None),
            None
        );
    }
}

pub async fn handle_session_export(
    session_id: String,
    output_path: Option<PathBuf>,
    format: String,
) -> Result<()> {
    let session_manager = SessionManager::instance();
    let session = match session_manager.get_session(&session_id, true).await {
        Ok(session) => session,
        Err(e) => {
            return Err(anyhow::anyhow!(
                "Session '{}' not found or failed to read: {}",
                session_id,
                e
            ));
        }
    };

    let output = match format.as_str() {
        "json" => serde_json::to_string_pretty(&session)?,
        "yaml" => serde_yaml::to_string(&session)?,
        "markdown" => {
            let conversation = session
                .conversation
                .clone()
                .ok_or_else(|| anyhow::anyhow!("Session has no messages"))?;
            export_session_to_markdown(conversation.user_visible_messages(), &session.name)
        }
        "html" => export_session_to_html(&session)?,
        _ => return Err(anyhow::anyhow!("Unsupported format: {}", format)),
    };

    if let Some(output_path) = output_path {
        fs::write(&output_path, output).with_context(|| {
            format!("Failed to write to output file: {}", output_path.display())
        })?;
        println!("Session exported to {}", output_path.display());
    } else {
        println!("{}", output);
    }

    Ok(())
}

pub async fn handle_session_import(input: String) -> Result<()> {
    let json = fs::read_to_string(&input)
        .with_context(|| format!("Failed to read session import file: {input}"))?;

    let format = goose::session::import_formats::detect_format(&json);
    let label = match format {
        goose::session::import_formats::ImportFormat::Goose => "goose",
        goose::session::import_formats::ImportFormat::ClaudeCode => "Claude Code",
        goose::session::import_formats::ImportFormat::Codex => "Codex",
        goose::session::import_formats::ImportFormat::Pi => "Pi",
    };
    println!("Detected format: {}", label);

    let session_manager = SessionManager::instance();
    let session = session_manager
        .import_session(&json, Some(SessionType::User))
        .await?;

    println!("Session imported:");
    println!("{} - {}", session.id, session.name);

    Ok(())
}

#[cfg(unix)]
fn open_diagnostics_output(path: &Path) -> io::Result<fs::File> {
    use std::os::unix::fs::OpenOptionsExt;

    fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
}

#[cfg(windows)]
fn open_diagnostics_output(path: &Path) -> io::Result<fs::File> {
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    use winapi::um::winbase::FILE_FLAG_OPEN_REPARSE_POINT;
    use winapi::um::winnt::FILE_ATTRIBUTE_REPARSE_POINT;

    let file = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    if file.metadata()?.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "diagnostics output must be a regular file",
        ));
    }
    file.set_len(0)?;
    Ok(file)
}

#[cfg(not(any(unix, windows)))]
fn open_diagnostics_output(path: &Path) -> io::Result<fs::File> {
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
}

pub async fn handle_diagnostics(session_id: &str, output_path: Option<PathBuf>) -> Result<()> {
    println!(
        "Generating diagnostics report for session '{}'...",
        session_id
    );

    let session_manager = SessionManager::instance();
    let diagnostics_report =
        generate_diagnostics(&session_manager, session_id, DiagnosticsLevel::Full)
            .await
            .with_context(|| {
                format!(
                    "Failed to generate diagnostics report for session '{}'",
                    session_id
                )
            })?;
    let diagnostics_data = serde_json::to_vec_pretty(&diagnostics_report)
        .context("Failed to serialize diagnostics report")?;

    let output_file = if let Some(path) = output_path {
        path.clone()
    } else {
        PathBuf::from(format!("diagnostics_{}.json", session_id))
    };

    let mut file = open_diagnostics_output(&output_file).context(format!(
        "Failed to create output file: {}",
        output_file.display()
    ))?;

    file.write_all(&diagnostics_data)
        .context("Failed to write diagnostics data")?;

    println!("Diagnostics report saved to: {}", output_file.display());

    Ok(())
}

/// Prompt the user to interactively select a session
///
/// Shows a list of available sessions and lets the user select one
pub async fn prompt_interactive_session_selection(
    session_manager: &SessionManager,
) -> Result<String> {
    let sessions = session_manager.list_sessions().await?;

    if sessions.is_empty() {
        return Err(anyhow::anyhow!("No sessions found"));
    }

    // Build the selection prompt
    let mut selector = select("Select a session");

    // Map to display text
    let rows = ReadableRows::settle(session_manager, &sessions, session_name).await;
    let display_map: std::collections::HashMap<String, Session> = sessions
        .iter()
        .map(|s| {
            let desc = if s.name.is_empty() {
                "(no name)"
            } else {
                &s.name
            };
            let truncated_desc = rows.label(s, desc);

            let display_text = format!("{} - {} ({})", s.updated_at, truncated_desc, s.id);
            (display_text, s.clone())
        })
        .collect();

    // Add each session as an option
    for display_text in display_map.keys() {
        selector = selector.item(display_text.clone(), display_text.clone(), "");
    }

    // Add a cancel option
    let cancel_value = String::from("cancel");
    selector = selector.item(cancel_value, "Cancel", "");

    // Get user selection
    let selected_display_text: String = selector.interact()?;

    if selected_display_text == "cancel" {
        return Err(anyhow::anyhow!("No session selected"));
    }

    if let Some(session) = display_map.get(&selected_display_text) {
        Ok(session.id.clone())
    } else {
        Err(anyhow::anyhow!("Invalid selection"))
    }
}

pub fn same_working_dir(a: &Path, b: &Path) -> bool {
    a == b
        || a.canonicalize()
            .ok()
            .zip(b.canonicalize().ok())
            .is_some_and(|(ca, cb)| ca == cb)
}

pub async fn recent_sessions_in_dir(
    session_manager: &SessionManager,
    cwd: &Path,
) -> Result<Vec<Session>> {
    let mut sessions = session_manager
        .list_sessions_by_types(&[SessionType::User])
        .await?;
    sessions.retain(|s| same_working_dir(&s.working_dir, cwd));
    sessions.sort_by_key(|s| std::cmp::Reverse(session_activity_at(s)));
    Ok(sessions)
}

fn resume_session_name(session: &Session) -> String {
    if session.user_set_name && !session.name.trim().is_empty() {
        session.name.trim().to_string()
    } else if let Some(snippet) = session
        .last_message_snippet
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        snippet.split_whitespace().collect::<Vec<_>>().join(" ")
    } else if !session.name.trim().is_empty() {
        session.name.trim().to_string()
    } else {
        "CLI Session".to_string()
    }
}

fn format_resume_session_choice(session: &Session, rows: &ReadableRows) -> (String, String) {
    let label = rows.label(session, &resume_session_name(session));
    let ts = session_activity_at(session)
        .with_timezone(&chrono::Local)
        .format("%Y-%m-%d %H:%M");
    let msgs = format!(
        "{} msg{}",
        session.message_count,
        if session.message_count == 1 { "" } else { "s" }
    );
    let hint = format!("{ts} · {msgs} · {}", session.id);
    (label, hint)
}

pub async fn prompt_resume_session_in_dir(
    session_manager: &SessionManager,
    sessions: &[Session],
    cwd: &Path,
) -> Result<String> {
    const MAX_RECENT_SESSIONS: usize = 20;
    let sessions = &sessions[..sessions.len().min(MAX_RECENT_SESSIONS)];
    let rows = ReadableRows::settle(session_manager, sessions, resume_session_name).await;
    let items: Vec<(String, String, String)> = sessions
        .iter()
        .map(|s| {
            let (label, hint) = format_resume_session_choice(s, &rows);
            (s.id.clone(), label, hint)
        })
        .collect();

    let prompt = format!(
        "Select a recent session to resume in {}:",
        display_path_with_tilde(cwd)
    );
    let selected = select(prompt).items(&items).interact()?;
    Ok(selected)
}

#[cfg(test)]
mod diagnostics_output_tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn creates_new_output_file() {
        let temp_dir = TempDir::new().unwrap();
        let output = temp_dir.path().join("diagnostics.json");

        let mut file = open_diagnostics_output(&output).unwrap();
        file.write_all(b"diagnostics").unwrap();
        drop(file);

        assert_eq!(fs::read(&output).unwrap(), b"diagnostics");
    }

    #[test]
    fn truncates_existing_regular_output_file() {
        let temp_dir = TempDir::new().unwrap();
        let output = temp_dir.path().join("diagnostics.json");
        fs::write(&output, "old diagnostics").unwrap();

        let mut file = open_diagnostics_output(&output).unwrap();
        file.write_all(b"new").unwrap();
        drop(file);

        assert_eq!(fs::read(&output).unwrap(), b"new");
    }

    #[cfg(unix)]
    #[test]
    fn refuses_existing_symlink_output() {
        use std::os::unix::fs::symlink;

        let temp_dir = TempDir::new().unwrap();
        let target = temp_dir.path().join("target.json");
        let output = temp_dir.path().join("diagnostics.json");
        fs::write(&target, "preserve").unwrap();
        symlink(&target, &output).unwrap();

        assert!(open_diagnostics_output(&output).is_err());
        assert_eq!(fs::read_to_string(target).unwrap(), "preserve");
    }

    #[cfg(unix)]
    #[test]
    fn refuses_dangling_symlink_output() {
        use std::os::unix::fs::symlink;

        let temp_dir = TempDir::new().unwrap();
        let target = temp_dir.path().join("missing.json");
        let output = temp_dir.path().join("diagnostics.json");
        symlink(&target, &output).unwrap();

        assert!(open_diagnostics_output(&output).is_err());
        assert!(!target.exists());
    }

    #[cfg(windows)]
    #[test]
    fn refuses_existing_symlink_output() {
        use std::os::windows::fs::symlink_file;

        let temp_dir = TempDir::new().unwrap();
        let target = temp_dir.path().join("target.json");
        let output = temp_dir.path().join("diagnostics.json");
        fs::write(&target, "preserve").unwrap();
        if symlink_file(&target, &output).is_err() {
            return;
        }

        assert!(open_diagnostics_output(&output).is_err());
        assert_eq!(fs::read_to_string(target).unwrap(), "preserve");
    }

    #[tokio::test]
    async fn recent_sessions_in_dir_filters_by_directory_and_orders_newest_first() {
        let temp = TempDir::new().unwrap();
        let data_dir = temp.path().join("data");
        let dir_a = temp.path().join("project_a");
        let dir_b = temp.path().join("project_b");
        fs::create_dir_all(&dir_a).unwrap();
        fs::create_dir_all(&dir_b).unwrap();

        let manager = SessionManager::new(data_dir);
        let first = manager
            .create_session(
                dir_a.clone(),
                "First in A".to_string(),
                SessionType::User,
                goose::config::GooseMode::Auto,
            )
            .await
            .unwrap();
        let _other = manager
            .create_session(
                dir_b.clone(),
                "Only in B".to_string(),
                SessionType::User,
                goose::config::GooseMode::Auto,
            )
            .await
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(15)).await;
        let second = manager
            .create_session(
                dir_a.clone(),
                "Second in A".to_string(),
                SessionType::User,
                goose::config::GooseMode::Auto,
            )
            .await
            .unwrap();

        let found_a = recent_sessions_in_dir(&manager, &dir_a).await.unwrap();
        let ids: Vec<&str> = found_a.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(ids, vec![second.id.as_str(), first.id.as_str()]);

        let empty_dir = temp.path().join("empty_project");
        fs::create_dir_all(&empty_dir).unwrap();
        assert!(recent_sessions_in_dir(&manager, &empty_dir)
            .await
            .unwrap()
            .is_empty());
    }
}

#[cfg(test)]
mod session_title_tests {
    use super::*;
    use crate::session::source_links::testing::{
        assert_no_raw_id, with_calls, AGENT, GRANTED, PERSON,
    };
    use goose::config::GooseMode;
    use goose::conversation::message::{InferenceMetadata, Message};

    async fn stored(
        manager: &SessionManager,
        name: String,
        provider: &str,
        ran_as: &[&str],
    ) -> Session {
        let dir = PathBuf::from("/tmp/checkout");
        let id = manager
            .create_session(dir, name, SessionType::User, GooseMode::default())
            .await
            .unwrap()
            .id;
        manager
            .update(&id)
            .provider_name(provider)
            .apply()
            .await
            .unwrap();
        for router_session in ran_as {
            let mut reply = Message::assistant().with_text("done");
            reply.metadata.inference = Some(InferenceMetadata {
                provider: provider.into(),
                requested_model: "auto".into(),
                resolved_model: None,
                provider_session_id: Some((*router_session).into()),
            });
            manager.add_message(&id, &reply).await.unwrap();
        }
        manager.get_session(&id, false).await.unwrap()
    }

    #[test]
    fn a_list_looks_up_and_names_only_the_rows_that_hold_no_messaging_grant() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        with_calls(|asked| {
            runtime.block_on(async {
                let dir = tempfile::TempDir::new().unwrap();
                let manager = SessionManager::new(dir.path().to_path_buf());
                let name = |id: &str| format!("Follow {id}");
                let sessions = [
                    stored(&manager, name(PERSON), "kory", &["rtr-ordinary"]).await,
                    stored(&manager, name(AGENT), "kory", &[GRANTED]).await,
                    // The grant held for part of the session, or nothing says whether it did.
                    stored(&manager, name(AGENT), "kory", &[GRANTED, "rtr-later"]).await,
                    stored(&manager, name(AGENT), "kory", &[]).await,
                    stored(&manager, "Plain words".into(), "kory", &[GRANTED]).await,
                    stored(&manager, name(PERSON), "openai", &[]).await,
                    // A title the lookup of another row already read.
                    stored(&manager, name(PERSON), "kory", &[GRANTED]).await,
                ];
                let rows = ReadableRows::settle(&manager, &sessions, session_name).await;
                assert_eq!(asked(), [PERSON]);
                let titled = "Follow ⚖️ Keep the review (https://source.example/decisions/";
                for (row, session) in sessions.iter().enumerate() {
                    let resumed = format_resume_session_choice(session, &rows).0;
                    let shown = [
                        rows.text(session),
                        rows.label(session, &session.name),
                        resumed,
                    ];
                    for shown in shown {
                        assert_no_raw_id(&shown);
                        match row {
                            0 | 5 => assert!(shown.starts_with(titled), "{row}: {shown}"),
                            4 => assert_eq!(shown, "Plain words"),
                            _ => assert_eq!(shown, "Follow 🌿 Kory Source item", "{row}"),
                        }
                    }
                }
                assert_eq!(asked(), [PERSON], "drawing asks for nothing more");
            });
        });
    }
}
