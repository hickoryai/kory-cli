use anyhow::{anyhow, Result};
use console::style;
use goose::acp::ACP_CURRENT_MODEL;
use goose::config::base::CONFIG_YAML_NAME;
use goose::config::paths::Paths;
use goose::config::Config;
use goose::conversation::message::Message;
use goose::providers::router_acp::{
    parse_accounts, resolve_router_config, AccountState, KORY_PROVIDER_NAME,
};
use goose::session::session_manager::{DB_NAME, SESSIONS_FOLDER};
use goose_providers::errors::ProviderError;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

fn print_aligned(label: &str, value: &str, width: usize) {
    println!("  {:<width$} {}", label, value, width = width);
}

fn check_path_status(path: &Path) -> String {
    if path.exists() {
        "".to_string()
    } else {
        let mut current = path.parent();
        while let Some(parent) = current {
            if parent.exists() {
                return match fs::metadata(parent).map(|m| !m.permissions().readonly()) {
                    Ok(true) => style("missing (can create)").dim().to_string(),
                    Ok(false) => style("missing (read-only parent)").red().to_string(),
                    Err(_) => style("missing (cannot check)").red().to_string(),
                };
            }
            current = parent.parent();
        }
        style("missing (no writable parent)").red().to_string()
    }
}

struct ProviderCheckSuccess {
    elapsed: Duration,
}

enum ProviderCheckError {
    ProviderCreate(String),
    ProviderRequest(ProviderError),
}

async fn check_router() -> std::result::Result<ProviderCheckSuccess, ProviderCheckError> {
    let model_config =
        goose::model_config::model_config_from_user_config(KORY_PROVIDER_NAME, ACP_CURRENT_MODEL)
            .map_err(|e| ProviderCheckError::ProviderCreate(e.to_string()))?;

    let provider_client = goose::providers::create(KORY_PROVIDER_NAME, Vec::new())
        .await
        .map_err(|e| ProviderCheckError::ProviderCreate(e.to_string()))?;

    let test_msg = Message::user().with_text("Say 'ok'");
    let start = std::time::Instant::now();
    goose::session_context::with_session_id(
        Some("check".to_string()),
        provider_client.complete(&model_config, "", &[test_msg], &[]),
    )
    .await
    .map_err(ProviderCheckError::ProviderRequest)?;

    Ok(ProviderCheckSuccess {
        elapsed: start.elapsed(),
    })
}

pub async fn handle_info(verbose: bool, check: bool) -> Result<()> {
    let logs_dir = Paths::in_state_dir("logs");
    let sessions_dir = Paths::in_data_dir(SESSIONS_FOLDER);
    let sessions_db = sessions_dir.join(DB_NAME);
    let config = Config::global();
    let config_dir = Paths::config_dir();
    let config_yaml_file = config_dir.join(CONFIG_YAML_NAME);
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let (router_config_path, router_explicit) =
        resolve_router_config(config, &cwd).unwrap_or_else(|_| {
            (
                kory_router::project_config::user_path()
                    .unwrap_or_else(|_| PathBuf::from("~/.config/kory/router.yaml")),
                false,
            )
        });
    let router_cfg = if router_explicit {
        kory_router::config::Config::from_file(&router_config_path).ok()
    } else {
        kory_router::config::Config::load_or_default(&router_config_path).ok()
    };
    let router_state_db = router_cfg
        .as_ref()
        .map(|c| c.state_file.clone())
        .unwrap_or_else(kory_router::local_state::default_state_file);

    let paths = [
        ("Router config:", &router_config_path),
        ("Router state DB:", &router_state_db),
        ("CLI config yaml:", &config_yaml_file),
        ("Sessions DB (sqlite):", &sessions_db),
        ("Logs dir:", &logs_dir),
    ];

    let label_padding = paths.iter().map(|(l, _)| l.len()).max().unwrap_or(0) + 4;
    let path_padding = paths
        .iter()
        .map(|(_, p)| p.display().to_string().len())
        .max()
        .unwrap_or(0)
        + 4;

    println!("{}", style("Kory Version:").cyan().bold());
    print_aligned("Version:", env!("CARGO_PKG_VERSION"), label_padding);
    println!();

    println!("{}", style("Paths:").cyan().bold());
    for (label, path) in &paths {
        println!(
            "{:<label_padding$}{:<path_padding$}{}",
            label,
            path.display(),
            check_path_status(path)
        );
    }

    if let Some(cfg) = &router_cfg {
        println!("\n{}", style("Router Accounts:").cyan().bold());
        let status_bytes =
            serde_json::to_vec(&kory_router::account_usage::status(cfg)).unwrap_or_default();
        match parse_accounts(&status_bytes) {
            Ok(accounts) if !accounts.is_empty() => {
                for account in accounts {
                    let badge = match account.state {
                        AccountState::Available => style("available").green(),
                        AccountState::Paused => style("paused").yellow(),
                        AccountState::SignedOut => style("signed out").red(),
                    };
                    print_aligned(
                        &format!("{}:", account.id),
                        &format!("{} ({badge})", account.label),
                        label_padding,
                    );
                }
            }
            _ => {
                println!(
                    "  No connected accounts found. Run '{}' to sign in.",
                    style("kory configure").cyan()
                );
            }
        }
    }

    if verbose {
        println!("\n{}", style("Kory CLI Configuration:").cyan().bold());
        let values = config.all_values()?;
        if values.is_empty() {
            println!("  Using defaults");
        } else {
            let sorted_values: std::collections::BTreeMap<_, _> =
                values.iter().map(|(k, v)| (k.clone(), v.clone())).collect();

            if let Ok(yaml) = serde_yaml::to_string(&sorted_values) {
                for line in yaml.lines() {
                    println!("  {}", line);
                }
            }
        }
    }

    if check {
        println!("\n{}", style("Router Check:").cyan().bold());

        let result = check_router().await;
        match &result {
            Ok(success) => {
                print_aligned("Router:", KORY_PROVIDER_NAME, label_padding);
                print_aligned(
                    "Connection:",
                    &format!(
                        "{} (verified in {:.1}s)",
                        style("ok").green(),
                        success.elapsed.as_secs_f64()
                    ),
                    label_padding,
                );
            }
            Err(ProviderCheckError::ProviderCreate(error)) => {
                print_aligned(
                    "Router:",
                    &format!("{} {}", style("FAILED").red().bold(), error),
                    label_padding,
                );
                print_aligned(
                    "Hint:",
                    &format!(
                        "Connect at least one account with '{}'",
                        style("kory configure").cyan()
                    ),
                    label_padding,
                );
            }
            Err(ProviderCheckError::ProviderRequest(error)) => {
                print_aligned(
                    "Check:",
                    &format!("{} {}", style("FAILED").red().bold(), error),
                    label_padding,
                );
                print_aligned(
                    "Hint:",
                    &format!(
                        "Check account status with '{}' or run '{}'",
                        style("kory account-status").cyan(),
                        style("kory configure").cyan()
                    ),
                    label_padding,
                );
            }
        }

        if result.is_err() {
            return Err(anyhow!("router check failed"));
        }
    }

    Ok(())
}
