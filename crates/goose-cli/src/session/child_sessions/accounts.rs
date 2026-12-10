//! The account bar pinned above a router session's transcript: the account the session runs on
//! now on the left, MCP sign-ins and every router-acp account's status on the right, and under
//! them the divider, which is the context window's figures and fill.
//!
//! ```text
//!   ▶ claude: a@example.com (Personal Ultra) [5%/90% + 10%/100%]       ● datadog ■ buildkite  ● claude ⏸ claude x3
//!   25% opus-5.5 (100k/400k) [1M] ━━━━━━━━━━━━━━━━━━━━╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌
//! ```
//!
//! The context figures are measured against the point where the adapter compacts or kory hands
//! the context off (`agents[].compaction_percent` of the window), with the whole window in
//! brackets when that point is short of it. They turn amber at 80% and red at 99%, and can
//! pass 100% when a handoff lands late.
//!
//! Signed-in accounts are counted separately per provider and routing state: green `●` for
//! available accounts and amber `⏸` for paused accounts. Signed-out accounts are the only ones
//! named, in red (`■ claude: label`), and are not counted. MCP servers the router
//! signs in to are each named: green `●` signed in, red `■` signed out, amber `▲` degraded.
//! Servers with no sign-in (stdio) are not shown. They sit left of the accounts, or right-justified on a row of their own when the
//! first row has no room. Colors are true color, independent of the terminal's palette.
//! The data comes from router-acp's sanitized `account-status`, `mcp-status` and
//! `state-query v1 session` readers, polled off the render path.

use super::relay;
use goose::providers::router_acp::{
    AccountState, McpServerState, RouterAccount, RouterMcpServer, RouterSessionStatus,
    RouterStateSource,
};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio_util::task::AbortOnDropHandle;

const POLL: Duration = Duration::from_secs(1);
const ACCOUNTS_EVERY: u32 = 10;
const QUERY_TIMEOUT: Duration = Duration::from_secs(5);
const GREEN: &str = "\x1b[38;2;63;185;80m";
const AMBER: &str = "\x1b[38;2;210;153;34m";
const RED: &str = "\x1b[38;2;229;72;77m";
const GRAY: &str = "\x1b[38;2;139;148;158m";
const DEFAULT_FG: &str = "\x1b[39m";
const UP: &str = "●";
const PAUSED: &str = "⏸";
const DOWN: &str = "■";
const ACTIVE: &str = "▶";
const DEGRADED: &str = "▲";
/// MCP sign-ins change rarely and reading them can run the host's credential helper.
const MCP_EVERY: u32 = 30;

#[derive(Default)]
struct Snapshot {
    accounts: Vec<RouterAccount>,
    mcp: Vec<RouterMcpServer>,
    session: RouterSessionStatus,
}

impl Snapshot {
    fn lines(&self, context: Option<(usize, usize)>, cols: usize) -> Vec<String> {
        let context = context.or(self.session.context).map(|(used, limit)| {
            ContextUse::new(
                used,
                limit,
                self.session.compaction_percent,
                &self.session.model,
            )
        });
        header_lines(
            &self.accounts,
            self.session.agent.as_deref(),
            &self.mcp,
            context,
            cols,
        )
    }
}

/// Tokens in the context, the point where it is compacted or handed off, and the whole window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContextUse {
    pub model: String,
    pub used: usize,
    pub budget: usize,
    pub limit: usize,
}

impl ContextUse {
    pub fn new(used: usize, limit: usize, compaction_percent: Option<u8>, model: &str) -> Self {
        let percent = usize::from(compaction_percent.unwrap_or(100).clamp(1, 100));
        Self {
            model: model.to_string(),
            used,
            budget: limit.saturating_mul(percent) / 100,
            limit,
        }
    }

    fn percent(&self) -> usize {
        if self.budget == 0 {
            return 0;
        }
        ((self.used as f64 / self.budget as f64) * 100.0).round() as usize
    }

    fn color(&self) -> &'static str {
        match self.percent() {
            0..=79 => GREEN,
            80..=98 => AMBER,
            _ => RED,
        }
    }

    /// `25% opus-5.5 (100k/400k) [1M]`.
    fn text(&self) -> String {
        use super::dock::tokens;
        if self.limit == 0 {
            return format!("{GRAY}context unavailable");
        }
        let window = if self.budget < self.limit {
            format!(" [{}]", tokens(self.limit).replace(".0M", "M"))
        } else {
            String::new()
        };
        let model = if self.model.is_empty() {
            String::new()
        } else {
            format!(" {}", self.model)
        };
        format!(
            "{}{}%{GRAY}{model} ({}/{}){window}",
            self.color(),
            self.percent(),
            tokens(self.used),
            tokens(self.budget)
        )
    }

    /// The fill as a rule `width` columns wide.
    fn rule(&self, width: usize) -> String {
        let filled = (self.percent() * width).div_ceil(100).min(width);
        format!(
            "{}{}{GRAY}{}",
            self.color(),
            "━".repeat(filled),
            "╌".repeat(width - filled)
        )
    }

    /// The divider `width` columns wide: the figures, then the fill over the rest of the row.
    fn divider(&self, width: usize) -> String {
        let text = console::truncate_str(&self.text(), width, "…").into_owned();
        let bar = width.saturating_sub(console::measure_text_width(&text) + 1);
        if bar == 0 {
            return text;
        }
        let rule = if self.limit == 0 {
            "─".repeat(bar)
        } else {
            self.rule(bar)
        };
        format!("{text} {rule}")
    }
}

/// Polls the accounts while alive and draws them as the relay's header.
pub struct AccountBar {
    painter: relay::Painter,
    _poller: AbortOnDropHandle<()>,
}

impl AccountBar {
    pub fn start(
        source: RouterStateSource,
        session_id: String,
        context: impl Fn() -> Option<(usize, usize)> + Send + Sync + 'static,
    ) -> Self {
        let latest = Arc::new(Mutex::new(Snapshot::default()));
        let painted = latest.clone();
        let painter: relay::Painter = Arc::new(move |cols, _lines| {
            let context = context();
            let snapshot = painted.lock().unwrap();
            snapshot.lines(context, cols)
        });
        let poller = tokio::spawn(async move {
            let project = std::env::current_dir().unwrap_or_default();
            let mut polls = 0u32;
            loop {
                // Every reader runs on its refresh, so a sign-in, sign-out or limit anywhere
                // shows within one interval. A failed read keeps the last known state rather
                // than blanking the bar.
                if polls.is_multiple_of(ACCOUNTS_EVERY) {
                    if let Ok(accounts) = source.accounts(QUERY_TIMEOUT).await {
                        latest.lock().unwrap().accounts = accounts;
                    }
                }
                if let Ok(session) = source.session_status(&session_id, QUERY_TIMEOUT).await {
                    latest.lock().unwrap().session = session;
                }
                if polls.is_multiple_of(MCP_EVERY) {
                    if let Ok(mcp) = source.mcp_servers(&project, QUERY_TIMEOUT).await {
                        latest.lock().unwrap().mcp = mcp;
                    }
                }
                polls = polls.wrapping_add(1);
                relay::repaint();
                tokio::time::sleep(POLL).await;
            }
        });
        Self {
            painter,
            _poller: AbortOnDropHandle::new(poller),
        }
    }

    pub fn painter(&self) -> relay::Painter {
        self.painter.clone()
    }
}

/// The bar's rows for a terminal `cols` wide; none before any account is known. Like the
/// pane's rows, none reaches the last column, so the terminal never wraps one. The last row is
/// the divider, which is the context window's fill once that is known.
pub fn header_lines(
    accounts: &[RouterAccount],
    active: Option<&str>,
    mcp: &[RouterMcpServer],
    context: Option<ContextUse>,
    cols: usize,
) -> Vec<String> {
    if accounts.is_empty() || cols < 4 {
        return Vec::new();
    }
    // One leading space and the last column kept free.
    let width = cols - 2;
    let right = status_text(accounts);
    let mcp = mcp_text(mcp);
    let account = active
        .and_then(|id| accounts.iter().find(|account| account.id == id))
        .map(|account| {
            let figures = [&account.usage.session, &account.usage.weekly]
                .into_iter()
                .flatten()
                .map(|usage| format!("{}%/{}%", usage.percent, usage.max_percent))
                .collect::<Vec<_>>()
                .join(" + ");
            let usage = if figures.is_empty() {
                String::new()
            } else {
                format!(" [{figures}]")
            };
            let plan = account
                .plan
                .as_ref()
                .map(|plan| format!(" ({plan})"))
                .unwrap_or_default();
            format!(
                "{GREEN}{ACTIVE}{GRAY} {}: {}{plan}{usage}",
                account.provider, account.label
            )
        });
    let left = account.unwrap_or_default();
    let measure = console::measure_text_width;
    let left_width = measure(&left);
    let lead = left_width + usize::from(!left.is_empty());
    let mcp_fits = !mcp.is_empty() && lead + measure(&mcp) + 2 + measure(&right) <= width;
    let right = if mcp_fits {
        format!("{mcp}  {right}")
    } else {
        right
    };
    let line = if left_width >= width {
        console::truncate_str(&left, width, "…").into_owned()
    } else {
        let right = console::truncate_str(&right, width - lead, "…").into_owned();
        let gap = width - left_width - measure(&right);
        format!("{left}{}{right}", " ".repeat(gap))
    };
    let mut lines = vec![format!(" {line}")];
    if !mcp.is_empty() && !mcp_fits {
        let mcp = console::truncate_str(&mcp, width, "…").into_owned();
        lines.push(format!(" {}{mcp}", " ".repeat(width - measure(&mcp))));
    }
    let rule = match context {
        Some(context) => context.divider(width),
        None => "─".repeat(width),
    };
    lines.push(format!("{GRAY} {rule}{DEFAULT_FG}"));
    lines
}

/// Every MCP server by name behind its sign-in state.
fn mcp_text(servers: &[RouterMcpServer]) -> String {
    servers
        .iter()
        .map(|server| {
            let (color, icon) = match server.state {
                McpServerState::SignedIn => (GREEN, UP),
                McpServerState::SignedOut => (RED, DOWN),
                McpServerState::Degraded => (AMBER, DEGRADED),
            };
            format!("{color}{icon}{GRAY} {}", server.name)
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Per provider in the order first listed: available and paused counts separately,
/// then each signed-out account by name.
fn status_text(accounts: &[RouterAccount]) -> String {
    let mut providers: Vec<&str> = Vec::new();
    for account in accounts {
        if !providers.contains(&account.provider.as_str()) {
            providers.push(&account.provider);
        }
    }
    let mut parts = Vec::new();
    for provider in providers {
        let of: Vec<&RouterAccount> = accounts.iter().filter(|a| a.provider == provider).collect();
        for (state, color, icon) in [
            (AccountState::Available, GREEN, UP),
            (AccountState::Paused, AMBER, PAUSED),
        ] {
            let count = of.iter().filter(|a| a.state == state).count();
            match count {
                0 => {}
                1 => parts.push(format!("{color}{icon}{GRAY} {provider}")),
                _ => parts.push(format!("{color}{icon}{GRAY} {provider} x{count}")),
            }
        }
        for account in of.iter().filter(|a| a.state == AccountState::SignedOut) {
            parts.push(format!("{RED}{DOWN}{GRAY} {provider}: {}", account.label));
        }
    }
    parts.join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn account(id: &str, label: &str, state: AccountState) -> RouterAccount {
        RouterAccount {
            id: id.into(),
            provider: id.split('@').next().unwrap().into(),
            label: label.into(),
            plan: None,
            state,
            usage: Default::default(),
        }
    }

    fn fleet() -> Vec<RouterAccount> {
        vec![
            account("claude@1", "a@x.com", AccountState::Available),
            account("codex@1", "c@x.com", AccountState::Available),
            account("claude@2", "b@x.com", AccountState::SignedOut),
            account("claude@3", "d@x.com", AccountState::Available),
            account("grok@1", "g@x.com", AccountState::Available),
            account("claude@4", "e@x.com", AccountState::Paused),
            account("codex@2", "f@x.com", AccountState::Available),
            account("claude@5", "w@x.com", AccountState::Paused),
        ]
    }

    fn claude(states: [AccountState; 4]) -> Vec<RouterAccount> {
        states
            .iter()
            .enumerate()
            .map(|(i, state)| account(&format!("claude@{i}"), &format!("{i}@x.com"), *state))
            .collect()
    }

    fn plain(text: &str) -> String {
        console::strip_ansi_codes(text).into_owned()
    }

    #[test]
    fn available_and_paused_accounts_are_counted_and_signed_out_ones_are_named() {
        assert_eq!(
            plain(&status_text(&fleet())),
            "● claude x2 ⏸ claude x2 ■ claude: b@x.com ● codex x2 ● grok"
        );
    }

    #[test]
    fn a_routable_account_does_not_hide_paused_accounts() {
        use AccountState::{Available, Paused};
        let text = status_text(&claude([Available, Paused, Paused, Paused]));
        assert_eq!(
            text,
            format!("{GREEN}{UP}{GRAY} claude {AMBER}{PAUSED}{GRAY} claude x3")
        );
    }

    #[test]
    fn a_group_with_no_routable_account_is_paused_in_amber() {
        let text = status_text(&claude([AccountState::Paused; 4]));
        assert_eq!(plain(&text), "⏸ claude x4");
        assert!(text.starts_with(AMBER) && !text.contains(RED), "{text:?}");
    }

    #[test]
    fn a_signed_out_account_is_named_in_red_and_not_counted() {
        use AccountState::{Available, SignedOut};
        let text = status_text(&claude([Available, Available, SignedOut, Available]));
        assert_eq!(plain(&text), "● claude x3 ■ claude: 2@x.com");
        assert!(text.contains(&format!("{RED}{DOWN}")), "{text:?}");
    }

    #[test]
    fn a_provider_with_no_available_account_shows_only_its_names() {
        let text = status_text(&[account("grok@1", "g@x.com", AccountState::SignedOut)]);
        assert_eq!(console::strip_ansi_codes(&text), "■ grok: g@x.com");
    }

    #[test]
    fn the_active_account_is_on_the_left_and_status_is_right_justified() {
        let lines = header_lines(&fleet(), Some("claude@3"), &[], None, 120);
        assert_eq!(lines.len(), 2, "one text row and the rule, nothing more");
        let top = console::strip_ansi_codes(&lines[0]).into_owned();
        assert!(top.starts_with(" ▶ claude: d@x.com"), "{top}");
        assert!(top.ends_with("● grok"), "{top}");
        assert!(lines[0].contains(&format!("{GREEN}{ACTIVE}")));
        // Neither row reaches the last column, so the terminal never wraps it.
        assert_eq!(console::measure_text_width(&lines[0]), 119);
        assert!(lines[1].starts_with(GRAY));
        assert_eq!(console::measure_text_width(&lines[1]), 119);
    }

    #[test]
    fn a_narrow_terminal_shortens_the_status_and_keeps_the_active_account() {
        let lines = header_lines(&fleet(), Some("claude@3"), &[], None, 40);
        let top = console::strip_ansi_codes(&lines[0]).into_owned();
        assert!(console::measure_text_width(&top) < 40, "{top}");
        assert!(
            top.starts_with(" ▶ claude: d@x.com") && top.contains('…'),
            "{top}"
        );

        let accounts = [account(
            "claude@1",
            "alexandra.morris@company.com",
            AccountState::Available,
        )];
        for cols in [40, 41] {
            let lines = header_lines(&accounts, Some("claude@1"), &[], None, cols);
            let top = plain(&lines[0]);
            assert!(
                top.starts_with(" ▶ claude: alexandra.morris@company.com"),
                "{top}"
            );
            assert!(console::measure_text_width(&top) < cols);
        }
        let lines = header_lines(&accounts, Some("claude@1"), &[], None, 20);
        let top = plain(&lines[0]);
        assert!(top.starts_with(" ▶ claude:") && top.ends_with('…'), "{top}");
        assert!(console::measure_text_width(&top) < 20);
    }

    #[test]
    fn an_unrouted_session_shows_only_the_fleet_status() {
        assert!(header_lines(&[], Some("claude@1"), &[], None, 80).is_empty());
        for active in [None, Some("claude@9")] {
            let lines = header_lines(&fleet(), active, &[], None, 80);
            let top = console::strip_ansi_codes(&lines[0]).into_owned();
            assert!(!top.contains('▶'), "{top}");
            assert!(console::measure_text_width(&top) < 80, "{top}");
        }
    }

    #[test]
    fn a_legacy_antigravity_account_shows_as_gemini_and_still_matches_the_session() {
        let accounts = goose::providers::router_acp::parse_accounts(
            br#"{"accounts":[
            {"id":"antigravity@a","provider":"antigravity","label":"a@x.com","routing":{"available":true}},
            {"id":"gemini@b","provider":"gemini","label":"b@x.com","routing":{"available":true}}]}"#,
        )
        .unwrap();
        let top = plain(&header_lines(&accounts, Some("antigravity@a"), &[], None, 120)[0]);
        assert!(top.starts_with(" ▶ gemini: a@x.com "), "{top}");
        assert!(top.ends_with("● gemini x2"), "{top}");
        assert!(!top.contains("antigravity"), "{top}");
    }

    #[test]
    fn current_account_shows_session_usage_then_weekly_with_the_matching_reserve() {
        let accounts = goose::providers::router_acp::parse_accounts(
            br#"{"accounts":[
            {"id":"claude@a","label":"zane@chordzy.com","routing":{"available":true},
             "reserveCapacity":{"session":20,"weekly":10},"usage":{"windows":[
                {"id":"weekly","percent":92,"reserveKind":"weekly"},
                {"id":"session","percent":45,"reserveKind":"session"},
                {"id":"weekly_scoped","percent":99,"scope":"Opus","reserveKind":"weekly"}]}},
            {"id":"codex@b","routing":{"available":true},
             "reserveCapacity":{"session":20,"weekly":15},"usage":{"windows":[
                {"id":"primary","percent":34,"reserveKind":"weekly"},
                {"id":"secondary","percent":12,"reserveKind":"weekly"},
                {"id":"member","percent":99,"reserveKind":null}]}},
            {"id":"claude@c","routing":{"available":true},"usage":{"windows":[
                {"id":"session","percent":0,"reserveKind":"session"},
                {"id":"weekly","percent":60,"reserveKind":"weekly"}]}},
            {"id":"grok@d","routing":{"available":true}}]}"#,
        )
        .unwrap();
        for (id, label) in [
            ("claude@a", "claude: zane@chordzy.com [45%/80% + 92%/90%]"),
            ("codex@b", "codex: codex@b [34%/85%]"),
            ("claude@c", "claude: claude@c [0%/100% + 60%/100%]"),
            ("grok@d", "grok: grok@d"),
        ] {
            let lines = header_lines(&accounts, Some(id), &[], None, 120);
            let top = plain(&lines[0]);
            assert!(top.starts_with(&format!(" ▶ {label} ")), "{top}");
            assert!(top.ends_with("● grok"), "{top}");
            assert_eq!(console::measure_text_width(&top), 119);
        }
    }

    #[test]
    fn gemini_shows_both_windows_and_omits_a_missing_session_window() {
        let accounts = goose::providers::router_acp::parse_accounts(
            br#"{"accounts":[
            {"id":"gemini@both","label":"zaneclaes@gmail.com","plan":"Personal Ultra",
             "routing":{"available":true},"reserveCapacity":{"session":10,"weekly":0},
             "usage":{"windows":[
                {"id":"gemini-weekly","percent":10,"reserveKind":"weekly"},
                {"id":"gemini-5h","percent":5,"reserveKind":"session"}]}},
            {"id":"gemini@weekly","label":"weekly@example.com","plan":"Pro",
             "routing":{"available":true},"reserveCapacity":{"session":20,"weekly":5},
             "usage":{"windows":[
                {"id":"gemini-weekly","percent":9,"reserveKind":"weekly"}]}},
            {"id":"gemini@unknown","label":"unknown@example.com","plan":"Pro",
             "routing":{"available":true},"usage":{"windows":[
                {"id":"gemini-5h","percent":-1,"reserveKind":"session"},
                {"id":"gemini-weekly","percent":null,"reserveKind":"weekly"}]}}
        ]}"#,
        )
        .unwrap();
        for (id, expected) in [
            (
                "gemini@both",
                "gemini: zaneclaes@gmail.com (Personal Ultra) [5%/90% + 10%/100%]",
            ),
            ("gemini@weekly", "gemini: weekly@example.com (Pro) [9%/95%]"),
            ("gemini@unknown", "gemini: unknown@example.com (Pro)"),
        ] {
            let lines = header_lines(&accounts, Some(id), &[], None, 120);
            let top = plain(&lines[0]);
            assert!(top.starts_with(&format!(" ▶ {expected} ")), "{top}");
            assert!(top.ends_with("● gemini x3"), "{top}");
            assert_eq!(top.contains('['), id != "gemini@unknown");
        }
    }

    #[test]
    fn child_header_uses_its_own_account_model_context_and_compaction_threshold() {
        let accounts = goose::providers::router_acp::parse_accounts(
            br#"{"accounts":[
            {"id":"gemini@parent","label":"parent@example.com","plan":"Ultra",
             "routing":{"available":true},"usage":{"windows":[
                {"id":"gemini-weekly","percent":9,"reserveKind":"weekly"}]}},
            {"id":"claude@child","label":"child@example.com","plan":"Max",
             "routing":{"available":true},"reserveCapacity":{"session":10,"weekly":0},
             "usage":{"windows":[
                {"id":"session","percent":5,"reserveKind":"session"},
                {"id":"weekly","percent":10,"reserveKind":"weekly"}]}}
        ]}"#,
        )
        .unwrap();
        let parent = Snapshot {
            accounts: accounts.clone(),
            session: RouterSessionStatus {
                agent: Some("gemini@parent".into()),
                model: "neon-4.0".into(),
                context: Some((165_000, 1_000_000)),
                compaction_percent: Some(50),
            },
            ..Default::default()
        };
        let mut child = Snapshot {
            accounts,
            session: RouterSessionStatus {
                agent: Some("claude@child".into()),
                model: "opus-5.5".into(),
                context: Some((32_000, 200_000)),
                compaction_percent: Some(80),
            },
            ..Default::default()
        };
        let original = parent.lines(Some((170_000, 1_000_000)), 120);
        let lines = child.lines(None, 120);
        assert!(
            plain(&lines[0]).starts_with(" ▶ claude: child@example.com (Max) [5%/90% + 10%/100%] ")
        );
        assert!(plain(&lines[1]).starts_with(" 20% opus-5.5 (32k/160k) [200k] "));
        assert!(plain(&original[1]).starts_with(" 34% neon-4.0 (170k/500k) [1M] "));
        child.session.context = Some((48_000, 200_000));
        assert!(plain(&child.lines(None, 120)[1]).starts_with(" 30% opus-5.5 (48k/160k) [200k] "));
        assert_eq!(parent.lines(Some((170_000, 1_000_000)), 120), original);
        child.session = RouterSessionStatus::default();
        let missing = child.lines(None, 120);
        assert!(!plain(&missing[0]).contains('▶'));
        assert!(!plain(&missing[1]).contains('%'));
        for cols in [4, 20, 40, 80] {
            assert!(parent
                .lines(None, cols)
                .iter()
                .all(|line| console::measure_text_width(line) < cols));
        }
    }

    #[test]
    fn the_context_and_its_fill_are_the_divider() {
        let accounts = goose::providers::router_acp::parse_accounts(
            br#"{"accounts":[{"id":"claude","label":"zane@chordzy.com","plan":"Personal Max",
             "routing":{"available":true},"reserveCapacity":{"session":20,"weekly":3},
             "usage":{"windows":[{"id":"session","percent":29,"reserveKind":"session"}]}}]}"#,
        )
        .unwrap();
        let context = ContextUse::new(100_000, 1_000_000, Some(40), "opus-5.5");
        let lines = header_lines(&accounts, Some("claude"), &[], Some(context), 120);
        let top = plain(&lines[0]);
        assert!(
            top.starts_with(" ▶ claude: zane@chordzy.com (Personal Max) [29%/80%] "),
            "{top}"
        );
        let divider = plain(&lines[1]);
        assert_eq!(
            divider,
            format!(
                " 25% opus-5.5 (100k/400k) [1M] {}{}",
                "━".repeat(22),
                "╌".repeat(66)
            )
        );
        assert_eq!(console::measure_text_width(&divider), 119);
        assert!(lines[1].contains(&format!("{GREEN}━")), "{:?}", lines[1]);
    }

    #[test]
    fn a_window_with_no_earlier_compaction_point_is_not_repeated() {
        let context = ContextUse::new(232_000, 258_000, None, "sol-6.2");
        assert_eq!(plain(&context.text()), "90% sol-6.2 (232k/258k)");
        assert!(context.rule(10).starts_with(AMBER));
        assert_eq!(plain(&context.rule(10)), "━━━━━━━━━╌");
    }

    #[test]
    fn the_fill_warns_near_the_compaction_point_and_counts_past_it() {
        let at = |used| ContextUse::new(used, 1_000_000, Some(40), "neon-4.0");
        assert!(at(316_000).rule(10).starts_with(GREEN));
        assert!(at(320_000).rule(10).starts_with(AMBER));
        assert!(at(392_000).rule(10).starts_with(AMBER));
        assert!(at(396_000).rule(10).starts_with(RED));
        // A handoff can land late, so use runs past the budget.
        let over = at(500_000);
        assert_eq!(plain(&over.text()), "125% neon-4.0 (500k/400k) [1M]");
        assert!(over.text().starts_with(RED));
        assert_eq!(plain(&over.rule(10)), "━━━━━━━━━━");
    }

    fn mcp(name: &str, state: McpServerState) -> RouterMcpServer {
        RouterMcpServer {
            name: name.into(),
            state,
        }
    }

    fn chordzy_mcp() -> Vec<RouterMcpServer> {
        vec![
            mcp("buildkite", McpServerState::SignedOut),
            mcp("datadog", McpServerState::SignedIn),
            mcp("search-console", McpServerState::Degraded),
        ]
    }

    const CHORDZY_MCP: &str = "■ buildkite ● datadog ▲ search-console";

    #[test]
    fn mcp_sign_ins_sit_left_of_the_accounts_when_the_row_has_room() {
        let lines = header_lines(&fleet(), Some("claude@3"), &chordzy_mcp(), None, 200);
        assert_eq!(lines.len(), 2);
        let top = plain(&lines[0]);
        assert!(top.starts_with(" ▶ claude: d@x.com "), "{top}");
        assert!(
            top.ends_with(&format!(
                "{CHORDZY_MCP}  ● claude x2 ⏸ claude x2 ■ claude: b@x.com ● codex x2 ● grok"
            )),
            "{top}"
        );
        assert_eq!(console::measure_text_width(&top), 199);
        assert!(lines[0].contains(&format!("{RED}{DOWN}{GRAY} buildkite")));
        assert!(lines[0].contains(&format!("{AMBER}{DEGRADED}{GRAY} search-console")));
    }

    #[test]
    fn mcp_sign_ins_take_a_right_justified_row_of_their_own_when_the_first_is_full() {
        let lines = header_lines(&fleet(), Some("claude@3"), &chordzy_mcp(), None, 100);
        assert_eq!(lines.len(), 3, "accounts, MCP, then the rule");
        let top = plain(&lines[0]);
        assert!(top.ends_with("● grok") && !top.contains("datadog"), "{top}");
        let second = plain(&lines[1]);
        assert_eq!(second.trim_start(), CHORDZY_MCP);
        assert_eq!(console::measure_text_width(&second), 99);
        assert_eq!(console::measure_text_width(&lines[2]), 99);
    }

    #[test]
    fn mcp_servers_with_no_sign_in_are_left_out() {
        let servers = goose::providers::router_acp::parse_mcp_servers(&serde_json::json!({
            "servers": [
                {"name": "datadog", "state": "signed-in"},
                {"name": "buildkite", "state": "signed-out"},
                {"name": "chrome-devtools", "handling": "pass-through (stdio)"},
            ]
        }));
        assert_eq!(plain(&mcp_text(&servers)), "● datadog ■ buildkite");
    }
}
