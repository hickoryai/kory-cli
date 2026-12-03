//! The account bar pinned above a router session's transcript: every router-acp account's
//! status on the right, the account the session runs on now on the left, a white rule under
//! them.
//!
//! ```text
//!   ▶ claude: a@example.com (45%/80%)              ● claude ⏸ claude x3 ■ claude: b@example.com
//!   ─────────────────────────────────────────────────────────────────────────────────────────
//! ```
//!
//! Signed-in accounts are counted separately per provider and routing state: green `●` for
//! available accounts and amber `⏸` for paused accounts. Signed-out accounts are the only ones
//! named, in red (`■ claude: label`), and are not counted. Colors are true color, independent
//! of the terminal's palette.
//! The data comes from router-acp's sanitized `account-status` and `state-query v1 session`
//! readers, polled off the render path.

use super::relay;
use goose::providers::router_acp::{AccountState, RouterAccount, RouterStateSource};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio_util::task::AbortOnDropHandle;

const POLL: Duration = Duration::from_secs(10);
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

#[derive(Default)]
struct Snapshot {
    accounts: Vec<RouterAccount>,
    /// The router agent (`claude@<id>`) the session is routed to.
    active: Option<String>,
}

/// Polls the accounts while alive and draws them as the relay's header.
pub struct AccountBar {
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
        relay::set_header(Some(Arc::new(move |cols, _lines| {
            let context = context();
            let snapshot = painted.lock().unwrap();
            header_lines(
                &snapshot.accounts,
                snapshot.active.as_deref(),
                context,
                cols,
            )
        })));
        let poller = tokio::spawn(async move {
            loop {
                // Both readers run on every refresh, so a sign-in, sign-out or limit anywhere
                // shows within one interval. A failed read keeps the last known state rather
                // than blanking the bar.
                if let Ok(accounts) = source.accounts(QUERY_TIMEOUT).await {
                    latest.lock().unwrap().accounts = accounts;
                }
                if let Ok(active) = source.session_agent(&session_id, QUERY_TIMEOUT).await {
                    latest.lock().unwrap().active = active;
                }
                relay::repaint();
                tokio::time::sleep(POLL).await;
            }
        });
        Self {
            _poller: AbortOnDropHandle::new(poller),
        }
    }
}

impl Drop for AccountBar {
    fn drop(&mut self) {
        relay::set_header(None);
    }
}

/// The bar's two rows for a terminal `cols` wide; none before any account is known. Like the
/// pane's rows, neither reaches the last column, so the terminal never wraps one. The divider
/// row carries the context bar at its left.
pub fn header_lines(
    accounts: &[RouterAccount],
    active: Option<&str>,
    context: Option<(usize, usize)>,
    cols: usize,
) -> Vec<String> {
    if accounts.is_empty() || cols < 4 {
        return Vec::new();
    }
    // One leading space and the last column kept free.
    let width = cols - 2;
    let right = status_text(accounts);
    let left = active
        .and_then(|id| accounts.iter().find(|account| account.id == id))
        .map(|account| {
            let figures = account.usage.as_ref().map(|usage| match usage.max_percent {
                Some(max) => format!("{}%/{max}%", usage.percent),
                None => format!("{}%", usage.percent),
            });
            let detail = match (&account.plan, figures) {
                (Some(plan), Some(figures)) => format!(" ({plan}: {figures})"),
                (Some(plan), None) => format!(" ({plan})"),
                (None, Some(figures)) => format!(" ({figures})"),
                (None, None) => String::new(),
            };
            format!(
                "{GREEN}{ACTIVE}{GRAY} {}: {}{detail}",
                account.provider, account.label
            )
        })
        .unwrap_or_default();
    let left_width = console::measure_text_width(&left);
    let line = if left_width >= width {
        console::truncate_str(&left, width, "…").into_owned()
    } else {
        let room = width - left_width - usize::from(!left.is_empty());
        let right = console::truncate_str(&right, room, "…").into_owned();
        let gap = width - left_width - console::measure_text_width(&right);
        format!("{left}{}{right}", " ".repeat(gap))
    };
    let bar = context
        .map(|(used, limit)| format!("{} ", super::dock::context_bar(used, limit)))
        .unwrap_or_default();
    let dashes = (cols - 1).saturating_sub(1 + console::measure_text_width(&bar));
    vec![
        format!(" {line}"),
        format!("{GRAY} {bar}{}{DEFAULT_FG}", "─".repeat(dashes)),
    ]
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
            usage: None,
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
        let lines = header_lines(&fleet(), Some("claude@3"), None, 120);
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
        let lines = header_lines(&fleet(), Some("claude@3"), None, 40);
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
            let lines = header_lines(&accounts, Some("claude@1"), None, cols);
            let top = plain(&lines[0]);
            assert!(
                top.starts_with(" ▶ claude: alexandra.morris@company.com"),
                "{top}"
            );
            assert!(console::measure_text_width(&top) < cols);
        }
        let lines = header_lines(&accounts, Some("claude@1"), None, 20);
        let top = plain(&lines[0]);
        assert!(top.starts_with(" ▶ claude:") && top.ends_with('…'), "{top}");
        assert!(console::measure_text_width(&top) < 20);
    }

    #[test]
    fn an_unrouted_session_shows_only_the_fleet_status() {
        assert!(header_lines(&[], Some("claude@1"), None, 80).is_empty());
        for active in [None, Some("claude@9")] {
            let lines = header_lines(&fleet(), active, None, 80);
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
        let top = plain(&header_lines(&accounts, Some("antigravity@a"), None, 120)[0]);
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
            ("claude@a", "claude: zane@chordzy.com (45%/80%)"),
            ("codex@b", "codex: codex@b (34%/85%)"),
            ("claude@c", "claude: claude@c (0%)"),
            ("grok@d", "grok: grok@d"),
        ] {
            let lines = header_lines(&accounts, Some(id), None, 120);
            let top = plain(&lines[0]);
            assert!(top.starts_with(&format!(" ▶ {label} ")), "{top}");
            assert!(top.ends_with("● grok"), "{top}");
            assert_eq!(console::measure_text_width(&top), 119);
        }
    }

    #[test]
    fn the_plan_leads_the_usage_and_the_divider_carries_the_context_bar() {
        let accounts = goose::providers::router_acp::parse_accounts(
            br#"{"accounts":[{"id":"claude","label":"zane@chordzy.com","plan":"Personal Max",
             "routing":{"available":true},"reserveCapacity":{"session":20,"weekly":3},
             "usage":{"windows":[{"id":"session","percent":29,"reserveKind":"session"}]}}]}"#,
        )
        .unwrap();
        let lines = header_lines(&accounts, Some("claude"), Some((49_000, 1_000_000)), 120);
        let top = plain(&lines[0]);
        assert!(
            top.starts_with(" ▶ claude: zane@chordzy.com (Personal Max: 29%/80%) "),
            "{top}"
        );
        let divider = plain(&lines[1]);
        assert!(divider.starts_with(" ━"), "{divider}");
        assert!(divider.contains(" 5% 49k/1.0M "), "{divider}");
        assert!(divider.ends_with("─"), "{divider}");
        assert_eq!(console::measure_text_width(&divider), 119);
    }
}
