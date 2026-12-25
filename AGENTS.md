# AGENTS Instructions

`kory-cli` (`kory`, Hickory AI's fork of `goose`) is an AI agent framework in Rust with CLI and Electron desktop interfaces and a built-in ACP session router (`crates/kory-router`).

## Contribution Workflow

The issue is the source of truth for work intended for an upstream pull request. Track issue status on the [Goose Issues board](https://github.com/orgs/aaif-goose/projects/1).

- Before implementing an issue for a pull request, confirm that it is on the board with Status **Ready**.
- Do not implement issues in **Inbox**, **Needs info**, or **Accepted / design**. Help resolve the issue discussion instead.
- Read the agreed design, constraints, non-goals, and verification plan before changing code.
- Keep the implementation within the issue's agreed scope.
- If implementation reveals a material design change, return to the issue before continuing.
- Every external pull request must link the Ready issue it implements and explain how the verification plan was performed.
- Structure new issues on the matching template in `.github/ISSUE_TEMPLATE/` and set the issue type (e.g. Bug, Feature). `gh issue create` does not apply templates automatically.

Maintainer-directed work, urgent security fixes, release automation, and local or exploratory changes do not require a Ready issue.

## MCP Server Directory

goose is retiring its project-specific MCP server directory in favor of the [official MCP Registry](https://github.com/modelcontextprotocol/registry) and its `server.json` format.

- Do not add new third-party servers to `documentation/static/servers.json`; these contributions are no longer accepted.
- Direct server authors to publish to the official MCP Registry instead.
- Treat the existing goose directory as legacy data while registry-backed discovery and installation are implemented.
- Changes that maintain, migrate, or remove existing directory entries are allowed when they support the migration and are within an approved issue's scope.

See [Discussion #10830](https://github.com/aaif-goose/goose/discussions/10830) for the decision and migration direction.

## GitHub Communication

Write issue and pull request comments for humans, not as exhaustive work logs.

- Lead with the conclusion or action needed.
- Keep comments concise; do not repeat context already present in the thread.
- Use short paragraphs or bullets, and include implementation details only when they affect a decision or review.
- Prefer one clear summary over multiple incremental comments.

## Setup
```bash
source bin/activate-hermit
./scripts/install-git-hooks.sh  # once per clone; blocks commits that default to a model version
cargo build
```

On macOS, set `OPENSSL_ROOT_DIR="$(brew --prefix openssl@3)"` before cargo builds so llama.cpp does not pick up OpenSSL 4 headers (see CONTRIBUTING.md, "macOS: point the llama.cpp build at OpenSSL 3").

## Commands

### Build
```bash
cargo build                   # debug
cargo build --release         # release  
just release-binary           # release binary
```

### Test
```bash
export GOOSE_DISABLE_KEYRING=1  # avoid system keyring prompts
cargo test                   # all tests
cargo test -p kory-router    # router unit + protocol + planner tests
cargo test -p goose          # core agent crate
cargo test -p goose-cli      # CLI + unified router integration tests
cargo test --package goose --test mcp_integration_test
just record-mcp-tests        # record MCP
just update-models --validate-only  # validate router model catalogs
```

### Lint/Format
```bash
cargo fmt
cargo clippy --all-targets -- -D warnings
```

### UI
```bash
just run-ui                  # start desktop
cd ui/desktop && pnpm run typecheck
cd ui/desktop && pnpm test   # test UI
```

## Structure
```
crates/             # Rust workspace members — see root Cargo.toml (`members = ["crates/*"]`)
crates/kory-router/ # Built-in ACP session router (see crates/kory-router/AGENTS.md for router invariants)
ui/desktop/         # Electron app
ui/text/            # deprecated ACP TUI (see ui/text/README.md)
```

Some workspace crates, including those that make up the GDK, are published to crates.io and expose public APIs. The authoritative list of GDK crates is the `release = true`, `version_group = "gdk"` package set in `release-plz.toml`, which drives the GDK release; run `python3 crates/goose-sdk/scripts/gdk-release.py crates` to print it. Other crates, such as `goose` and `goose-cli`, do not provide stable public APIs; their `pub` items are internal implementation details and may change without notice.

## Development Loop

Every change must be formatted, built, tested as appropriate, installed locally, and pushed to a pull request before the task is complete. These steps are required by default; do not wait for a separate request to build, test, install, or open/update a PR. Preserve unrelated local edits and keep the PR scoped to the requested work.

```bash
# 1. source bin/activate-hermit
# 2. On macOS: export OPENSSL_ROOT_DIR="$(brew --prefix openssl@3)"
# 3. Make changes
# 4. cargo fmt
# 5. GOOSE_DISABLE_KEYRING=1 cargo test -p <affected-crate>
# 6. cargo clippy --all-targets -- -D warnings
# 7. cargo build --locked --release -p goose-cli --bin kory
# 8. Install target/release/kory to the active kory location using an atomic rename
# 9. Verify the installed binary with kory --version and kory --help
# 10. Commit the changes, push a branch, and open or update a pull request
```

Record the validation performed in the PR. If a required step fails, resolve it or report the concrete blocker; do not describe the task as complete while a required step remains unfinished. Opening a PR does not authorize merging it.

## Rules

- Test: Prefer tests/ folder, e.g. crates/goose/tests/
- Test: When adding features, update goose-self-test.yaml, rebuild, then run `goose run --recipe goose-self-test.yaml` to validate
- Error: Use anyhow::Result
- Provider: Implement Provider trait see providers/base.rs
- MCP: Extensions in crates/goose-mcp/
- Models: Defaults name a model (`claude/opus`, `*terra*`), never a version (`claude-opus-4-6`); see crates/kory-router/AGENTS.md
- UI Desktop: Use ACP SDK types or local `src/types/*` types. Do not import generated OpenAPI types/client code from `ui/desktop/src/api`

## Code Quality

- Comments: Write self-documenting code - prefer clear names over comments
- Comments: Never add comments that restate what code does
- Comments: Only comment for complex algorithms, non-obvious business logic, or "why" not "what"
- Simplicity: Don't make things optional that don't need to be - the compiler will enforce
- Simplicity: Booleans should default to false, not be optional
- Errors: Don't add error context that doesn't add useful information (e.g., `.context("Failed to X")` when error already says it failed)
- Simplicity: Avoid overly defensive code - trust Rust's type system
- Logging: Clean up existing logs, don't add more unless for errors or security events

## Never

- Never: Recreate `ui/desktop/src/api` or add `@hey-api/openapi-ts` to `ui/desktop`
- Cargo.toml: For human-authored dependency changes, use `cargo add` instead of manually editing dependency entries unless there is a specific reason not to.
- Cargo.toml: Automated dependency bump PRs are exempt; when manual edits are necessary, keep `Cargo.lock` consistent.
- Never: Skip cargo fmt
- Never: Merge without running clippy
- Never: Comment self-evident operations (`// Initialize`, `// Return result`), getters/setters, constructors, or standard Rust idioms
- Never: Overwrite a live binary in place (e.g. `cp`/`fs.copyFileSync` onto an existing executable) - unlink or atomic-rename the destination first, otherwise macOS SIGKILLs running processes with "Code Signature Invalid"

## Entry Points
- CLI: crates/goose-cli/src/main.rs (`kory`, sole CLI binary; exposes router commands directly and under `kory router`)
- Router: crates/kory-router/src/session.rs (`serve_shared`, run in-process by `crates/goose/src/providers/router_acp.rs`)
- Credentials: crates/kory-router/src/credentials.rs (sole canonical writer for provider seat credentials)
- UI: ui/desktop/src/main.ts
- Agent: crates/goose/src/agents/agent.rs

<!-- kory-source:begin -->
# Kory Source rules

Kory Source installs this section and the hooks that go with it. Change them in
the Kory Source repository, not here.

- When a person states a rule, preference or decision that should outlast this
  chat, record it with the Kory Source `put_decision` tool. An agent memory file
  is not a record: it stays on one machine.
- Pass the person's exact words as `quote` only if they said them in this chat.
  Otherwise leave `quote` out, so the record stays the agent's own.
- If you also save a memory file, put `Memory file: <file name>` on its own line
  of the decision's body.
- Say that a rule is saved only after `put_decision` succeeds. If it fails or is
  not available, keep the memory file and say in one plain line that the Kory
  Source save failed.
- Before you offer `Create EPIC` or file a ticket, check the exact text with the
  Kory Source `check_text_decisions` tool. A hook refuses text with no clean check.
- Do not edit or delete the installed files. If a session starts with a report
  that they are missing or old, tell the person.
<!-- kory-source:end -->
