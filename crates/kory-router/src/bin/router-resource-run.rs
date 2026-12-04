//! Guard standalone builds/tools too, including monitor work outside an agent session.
//! Kept independent of the router library so bootstrap needs only libc, not the router build.
#[path = "../resource_guard.rs"]
mod resource_guard;

fn main() -> std::io::Result<()> {
    let mut args: Vec<String> = std::env::args().collect();
    if let Some(result) = resource_guard::internal_entry(&args) {
        return result;
    }
    let inherit_group = args.get(1).map(String::as_str) == Some("--inherit-group");
    if inherit_group {
        args.remove(1);
    }
    if args.get(1).map(String::as_str) != Some("--") || args.len() < 3 {
        return Err(std::io::Error::other(
            "usage: router-resource-run -- <command> [arguments]",
        ));
    }
    resource_guard::run_subcommand(inherit_group, &args[2..])
}
