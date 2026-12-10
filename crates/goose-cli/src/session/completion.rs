use goose::agents::execute_commands::list_commands;
use goose::config::{Config, GooseMode};
use rustyline::completion::{Completer, FilenameCompleter, Pair};
use rustyline::highlight::{CmdKind, Highlighter};
use rustyline::hint::Hinter;
use rustyline::validate::Validator;
use rustyline::{Context, Helper, Result};
use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use strum::VariantNames;

use super::{CompletionCache, HintStatus};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SlashEntry {
    pub command: String,
    pub description: String,
}

const BUILTIN_SLASH_COMMANDS: &[(&str, &str)] = &[
    ("/model", "Select account, model family, and version"),
    ("/effort", "Select reasoning effort for the active model"),
    ("/usage", "Show account usage, limits, and reset timers"),
    ("/login", "Manage provider accounts and drain priority"),
    ("/mcp", "Manage MCP server sign-ins"),
    ("/plan", "Enter the planning workflow"),
    (
        "/implement",
        "Run or resume a multi-agent implementation plan",
    ),
    ("/goal", "Keep working until an objective is met"),
    ("/grind", "Keep working until an objective is met"),
    ("/review", "Run a local pull request review"),
    ("/clear", "Clear context and return to the starting screen"),
    ("/new", "Start a fresh session"),
    ("/compact", "Compact conversation history"),
    ("/status", "Show session status and token usage"),
    ("/children", "Browse subagent sessions"),
    ("/shutdown", "Save an /implement run and exit cleanly"),
    ("/skills", "List available skills or load skills by name"),
    ("/prompts", "List extension prompts"),
    ("/prompt", "Run an extension prompt"),
    ("/mode", "Set approval mode"),
    ("/edit", "Compose a prompt in $VISUAL / $EDITOR"),
    ("/extension", "Add a stdio MCP extension"),
    ("/builtin", "Add built-in extensions"),
    ("/r", "Toggle full tool output display"),
    ("/t", "Cycle or select color theme"),
    ("/markdown", "Toggle rendered markdown display"),
    ("/help", "Show all Kory commands"),
    ("/?", "Show all Kory commands"),
    ("/exit", "Exit kory"),
    ("/quit", "Exit kory"),
];

pub const KORY_MODEL_SHORTHANDS: &[&str] = &[
    "auto", "opus", "sonnet", "haiku", "fable", "astra", "sol", "luna", "neon", "hydrogen",
    "helium", "mercury", "flash", "pro", "grok", "gemini", "kimi", "hard", "easy",
];

pub const KORY_EFFORT_LEVELS: &[&str] = &["auto", "low", "medium", "high", "xhigh", "max"];

type SkillCacheState = (Instant, PathBuf, Vec<(String, String)>);
static SKILL_CACHE: OnceLock<Mutex<Option<SkillCacheState>>> = OnceLock::new();

pub fn cached_installed_skills(cwd: Option<&Path>) -> Vec<(String, String)> {
    let dir = cwd
        .map(Path::to_path_buf)
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
    let lock = SKILL_CACHE.get_or_init(|| Mutex::new(None));
    {
        let guard = lock.lock().unwrap();
        if let Some((at, cached_dir, entries)) = guard.as_ref() {
            if cached_dir == &dir && at.elapsed() < Duration::from_secs(2) {
                return entries.clone();
            }
        }
    }
    let loaded: Vec<(String, String)> = goose::skills::list_installed_skills(Some(&dir))
        .into_iter()
        .map(|s| (s.name, s.description))
        .collect();
    *lock.lock().unwrap() = Some((Instant::now(), dir, loaded.clone()));
    loaded
}

pub fn slash_command_catalog(cwd: Option<&Path>) -> Vec<SlashEntry> {
    let mut entries: Vec<SlashEntry> = BUILTIN_SLASH_COMMANDS
        .iter()
        .map(|(cmd, desc)| SlashEntry {
            command: (*cmd).to_string(),
            description: (*desc).to_string(),
        })
        .collect();

    for cmd in list_commands() {
        let slash = format!("/{}", cmd.name);
        if !entries.iter().any(|e| e.command == slash) {
            entries.push(SlashEntry {
                command: slash,
                description: cmd.description.to_string(),
            });
        }
    }

    for (name, desc) in cached_installed_skills(cwd) {
        let slash = format!("/{name}");
        if !entries.iter().any(|e| e.command == slash) {
            entries.push(SlashEntry {
                command: slash,
                description: if desc.is_empty() {
                    "Skill".to_string()
                } else {
                    desc
                },
            });
        }
    }

    entries
}

/// Character span `(start, end)` of a recognized leading `/command`, `/skill`, `$skill`,
/// or `<model>:` shorthand so the input box can highlight it in Kory green.
pub fn recognized_highlight_span(chars: &[char]) -> Option<(usize, usize)> {
    let start = chars.iter().position(|c| !c.is_whitespace())?;
    let end = chars[start..]
        .iter()
        .position(|c| c.is_whitespace())
        .map_or(chars.len(), |off| start + off);
    if end <= start {
        return None;
    }
    let token: String = chars[start..end].iter().collect();
    if token.starts_with('/') {
        let catalog = slash_command_catalog(None);
        if catalog
            .iter()
            .any(|e| e.command.eq_ignore_ascii_case(&token))
        {
            return Some((start, end));
        }
        return None;
    }
    if let Some(skill_name) = token.strip_prefix('$') {
        if !skill_name.is_empty()
            && cached_installed_skills(None)
                .iter()
                .any(|(name, _)| name.eq_ignore_ascii_case(skill_name))
        {
            return Some((start, end));
        }
    }
    if let Some(prefix) = token.strip_suffix(':') {
        if !prefix.is_empty() {
            let fam = prefix
                .rsplit_once('/')
                .map_or(prefix, |(_, f)| f)
                .to_ascii_lowercase();
            if KORY_MODEL_SHORTHANDS.contains(&fam.as_str())
                || matches!(
                    prefix
                        .split('/')
                        .next()
                        .unwrap_or_default()
                        .to_ascii_lowercase()
                        .as_str(),
                    "claude" | "codex" | "grok" | "kimi" | "gemini"
                )
            {
                return Some((start, end));
            }
        }
    }
    None
}

/// Live autocomplete suggestions `(token, description)` for a partial `/` or `$` input line.
pub fn live_suggestions(input: &str, limit: usize) -> Vec<(String, String)> {
    if limit == 0 || input.contains('\n') {
        return Vec::new();
    }
    let trimmed_start = input.trim_start();
    if let Some(after) = trimmed_start.strip_prefix("/effort ") {
        let partial = after.trim().to_ascii_lowercase();
        if partial.contains(' ') {
            return Vec::new();
        }
        return KORY_EFFORT_LEVELS
            .iter()
            .filter(|lvl| lvl.starts_with(&partial) && **lvl != partial)
            .take(limit)
            .map(|lvl| {
                let desc = match *lvl {
                    "auto" => "Automatic reasoning effort",
                    "low" => "Fast, minimal reasoning budget",
                    "medium" => "Balanced reasoning effort",
                    "high" => "Deep reasoning effort",
                    "xhigh" => "Extra-high reasoning effort",
                    "max" => "Maximum reasoning effort",
                    _ => "Reasoning effort",
                };
                (format!("/effort {lvl}"), desc.to_string())
            })
            .collect();
    }
    if let Some(after) = trimmed_start.strip_prefix("/model ") {
        let partial = after.trim().to_ascii_lowercase();
        if partial.contains(' ') || partial.starts_with('-') {
            return Vec::new();
        }
        return KORY_MODEL_SHORTHANDS
            .iter()
            .filter(|m| m.starts_with(&partial) && **m != partial)
            .take(limit)
            .map(|m| {
                let desc = match *m {
                    "auto" => "Reset to automatic model routing",
                    "hard" => "Planner hard pool (astra / fable)",
                    "easy" => "Planner easy pool (opus / sol)",
                    _ => "Switch session to this model family",
                };
                (format!("/model {m}"), desc.to_string())
            })
            .collect();
    }
    if trimmed_start.starts_with('/') && !trimmed_start.contains(char::is_whitespace) {
        let lower = trimmed_start.to_ascii_lowercase();
        let catalog = slash_command_catalog(None);
        if catalog
            .iter()
            .any(|e| e.command.eq_ignore_ascii_case(&lower))
            && catalog
                .iter()
                .filter(|e| e.command.to_ascii_lowercase().starts_with(&lower))
                .count()
                == 1
        {
            return Vec::new();
        }
        return catalog
            .into_iter()
            .filter(|e| e.command.to_ascii_lowercase().starts_with(&lower))
            .take(limit)
            .map(|e| (e.command, e.description))
            .collect();
    }
    if let Some(skill_partial) = trimmed_start.strip_prefix('$') {
        if !skill_partial.contains(char::is_whitespace) {
            let lower = skill_partial.to_ascii_lowercase();
            return cached_installed_skills(None)
                .into_iter()
                .filter(|(name, _)| {
                    name.to_ascii_lowercase().starts_with(&lower)
                        && !name.eq_ignore_ascii_case(&lower)
                })
                .take(limit)
                .map(|(name, desc)| (format!("${name}"), desc))
                .collect();
        }
    }
    Vec::new()
}

/// Completer for goose CLI commands
pub struct GooseCompleter {
    pub completion_cache: Arc<std::sync::RwLock<CompletionCache>>,
    filename_completer: FilenameCompleter,
}

impl GooseCompleter {
    /// Create a new GooseCompleter with a reference to the Session's completion cache
    pub fn new(completion_cache: Arc<std::sync::RwLock<CompletionCache>>) -> Self {
        Self {
            completion_cache,
            filename_completer: FilenameCompleter::new(),
        }
    }

    /// Complete prompt names for the /prompt command
    fn complete_prompt_names(&self, line: &str) -> Result<(usize, Vec<Pair>)> {
        // Get the prefix of the prompt name being typed
        let prefix = line.get(8..).unwrap_or("");

        // Get available prompts from cache
        let cache = self.completion_cache.read().unwrap();

        // Create completion candidates that match the prefix
        let candidates: Vec<Pair> = cache
            .prompts
            .values()
            .flatten()
            .filter(|name| name.starts_with(prefix.trim()))
            .map(|name| Pair {
                display: name.clone(),
                replacement: name.clone(),
            })
            .collect();

        Ok((8, candidates))
    }

    /// Complete flags for the /prompt command
    fn complete_prompt_flags(&self, line: &str) -> Result<(usize, Vec<Pair>)> {
        // Get the last part of the line
        let parts: Vec<&str> = line.split_whitespace().collect();
        if let Some(last_part) = parts.last() {
            // If the last part starts with '-', it might be a partial flag
            if last_part.starts_with('-') {
                // Define available flags
                let flags = ["--info"];

                // Find flags that match the prefix
                let matching_flags: Vec<Pair> = flags
                    .iter()
                    .filter(|flag| flag.starts_with(last_part))
                    .map(|flag| Pair {
                        display: flag.to_string(),
                        replacement: flag.to_string(),
                    })
                    .collect();

                if !matching_flags.is_empty() {
                    // Return matches for the partial flag
                    // The position is the start of the last word
                    let pos = line.len() - last_part.len();
                    return Ok((pos, matching_flags));
                }
            }
        }

        // No flag completions available
        Ok((line.len(), vec![]))
    }

    /// Complete flags for the /mode command
    fn complete_mode_flags(&self, line: &str) -> Result<(usize, Vec<Pair>)> {
        let modes = GooseMode::VARIANTS;

        let parts: Vec<&str> = line.split_whitespace().collect();

        // If we're just after "/mode" with a space, show all options
        if line == "/mode " {
            return Ok((
                line.len(),
                modes
                    .iter()
                    .map(|mode| Pair {
                        display: mode.to_string(),
                        replacement: format!("{} ", mode),
                    })
                    .collect(),
            ));
        }

        // If we're typing a mode name, show the flags for that mode
        if parts.len() == 2 {
            let partial = parts[1].to_lowercase();
            return Ok((
                line.len() - partial.len(),
                modes
                    .iter()
                    .filter(|mode| mode.to_lowercase().starts_with(&partial.to_lowercase()))
                    .map(|mode| Pair {
                        display: mode.to_string(),
                        replacement: format!("{} ", mode),
                    })
                    .collect(),
            ));
        }

        // No completions available
        Ok((line.len(), vec![]))
    }

    /// Complete skill names for the /skills command
    fn complete_skill_names(&self, line: &str) -> Result<(usize, Vec<Pair>)> {
        use goose::skills::list_installed_skills;

        let cwd = std::env::current_dir().unwrap_or_default();
        let skills = list_installed_skills(Some(&cwd));
        let skill_names: Vec<String> = skills.iter().map(|s| s.name.clone()).collect();

        let last = line.rsplit_once(' ').map_or("", |(_, w)| w);
        let pos = line.len() - last.len();

        let partial = last.to_lowercase();
        let candidates: Vec<Pair> = skill_names
            .iter()
            .filter(|name| name.to_lowercase().starts_with(&partial))
            .map(|name| Pair {
                display: name.clone(),
                replacement: format!("{} ", name),
            })
            .collect();

        Ok((pos, candidates))
    }

    fn complete_model_names(&self, line: &str) -> Result<(usize, Vec<Pair>)> {
        let after_cmd = line.strip_prefix("/model").unwrap_or("").trim_start();

        if after_cmd == "--provider" || after_cmd.starts_with("--provider ") {
            let flag_rest = after_cmd.strip_prefix("--provider").unwrap_or("").trim();
            if after_cmd == "--provider" {
                return Ok((line.len(), vec![]));
            }

            let parts: Vec<&str> = flag_rest.split_whitespace().collect();
            let trailing_space = after_cmd.ends_with(' ');

            if parts.is_empty() || (parts.len() == 1 && !trailing_space) {
                let partial = if parts.is_empty() { "" } else { parts[0] };
                let cache = self.completion_cache.read().unwrap();
                let candidates: Vec<Pair> = cache
                    .provider_names
                    .iter()
                    .filter(|name| name.starts_with(partial))
                    .map(|name| Pair {
                        display: name.clone(),
                        replacement: format!("{} ", name),
                    })
                    .collect();
                let pos = line.len() - partial.len();
                return Ok((pos, candidates));
            }

            let provider_name = parts[0];
            let partial = if parts.len() > 1 && !trailing_space {
                parts[1]
            } else {
                ""
            };
            return self.models_completion_from_cache(provider_name, partial, line);
        }

        if after_cmd.starts_with("--") {
            let flag_partial = &after_cmd;
            if "--provider".starts_with(flag_partial) {
                return Ok((
                    line.len() - flag_partial.len(),
                    vec![Pair {
                        display: "--provider".to_string(),
                        replacement: "--provider ".to_string(),
                    }],
                ));
            }
            return Ok((line.len(), vec![]));
        }

        let current_provider = {
            let cache = self.completion_cache.read().unwrap();
            if cache.current_session_provider.is_empty() {
                Config::global().get_goose_provider().unwrap_or_default()
            } else {
                cache.current_session_provider.clone()
            }
        };
        let cache_has_custom_models = {
            let cache = self.completion_cache.read().unwrap();
            cache
                .provider_models
                .get(&current_provider)
                .is_some_and(|m| !m.is_empty() && m.as_slice() != ["current"])
        };
        if !cache_has_custom_models
            || goose::providers::router_acp::is_kory_router(&current_provider)
        {
            let partial = after_cmd.to_ascii_lowercase();
            if !partial.contains(' ') {
                let candidates: Vec<Pair> = KORY_MODEL_SHORTHANDS
                    .iter()
                    .filter(|name| name.starts_with(&partial))
                    .map(|name| Pair {
                        display: (*name).to_string(),
                        replacement: format!("{name} "),
                    })
                    .collect();
                let pos = line.len() - after_cmd.len();
                return Ok((pos, candidates));
            }
        }
        self.models_completion_from_cache(&current_provider, after_cmd, line)
    }

    fn complete_effort_levels(&self, line: &str) -> Result<(usize, Vec<Pair>)> {
        let after_cmd = line.strip_prefix("/effort").unwrap_or("").trim_start();
        if after_cmd.contains(' ') {
            return Ok((line.len(), vec![]));
        }
        let partial = after_cmd.to_ascii_lowercase();
        let candidates: Vec<Pair> = KORY_EFFORT_LEVELS
            .iter()
            .filter(|lvl| lvl.starts_with(&partial))
            .map(|lvl| Pair {
                display: (*lvl).to_string(),
                replacement: format!("{lvl} "),
            })
            .collect();
        let pos = line.len() - after_cmd.len();
        Ok((pos, candidates))
    }

    fn complete_dollar_skills(&self, line: &str) -> Result<(usize, Vec<Pair>)> {
        let last = line
            .rsplit_once(char::is_whitespace)
            .map_or(line, |(_, w)| w);
        let Some(partial) = last.strip_prefix('$') else {
            return Ok((line.len(), vec![]));
        };
        let lower = partial.to_ascii_lowercase();
        let pos = line.len() - last.len();
        let candidates: Vec<Pair> = cached_installed_skills(None)
            .into_iter()
            .filter(|(name, _)| name.to_ascii_lowercase().starts_with(&lower))
            .map(|(name, _)| Pair {
                display: format!("${name}"),
                replacement: format!("${name} "),
            })
            .collect();
        Ok((pos, candidates))
    }

    fn models_completion_from_cache(
        &self,
        provider_name: &str,
        partial: &str,
        full_line: &str,
    ) -> Result<(usize, Vec<Pair>)> {
        let cache = self.completion_cache.read().unwrap();
        let models = cache.provider_models.get(provider_name);
        let candidates: Vec<Pair> = match models {
            Some(names) if !names.is_empty() => names
                .iter()
                .filter(|name| name.starts_with(partial))
                .map(|name| Pair {
                    display: name.clone(),
                    replacement: format!("{} ", name),
                })
                .collect(),
            _ => vec![],
        };
        let pos = full_line.len() - partial.len();
        Ok((pos, candidates))
    }

    /// Complete slash commands
    fn complete_slash_commands(&self, line: &str) -> Result<(usize, Vec<Pair>)> {
        let mut commands: Vec<String> = slash_command_catalog(None)
            .into_iter()
            .map(|e| e.command)
            .collect();
        commands.sort();
        commands.dedup();

        let lower = line.to_ascii_lowercase();
        let matching_commands: Vec<Pair> = commands
            .iter()
            .filter(|cmd| cmd.to_ascii_lowercase().starts_with(&lower))
            .map(|cmd| Pair {
                display: cmd.to_string(),
                replacement: format!("{} ", cmd),
            })
            .collect();

        if !matching_commands.is_empty() {
            return Ok((0, matching_commands));
        }

        Ok((line.len(), vec![]))
    }

    /// Complete argument keys for a specific prompt
    fn complete_argument_keys(&self, line: &str) -> Result<(usize, Vec<Pair>)> {
        let parts: Vec<&str> = line.get(8..).unwrap_or("").split_whitespace().collect();

        // We need at least the prompt name
        if parts.is_empty() {
            return Ok((line.len(), vec![]));
        }

        let prompt_name = parts[0];

        // Get prompt info from cache
        let cache = self.completion_cache.read().unwrap();
        let prompt_info = cache.prompt_info.get(prompt_name).cloned();

        if let Some(info) = prompt_info {
            if let Some(args) = info.arguments {
                // Find required arguments that haven't been provided yet
                let existing_args: Vec<&str> = parts
                    .iter()
                    .skip(1)
                    .filter_map(|part| {
                        if part.contains('=') {
                            Some(part.split('=').next().unwrap())
                        } else {
                            None
                        }
                    })
                    .collect();

                // Check if we're trying to complete a partial argument name
                if let Some(last_part) = parts.last() {
                    // ignore if last_part starts with = / \ for suggestions
                    if let Some(c) = last_part.chars().next() {
                        if matches!(c, '=' | '/' | '\\') {
                            return Ok((line.len(), vec![]));
                        }
                    }

                    // If the last part doesn't contain '=', it might be a partial argument name
                    if !last_part.contains('=') {
                        // Find arguments that match the prefix
                        let matching_args: Vec<Pair> = args
                            .iter()
                            .filter(|arg| {
                                arg.name.starts_with(last_part)
                                    && !existing_args.contains(&arg.name.as_str())
                            })
                            .map(|arg| Pair {
                                display: format!("{}=", arg.name),
                                replacement: format!("{}=", arg.name),
                            })
                            .collect();

                        if !matching_args.is_empty() {
                            // Return matches for the partial argument name
                            // The position is the start of the last word
                            let pos = line.len() - last_part.len();
                            return Ok((pos, matching_args));
                        }

                        // If we have a partial argument that doesn't match anything,
                        // return an empty list rather than suggesting unrelated arguments
                        if !last_part.is_empty() && *last_part != prompt_name {
                            return Ok((line.len(), vec![]));
                        }
                    }
                }

                // If no partial match or no last part, suggest all required arguments
                // Use a reference to avoid moving args
                let mut candidates: Vec<_> = Vec::new();
                for arg in &args {
                    if arg.required.unwrap_or(false) && !existing_args.contains(&arg.name.as_str())
                    {
                        candidates.push(Pair {
                            display: format!("{}=", arg.name),
                            replacement: format!("{}=", arg.name),
                        });
                    }
                }

                if !candidates.is_empty() {
                    return Ok((line.len(), candidates));
                }

                // If no required arguments left, suggest all optional ones
                // Use a reference to avoid moving args
                for arg in &args {
                    if !arg.required.unwrap_or(true) && !existing_args.contains(&arg.name.as_str())
                    {
                        candidates.push(Pair {
                            display: format!("{}=", arg.name),
                            replacement: format!("{}=", arg.name),
                        });
                    }
                }
                return Ok((line.len(), candidates));
            }
        }

        // No completions available
        Ok((line.len(), vec![]))
    }

    /// Complete file paths
    fn complete_file_path(&self, line: &str, ctx: &Context) -> Result<(usize, Vec<Pair>)> {
        let parts: Vec<&str> = line.split_whitespace().collect();

        if let Some(last_part) = parts.last() {
            // Skip filename completion for words starting with special characters
            if last_part.starts_with('/') && last_part.len() == 1 {
                // Just a slash - no completion
                return Ok((line.len(), vec![]));
            }

            if last_part.starts_with('-') || last_part.contains('=') {
                // Skip flag or key-value pairs
                return Ok((line.len(), vec![]));
            }

            // Complete the partial path
            let pos = line.len() - last_part.len();
            let (start, candidates) =
                self.filename_completer
                    .complete(last_part, last_part.len(), ctx)?;

            // Return the completion results, with adjusted position
            return Ok((pos + start, candidates));
        }

        Ok((line.len(), vec![]))
    }
}

impl Completer for GooseCompleter {
    type Candidate = Pair;

    fn complete(
        &self,
        line: &str,
        pos: usize,
        ctx: &Context<'_>,
    ) -> Result<(usize, Vec<Self::Candidate>)> {
        // If the cursor is not at the end of the line, don't try to complete
        if pos < line.len() {
            return Ok((pos, vec![]));
        }

        // If the line starts with '/', it might be a slash command
        if line.starts_with('/') {
            // If it's just a partial slash command (no space yet)
            if !line.contains(' ') {
                return self.complete_slash_commands(line);
            }

            // Handle /prompt command
            if line.starts_with("/prompt") {
                // If we're just after "/prompt" with or without a space
                if line == "/prompt" || line == "/prompt " {
                    return self.complete_prompt_names(line);
                }

                // Get the parts of the command
                let parts: Vec<&str> = line.split_whitespace().collect();

                // If we're typing a prompt name (only one part after /prompt)
                if parts.len() == 2 && !line.ends_with(' ') {
                    return self.complete_prompt_names(line);
                }

                // Check if we might be typing a flag
                if let Some(last_part) = parts.last() {
                    if last_part.starts_with('-') {
                        return self.complete_prompt_flags(line);
                    }
                }

                // If we have a prompt name and need argument completion
                if parts.len() >= 2 {
                    return self.complete_argument_keys(line);
                }
            }

            // Handle /prompts command
            if line.starts_with("/prompts") {
                // If we're just after "/prompts" with a space
                if line == "/prompts " {
                    // Suggest the --extension flag
                    return Ok((
                        line.len(),
                        vec![Pair {
                            display: "--extension".to_string(),
                            replacement: "--extension ".to_string(),
                        }],
                    ));
                }

                // Check if we might be typing the --extension flag
                let parts: Vec<&str> = line.split_whitespace().collect();
                if parts.len() == 2
                    && parts[1].starts_with('-')
                    && "--extension".starts_with(parts[1])
                {
                    return Ok((
                        line.len() - parts[1].len(),
                        vec![Pair {
                            display: "--extension".to_string(),
                            replacement: "--extension ".to_string(),
                        }],
                    ));
                }
            }

            if line.starts_with("/model") {
                return self.complete_model_names(line);
            }

            if line.starts_with("/effort") {
                return self.complete_effort_levels(line);
            }

            if line.starts_with("/mode") {
                return self.complete_mode_flags(line);
            }

            if line.starts_with("/skills ") {
                return self.complete_skill_names(line);
            }

            return Ok((pos, vec![]));
        }

        if line
            .rsplit_once(char::is_whitespace)
            .map_or(line, |(_, w)| w)
            .starts_with('$')
        {
            return self.complete_dollar_skills(line);
        }

        // For normal text (not slash commands), try file path completion
        self.complete_file_path(line, ctx)
    }
}

// Implement the Helper trait which is required by rustyline
impl Helper for GooseCompleter {}

// Implement required traits with default implementations
impl Hinter for GooseCompleter {
    type Hint = String;

    fn hint(&self, line: &str, _pos: usize, _ctx: &Context<'_>) -> Option<Self::Hint> {
        let cache = self.completion_cache.read().unwrap();

        if !line.is_empty() && cache.hint_status != HintStatus::Default {
            drop(cache);
            let mut cache_write = self.completion_cache.write().unwrap();
            cache_write.hint_status = HintStatus::Default;
            return None;
        }

        if !line.is_empty() {
            return None;
        }

        match cache.hint_status {
            HintStatus::Interrupted => {
                Some("Interrupted, what should kory work on instead?".to_string())
            }
            HintStatus::MaybeExit => {
                if cache.planner_quit.is_some() {
                    return Some(super::shutdown::QUIT_CONFIRM.to_string());
                }
                Some("Press Ctrl+C again to exit, or type new instructions to continue".to_string())
            }
            HintStatus::Default => {
                let newline_key = super::input::get_newline_key().to_ascii_uppercase();
                Some(format!("Enter to send · Ctrl+{newline_key} newline"))
            }
        }
    }
}

impl Highlighter for GooseCompleter {
    fn highlight_prompt<'b, 's: 'b, 'p: 'b>(
        &'s self,
        prompt: &'p str,
        _default: bool,
    ) -> Cow<'b, str> {
        Cow::Borrowed(prompt)
    }

    fn highlight_hint<'h>(&self, hint: &'h str) -> Cow<'h, str> {
        // Style the hint text with a dim color
        let styled = console::Style::new().dim().apply_to(hint).to_string();
        Cow::Owned(styled)
    }

    fn highlight<'l>(&self, line: &'l str, _pos: usize) -> Cow<'l, str> {
        let chars: Vec<char> = line.chars().collect();
        let Some((start, end)) = recognized_highlight_span(&chars) else {
            return Cow::Borrowed(line);
        };
        if !console::colors_enabled() {
            return Cow::Borrowed(line);
        }
        let prefix: String = chars[..start].iter().collect();
        let highlighted: String = chars[start..end].iter().collect();
        let suffix: String = chars[end..].iter().collect();
        Cow::Owned(format!(
            "{prefix}\x1b[38;2;129;199;132m\x1b[1m{highlighted}\x1b[22m\x1b[39m{suffix}"
        ))
    }

    fn highlight_char(&self, line: &str, _pos: usize, _cmd_kind: CmdKind) -> bool {
        line.trim_start().starts_with('/') || line.contains(':') || line.contains('$')
    }
}

impl Validator for GooseCompleter {
    fn validate(
        &self,
        _ctx: &mut rustyline::validate::ValidationContext,
    ) -> Result<rustyline::validate::ValidationResult> {
        Ok(rustyline::validate::ValidationResult::Valid(None))
    }
}

#[cfg(test)]
mod tests {
    use rmcp::model::PromptArgument;

    use super::*;
    use crate::session::output;
    use std::sync::{Arc, RwLock};

    // Helper function to create a test completion cache
    fn create_test_cache() -> Arc<RwLock<CompletionCache>> {
        let mut cache = CompletionCache::new();

        // Add some test prompts
        cache.prompts.insert(
            "extension1".to_string(),
            vec!["test_prompt1".to_string(), "test_prompt2".to_string()],
        );

        cache
            .prompts
            .insert("extension2".to_string(), vec!["other_prompt".to_string()]);

        // Add prompt info with arguments
        let test_prompt1_args = vec![
            PromptArgument::new("required_arg")
                .with_description("A required argument")
                .with_required(true),
            PromptArgument::new("optional_arg")
                .with_description("An optional argument")
                .with_required(false),
        ];

        let test_prompt1_info = output::PromptInfo {
            name: "test_prompt1".to_string(),
            description: Some("Test prompt 1 description".to_string()),
            arguments: Some(test_prompt1_args),
            extension: Some("extension1".to_string()),
        };
        cache
            .prompt_info
            .insert("test_prompt1".to_string(), test_prompt1_info);

        let test_prompt2_info = output::PromptInfo {
            name: "test_prompt2".to_string(),
            description: Some("Test prompt 2 description".to_string()),
            arguments: None,
            extension: Some("extension1".to_string()),
        };
        cache
            .prompt_info
            .insert("test_prompt2".to_string(), test_prompt2_info);

        let other_prompt_info = output::PromptInfo {
            name: "other_prompt".to_string(),
            description: Some("Other prompt description".to_string()),
            arguments: None,
            extension: Some("extension2".to_string()),
        };
        cache
            .prompt_info
            .insert("other_prompt".to_string(), other_prompt_info);

        cache.provider_names = vec![
            "anthropic".to_string(),
            "openai".to_string(),
            "zai".to_string(),
        ];
        cache.current_session_provider = "anthropic".to_string();
        cache.provider_models.insert(
            "anthropic".to_string(),
            vec!["claude-sonnet-4".to_string(), "claude-haiku-4".to_string()],
        );
        cache.provider_models.insert(
            "openai".to_string(),
            vec!["gpt-4.1".to_string(), "gpt-4.1-mini".to_string()],
        );
        cache
            .provider_models
            .insert("zai".to_string(), vec!["glm-4.5".to_string()]);

        Arc::new(RwLock::new(cache))
    }

    #[test]
    fn test_complete_slash_commands() {
        let cache = create_test_cache();
        let completer = GooseCompleter::new(cache);

        // Test complete match
        let (pos, candidates) = completer.complete_slash_commands("/exit").unwrap();
        assert_eq!(pos, 0);
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].display, "/exit");
        assert_eq!(candidates[0].replacement, "/exit ");

        // Test partial match
        let (pos, candidates) = completer.complete_slash_commands("/e").unwrap();
        assert_eq!(pos, 0);
        // There might be multiple commands starting with "e" like "/exit" and "/extension"
        assert!(!candidates.is_empty());

        // Test multiple matches
        let (pos, candidates) = completer.complete_slash_commands("/").unwrap();
        assert_eq!(pos, 0);
        assert!(candidates.len() > 1);
        for command in list_commands() {
            assert!(
                candidates
                    .iter()
                    .any(|candidate| candidate.display == format!("/{}", command.name)),
                "slash completion should list /{}",
                command.name
            );
        }

        // Test no match
        let (_pos, candidates) = completer.complete_slash_commands("/nonexistent").unwrap();
        assert_eq!(candidates.len(), 0);
    }

    #[test]
    fn test_complete_slash_commands_new() {
        let cache = create_test_cache();
        let completer = GooseCompleter::new(cache);

        let (pos, candidates) = completer.complete_slash_commands("/new").unwrap();
        assert_eq!(pos, 0);
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].display, "/new");
        assert_eq!(candidates[0].replacement, "/new ");
    }

    #[test]
    fn test_complete_model_names() {
        let cache = create_test_cache();
        let completer = GooseCompleter::new(cache);

        let (pos, candidates) = completer
            .complete_model_names("/model --provider ")
            .unwrap();
        assert_eq!(pos, "/model --provider ".len());
        assert!(candidates.len() >= 3);
        assert!(candidates.iter().any(|c| c.display == "anthropic"));
        assert!(candidates.iter().any(|c| c.display == "openai"));
        assert!(candidates.iter().any(|c| c.display == "zai"));

        let (pos, candidates) = completer
            .complete_model_names("/model --provider a")
            .unwrap();
        assert_eq!(pos, "/model --provider ".len());
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].display, "anthropic");

        let (pos, candidates) = completer
            .complete_model_names("/model --provider anthropic ")
            .unwrap();
        assert_eq!(pos, "/model --provider anthropic ".len());
        assert_eq!(candidates.len(), 2);
        assert!(candidates.iter().any(|c| c.display == "claude-sonnet-4"));

        let (pos, candidates) = completer
            .complete_model_names("/model --provider anthropic claude-s")
            .unwrap();
        assert_eq!(pos, "/model --provider anthropic ".len());
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].display, "claude-sonnet-4");

        let (pos, candidates) = completer.complete_model_names("/model --p").unwrap();
        assert_eq!(pos, "/model ".len());
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].display, "--provider");
    }

    #[test]
    fn test_complete_model_names_edge_cases() {
        let cache = create_test_cache();
        let completer = GooseCompleter::new(cache);

        let (pos, candidates) = completer
            .complete_model_names("/model --provider z")
            .unwrap();
        assert_eq!(pos, "/model --provider ".len());
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].display, "zai");

        let (pos, candidates) = completer
            .complete_model_names("/model --provider zai ")
            .unwrap();
        assert_eq!(pos, "/model --provider zai ".len());
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].display, "glm-4.5");

        let (_pos, candidates) = completer
            .complete_model_names("/model --provider nonexistent ")
            .unwrap();
        assert!(candidates.is_empty());

        let (_pos, candidates) = completer
            .complete_model_names("/model --provider anthropic nonexistent_model")
            .unwrap();
        assert!(candidates.is_empty());

        let (_pos, candidates) = completer.complete_model_names("/model --xyz").unwrap();
        assert!(candidates.is_empty());

        let (_pos, candidates) = completer
            .complete_model_names("/model --provider nosuchprovider")
            .unwrap();
        assert!(candidates.is_empty());

        let (_pos, candidates) = completer.complete_model_names("/model ").unwrap();
        assert!(candidates.iter().any(|c| c.display == "claude-sonnet-4"));
        assert!(candidates.iter().any(|c| c.display == "claude-haiku-4"));

        let (pos, candidates) = completer.complete_model_names("/model claude-s").unwrap();
        assert_eq!(pos, "/model ".len());
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].display, "claude-sonnet-4");
    }

    #[test]
    fn test_complete_prompt_names() {
        let cache = create_test_cache();
        let completer = GooseCompleter::new(cache);

        // Test with just "/prompt "
        let (pos, candidates) = completer.complete_prompt_names("/prompt ").unwrap();
        assert_eq!(pos, 8);
        assert_eq!(candidates.len(), 3); // All prompts

        // Test with partial prompt name
        let (pos, candidates) = completer.complete_prompt_names("/prompt test").unwrap();
        assert_eq!(pos, 8);
        assert_eq!(candidates.len(), 2); // test_prompt1 and test_prompt2

        // Test with specific prompt name
        let (pos, candidates) = completer
            .complete_prompt_names("/prompt test_prompt1")
            .unwrap();
        assert_eq!(pos, 8);
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].display, "test_prompt1");

        // Test with no match
        let (pos, candidates) = completer
            .complete_prompt_names("/prompt nonexistent")
            .unwrap();
        assert_eq!(pos, 8);
        assert_eq!(candidates.len(), 0);
    }

    #[test]
    fn test_complete_prompt_flags() {
        let cache = create_test_cache();
        let completer = GooseCompleter::new(cache);

        // Test with partial flag
        let (_pos, candidates) = completer
            .complete_prompt_flags("/prompt test_prompt1 --")
            .unwrap();
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].display, "--info");

        // Test with exact flag
        let (_pos, candidates) = completer
            .complete_prompt_flags("/prompt test_prompt1 --info")
            .unwrap();
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].display, "--info");

        // Test with no match
        let (_pos, candidates) = completer
            .complete_prompt_flags("/prompt test_prompt1 --nonexistent")
            .unwrap();
        assert_eq!(candidates.len(), 0);

        // Test with no flag
        let (_pos, candidates) = completer
            .complete_prompt_flags("/prompt test_prompt1")
            .unwrap();
        assert_eq!(candidates.len(), 0);
    }

    #[test]
    fn test_complete_argument_keys() {
        let cache = create_test_cache();
        let completer = GooseCompleter::new(cache);

        // Test with just a prompt name (no space after)
        // This case doesn't return any candidates in the current implementation
        let (_pos, candidates) = completer
            .complete_argument_keys("/prompt test_prompt1")
            .unwrap();
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].display, "required_arg=");

        // Test with partial argument
        let (_pos, candidates) = completer
            .complete_argument_keys("/prompt test_prompt1 req")
            .unwrap();
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].display, "required_arg=");

        // Test with one argument already provided
        let (_pos, candidates) = completer
            .complete_argument_keys("/prompt test_prompt1 required_arg=value")
            .unwrap();
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].display, "optional_arg=");

        // Test with all arguments provided
        let (_pos, candidates) = completer
            .complete_argument_keys("/prompt test_prompt1 required_arg=value optional_arg=value")
            .unwrap();
        assert_eq!(candidates.len(), 0);

        // Test with prompt that has no arguments
        let (_pos, candidates) = completer
            .complete_argument_keys("/prompt test_prompt2")
            .unwrap();
        assert_eq!(candidates.len(), 0);

        // Test with nonexistent prompt
        let (_pos, candidates) = completer
            .complete_argument_keys("/prompt nonexistent")
            .unwrap();
        assert_eq!(candidates.len(), 0);
    }

    #[test]
    fn highlights_and_completes_kory_commands_and_shorthands() {
        let cache = create_test_cache();
        cache.write().unwrap().current_session_provider = "kory".to_string();
        let completer = GooseCompleter::new(cache);

        let (_pos, effort) = completer.complete_effort_levels("/effort h").unwrap();
        assert_eq!(effort.len(), 1);
        assert_eq!(effort[0].display, "high");

        let (_pos, models) = completer.complete_model_names("/model op").unwrap();
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].display, "opus");

        let chars: Vec<char> = "/model opus".chars().collect();
        assert_eq!(recognized_highlight_span(&chars), Some((0, 6)));
        let shorthand: Vec<char> = "opus: fix bug".chars().collect();
        assert_eq!(recognized_highlight_span(&shorthand), Some((0, 5)));
        if console::colors_enabled() {
            let highlighted = completer.highlight("/model opus", 11);
            assert!(highlighted.contains("\x1b[38;2;129;199;132m"));
        }
    }
}
