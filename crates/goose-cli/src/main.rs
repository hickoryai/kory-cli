#![recursion_limit = "256"]

use anyhow::Result;
use goose_cli::cli::cli;

/// Enable ANSI/VT escape sequence processing on Windows Console Host.
#[cfg(windows)]
fn enable_windows_vt_processing() {
    let _ = console::Term::stdout().features().colors_supported();
    let _ = console::Term::stderr().features().colors_supported();
}

async fn run() -> Result<()> {
    let result = cli().await;

    #[cfg(feature = "otel")]
    if goose::otel::otlp::is_otlp_initialized() {
        goose::otel::otlp::shutdown_otlp();
    }

    result
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    if let Some(result) = kory_router::resource_guard::internal_entry(&args) {
        return result.map_err(Into::into);
    }
    if let Some(result) = kory_router::ticket_sandbox::entry(&args) {
        return result;
    }

    if let Some(stem) = args
        .first()
        .and_then(|arg0| std::path::Path::new(arg0).file_stem())
        .and_then(|stem| stem.to_str())
    {
        if stem == "router-acp" {
            return kory_router::cli::main_entry();
        }
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        if stem == "router-resource-run" {
            let mut rest = args;
            let inherit_group = rest.get(1).map(String::as_str) == Some("--inherit-group");
            if inherit_group {
                rest.remove(1);
            }
            if rest.get(1).map(String::as_str) != Some("--") || rest.len() < 3 {
                anyhow::bail!("usage: router-resource-run [--inherit-group] -- <command> [args]");
            }
            return kory_router::resource_guard::run_subcommand(inherit_group, &rest[2..])
                .map_err(Into::into);
        }
    }

    #[cfg(windows)]
    enable_windows_vt_processing();

    let handle = std::thread::Builder::new()
        .name("kory-cli-main".to_string())
        .stack_size(8 * 1024 * 1024)
        .spawn(|| {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .expect("Failed to build Tokio runtime");
            let result = runtime.block_on(run());
            runtime.shutdown_timeout(std::time::Duration::from_secs(2));
            result
        })
        .map_err(|e| anyhow::anyhow!("Failed to spawn kory main thread: {}", e))?;

    handle
        .join()
        .map_err(|_| anyhow::anyhow!("kory main thread panicked"))?
}
