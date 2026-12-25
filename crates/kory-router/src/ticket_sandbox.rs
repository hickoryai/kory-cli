//! `kory router ticket-launch`: the sandbox that `ticket_dispatch.launcher`
//! names. The router side of the handshake is `ticket_launch`.
//!
//! One launch is four processes:
//!
//! - `outside`: checks the request, marks the checkout, then stays outside as
//!   the only way in and out: it forwards the router's loopback ports and owns
//!   slirp4netns. Its death ends the sandbox.
//! - slirp4netns: the outbound network.
//! - PID 1 of the sandbox (`inside`): builds the mounts, drops everything, reaps.
//! - the adapter: checks from inside, prints the confirmation, and becomes the
//!   agent.
//!
//! Host details are arguments. Nothing here knows Kory Code or Kory Source.

use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};

#[cfg(target_os = "linux")]
mod inside;
#[cfg(target_os = "linux")]
mod marker;
#[cfg(target_os = "linux")]
mod outside;
#[cfg(target_os = "linux")]
mod sys;

#[cfg(target_os = "linux")]
pub(crate) use inside::SYSTEM;

pub const COMMAND: &str = "ticket-launch";

#[derive(clap::Args, Debug, Clone)]
pub struct LaunchArgs {
    /// Folder for the used-checkout marks and router records. Never visible inside.
    #[arg(long)]
    marker_dir: PathBuf,
    /// Folder whose direct children are the checkouts a ticket may use.
    #[arg(long)]
    checkout_root: PathBuf,
    /// The router's own `<state dir>/planner-workspaces`.
    #[arg(long)]
    planner_workspaces: PathBuf,
    /// The one adapter command allowed, exactly as the router configures it.
    #[arg(long)]
    adapter: String,
    /// Path of slirp4netns.
    #[arg(long)]
    slirp4netns: PathBuf,
    /// Path of iproute2's `ip`.
    #[arg(long)]
    ip: PathBuf,
    /// Public IPv4 address of the DNS server the sandbox uses.
    #[arg(long, value_parser = public_address)]
    resolver: Ipv4Addr,
    /// A folder no ticket may use, or a link to it. Resolved at every launch,
    /// because the link may move. Repeatable.
    #[arg(long = "refuse-checkout", value_name = "PATH")]
    refuse_checkout: Vec<PathBuf>,
    /// Another environment variable the agent receives. Repeatable.
    #[arg(long = "pass-env", value_name = "NAME")]
    pass_env: Vec<String>,
    /// The router's state database, found in the router's environment.
    #[arg(long, hide = true)]
    state: Option<PathBuf>,
}

fn public_address(text: &str) -> Result<Ipv4Addr, String> {
    let address: Ipv4Addr = text.parse().map_err(|_| "not an IPv4 address")?;
    let [a, b, ..] = address.octets();
    let reserved = address.is_private()
        || address.is_loopback()
        || address.is_link_local()
        || address.is_documentation()
        || (a == 100 && (64..128).contains(&b))
        || (a == 198 && (18..20).contains(&b))
        || a == 0
        || a >= 224;
    if reserved {
        return Err("must be a public address".into());
    }
    Ok(address)
}

/// The path of a program as `/proc/<pid>/exe` shows it, without the suffix of a
/// file that has been replaced since.
pub(crate) fn without_deleted(exe: &Path) -> PathBuf {
    exe.to_str()
        .and_then(|exe| exe.strip_suffix(" (deleted)"))
        .map_or_else(|| exe.to_owned(), PathBuf::from)
}

/// Run the launcher when `args` ask for it. Called before any thread exists,
/// because a process with threads cannot enter a new user namespace.
pub fn entry(args: &[String]) -> Option<anyhow::Result<()>> {
    let at = 1 + usize::from(args.get(1).map(String::as_str) == Some("router"));
    if args.get(at).map(String::as_str) != Some(COMMAND) {
        return None;
    }
    #[derive(clap::Parser)]
    #[command(name = "kory router ticket-launch")]
    struct Launch {
        #[command(flatten)]
        args: LaunchArgs,
    }
    let launch = <Launch as clap::Parser>::parse_from(&args[at..]);
    #[cfg(target_os = "linux")]
    {
        let Err(refused) = outside::run(launch.args);
        // The router logs only an adapter's ERROR lines.
        eprintln!("ERROR ticket launch refused: {refused:#}");
        // It also stops reading them when this process ends.
        std::thread::sleep(std::time::Duration::from_millis(200));
        std::process::exit(1);
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = launch.args;
        Some(Err(anyhow::anyhow!("ticket-launch needs Linux")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_replaced_program_keeps_its_path() {
        for (link, path) in [
            ("/bin/kory", "/bin/kory"),
            ("/bin/kory (deleted)", "/bin/kory"),
            ("/bin/kory (deleted) (deleted)", "/bin/kory (deleted)"),
        ] {
            assert_eq!(without_deleted(Path::new(link)), Path::new(path));
        }
    }

    #[test]
    fn only_a_public_resolver_is_accepted() {
        for address in ["8.8.8.8", "1.1.1.1", "100.128.0.1", "172.32.0.1"] {
            assert!(public_address(address).is_ok(), "{address}");
        }
        for address in [
            "10.0.2.3",
            "127.0.0.53",
            "169.254.169.254",
            "172.16.0.1",
            "192.168.1.1",
            "100.64.0.1",
            "0.0.0.0",
            "224.0.0.1",
            "255.255.255.255",
            "2001:4860:4860::8888",
            "dns.google",
        ] {
            assert!(public_address(address).is_err(), "{address}");
        }
    }
}
