use crate::recipes::github_recipe::GOOSE_RECIPE_GITHUB_REPO_CONFIG_KEY;
use console::style;
use goose::agents::extension::{Envs, ToolInfo, PLATFORM_EXTENSIONS};
use goose::agents::extension_manager::get_parameter_names;
use goose::agents::{Agent, ExtensionConfig};
use goose::config::extensions::{
    get_all_extension_names, get_all_extensions, get_enabled_extensions, get_extension_by_name,
    name_to_key, remove_extension, set_extension, set_extension_enabled,
};
use goose::config::paths::Paths;
use goose::config::permission::PermissionLevel;
use goose::config::{
    Config, ConfigError, ExperimentManager, ExtensionEntry, GooseMode, PermissionManager,
};
#[cfg(feature = "telemetry")]
use goose::posthog::{get_telemetry_choice, TELEMETRY_ENABLED_KEY};
use goose::providers::router_acp::{load_router_config, resolve_router_config};
use goose::session::SessionType;
use kory_router::accounts::{CliMenuUi, CliReserveInput};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};

const MULTISELECT_VISIBILITY_HINT: &str = "<";
const SHOW_CURSOR: &[u8] = b"\x1b[?25h";

struct CursorRestoreGuard;

impl Drop for CursorRestoreGuard {
    fn drop(&mut self) {
        let mut stdout = std::io::stdout().lock();
        let _ = stdout.write_all(SHOW_CURSOR);
        let _ = stdout.flush();
    }
}

fn configure_menu_items() -> Vec<(&'static str, &'static str, &'static str)> {
    vec![
        (
            "accounts",
            "Configure Accounts",
            "Manage Claude, Codex, Grok, Kimi, and Gemini logins",
        ),
        (
            "mcp",
            "Configure MCP Servers",
            "Manage project MCP server sign-ins and account scopes",
        ),
        (
            "toggle",
            "Toggle Extensions",
            "Enable or disable connected extensions",
        ),
        ("remove", "Remove Extension", "Remove an extension"),
        (
            "settings",
            "Kory Settings",
            "Set the kory mode, Tool Output, Tool Permissions, Experiment, kory recipe github repo and more",
        ),
    ]
}

pub async fn handle_configure() -> anyhow::Result<()> {
    if !std::io::stdin().is_terminal() {
        anyhow::bail!(
            "kory configure requires an interactive terminal.\n\
             If you installed via 'curl ... | bash', run 'kory configure' separately after installation."
        );
    }

    let _cursor_restore = CursorRestoreGuard;
    let config = Config::global();

    #[cfg(feature = "telemetry")]
    if get_telemetry_choice().is_none() {
        configure_telemetry_consent_dialog()?;
    }

    configure_first_time_goose_mode(config, select_goose_mode)?;

    let cwd = std::env::current_dir()?;
    println!();
    cliclack::intro(style(" kory-configure ").on_cyan().black())?;

    let items = configure_menu_items();
    let mut select = cliclack::select("What would you like to configure?");
    for (id, label, hint) in &items {
        select = select.item(*id, *label, *hint);
    }
    let section = match select.interact() {
        Ok(choice) => choice,
        Err(err) if err.kind() == std::io::ErrorKind::Interrupted => return Ok(()),
        Err(err) => return Err(err.into()),
    };

    match section {
        "accounts" => configure_accounts_dialog(&cwd).await,
        "mcp" => configure_project_mcp_dialog(&cwd).await,
        "toggle" => toggle_extensions_dialog(),
        "remove" => remove_extension_dialog(),
        "settings" => configure_settings_dialog().await,
        _ => unreachable!(),
    }
}

fn load_router_for_configure(cwd: &Path) -> anyhow::Result<(PathBuf, kory_router::config::Config)> {
    let (selected, explicit) = resolve_router_config(Config::global(), cwd)?;
    if selected.exists() {
        let _ = kory_router::accounts::adopt_seat_directories(&selected);
        let _ = kory_router::accounts::merge_same_login_accounts(&selected);
    }
    let cfg = load_router_config(&selected, explicit)?;
    Ok((selected, cfg))
}

fn build_configure_shared(
    cwd: &Path,
) -> anyhow::Result<std::sync::Arc<kory_router::session::Shared>> {
    let (_, router_cfg) = load_router_for_configure(cwd)?;
    kory_router::session::Shared::new_in_process(router_cfg, cwd.to_path_buf(), None)
        .map_err(|e| anyhow::anyhow!(e.to_string()))
}

struct CliclackMenuUi;

impl CliMenuUi for CliclackMenuUi {
    fn info(&mut self, message: &str) {
        let _ = cliclack::log::info(message);
    }

    fn success(&mut self, message: &str) {
        let _ = cliclack::log::success(message);
    }

    fn error(&mut self, message: &str) {
        let _ = cliclack::log::error(message);
    }

    fn select(&mut self, title: &str, options: &[String]) -> Option<usize> {
        let prompt = if title.contains('\n') {
            let _ = cliclack::log::info(title);
            "Choose an option"
        } else {
            title
        };
        let mut select = cliclack::select(prompt);
        for (index, label) in options.iter().enumerate() {
            select = select.item(index + 1, label.as_str(), "");
        }
        select.interact().ok()
    }

    fn prompt_code(&mut self, prompt: &str) -> Result<Option<String>, String> {
        match cliclack::input(prompt)
            .required(false)
            .placeholder("Paste code or press Enter if browser sign-in already finished")
            .interact()
        {
            Ok(code) => Ok(Some(code)),
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => Ok(None),
            Err(err) => Err(err.to_string()),
        }
    }

    fn prompt_reserve(
        &mut self,
        title: &str,
        current: f64,
        allow_system_reset: bool,
    ) -> CliReserveInput {
        let default_text = format!("{:.0}", current.clamp(0.0, 100.0).round());
        let prompt = if allow_system_reset {
            format!("{title} (or /system to drop project override)")
        } else {
            title.to_string()
        };
        let result: Result<String, std::io::Error> = cliclack::input(prompt)
            .default_input(&default_text)
            .validate(move |input: &String| {
                let trimmed = input.trim();
                if allow_system_reset && trimmed == "/system" {
                    return Ok(());
                }
                match trimmed.parse::<u32>() {
                    Ok(v) if v <= 100 => Ok(()),
                    _ if allow_system_reset => Err("Enter an integer from 0 to 100, or /system"),
                    _ => Err("Enter an integer from 0 to 100"),
                }
            })
            .interact();
        match result {
            Ok(raw) => {
                let trimmed = raw.trim();
                if allow_system_reset && trimmed == "/system" {
                    CliReserveInput::UseSystem
                } else {
                    trimmed
                        .parse::<u32>()
                        .map(CliReserveInput::Percent)
                        .unwrap_or(CliReserveInput::Cancel)
                }
            }
            Err(_) => CliReserveInput::Cancel,
        }
    }
}

async fn configure_accounts_dialog(cwd: &Path) -> anyhow::Result<()> {
    let shared = build_configure_shared(cwd)?;
    let mut ui = CliclackMenuUi;
    kory_router::accounts::cli_run_login_menu(&shared, cwd, &mut ui)
        .await
        .map_err(anyhow::Error::msg)?;
    cliclack::outro("Account configuration complete.")?;
    Ok(())
}

async fn configure_project_mcp_dialog(cwd: &Path) -> anyhow::Result<()> {
    let shared = build_configure_shared(cwd)?;
    let mut ui = CliclackMenuUi;
    kory_router::mcp_menu::cli_run_mcp_menu(&shared, cwd, &mut ui)
        .await
        .map_err(anyhow::Error::msg)?;
    cliclack::outro("MCP server configuration complete.")?;
    Ok(())
}

fn apply_routing_patch(
    router_path: &Path,
    patch: impl FnOnce(&mut Value),
) -> anyhow::Result<Value> {
    let shown =
        kory_router::config_admin::show(router_path).map_err(|e| anyhow::anyhow!(e.to_string()))?;
    let expected_rev = shown["revision"].as_str().map(str::to_string);
    let mut doc = match shown.get("config").cloned() {
        Some(Value::Object(map)) => Value::Object(map),
        _ => json!({}),
    };
    patch(&mut doc);
    kory_router::config_admin::apply(router_path, doc, expected_rev.as_deref(), false)
        .map_err(|e| anyhow::anyhow!(e.to_string()))
}

fn ensure_object<'a>(parent: &'a mut Value, key: &str) -> &'a mut serde_json::Map<String, Value> {
    if !parent.get(key).is_some_and(Value::is_object) {
        parent[key] = json!({});
    }
    parent[key].as_object_mut().expect("inserted object")
}

async fn configure_routing_settings_dialog(router_path: &Path) -> anyhow::Result<()> {
    loop {
        let cfg = kory_router::config::Config::load_or_default(router_path)?;
        let strategy = cfg.router.as_str().to_string();
        let tradeoff = cfg.routers.auto.cost_quality_tradeoff;
        let delegation_enabled = cfg.delegation.enabled;
        let max_concurrent = cfg.delegation.max_concurrent;
        let handoff_enabled = cfg.routers.planner.handoff.enabled;

        let choice = cliclack::select(format!("Routing Settings ({})", router_path.display()))
            .item(
                "strategy",
                "Default Routing Strategy",
                format!("Current: {strategy}"),
            )
            .item(
                "tradeoff",
                "Auto Cost / Quality Tradeoff (0–10)",
                format!("Current: {tradeoff:.1} (0 = max quality, 10 = max savings)"),
            )
            .item(
                "delegation",
                "Subagent Delegation",
                format!(
                    "Current: {}, max_concurrent = {max_concurrent}",
                    if delegation_enabled {
                        "enabled"
                    } else {
                        "disabled"
                    }
                ),
            )
            .item(
                "handoff",
                "Planner Context Handoff",
                format!(
                    "Current: {}",
                    if handoff_enabled {
                        "enabled"
                    } else {
                        "disabled"
                    }
                ),
            )
            .item("back", "Back", "Return to main menu")
            .interact()?;

        match choice {
            "strategy" => {
                let selected = cliclack::select("Select default routing strategy:")
                    .initial_value(strategy.as_str())
                    .item(
                        "auto",
                        "auto (Recommended)",
                        "Classifies each prompt and picks the best candidate for complexity and headroom",
                    )
                    .item(
                        "planner",
                        "planner",
                        "Frontier planning session with orchestrated workhorse implementation runs",
                    )
                    .item(
                        "escalation",
                        "escalation",
                        "Starts on fast/economical models and escalates when complexity demands it",
                    )
                    .item(
                        "pareto-code",
                        "pareto-code",
                        "Selects along the coding quality/cost Pareto frontier",
                    )
                    .item(
                        "static",
                        "static",
                        "Uses a fixed configured primary candidate",
                    )
                    .interact()?;

                apply_routing_patch(router_path, |doc| {
                    doc["router"] = json!(selected);
                })?;
                let _ = cliclack::log::success(format!(
                    "Default routing strategy set to '{selected}'."
                ));
            }
            "tradeoff" => {
                let default_str = format!("{tradeoff:.1}");
                let raw: String = cliclack::input(
                    "Enter auto cost/quality tradeoff (0 = pure quality, 10 = cheapest surviving candidate):",
                )
                .default_input(&default_str)
                .validate(|input: &String| match input.trim().parse::<f64>() {
                    Ok(v) if v.is_finite() && (0.0..=10.0).contains(&v) => Ok(()),
                    _ => Err("Enter a number from 0 to 10"),
                })
                .interact()?;
                let value: f64 = raw.trim().parse()?;

                apply_routing_patch(router_path, |doc| {
                    let routers = ensure_object(doc, "routers");
                    if !routers.get("auto").is_some_and(Value::is_object) {
                        routers.insert("auto".to_string(), json!({}));
                    }
                    routers
                        .get_mut("auto")
                        .and_then(Value::as_object_mut)
                        .expect("auto object")
                        .insert("cost_quality_tradeoff".to_string(), json!(value));
                })?;
                let _ = cliclack::log::success(format!(
                    "Auto cost/quality tradeoff set to {value:.1}."
                ));
            }
            "delegation" => {
                let enabled = cliclack::confirm("Enable router subagent delegation?")
                    .initial_value(delegation_enabled)
                    .interact()?;
                let max_c = if enabled {
                    let raw: String = cliclack::input("Maximum concurrent delegate sessions:")
                        .default_input(&max_concurrent.to_string())
                        .validate(|input: &String| match input.trim().parse::<usize>() {
                            Ok(v) if v >= 1 => Ok(()),
                            _ => Err("Enter a whole number >= 1"),
                        })
                        .interact()?;
                    raw.trim().parse::<usize>()?
                } else {
                    max_concurrent
                };

                apply_routing_patch(router_path, |doc| {
                    let delegation = ensure_object(doc, "delegation");
                    delegation.insert("enabled".to_string(), json!(enabled));
                    delegation.insert("max_concurrent".to_string(), json!(max_c));
                })?;
                let _ = cliclack::log::success(format!(
                    "Delegation {} (max_concurrent = {max_c}).",
                    if enabled { "enabled" } else { "disabled" }
                ));
            }
            "handoff" => {
                let enabled = cliclack::confirm("Enable automatic planner parent context handoff?")
                    .initial_value(handoff_enabled)
                    .interact()?;

                apply_routing_patch(router_path, |doc| {
                    let routers = ensure_object(doc, "routers");
                    let planner = routers
                        .entry("planner".to_string())
                        .or_insert_with(|| json!({}));
                    if !planner.is_object() {
                        *planner = json!({});
                    }
                    let handoff = ensure_object(planner, "handoff");
                    handoff.insert("enabled".to_string(), json!(enabled));
                })?;
                let _ = cliclack::log::success(format!(
                    "Planner context handoff {}.",
                    if enabled { "enabled" } else { "disabled" }
                ));
            }
            "back" => return Ok(()),
            _ => unreachable!(),
        }
    }
}

#[cfg(feature = "telemetry")]
pub fn configure_telemetry_consent_dialog() -> anyhow::Result<bool> {
    let config = Config::global();

    println!();
    println!("{}", style("Help improve Kory").bold());
    println!();
    println!(
        "{}",
        style("Would you like to help improve Kory by sharing anonymous usage data?").dim()
    );
    println!(
        "{}",
        style("This helps us understand how kory is used and identify areas for improvement.")
            .dim()
    );
    println!();
    println!("{}", style("What we collect:").dim());
    println!(
        "{}",
        style("  • Operating system, version, and architecture").dim()
    );
    println!("{}", style("  • Kory version and install method").dim());
    println!("{}", style("  • Candidate and model usage").dim());
    println!(
        "{}",
        style("  • Extensions and tool usage counts (names only)").dim()
    );
    println!(
        "{}",
        style("  • Session metrics (duration, interaction count, token usage)").dim()
    );
    println!(
        "{}",
        style("  • Error types (e.g., \"rate_limit\", \"auth\" - no details)").dim()
    );
    println!();
    println!(
        "{}",
        style("We never collect your conversations, code, tool arguments, error messages,").dim()
    );
    println!(
        "{}",
        style("or any personal data. You can change this anytime with 'kory configure'.").dim()
    );
    println!();

    let enabled = cliclack::confirm("Share anonymous usage data to help improve Kory?")
        .initial_value(true)
        .interact()?;

    config.set_param(TELEMETRY_ENABLED_KEY, enabled)?;

    if enabled {
        let _ = cliclack::log::success("Thank you for helping improve Kory!");
    } else {
        let _ = cliclack::log::info("Telemetry disabled. You can enable it anytime in settings.");
    }

    Ok(enabled)
}

fn configure_first_time_goose_mode(
    config: &Config,
    select: impl FnOnce() -> anyhow::Result<GooseMode>,
) -> anyhow::Result<()> {
    if !matches!(config.get_goose_mode(), Err(ConfigError::NotFound(_))) {
        return Ok(());
    }

    println!();
    cliclack::intro(style(" kory-mode ").on_cyan().black())?;
    let _ = cliclack::log::info(
        "Kory mode controls whether Kory uses tools freely or asks for your approval first.\n\
         You can change this anytime with '/mode' in chat or 'kory configure'.",
    );
    let mode = select()?;
    config.set_goose_mode(mode)?;
    cliclack::outro(goose_mode_saved_message(mode))?;
    Ok(())
}

fn try_store_secret(config: &Config, key_name: &str, value: String) -> anyhow::Result<bool> {
    match config.set_secret(key_name, &value) {
        Ok(_) => Ok(true),
        Err(ConfigError::FallbackToFileStorage) => Ok(true),
        Err(e) => {
            cliclack::outro(
                style(format!(
                    "Failed to store {key_name} securely: {e}. Ensure your system's secure storage is accessible, or run with GOOSE_DISABLE_KEYRING=true."
                ))
                .on_red()
                .white(),
            )?;
            Ok(false)
        }
    }
}

pub fn toggle_extensions_dialog() -> anyhow::Result<()> {
    for warning in goose::config::get_warnings() {
        eprintln!("{}", style(format!("Warning: {}", warning)).yellow());
    }

    let extensions = get_all_extensions();

    if extensions.is_empty() {
        cliclack::outro(
            "No extensions configured yet. Run configure and add some extensions first.",
        )?;
        return Ok(());
    }

    let mut extension_status: Vec<(String, bool)> = extensions
        .iter()
        .map(|entry| (entry.config.name().to_string(), entry.enabled))
        .collect();

    extension_status.sort_by(|a, b| a.0.cmp(&b.0));

    let enabled_extensions: Vec<&String> = extension_status
        .iter()
        .filter(|(_, enabled)| *enabled)
        .map(|(name, _)| name)
        .collect();

    let selected = cliclack::multiselect(
        "enable extensions: (use \"space\" to toggle and \"enter\" to submit)",
    )
    .required(false)
    .items(
        &extension_status
            .iter()
            .map(|(name, _)| (name, name.as_str(), MULTISELECT_VISIBILITY_HINT))
            .collect::<Vec<_>>(),
    )
    .initial_values(enabled_extensions)
    .filter_mode()
    .interact()?;

    for name in extension_status.iter().map(|(name, _)| name) {
        set_extension_enabled(
            &name_to_key(name),
            selected.iter().any(|s| s.as_str() == name),
        );
    }

    let config = Config::global();
    cliclack::outro(format!(
        "Extension settings saved successfully to {}",
        config.path()
    ))?;
    Ok(())
}

fn prompt_extension_timeout() -> anyhow::Result<u64> {
    Ok(
        cliclack::input("Please set the timeout for this tool (in secs):")
            .placeholder(&goose::config::DEFAULT_EXTENSION_TIMEOUT.to_string())
            .validate(|input: &String| match input.parse::<u64>() {
                Ok(_) => Ok(()),
                Err(_) => Err("Please enter a valid timeout"),
            })
            .interact()?,
    )
}

fn prompt_extension_description() -> anyhow::Result<String> {
    Ok(cliclack::input("Enter a description for this extension:")
        .placeholder("Description")
        .validate(|input: &String| {
            if input.trim().is_empty() {
                Err("Please enter a valid description")
            } else {
                Ok(())
            }
        })
        .interact()?)
}

fn prompt_extension_name(placeholder: &str) -> anyhow::Result<String> {
    let extensions = get_all_extension_names();
    Ok(
        cliclack::input("What would you like to call this extension?")
            .placeholder(placeholder)
            .validate(move |input: &String| {
                if input.is_empty() {
                    Err("Please enter a name")
                } else if extensions.contains(input) {
                    Err("An extension with this name already exists")
                } else {
                    Ok(())
                }
            })
            .interact()?,
    )
}

fn collect_env_vars() -> anyhow::Result<(HashMap<String, String>, Vec<String>)> {
    let envs = HashMap::new();
    let mut env_keys = Vec::new();
    let config = Config::global();

    if !cliclack::confirm("Would you like to add environment variables?").interact()? {
        return Ok((envs, env_keys));
    }

    loop {
        let key: String = cliclack::input("Environment variable name:")
            .placeholder("API_KEY")
            .interact()?;

        let value: String = cliclack::password("Environment variable value:")
            .mask('▪')
            .interact()?;

        if !try_store_secret(config, &key, value)? {
            return Err(anyhow::anyhow!("Failed to store secret"));
        }
        env_keys.push(key);

        if !cliclack::confirm("Add another environment variable?").interact()? {
            break;
        }
    }

    Ok((envs, env_keys))
}

fn collect_headers() -> anyhow::Result<HashMap<String, String>> {
    let mut headers = HashMap::new();

    if !cliclack::confirm("Would you like to add custom headers?").interact()? {
        return Ok(headers);
    }

    loop {
        let key: String = cliclack::input("Header name:")
            .placeholder("Authorization")
            .interact()?;

        let value: String = cliclack::input("Header value:")
            .placeholder("Bearer token123")
            .interact()?;

        headers.insert(key, value);

        if !cliclack::confirm("Add another header?").interact()? {
            break;
        }
    }

    Ok(headers)
}

fn configure_builtin_extension() -> anyhow::Result<()> {
    let extensions = vec![
        (
            "autovisualiser",
            "Auto Visualiser",
            "Data visualisation and UI generation tools",
        ),
        (
            "computercontroller",
            "Computer Controller",
            "Controls for webscraping, file caching, and automations",
        ),
        (
            "developer",
            "Developer Tools",
            "Code editing and shell access",
        ),
        (
            "memory",
            "Memory",
            "Tools to save and retrieve durable memories",
        ),
        (
            "tutorial",
            "Tutorial",
            "Access interactive tutorials and guides",
        ),
    ];

    let mut select = cliclack::select("Which built-in extension would you like to enable?");
    for (id, name, desc) in &extensions {
        select = select.item(id, name, desc);
    }
    let extension = select.interact()?.to_string();
    let (display_name, description) = extensions
        .iter()
        .find(|(id, _, _)| id == &extension)
        .map(|(_, name, desc)| (name.to_string(), desc.to_string()))
        .unwrap_or_else(|| (extension.clone(), extension.clone()));

    let config = if PLATFORM_EXTENSIONS.contains_key(extension.as_str()) {
        ExtensionConfig::Platform {
            name: extension.clone(),
            description,
            display_name: Some(display_name),
            bundled: Some(true),
            available_tools: Vec::new(),
        }
    } else {
        let timeout = prompt_extension_timeout()?;
        ExtensionConfig::Builtin {
            name: extension.clone(),
            display_name: Some(display_name),
            timeout: Some(timeout),
            bundled: Some(true),
            description,
            available_tools: Vec::new(),
        }
    };

    set_extension(ExtensionEntry {
        enabled: true,
        config,
    });

    cliclack::outro(format!("Enabled {} extension", style(extension).green()))?;
    Ok(())
}

fn configure_stdio_extension() -> anyhow::Result<()> {
    let name = prompt_extension_name("my-extension")?;

    let command_str: String = cliclack::input("What command should be run?")
        .placeholder("npx -y @block/gdrive")
        .validate(|input: &String| {
            if input.is_empty() {
                Err("Please enter a command")
            } else {
                Ok(())
            }
        })
        .interact()?;

    let timeout = prompt_extension_timeout()?;

    let mut parts = goose::utils::split_command_args(&command_str)?;
    let cmd = if parts.is_empty() {
        String::new()
    } else {
        parts.remove(0)
    };
    let args = parts;

    let description = prompt_extension_description()?;
    let (envs, env_keys) = collect_env_vars()?;

    set_extension(ExtensionEntry {
        enabled: true,
        config: ExtensionConfig::Stdio {
            name: name.clone(),
            cmd,
            args,
            envs: Envs::new(envs),
            env_keys,
            description,
            timeout: Some(timeout),
            cwd: None,
            bundled: None,
            available_tools: Vec::new(),
        },
    });

    cliclack::outro(format!("Added {} extension", style(name).green()))?;
    Ok(())
}

fn configure_streamable_http_extension() -> anyhow::Result<()> {
    let name = prompt_extension_name("my-remote-extension")?;

    let uri: String = cliclack::input("What is the Streaming HTTP endpoint URI?")
        .placeholder("http://localhost:8000/messages")
        .validate(|input: &String| {
            if input.is_empty() {
                Err("Please enter a URI")
            } else if !(input.starts_with("http://") || input.starts_with("https://")) {
                Err("URI should start with http:// or https://")
            } else {
                Ok(())
            }
        })
        .interact()?;

    let timeout = prompt_extension_timeout()?;
    let description = prompt_extension_description()?;
    let headers = collect_headers()?;

    set_extension(ExtensionEntry {
        enabled: true,
        config: ExtensionConfig::StreamableHttp {
            name: name.clone(),
            uri,
            envs: Envs::new(HashMap::new()),
            env_keys: Vec::new(),
            headers,
            description,
            timeout: Some(timeout),
            socket: None,
            client_id: None,
            client_secret_key: None,
            scopes: vec![],
            bundled: None,
            available_tools: Vec::new(),
        },
    });

    cliclack::outro(format!("Added {} extension", style(name).green()))?;
    Ok(())
}

pub fn configure_extensions_dialog() -> anyhow::Result<()> {
    let extension_type = cliclack::select("What type of extension would you like to add?")
        .item(
            "built-in",
            "Built-in Extension",
            "Use an extension bundled with Kory",
        )
        .item(
            "stdio",
            "Command-line Extension",
            "Run a local command or script",
        )
        .item(
            "streamable_http",
            "Remote Extension (Streamable HTTP)",
            "Connect to a remote extension via MCP Streamable HTTP",
        )
        .interact()?;

    match extension_type {
        "built-in" => configure_builtin_extension()?,
        "stdio" => configure_stdio_extension()?,
        "streamable_http" => configure_streamable_http_extension()?,
        _ => unreachable!(),
    };

    print_config_file_saved()?;
    Ok(())
}

pub fn remove_extension_dialog() -> anyhow::Result<()> {
    for warning in goose::config::get_warnings() {
        eprintln!("{}", style(format!("Warning: {}", warning)).yellow());
    }

    let extensions = get_all_extensions();

    let mut extension_status: Vec<(String, bool)> = extensions
        .iter()
        .map(|entry| (entry.config.name().to_string(), entry.enabled))
        .collect();

    extension_status.sort_by(|a, b| a.0.cmp(&b.0));

    if extensions.is_empty() {
        cliclack::outro(
            "No extensions configured yet. Run configure and add some extensions first.",
        )?;
        return Ok(());
    }

    if extension_status.iter().all(|(_, enabled)| *enabled) {
        cliclack::outro(
            "All extensions are currently enabled. You must first disable extensions before removing them.",
        )?;
        return Ok(());
    }

    let disabled_extensions: Vec<_> = extensions
        .iter()
        .filter(|entry| !entry.enabled)
        .map(|entry| (entry.config.name().to_string(), entry.enabled))
        .collect();

    let selected = cliclack::multiselect(
        "Select extensions to remove (only disabled extensions can be removed — space to toggle, enter to submit)",
    )
    .required(false)
    .items(
        &disabled_extensions
            .iter()
            .filter(|(_, enabled)| !enabled)
            .map(|(name, _)| (name, name.as_str(), MULTISELECT_VISIBILITY_HINT))
            .collect::<Vec<_>>(),
    )
    .filter_mode()
    .interact()?;

    for name in selected {
        remove_extension(&name_to_key(name));
        PermissionManager::instance().remove_extension(&name_to_key(name));
        cliclack::outro(format!("Removed {} extension", style(name).green()))?;
    }

    print_config_file_saved()?;

    Ok(())
}

pub async fn configure_settings_dialog() -> anyhow::Result<()> {
    #[allow(unused_mut)]
    let mut setting_select = cliclack::select("What Kory setting would you like to configure?")
        .item(
            "goose_mode",
            "Kory Mode",
            "Set the kory mode (Auto, Approve, Smart Approve, Chat)",
        )
        .item(
            "routing",
            "Routing Settings",
            "Strategy, cost/quality tradeoff, delegation, and planner handoff",
        )
        .item(
            "add_extension",
            "Add Extension",
            "Connect to a built-in, command-line, or remote MCP extension",
        );
    #[cfg(feature = "telemetry")]
    {
        setting_select = setting_select.item(
            "telemetry",
            "Telemetry",
            "Enable or disable anonymous usage data collection",
        );
    }
    let setting_type = setting_select
        .item(
            "tool_permission",
            "Tool Permission",
            "Set permission for individual tools of enabled extensions",
        )
        .item(
            "tool_output",
            "Tool Output",
            "Show more or less tool output",
        )
        .item(
            "markdown",
            "Markdown Rendering",
            "Render markdown as styled text or show raw markdown",
        )
        .item(
            "max_turns",
            "Max Turns",
            "Set maximum number of turns without user input",
        )
        .item(
            "keyring",
            "Secret Storage",
            "Configure how extension secrets are stored (keyring vs file)",
        )
        .item(
            "experiment",
            "Toggle Experiment",
            "Enable or disable an experimental feature",
        )
        .item(
            "recipe",
            "Kory Recipe GitHub Repo",
            "Kory will pull recipes from this repo if not found locally",
        )
        .item("back", "Back", "Return to main menu")
        .interact()?;

    let mut should_print_config_path = true;

    match setting_type {
        "goose_mode" => {
            configure_goose_mode_dialog()?;
        }
        "routing" => {
            let cwd = std::env::current_dir()?;
            let (router_path, _) = load_router_for_configure(&cwd)?;
            configure_routing_settings_dialog(&router_path).await?;
            should_print_config_path = false;
        }
        "add_extension" => {
            configure_extensions_dialog()?;
            should_print_config_path = false;
        }
        #[cfg(feature = "telemetry")]
        "telemetry" => {
            configure_telemetry_dialog()?;
        }
        "tool_permission" => {
            configure_tool_permissions_dialog().await?;
            should_print_config_path = false;
        }
        "tool_output" => {
            configure_tool_output_dialog()?;
        }
        "markdown" => {
            configure_markdown_dialog()?;
        }
        "max_turns" => {
            configure_max_turns_dialog()?;
        }
        "keyring" => {
            configure_keyring_dialog()?;
        }
        "experiment" => {
            toggle_experiments_dialog()?;
        }
        "recipe" => {
            configure_recipe_dialog()?;
        }
        "back" => {
            return Ok(());
        }
        _ => unreachable!(),
    };

    if should_print_config_path {
        print_config_file_saved()?;
    }

    Ok(())
}

pub fn configure_goose_mode_dialog() -> anyhow::Result<()> {
    let config = Config::global();

    if std::env::var("GOOSE_MODE").is_ok() {
        let _ = cliclack::log::info(
            "Notice: GOOSE_MODE environment variable is set and will override the configuration here.",
        );
    }

    let mode = select_goose_mode()?;
    config.set_goose_mode(mode)?;
    cliclack::outro(goose_mode_saved_message(mode))?;
    Ok(())
}

fn select_goose_mode() -> anyhow::Result<GooseMode> {
    let mode = cliclack::select("Which approval mode would you like to configure?")
        .initial_value(GooseMode::Auto)
        .item(
            GooseMode::Auto,
            "Auto Mode",
            "Full file modification, extension usage, edit, create and delete files freely",
        )
        .item(
            GooseMode::Approve,
            "Approve Mode",
            "All tools, extensions and file modifications will require human approval",
        )
        .item(
            GooseMode::SmartApprove,
            "Smart Approve Mode",
            "Editing, creating, deleting files and using extensions will require human approval",
        )
        .item(
            GooseMode::Chat,
            "Chat Mode",
            "Chat without using tools, extensions, or file modification",
        )
        .interact()?;
    Ok(mode)
}

fn goose_mode_saved_message(mode: GooseMode) -> &'static str {
    match mode {
        GooseMode::Auto => "Set to Auto Mode - full file modification enabled",
        GooseMode::Approve => "Set to Approve Mode - all tools and modifications require approval",
        GooseMode::SmartApprove => "Set to Smart Approve Mode - modifications require approval",
        GooseMode::Chat => "Set to Chat Mode - no tools or modifications enabled",
    }
}

#[cfg(feature = "telemetry")]
pub fn configure_telemetry_dialog() -> anyhow::Result<()> {
    let config = Config::global();

    if std::env::var("GOOSE_TELEMETRY_OFF").is_ok() {
        let _ = cliclack::log::info(
            "Notice: GOOSE_TELEMETRY_OFF environment variable is set and will override the configuration here.",
        );
    }

    let current_choice = get_telemetry_choice();
    let current_status = match current_choice {
        Some(true) => "Enabled",
        Some(false) => "Disabled",
        None => "Not set",
    };

    let _ = cliclack::log::info(format!("Current telemetry status: {}", current_status));

    let enabled = cliclack::confirm("Share anonymous usage data to help improve Kory?")
        .initial_value(current_choice.unwrap_or(true))
        .interact()?;

    config.set_param(TELEMETRY_ENABLED_KEY, enabled)?;

    if enabled {
        cliclack::outro("Telemetry enabled - thank you for helping improve Kory!")?;
    } else {
        cliclack::outro("Telemetry disabled")?;
    }

    Ok(())
}

pub fn configure_markdown_dialog() -> anyhow::Result<()> {
    let config = Config::global();

    if std::env::var("GOOSE_CLI_MARKDOWN").is_ok() {
        let _ = cliclack::log::info(
            "Notice: GOOSE_CLI_MARKDOWN environment variable is set and will override the configuration here.",
        );
    }

    let current = config
        .get_param::<bool>("GOOSE_CLI_MARKDOWN")
        .unwrap_or(true);

    let enabled = cliclack::confirm("Render markdown as styled text in the CLI?")
        .initial_value(current)
        .interact()?;

    config.set_param("GOOSE_CLI_MARKDOWN", enabled)?;

    if enabled {
        cliclack::outro("Markdown rendering enabled.")?;
    } else {
        cliclack::outro("Markdown rendering disabled (raw markdown will be shown).")?;
    }

    Ok(())
}

pub fn configure_tool_output_dialog() -> anyhow::Result<()> {
    let config = Config::global();

    if std::env::var("GOOSE_CLI_MIN_PRIORITY").is_ok() {
        let _ = cliclack::log::info(
            "Notice: GOOSE_CLI_MIN_PRIORITY environment variable is set and will override the configuration here.",
        );
    }
    let tool_log_level = cliclack::select("Which tool output would you like to show?")
        .item("high", "High Importance", "")
        .item("medium", "Medium Importance", "Ex. results of file-writes")
        .item("all", "All (default)", "Ex. shell command output")
        .interact()?;

    match tool_log_level {
        "high" => {
            config.set_param("GOOSE_CLI_MIN_PRIORITY", 0.8)?;
            cliclack::outro("Showing tool output of high importance only.")?;
        }
        "medium" => {
            config.set_param("GOOSE_CLI_MIN_PRIORITY", 0.2)?;
            cliclack::outro("Showing tool output of medium importance.")?;
        }
        "all" => {
            config.set_param("GOOSE_CLI_MIN_PRIORITY", 0.0)?;
            cliclack::outro("Showing all tool output.")?;
        }
        _ => unreachable!(),
    };

    Ok(())
}

pub fn configure_keyring_dialog() -> anyhow::Result<()> {
    let config = Config::global();

    if std::env::var("GOOSE_DISABLE_KEYRING").is_ok() {
        let _ = cliclack::log::info(
            "Notice: GOOSE_DISABLE_KEYRING environment variable is set and will override the configuration here.",
        );
    }

    let currently_disabled = config.get_param::<String>("GOOSE_DISABLE_KEYRING").is_ok();

    let current_status = if currently_disabled {
        "Disabled (using file-based storage)"
    } else {
        "Enabled (using system keyring)"
    };

    let _ = cliclack::log::info(format!("Current secret storage: {}", current_status));
    let secrets_path = Paths::config_dir().join("secrets.yaml");
    let _ = cliclack::log::warning(format!(
        "Note: Disabling the keyring stores secrets in a plain text file ({})",
        secrets_path.display()
    ));

    let storage_option = cliclack::select("How would you like to store secrets?")
        .item(
            "keyring",
            "System Keyring (recommended)",
            "Use secure system keyring for storing secrets",
        )
        .item(
            "file",
            "File-based Storage",
            "Store secrets in a local file (useful when keyring access is restricted)",
        )
        .interact()?;

    match storage_option {
        "keyring" => {
            config.set_param("GOOSE_DISABLE_KEYRING", Value::String(String::new()))?;
            cliclack::outro("Secret storage set to system keyring (secure)")?;
            let _ =
                cliclack::log::info("You may need to restart kory for this change to take effect");
        }
        "file" => {
            config.set_param("GOOSE_DISABLE_KEYRING", Value::String("true".to_string()))?;
            cliclack::outro(format!(
                "Secret storage set to file ({}). Keep this file secure!",
                secrets_path.display(),
            ))?;
            let _ =
                cliclack::log::info("You may need to restart kory for this change to take effect");
        }
        _ => unreachable!(),
    };

    Ok(())
}

pub fn toggle_experiments_dialog() -> anyhow::Result<()> {
    let experiments = ExperimentManager::get_all()?;

    if experiments.is_empty() {
        cliclack::outro("No experiments supported yet.")?;
        return Ok(());
    }

    let enabled_experiments: Vec<&String> = experiments
        .iter()
        .filter(|(_, enabled)| *enabled)
        .map(|(name, _)| name)
        .collect();

    let selected = cliclack::multiselect(
        "enable experiments: (use \"space\" to toggle and \"enter\" to submit)",
    )
    .required(false)
    .items(
        &experiments
            .iter()
            .map(|(name, _)| (name, name.as_str(), MULTISELECT_VISIBILITY_HINT))
            .collect::<Vec<_>>(),
    )
    .initial_values(enabled_experiments)
    .interact()?;

    for name in experiments.iter().map(|(name, _)| name) {
        ExperimentManager::set_enabled(name, selected.iter().any(|&s| s.as_str() == name))?;
    }

    cliclack::outro("Experiments settings updated successfully")?;
    Ok(())
}

pub async fn configure_tool_permissions_dialog() -> anyhow::Result<()> {
    let mut extensions: Vec<String> = get_enabled_extensions()
        .into_iter()
        .map(|ext| ext.name().clone())
        .collect();
    extensions.push("platform".to_string());
    extensions.sort();

    let selected_extension_name = cliclack::select("Choose an extension to configure tools")
        .items(
            &extensions
                .iter()
                .map(|ext| (ext.clone(), ext.clone(), ""))
                .collect::<Vec<_>>(),
        )
        .filter_mode()
        .interact()?;

    let config = Config::global();
    let agent = Agent::new();

    let session = agent
        .config
        .session_manager
        .create_session(
            std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            "Tool Permission Configuration".to_string(),
            SessionType::Hidden,
            config.get_goose_mode().unwrap_or_default(),
        )
        .await?;

    let extension_config = get_extension_by_name(&selected_extension_name);
    if let Some(ext_config) = extension_config.as_ref() {
        agent
            .add_extension(ext_config.clone(), &session.id)
            .await
            .unwrap_or_else(|_| {
                println!(
                    "{} Failed to check extension: {}",
                    style("Error").red().italic(),
                    ext_config.name()
                );
            });
    } else {
        println!(
            "{} Configuration not found for extension: {}",
            style("Warning").yellow().italic(),
            selected_extension_name
        );
        return Ok(());
    }

    let permission_manager = PermissionManager::instance();
    let selected_tools = agent
        .list_tools(&session.id, Some(selected_extension_name.clone()))
        .await?
        .into_iter()
        .map(|tool| {
            ToolInfo::new(
                &tool.name,
                tool.description
                    .as_ref()
                    .map(|d| d.as_ref())
                    .unwrap_or_default(),
                get_parameter_names(&tool),
                permission_manager.get_user_permission(&tool.name),
            )
        })
        .collect::<Vec<ToolInfo>>();

    if selected_tools.is_empty() {
        cliclack::outro("No tools exposed by the selected extension.")?;
        return Ok(());
    }

    let tool_name = cliclack::select("Choose a tool to update permission")
        .items(
            &selected_tools
                .iter()
                .map(|tool| {
                    let first_description = tool
                        .description
                        .split('.')
                        .next()
                        .unwrap_or("No description available")
                        .trim();
                    (tool.name.clone(), tool.name.clone(), first_description)
                })
                .collect::<Vec<_>>(),
        )
        .filter_mode()
        .interact()?;

    let tool = selected_tools
        .iter()
        .find(|tool| tool.name == tool_name)
        .unwrap();

    let current_permission = match tool.permission {
        Some(PermissionLevel::AlwaysAllow) => "Always Allow",
        Some(PermissionLevel::AskBefore) => "Ask Before",
        Some(PermissionLevel::NeverAllow) => "Never Allow",
        None => "Not Set",
    };

    let permission = cliclack::select(format!(
        "Set permission level for tool {}, current permission level: {}",
        tool.name, current_permission
    ))
    .item(
        "always_allow",
        "Always Allow",
        "Allow this tool to execute without asking",
    )
    .item(
        "ask_before",
        "Ask Before",
        "Prompt before executing this tool",
    )
    .item(
        "never_allow",
        "Never Allow",
        "Prevent this tool from executing",
    )
    .interact()?;

    let (permission_label, new_permission) = match permission {
        "always_allow" => ("Always Allow", PermissionLevel::AlwaysAllow),
        "ask_before" => ("Ask Before", PermissionLevel::AskBefore),
        "never_allow" => ("Never Allow", PermissionLevel::NeverAllow),
        _ => unreachable!(),
    };

    permission_manager.update_user_permission(&tool.name, new_permission);

    cliclack::outro(format!(
        "Updated permission level for tool {} to {}.",
        tool.name, permission_label
    ))?;

    cliclack::outro(format!(
        "Changes saved to {}",
        permission_manager.get_config_path().display()
    ))?;

    Ok(())
}

fn configure_recipe_dialog() -> anyhow::Result<()> {
    let key_name = GOOSE_RECIPE_GITHUB_REPO_CONFIG_KEY;
    let config = Config::global();
    let default_recipe_repo = std::env::var(key_name)
        .ok()
        .or_else(|| config.get_param(key_name).unwrap_or(None));
    let mut recipe_repo_input =
        cliclack::input("Enter your recipe GitHub repo (owner/repo), e.g. my_org/kory-recipes:")
            .required(false);
    if let Some(recipe_repo) = default_recipe_repo {
        recipe_repo_input = recipe_repo_input.default_input(&recipe_repo);
    }
    let input_value: String = recipe_repo_input.interact()?;
    if input_value.trim().is_empty() {
        config.delete(key_name)?;
    } else {
        config.set_param(key_name, &input_value)?;
    }
    Ok(())
}

pub fn configure_max_turns_dialog() -> anyhow::Result<()> {
    let config = Config::global();

    let current_max_turns: u32 = config.get_param("GOOSE_MAX_TURNS").unwrap_or(1000);

    let max_turns_input: String =
        cliclack::input("Set maximum number of agent turns without user input:")
            .placeholder(&current_max_turns.to_string())
            .default_input(&current_max_turns.to_string())
            .validate(|input: &String| match input.parse::<u32>() {
                Ok(value) if value >= 1 => Ok(()),
                Ok(_) => Err("Value must be at least 1"),
                Err(_) => Err("Please enter a valid number"),
            })
            .interact()?;

    let max_turns: u32 = max_turns_input.parse()?;
    config.set_param("GOOSE_MAX_TURNS", max_turns)?;

    cliclack::outro(format!(
        "Set maximum turns to {} - Kory will ask for input after {} consecutive actions",
        max_turns, max_turns
    ))?;

    Ok(())
}

fn print_config_file_saved() -> anyhow::Result<()> {
    let config = Config::global();
    cliclack::outro(format!(
        "Configuration saved successfully to {}",
        config.path()
    ))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn test_config(temp_dir: &TempDir) -> Config {
        Config::new_with_file_secrets(
            temp_dir.path().join("config.yaml"),
            temp_dir.path().join("secrets.yaml"),
        )
        .unwrap()
    }

    fn no_prompt() -> anyhow::Result<GooseMode> {
        panic!("goose mode prompt should not be shown");
    }

    #[test]
    fn first_time_goose_mode_prompts_and_persists_selection() {
        let _guard = env_lock::lock_env([("GOOSE_MODE", None::<&str>)]);
        let temp_dir = TempDir::new().unwrap();
        let config = test_config(&temp_dir);

        configure_first_time_goose_mode(&config, || Ok(GooseMode::Approve)).unwrap();

        assert_eq!(
            test_config(&temp_dir).get_goose_mode().unwrap(),
            GooseMode::Approve
        );
    }

    #[test]
    fn first_time_goose_mode_skips_when_set_in_env() {
        let _guard = env_lock::lock_env([("GOOSE_MODE", Some("chat"))]);
        let temp_dir = TempDir::new().unwrap();
        let config = test_config(&temp_dir);

        configure_first_time_goose_mode(&config, no_prompt).unwrap();

        assert!(!temp_dir.path().join("config.yaml").exists());
    }

    #[test]
    fn first_time_goose_mode_keeps_existing_config_value() {
        let _guard = env_lock::lock_env([("GOOSE_MODE", None::<&str>)]);
        let temp_dir = TempDir::new().unwrap();
        let config = test_config(&temp_dir);
        config.set_goose_mode(GooseMode::SmartApprove).unwrap();

        configure_first_time_goose_mode(&config, no_prompt).unwrap();

        assert_eq!(config.get_goose_mode().unwrap(), GooseMode::SmartApprove);
    }

    #[test]
    fn apply_routing_patch_creates_config_and_preserves_router_accounts() {
        let _guard = env_lock::lock_env([("GOOSE_MODE", None::<&str>)]);
        let temp_dir = TempDir::new().unwrap();
        let router_yaml = temp_dir.path().join("router.yaml");
        let seat_dir = temp_dir.path().join("accounts/claude@seat1");
        std::fs::create_dir_all(&seat_dir).unwrap();

        std::fs::write(
            &router_yaml,
            format!(
                "router: auto\nagents:\n  - name: claude\n    accounts:\n      - name: seat1\n        priority: 1\n        reserve_capacity:\n          weekly: 15\n          session: 5\n        env:\n          - name: CLAUDE_CONFIG_DIR\n            value: {}\n",
                seat_dir.display()
            ),
        )
        .unwrap();

        apply_routing_patch(&router_yaml, |doc| {
            doc["router"] = json!("planner");
            let delegation = ensure_object(doc, "delegation");
            delegation.insert("enabled".to_string(), json!(true));
            delegation.insert("max_concurrent".to_string(), json!(6));
            let routers = ensure_object(doc, "routers");
            routers.insert("auto".to_string(), json!({ "cost_quality_tradeoff": 3.5 }));
            routers.insert(
                "planner".to_string(),
                json!({ "handoff": { "enabled": true } }),
            );
        })
        .unwrap();

        let reloaded = kory_router::config::Config::from_file(&router_yaml).unwrap();
        assert_eq!(reloaded.router.as_str(), "planner");
        assert_eq!(reloaded.delegation.max_concurrent, 6);
        assert!((reloaded.routers.auto.cost_quality_tradeoff - 3.5).abs() < f64::EPSILON);
        assert!(reloaded.routers.planner.handoff.enabled);

        let seat = reloaded
            .agents
            .iter()
            .find(|a| a.name == "claude@seat1")
            .expect("router-owned account preserved");
        assert_eq!(seat.account_priority, Some(1));
        assert!((seat.reserve_capacity.weekly - 15.0).abs() < f64::EPSILON);
        assert!((seat.reserve_capacity.session - 5.0).abs() < f64::EPSILON);
    }

    #[test]
    fn configure_menu_matches_expected_layout_and_descriptions() {
        let items = configure_menu_items();
        let labels: Vec<&str> = items.iter().map(|(_, label, _)| *label).collect();
        assert_eq!(
            labels,
            vec![
                "Configure Accounts",
                "Configure MCP Servers",
                "Toggle Extensions",
                "Remove Extension",
                "Kory Settings",
            ]
        );
        assert_eq!(
            items[4].2,
            "Set the kory mode, Tool Output, Tool Permissions, Experiment, kory recipe github repo and more"
        );
    }

    #[tokio::test]
    async fn configure_accounts_and_mcp_menus_match_login_and_mcp_flows() {
        struct ScriptedUi {
            choices: std::collections::VecDeque<Option<usize>>,
            reserves: std::collections::VecDeque<CliReserveInput>,
            seen_menus: Vec<(String, Vec<String>)>,
        }

        impl CliMenuUi for ScriptedUi {
            fn info(&mut self, _message: &str) {}
            fn success(&mut self, _message: &str) {}
            fn error(&mut self, _message: &str) {}
            fn select(&mut self, title: &str, options: &[String]) -> Option<usize> {
                self.seen_menus.push((title.to_string(), options.to_vec()));
                self.choices.pop_front().flatten()
            }
            fn prompt_code(&mut self, _prompt: &str) -> Result<Option<String>, String> {
                Ok(None)
            }
            fn prompt_reserve(
                &mut self,
                _title: &str,
                _current: f64,
                _allow_system_reset: bool,
            ) -> CliReserveInput {
                self.reserves.pop_front().unwrap_or(CliReserveInput::Cancel)
            }
        }

        let temp_dir = TempDir::new().unwrap();
        let router_yaml = temp_dir.path().join("router.yaml");
        let state_db = temp_dir.path().join("state.db");
        let seat_dir = temp_dir.path().join("accounts/claude@seat1");
        std::fs::create_dir_all(&seat_dir).unwrap();
        std::fs::write(
            &router_yaml,
            format!(
                "state_file: {}\nrouter: auto\nagents:\n  - name: claude\n    accounts:\n      - name: seat1\n        priority: 1\n        env:\n          - name: CLAUDE_CONFIG_DIR\n            value: {}\n",
                state_db.display(),
                seat_dir.display()
            ),
        )
        .unwrap();
        std::fs::write(
            temp_dir.path().join(".mcp.json"),
            r#"{"mcpServers":{"docs":{"url":"https://mcp.example.com/sse"}}}"#,
        )
        .unwrap();

        let cfg = kory_router::config::Config::from_file(&router_yaml).unwrap();
        let shared =
            kory_router::session::Shared::new_in_process(cfg, temp_dir.path().to_path_buf(), None)
                .unwrap();

        // 1: claude -> 1: claude@seat1 -> 4: Reserve Capacity (System) -> 1: Weekly -> 25% -> 3: Back -> 7: Back -> 7: Close
        let mut login_ui = ScriptedUi {
            choices: std::collections::VecDeque::from([
                Some(1),
                Some(1),
                Some(4),
                Some(1),
                Some(3),
                Some(7),
                Some(7),
            ]),
            reserves: std::collections::VecDeque::from([CliReserveInput::Percent(25)]),
            seen_menus: Vec::new(),
        };
        kory_router::accounts::cli_run_login_menu(&shared, temp_dir.path(), &mut login_ui)
            .await
            .unwrap();

        assert_eq!(login_ui.seen_menus[0].0, "Manage logins");
        assert!(login_ui.seen_menus[0].1[0].starts_with("claude (1 account)"));
        assert!(login_ui.seen_menus[1]
            .0
            .starts_with("claude: accounts in priority order"));
        assert!(login_ui.seen_menus[2].1.contains(&"Re-login".to_string()));
        assert!(login_ui.seen_menus[2]
            .1
            .contains(&"Reserve Capacity (System)".to_string()));

        let reloaded = kory_router::config::Config::from_file(&router_yaml).unwrap();
        let seat = reloaded
            .agents
            .iter()
            .find(|a| a.name == "claude@seat1")
            .unwrap();
        assert!((seat.reserve_capacity.weekly - 25.0).abs() < f64::EPSILON);

        // MCP menu: 1: docs -> 4/Back -> 2: Close
        let mut mcp_ui = ScriptedUi {
            choices: std::collections::VecDeque::from([Some(1), Some(3), Some(2)]),
            reserves: std::collections::VecDeque::new(),
            seen_menus: Vec::new(),
        };
        kory_router::mcp_menu::cli_run_mcp_menu(&shared, temp_dir.path(), &mut mcp_ui)
            .await
            .unwrap();
        assert!(mcp_ui.seen_menus[0].0.starts_with("MCP servers in "));
        assert!(mcp_ui.seen_menus[0].1[0].starts_with("docs:"));
        assert!(mcp_ui.seen_menus[1].1.contains(&"Sign in".to_string()));
        assert!(mcp_ui.seen_menus[1]
            .1
            .contains(&"Change account scope".to_string()));
    }
}
