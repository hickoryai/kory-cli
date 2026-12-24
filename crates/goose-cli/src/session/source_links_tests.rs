use super::*;
use crate::session::history_groups::{
    render_finished_line, render_group_line, GroupItem, GroupKind,
};
use crate::session::markdown::render_markdown;
use crate::session::output::{self, Theme};
use crate::session::tool_calls::CallStatus;
use goose::conversation::message::Message;
use std::cell::RefCell;
use test_case::test_case;

thread_local! {
    pub(super) static LINKS: RefCell<Option<Arc<Links>>> = const { RefCell::new(None) };
}

const SITE: &str = "https://source.example";
/// An address that carries Kory Source's name, which nothing has confirmed.
const OWN: &str = "https://kory-source.go.example";
pub(crate) const PERSON: &str = "dec_0123456789ab";
pub(crate) const AGENT: &str = "dec_0123456789cd";
const LEGACY: &str = "reg_0123456789ef";
/// What the owner said: Kory Source has no page for it.
const STATEMENT: &str = "own_8dfbf05d";
const HIDDEN: &str = "dec_ffffffffffff";
const HIDDEN_LEGACY: &str = "reg_ffffffffffff";

/// The router session that holds a messaging grant.
pub(crate) const GRANTED: &str = "rtr-granted";

enum Fake {
    Answers,
    NoSite,
    /// The records cannot be read, but the site can.
    ItemsFail,
    /// The site answers, but the records do not in time.
    ItemsSilent,
    /// The records can be read, but the site cannot.
    SiteFails,
    Fails,
    Silent,
}

/// The ids and site flag of each lookup started.
type Calls = Arc<Mutex<Vec<(Vec<String>, bool)>>>;

struct FakeSource {
    mode: Fake,
    calls: Calls,
}

fn known() -> HashMap<String, Item> {
    let item = |id: &str, title: &str, author| Item {
        id: id.into(),
        title: title.into(),
        author,
    };
    HashMap::from([
        (
            PERSON.into(),
            item(PERSON, "Keep the review", Author::Person),
        ),
        (AGENT.into(), item(AGENT, "Verify the build", Author::Agent)),
        (
            LEGACY.into(),
            item("eng-42", "Build the app", Author::Other),
        ),
        (
            "eng-42".into(),
            item("eng-42", "Build the app", Author::Other),
        ),
    ])
}

impl Lookup for FakeSource {
    fn start(&self, links: &Arc<Links>, ids: Vec<String>, site: bool) {
        self.calls.lock().unwrap().push((ids.clone(), site));
        match self.mode {
            Fake::Silent => return,
            Fake::Fails => {
                links.arrived(Answer::Failed { asked: ids });
                if site {
                    links.arrived(Answer::Failed { asked: Vec::new() });
                }
                return;
            }
            Fake::ItemsSilent => {}
            Fake::ItemsFail if ids.is_empty() => {}
            Fake::ItemsFail => links.arrived(Answer::Failed { asked: ids }),
            Fake::Answers | Fake::NoSite | Fake::SiteFails => links.arrived(Answer::Items {
                asked: ids,
                found: known(),
            }),
        }
        if site && matches!(self.mode, Fake::SiteFails) {
            links.arrived(Answer::Failed { asked: Vec::new() });
        } else if site {
            let site = (!matches!(self.mode, Fake::NoSite)).then(|| SITE.to_string());
            links.arrived(Answer::Site(site));
        }
    }
}

/// Runs `run` with a Kory Source that knows `PERSON`, as the session's own is known.
pub(crate) fn with_records<T>(labeled: bool, run: impl FnOnce() -> T) -> T {
    with_source(Fake::Answers, labeled, |_| run())
}

/// `with_records` for a terminal without labeled links, given what reads the ids asked for.
pub(crate) fn with_calls(run: impl FnOnce(&dyn Fn() -> Vec<String>)) {
    with_source(Fake::Answers, false, |calls| {
        run(&|| {
            let calls = calls.lock().unwrap();
            calls.iter().flat_map(|(ids, _)| ids.clone()).collect()
        })
    });
}

fn with_source<T>(mode: Fake, labeled: bool, run: impl FnOnce(&Calls) -> T) -> T {
    let calls = Calls::default();
    let links = Links::new(
        Some(Network {
            server: "kory".into(),
            lookup: Box::new(FakeSource {
                mode,
                calls: calls.clone(),
            }),
            holds_grant: Box::new(|session, _| session == GRANTED),
        }),
        labeled,
        labeled,
        Duration::from_millis(50),
    );
    let outer = LINKS.with(|current| current.replace(Some(links)));
    let result = run(&calls);
    LINKS.with(|current| *current.borrow_mut() = outer);
    result
}

/// Runs `run` as in a checkout that joins no network, so nothing can be looked up.
fn without_source(run: impl FnOnce()) {
    let links = Links::new(None, true, true, Duration::from_millis(50));
    let outer = LINKS.with(|current| current.replace(Some(links)));
    run();
    LINKS.with(|current| *current.borrow_mut() = outer);
}

fn visible(text: &str) -> String {
    console::strip_ansi_codes(text).into_owned()
}

/// What a person reads that is not part of an address.
fn outside_addresses(text: &str) -> String {
    Regex::new(r"https?://[^\s)]+")
        .unwrap()
        .replace_all(&visible(text), "")
        .into_owned()
}

pub(crate) fn assert_no_raw_id(text: &str) {
    let read = outside_addresses(text);
    let raw = Regex::new(r"(?:dec|reg|own)_[0-9a-f]*|eng-42").unwrap();
    assert!(!raw.is_match(&read), "{read:?}");
}

fn markdown(content: &str) -> String {
    render_markdown(content, Theme::Dark, true, false)
}

/// Every surface a person reads a reference on, given text with references.
fn surfaces(content: &str) -> Vec<(&'static str, String)> {
    let group = |kind| {
        let items = [GroupItem {
            id: "agent".into(),
            detail: content.replace('\n', " "),
            description: None,
            status: CallStatus::Done,
        }];
        render_finished_line(kind, &items, Some(160))
    };
    vec![
        ("reply", markdown(content)),
        ("heading", markdown(&format!("## {content}\n"))),
        ("list and quote", markdown(&format!("> - **{content}**\n"))),
        (
            "table",
            markdown(&format!("| A | B |\n|---|---|\n| {content} | x |\n")),
        ),
        (
            "inline code",
            markdown(&format!("`compare {PERSON} with {AGENT}`")),
        ),
        ("raw markdown", plain_text(content)),
        ("question", text(content)),
        ("detail view", plain_text(content)),
        ("thinking", group(GroupKind::Thinking)),
        ("external message", group(GroupKind::ExternalMessage)),
        (
            "prompt",
            output::capture_output(|| output::print_submitted(content)),
        ),
        (
            "notice",
            output::capture_output(|| output::print_status_line(content)),
        ),
        (
            "inline message",
            output::capture_output(|| {
                output::render_message(
                    &Message::assistant()
                        .with_system_notification(SystemNotificationType::InlineMessage, content),
                    false,
                )
            }),
        ),
        (
            "child notice",
            output::render_transcript(&[output::TranscriptEntry::Notice(content.into())], false),
        ),
    ]
}

use goose::conversation::message::SystemNotificationType;

#[test_case(true; "labeled links")]
#[test_case(false; "title and address")]
fn every_surface_names_the_item(labeled: bool) {
    with_source(Fake::Answers, labeled, |_| {
        for (surface, shown) in surfaces(&format!("See {PERSON} and {AGENT}.")) {
            assert_no_raw_id(&shown);
            let read = visible(&shown);
            // A narrow table column may break a title between words.
            let joined = read.split_whitespace().collect::<Vec<_>>().join(" ");
            assert!(joined.contains("⚖️ Keep the review"), "{surface}: {read:?}");
            assert!(
                joined.contains("🤖 Verify the build"),
                "{surface}: {read:?}"
            );
            let address = format!("{SITE}/decisions/{PERSON}");
            let plain = !labeled || matches!(surface, "raw markdown" | "detail view");
            assert_eq!(read.contains(&address), plain, "{surface}: {read:?}");
            assert_eq!(
                shown.contains(&format!("\x1b]8;;{address}\x1b\\")),
                labeled && !matches!(surface, "raw markdown" | "detail view"),
                "{surface}: {shown:?}"
            );
        }
    });
}

#[test]
fn the_plain_form_is_the_title_then_its_address() {
    with_source(Fake::Answers, false, |_| {
        assert_eq!(
            text(&format!("See {PERSON}, then {LEGACY}")),
            format!(
                "See ⚖️ Keep the review ({SITE}/decisions/{PERSON}), then 🌿 Build the app ({SITE}/work/eng-42)"
            )
        );
        assert_eq!(
            visible(&markdown(&format!("See {PERSON}.\n"))),
            format!("See ⚖️ Keep the review ({SITE}/decisions/{PERSON}).\n")
        );
        assert!(
            !markdown(PERSON).contains("\x1b[4"),
            "only a link is underlined"
        );
    });
}

#[test]
fn authored_labels_are_never_shown() {
    with_source(Fake::Answers, true, |_| {
        for written in [
            format!("[Hidden]({SITE}/decisions/{PERSON})"),
            format!("[Hidden]({SITE}/decisions/{PERSON} \"Private\")"),
            format!("[`{PERSON}`]({SITE}/decisions/{PERSON})"),
            format!("[{PERSON}](https://elsewhere.example/x)"),
            format!("{SITE}/decisions/{PERSON}"),
        ] {
            for shown in [markdown(&written), text(&written)] {
                assert_eq!(visible(&shown).trim(), "⚖️ Keep the review", "{written}");
            }
        }
        let shown = markdown(&format!(
            "[Hidden][1] <{SITE}/work/eng-42>\n\n[1]: {SITE}/decisions/{AGENT}\n"
        ));
        assert_eq!(visible(&shown), "🤖 Verify the build 🌿 Build the app\n");
    });
}

#[test]
fn ordinary_text_code_and_links_are_untouched() {
    let source = format!(
        "covid-19 utf-8 feature/eng-42-review eng-42.md #eng-42 HAI-42 dec_123\n\n```json\n{{\"ids\": [\"{PERSON}\"]}}\n```\n\n[Docs](https://example.org/eng-42) https://other.example/decisions/{PERSON}\n"
    );
    let before = (markdown(&source), text(&source), plain_text(&source));
    with_source(Fake::Answers, true, |_| {
        assert_eq!(
            (markdown(&source), text(&source), plain_text(&source)),
            before
        );
        let indented = format!("Para\n\n    {PERSON}\n");
        assert!(visible(&markdown(&indented)).contains(PERSON));
        assert_eq!(visible(&text("Fix eng-42.")), "Fix 🌿 Build the app.");
    });
}

#[test]
fn a_reference_with_no_record_is_neutral_and_promises_no_page() {
    let ordinary = format!(
        "[Ticket](https://tracker.example/work/abc-12) https://tracker.example/work/abc-12 https://other.example/decisions/{PERSON}"
    );
    let before = (text(&ordinary), markdown(&ordinary));
    // Each reference Kory Source did not confirm, by what it did answer.
    let missing = [
        HIDDEN,
        HIDDEN_LEGACY,
        "SITE/decisions/HIDDEN",
        "[Mine](SITE/decisions/HIDDEN)",
        "SITE/work/eng-99",
        "[Mine](SITE/work/eng-99)",
    ];
    let unread = [
        "SITE/work/eng-42",
        "[Mine](SITE/work/eng-42)",
        "[eng-42](SITE/work/eng-42)",
    ];
    for labeled in [true, false] {
        for (mode, written) in [
            (Fake::Answers, &missing[..]),
            (Fake::ItemsFail, &unread[..]),
        ] {
            with_source(mode, labeled, |_| {
                for written in written {
                    let written = written.replace("SITE", SITE).replace("HIDDEN", HIDDEN);
                    let row = with_addresses(row(&written, true), &written, Some(20));
                    for shown in [
                        text(&written),
                        markdown(&written),
                        plain_text(&written),
                        row,
                    ] {
                        assert_eq!(visible(&shown).trim(), "🌿 Kory Source item", "{written}");
                        assert!(!shown.contains("http"), "{written}: {shown:?}");
                    }
                    assert!(list(&written).is_empty(), "{written}");
                }
                assert_eq!((text(&ordinary), markdown(&ordinary)), before);
                assert_eq!(text("eng-99 utf-8"), "eng-99 utf-8");
            });
        }
    }
}

#[test_case("ID"; "bare")]
#[test_case("SITE/decisions/ID"; "its address")]
#[test_case("[Mine](SITE/decisions/ID)"; "its address behind a label")]
#[test_case("[`ID`](https://elsewhere.example/x)"; "a label")]
fn an_unanswered_decision_is_neutral_and_still_opens(written: &str) {
    for id in [PERSON, LEGACY] {
        let written = written.replace("SITE", SITE).replace("ID", id);
        let address = format!("{SITE}/decisions/{id}");
        let printed = format!("🌿 Kory Source item ({address})");
        let link = format!("\x1b]8;;{address}\x1b\\");
        for mode in [Fake::ItemsSilent, Fake::ItemsFail] {
            with_source(mode, true, |_| {
                for shown in [text(&written), markdown(&written)] {
                    assert_eq!(visible(&shown).trim(), "🌿 Kory Source item", "{written}");
                    assert!(shown.contains(&link), "{written}: {shown:?}");
                }
                assert_eq!(plain_text(&written), printed);
                assert_eq!(list(&written).len(), 1);
            });
        }
        for mode in [Fake::ItemsSilent, Fake::ItemsFail] {
            with_source(mode, false, |_| {
                for shown in [text(&written), markdown(&written), plain_text(&written)] {
                    assert_eq!(visible(&shown).trim(), printed, "{written}");
                }
                let cut = with_addresses(row(&written, true), &written, Some(20));
                assert_eq!(cut, format!("🌿 Kory Source item\n   ↳ {printed}"));
            });
        }
    }
}

#[test]
fn only_an_unanswered_decision_opens_without_a_record() {
    with_source(Fake::ItemsSilent, true, |_| {
        assert_neutral(
            "Kory Source item eng-42",
            "Kory Source item 🌿 Kory Source item",
        );
        assert_neutral(&format!("{SITE}/work/eng-42"), "🌿 Kory Source item");
        assert_neutral(STATEMENT, "🌿 Kory Source item");
        assert_neutral(
            &format!("[{PERSON}](https://other.example/decisions/{PERSON})"),
            "🌿 Kory Source item",
        );
    });
}

#[test]
fn the_site_is_read_once_before_the_first_reference() {
    with_source(Fake::ItemsSilent, true, |calls| {
        begin_turn(None);
        assert_eq!(*calls.lock().unwrap(), [(vec![], true)]);
        assert!(text(PERSON).contains(&format!("{SITE}/decisions/{PERSON}")));
        begin_turn(None);
        text(AGENT);
        let read = calls.lock().unwrap();
        assert_eq!(read.iter().filter(|(_, site)| *site).count(), 1);
    });
    with_source(Fake::Silent, true, |calls| {
        begin_turn(None);
        begin_turn(None);
        assert_eq!(calls.lock().unwrap().len(), 1, "one is still under way");
    });
    without_source(|| begin_turn(None));
}

#[test_case("ID"; "bare")]
#[test_case("`ID`"; "a code span")]
#[test_case("**ID**"; "bold")]
#[test_case("[ID](https://elsewhere.example/x)"; "a label")]
#[test_case("[`ID`](SITE/decisions/PERSON2)"; "a label on another site")]
#[test_case("[Mine](SITE/decisions/ID)"; "an invented address behind a label")]
#[test_case("SITE/decisions/ID"; "an invented address")]
#[test_case("https://other.example/decisions/ID"; "an address on another site")]
fn an_owner_statement_is_neutral_and_never_looked_up(written: &str) {
    let written = written
        .replace(
            "SITE/decisions/PERSON2",
            "https://other.example/decisions/ID",
        )
        .replace("SITE", SITE)
        .replace("ID", STATEMENT);
    for links in [
        Some(Fake::Answers),
        Some(Fake::NoSite),
        Some(Fake::Fails),
        None,
    ] {
        let check = |calls: &Calls| {
            for shown in [text(&written), markdown(&written), plain_text(&written)] {
                let read = visible(&shown).replace(['`', '*'], "");
                assert_eq!(read.trim(), "🌿 Kory Source item", "{written}");
                assert!(!shown.contains("http"), "{written}: {shown:?}");
            }
            assert_no_raw_id(&row_label(&written, 60, true));
            assert!(list(&written).is_empty());
            assert!(calls.lock().unwrap().is_empty());
        };
        match links {
            Some(mode) => with_source(mode, true, check),
            None => without_source(|| check(&Calls::default())),
        }
    }
}

#[test]
fn an_owner_statement_stays_in_fenced_code_and_out_of_titles() {
    with_source(Fake::Answers, true, |calls| {
        assert_as_written(&format!("```json\n[\"{STATEMENT}\"]\n```\n"));
        assert_as_written("own_8dfbf05 own_8dfbf05d1 down_8dfbf05d");
        let shown = text(&format!("{PERSON} from {STATEMENT}"));
        assert_eq!(
            visible(&shown),
            "⚖️ Keep the review from 🌿 Kory Source item"
        );
        assert_eq!(calls.lock().unwrap()[0].0, [PERSON]);
    });
}

#[test]
fn an_id_inside_a_longer_label_is_hidden() {
    without_source(|| {
        for id in [PERSON, STATEMENT] {
            let written = format!("[see {id} here](https://elsewhere.example/x)");
            for shown in [text(&written), markdown(&written), plain_text(&written)] {
                assert_no_raw_id(&shown);
                assert!(visible(&shown).contains("see 🌿 Kory Source item here"));
            }
        }
    });
}

#[test]
fn without_a_kory_source_server_ids_are_neutral_and_addresses_still_open() {
    without_source(|| {
        for (surface, shown) in surfaces(&format!("See {PERSON}, {LEGACY} and {STATEMENT}.")) {
            assert_no_raw_id(&shown);
            assert!(shown.contains("🌿"), "{surface}: {shown:?}");
        }
        assert_neutral(
            &format!("[{PERSON}]({SITE}/decisions/{PERSON})"),
            "🌿 Kory Source item",
        );
        for written in [
            format!("{SITE}/decisions/{PERSON}"),
            format!("[Keep the review]({SITE}/decisions/{PERSON})"),
            format!("{OWN}/work/eng-42"),
            "Fix eng-42, then utf-8.".into(),
            TRACKER.into(),
            format!("```\n{PERSON}\n```\n"),
        ] {
            assert_as_written(&written);
        }
    });
}

#[test]
fn a_record_whose_site_cannot_be_confirmed_is_named_without_a_page() {
    for labeled in [true, false] {
        with_source(Fake::SiteFails, labeled, |_| {
            assert_eq!(text(PERSON), "⚖️ Keep the review");
            assert_eq!(text("Fix eng-42."), "Fix 🌿 Build the app.");
            for written in [
                format!("{OWN}/work/eng-42"),
                format!("[Mine]({OWN}/work/eng-42)"),
            ] {
                assert_eq!(text(&written), "🌿 Kory Source item");
            }
        });
    }
}

#[test]
fn without_an_address_from_kory_source_nothing_is_linked() {
    with_source(Fake::NoSite, true, |_| {
        assert_eq!(text(PERSON), "⚖️ Keep the review");
        for written in [
            format!("[Hidden](https://made-up.example/decisions/{PERSON})"),
            format!("https://made-up.example/decisions/{PERSON}"),
        ] {
            for shown in [text(&written), markdown(&written), plain_text(&written)] {
                assert_eq!(visible(&shown).trim(), "🌿 Kory Source item", "{written}");
                assert!(!shown.contains("made-up"), "{shown:?}");
            }
        }
    });
}

#[test]
fn an_unverified_address_never_reads_as_kory_source_and_other_links_stay() {
    let ordinary = "[Ticket](https://tracker.example/work/abc-12) https://tracker.example/work/abc-12 [Docs](https://example.org/a)\n";
    let before = (markdown(ordinary), text(ordinary));
    for mode in [Fake::NoSite, Fake::Fails, Fake::Silent] {
        for labeled in [true, false] {
            with_source(
                match mode {
                    Fake::NoSite => Fake::NoSite,
                    Fake::Fails => Fake::Fails,
                    _ => Fake::Silent,
                },
                labeled,
                |_| {
                    let shown = text(&format!(
                        "[Hidden](https://made-up.example/decisions/{HIDDEN})"
                    ));
                    assert_eq!(shown, "🌿 Kory Source item");
                    assert_eq!((markdown(ordinary), text(ordinary)), before);
                },
            );
        }
    }
}

/// Shows `content` on every drawing path and expects the neutral label with no address.
fn assert_neutral(content: &str, expected: &str) {
    for shown in [
        text(content),
        markdown(content),
        plain_text(content),
        row(content, true),
    ] {
        assert_eq!(visible(&shown).trim(), expected, "{content}");
        assert!(!shown.contains("http"), "{content}: {shown:?}");
    }
}

fn assert_as_written(content: &str) {
    let shown = [text(content), markdown(content), plain_text(content)];
    let outer = LINKS.with(|current| current.take());
    let before = [text(content), markdown(content), plain_text(content)];
    LINKS.with(|current| *current.borrow_mut() = outer);
    assert_eq!(shown, before, "{content}");
}

const TRACKER: &str = "[eng-42](https://tracker.example/work/eng-42) https://tracker.example/work/eng-42 https://linear.example/issue/eng-42/fix";

#[test]
fn a_tracker_link_with_kory_sources_own_id_stays_as_written() {
    for mode in [
        Fake::Answers,
        Fake::SiteFails,
        Fake::NoSite,
        Fake::ItemsFail,
        Fake::Fails,
    ] {
        with_source(mode, true, |_| {
            assert_as_written(TRACKER);
            // Marking the id as Kory Source's says nothing about the tracker's address.
            text("Kory Source item eng-42");
            assert_as_written(TRACKER);
        });
    }
}

#[test]
fn a_cold_outage_still_hides_an_address_with_kory_sources_name() {
    for mode in [Fake::Fails, Fake::Silent] {
        with_source(mode, true, |_| {
            for written in [
                format!("{OWN}/work/eng-42"),
                format!("[eng-42]({OWN}/work/eng-42)"),
                format!("[Mine]({OWN}/work/eng-42?tab=history)"),
                format!("{OWN}/decisions/{PERSON}"),
            ] {
                assert_neutral(&written, "🌿 Kory Source item");
            }
            assert_as_written("https://not-kory-source.example/work/eng-42");
            assert_as_written("https://tracker.example/kory-source./work/eng-42");
        });
    }
}

#[test]
fn a_cold_outage_still_hides_an_id_the_text_calls_kory_sources() {
    for (written, expected) in [
        (
            "See Kory Source item eng-42.",
            "See Kory Source item 🌿 Kory Source item.",
        ),
        (
            "Kory Source work items: eng-42, eng-43 and eng-44",
            "Kory Source work items: 🌿 Kory Source item, 🌿 Kory Source item and 🌿 Kory Source item",
        ),
    ] {
        with_source(Fake::Fails, true, |_| {
            assert_neutral(written, expected);
        });
    }
    with_source(Fake::Fails, true, |_| {
        assert_no_raw_id(&markdown("Kory Source work item **eng-42**, then `eng-42`"));
        assert_as_written("Kory Source items keep utf-8 and covid-19 text");
        assert_as_written("Kory Source runs eng-43. The item utf-8 is a Kory Source item.");
        assert_as_written("Kory Source item feature/eng-43-review");
    });
}

#[test]
fn an_unmarked_id_stays_ordinary_text_in_a_cold_outage() {
    with_source(Fake::Fails, true, |_| {
        assert_as_written("Fix eng-42, then utf-8 and covid-19.");
    });
}

#[test_case("See Kory Source item eng-42 now. ", "See Kory Source item # now. "; "one id")]
#[test_case("Kory Source items: **eng-42** and `eng-43`, eng-44 & eng-45 now. ", "Kory Source items: **#** and `#`, # & # now. "; "a formatted list")]
#[test_case("**Kory Source items:** eng-42,\neng-43 now. ", "**Kory Source items:** #,\n# now. "; "a list over two lines")]
#[test_case("> Kory Source item:\n> eng-42 now. ", "> Kory Source item:\n> # now. "; "a quoted line break")]
fn a_named_id_split_across_chunks_never_shows(written: &str, expected: &str) {
    let expected = expected.replace('#', "🌿 Kory Source item");
    for at in 1..written.len() {
        with_source(Fake::Fails, true, |_| {
            let (first, second) = written.split_at(at);
            let (settled, held) = first.split_at(unfinished_word(first));
            let shown = format!("{}{}", text(settled), text(&format!("{held}{second}")));
            assert_eq!(shown, expected, "{at}");
        });
    }
}

#[test]
fn a_name_reaches_over_a_line_break_but_not_a_paragraph_or_a_fence() {
    with_source(Fake::Fails, true, |_| {
        assert_as_written("Kory Source item:\n\neng-42 is ordinary");
        assert_as_written("Kory Source item:\n```\neng-42\n```\n");
        assert_no_raw_id(&markdown("Kory Source item:\neng-42 is hidden"));
    });
}

#[test]
fn many_names_on_one_line_are_all_marked() {
    let written: String = (0..2000)
        .map(|n| format!("Kory Source item eng-{n}, x-{n} "))
        .collect();
    with_source(Fake::Fails, true, |_| {
        let shown = text(&written.replace(", x-", " x-"));
        assert!(!shown.contains("eng-") && shown.contains("x-1999"));
    });
}

#[test]
fn names_settled_together_need_one_lookup() {
    with_source(Fake::Answers, true, |calls| {
        let names = [
            "```unclosed".to_string(),
            format!("Review {PERSON}"),
            format!("Check {AGENT}"),
            "Fix eng-42".into(),
        ];
        settle_all(&names);
        assert_as_written(&names[0]);
        for name in &names[1..] {
            assert_no_raw_id(&text(name));
            assert_no_raw_id(&row_label(name, 60, true));
        }
        assert_eq!(calls.lock().unwrap().len(), 1);
    });
}

#[test]
fn a_structured_result_marks_its_records() {
    let row = json!({"id": "eng-42", "kind": "work"});
    let payload = json!({"items": [row]});
    let wrapped = json!({"result": payload.to_string()});
    let typed = |value: &Value| {
        let mut result = rmcp::model::CallToolResult::success(vec![]);
        result.structured_content = Some(value.clone());
        result
    };
    let envelope = json!({"result": {"content": [], "structuredContent": payload}, "error": null});
    let text = rmcp::model::ContentBlock::text(envelope.to_string());
    for result in [
        typed(&payload),
        typed(&wrapped),
        rmcp::model::CallToolResult::success(vec![text]),
    ] {
        with_source(Fake::Fails, true, |_| {
            agent_result("kory: search_decisions", result);
            assert_neutral("eng-42", "🌿 Kory Source item");
        });
    }
    with_source(Fake::Fails, true, |_| {
        let nested = json!({"items": [{"id": PERSON, "metadata": payload}]});
        agent_result("kory: search_decisions", typed(&nested));
        assert_as_written("eng-42");
        let mut failed = typed(&payload);
        failed.is_error = Some(true);
        agent_result("kory: search_decisions", failed);
        assert_as_written("eng-42");
        let inner = json!({"content": [], "structuredContent": payload, "isError": true});
        agent_read(
            "kory: search_decisions",
            &json!({"result": inner, "error": null}),
        );
        assert_as_written("eng-42");
    });
}

/// The agent's own read of Kory Source, as the session receives it.
fn agent_read(title: &str, output: &Value) {
    let content = vec![rmcp::model::ContentBlock::text(output.to_string())];
    agent_result(title, rmcp::model::CallToolResult::success(content));
}

fn agent_result(title: &str, result: rmcp::model::CallToolResult) {
    let request = Message::assistant().with_tool_request(
        "read",
        Ok(rmcp::model::CallToolRequestParams::new(title.to_string())),
    );
    let response = Message::user().with_tool_response("read", Ok(result));
    for message in [request, response] {
        output::render_message(&message, false);
    }
}

#[test_case("kory: search_decisions"; "Claude and Codex")]
#[test_case("mcp__kory__search_decisions"; "Claude tool name")]
#[test_case("kory__search_decisions"; "goose")]
fn the_agents_own_read_marks_kory_sources_ids_and_site_in_a_cold_outage(title: &str) {
    let payload = json!({
        "items": [{"id": PERSON, "url": format!("{SITE}/decisions/{PERSON}"), "summary": "{\"id\": \"utf-8\", \"kind\": \"work\"}"}],
        "groups": [{"representative": {"id": "eng-42", "kind": "work", "source_url": "https://linear.example/work/eng-42", "agent": {"id": "opus-5"}}, "members": [{"id": "eng-42"}, {"id": "eng-43"}]}],
    })
    .to_string();
    let claude = json!({ "result": payload });
    let codex = json!({"result": {"content": [{"type": "text", "text": payload}]}, "error": null});
    for output in [claude, codex] {
        with_source(Fake::Fails, true, |_| {
            assert_as_written(&format!("Fix eng-42 at {SITE}/work/eng-42"));
            agent_read(title, &output);
            assert_neutral("eng-42", "🌿 Kory Source item");
            assert_neutral("eng-43", "🌿 Kory Source item");
            assert_neutral(&format!("{SITE}/work/eng-42"), "🌿 Kory Source item");
            assert_neutral(
                &format!("[eng-42]({SITE}/work/eng-99)"),
                "🌿 Kory Source item",
            );
            assert_as_written(TRACKER);
            assert_as_written("eng-99 utf-8 opus-5");
        });
    }
}

#[test_case("tracker: search_decisions"; "another server")]
#[test_case("kory: send_agent_message"; "a tool that carries other text")]
#[test_case("cat kory: search_decisions"; "a command")]
fn only_kory_sources_own_reads_mark_anything(title: &str) {
    let output = json!({"items": [{"id": "eng-42", "kind": "work", "url": "https://tracker.example/work/eng-42"}]});
    with_source(Fake::Fails, true, |_| {
        agent_read(title, &output);
        assert_as_written("eng-42");
        assert_as_written(TRACKER);
    });
}

#[test]
fn only_the_records_of_a_successful_read_mark_anything() {
    let row = json!({"id": "eng-42", "kind": "work", "url": format!("{SITE}/work/eng-42")});
    let written = format!("eng-42 {SITE}/work/eng-42");
    with_source(Fake::Fails, true, |_| {
        let nested = json!({"items": [{"id": PERSON, "metadata": row}], "note": {"items": [row]}});
        agent_read("kory: search_decisions", &nested);
        assert_as_written(&written);

        let failed = json!({"items": [row]}).to_string();
        let content = vec![rmcp::model::ContentBlock::text(failed)];
        agent_result(
            "kory: search_decisions",
            rmcp::model::CallToolResult::error(content),
        );
        assert_as_written(&written);
    });
}

#[test]
fn a_work_record_is_marked_whatever_represents_its_group() {
    with_source(Fake::Fails, true, |_| {
        let group = json!({"representative": {"id": PERSON, "kind": "decision"}, "members": [{"id": PERSON}, {"id": "eng-43"}]});
        agent_read("kory: get_live_decisions", &json!({"groups": [group]}));
        assert_neutral("eng-43", "🌿 Kory Source item");
    });
}

#[test]
fn a_mark_never_makes_a_link() {
    with_source(Fake::ItemsFail, true, |_| {
        agent_read(
            "kory: search_decisions",
            &json!({"items": [{"id": "eng-42", "kind": "work", "url": format!("{SITE}/work/eng-42")}]}),
        );
        assert_neutral("eng-42", "🌿 Kory Source item");
        assert!(list(&format!("eng-42 {SITE}/work/eng-42")).is_empty());
    });
}

fn finished(kind: GroupKind, detail: &str, width: usize) -> String {
    let items = [GroupItem {
        id: "agent".into(),
        detail: detail.into(),
        description: None,
        status: CallStatus::Done,
    }];
    visible(&render_finished_line(kind, &items, Some(width)))
}

#[test]
fn a_finished_row_keeps_every_shown_items_whole_address() {
    let person = format!("⚖️ Keep the review ({SITE}/decisions/{PERSON})");
    let agent = format!("🤖 Verify the build ({SITE}/decisions/{AGENT})");
    let detail = format!("Read {PERSON} then {AGENT}");
    with_source(Fake::Answers, false, |_| {
        for kind in [GroupKind::Thinking, GroupKind::ExternalMessage] {
            let wide = finished(kind, &detail, 200);
            assert!(
                wide.contains(&format!("Read {person} then {agent}")),
                "{wide}"
            );
            assert_eq!(wide.lines().count(), 1);

            for width in 10..160 {
                let shown = finished(kind, &detail, width);
                assert_no_raw_id(&shown);
                let mut lines = shown.lines();
                let row = lines.next().unwrap();
                let below: Vec<&str> = lines.collect();
                assert!(console::measure_text_width(row) <= width, "{width}: {row}");
                if below.is_empty() {
                    assert_eq!(row.contains("⚖️"), row.contains(&person), "{width}: {row}");
                    continue;
                }
                assert_eq!(below[0], format!("   ↳ {person}"), "{width}");
                assert_eq!(
                    below.get(1).copied(),
                    row.rsplit("⚖️")
                        .next()
                        .unwrap()
                        .contains("🤖")
                        .then(|| format!("   ↳ {agent}"))
                        .as_deref(),
                    "{width}: {row}"
                );
            }
        }
        let twice = finished(GroupKind::Thinking, &format!("{PERSON} and {PERSON}"), 60);
        assert_eq!(twice.matches(SITE).count(), 1, "{twice}");
    });
    with_source(Fake::Answers, true, |_| {
        assert_eq!(
            finished(GroupKind::Thinking, &detail, 40).lines().count(),
            1
        );
    });
}

#[test]
fn router_notices_and_handoffs_open_their_items() {
    use crate::session::streaming_buffer::MarkdownBuffer;
    let quoted = |line: &str| {
        let message = Message::assistant().with_text(format!("> {line}\n\n"));
        output::capture_output(|| {
            let mut buffer = MarkdownBuffer::new();
            let mut thinking = output::ThinkingBlock::default();
            output::render_message_streaming(&message, &mut buffer, &mut thinking, false);
            output::flush_markdown_buffer_current_theme(&mut buffer);
        })
    };
    let address = format!("{SITE}/decisions/{PERSON}");
    for line in [
        format!("kory · parent context refreshed for {PERSON}"),
        format!("kory · checking {PERSON}"),
    ] {
        with_source(Fake::Answers, false, |_| {
            let shown = quoted(&line);
            assert_no_raw_id(&shown);
            assert!(
                visible(&shown).contains(&format!("⚖️ Keep the review ({address})")),
                "{shown}"
            );
        });
        with_source(Fake::Answers, true, |_| {
            let shown = quoted(&line);
            assert_no_raw_id(&shown);
            assert!(
                shown.contains(&format!("\x1b]8;;{address}\x1b\\")),
                "{shown:?}"
            );
        });
    }
}

#[test]
fn a_list_label_is_cut_around_whole_references() {
    let long = format!("Look at {PERSON} {}", "and more ".repeat(20));
    let cut = row_label("plain words that are much too long", 12, true);
    assert_eq!(cut, "plain wor...");
    with_source(Fake::Answers, false, |_| {
        let shown = row_label(&long, 40, true);
        assert!(
            shown.starts_with(&format!(
                "Look at ⚖️ Keep the review ({SITE}/decisions/{PERSON}) and"
            )),
            "{shown}"
        );
        assert!(shown.ends_with("..."), "{shown}");
        for max in 1..40 {
            assert_no_raw_id(&row_label(&long, max, true));
        }
    });
}

#[test]
fn a_failed_or_slow_lookup_waits_once_for_the_turn() {
    for mode in [Fake::Fails, Fake::Silent] {
        with_source(mode, true, |calls| {
            assert_eq!(text(PERSON), "🌿 Kory Source item");
            let started = Instant::now();
            assert_eq!(
                text(&format!("{AGENT} eng-42")),
                "🌿 Kory Source item eng-42"
            );
            assert!(started.elapsed() < Duration::from_millis(40));
            let reads = || {
                calls
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|c| !c.0.is_empty())
                    .count()
            };
            assert_eq!(reads(), 1);
            begin_turn(None);
            text(AGENT);
            assert_eq!(reads(), 2);
        });
    }
}

#[test]
fn a_session_with_a_messaging_grant_looks_nothing_up() {
    with_source(Fake::Answers, true, |calls| {
        begin_turn(Some(GRANTED.into()));
        assert_eq!(
            text(&format!("{PERSON} is Kory Source item eng-42")),
            "🌿 Kory Source item is Kory Source item 🌿 Kory Source item"
        );
        settle_all([AGENT]);
        assert_no_raw_id(&markdown(&format!("[{AGENT}]({SITE}/decisions/{AGENT})")));
        assert!(calls.lock().unwrap().is_empty());
        begin_turn(Some("rtr-ordinary".into()));
        assert!(text(PERSON).contains("Keep the review"));
        let expected = [(vec![], true), (vec![PERSON.to_string()], false)];
        assert_eq!(*calls.lock().unwrap(), expected);
    });
}

#[test]
fn a_session_with_a_messaging_grant_shows_nothing_another_one_read() {
    let written = format!("{PERSON} [{PERSON}]({SITE}/decisions/{PERSON})");
    let neutral = "🌿 Kory Source item 🌿 Kory Source item";
    let assert_hidden = || {
        for shown in [text(&written), markdown(&written), plain_text(&written)] {
            assert_eq!(visible(&shown).trim(), neutral);
            assert!(!shown.contains("http"), "{shown:?}");
        }
        assert!(list(&written).is_empty());
    };
    with_source(Fake::Answers, true, |_| {
        begin_turn(Some("rtr-ordinary".into()));
        assert!(text(PERSON).contains("Keep the review"));
        begin_turn(Some(GRANTED.into()));
        assert_hidden();
        begin_turn(Some("rtr-ordinary".into()));
        assert!(text(PERSON).contains("Keep the review"));
    });
    // The answer of the ordinary session arrives while the other one is shown.
    with_source(Fake::Silent, true, |_| {
        begin_turn(Some("rtr-ordinary".into()));
        text(PERSON);
        begin_turn(Some(GRANTED.into()));
        let links = current().unwrap();
        links.arrived(Answer::Site(Some(SITE.into())));
        links.arrived(Answer::Items {
            asked: vec![PERSON.into()],
            found: known(),
        });
        assert_hidden();
    });
}

#[test]
fn a_turn_looks_up_a_bounded_number_of_ids() {
    let many = |kind: &str| -> String { (0..3000).map(|n| format!("{kind}_{n:012x} ")).collect() };
    let asked = |calls: &Calls, kind: &str| -> usize {
        let calls = calls.lock().unwrap();
        let ids = calls.iter().flat_map(|(ids, _)| ids);
        ids.filter(|id| id.starts_with(kind)).count()
    };
    with_source(Fake::Answers, true, |calls| {
        let words: String = (0..3000).map(|n| format!("word-{n} ")).collect();
        let shown = text(&format!("{words}{}{}{PERSON}", many("reg"), many("dec")));
        assert_no_raw_id(&shown);
        assert_eq!(asked(calls, "reg_"), LEGACY_IDS_PER_TURN);
        assert_eq!(asked(calls, ""), IDS_PER_TURN);
        text(&many("reg"));
        assert_eq!(asked(calls, ""), IDS_PER_TURN, "for the whole turn");
        begin_turn(None);
        assert!(text(PERSON).contains("Keep the review"));
    });
    // A server that never answers collects no more of them, turn after turn.
    with_source(Fake::Silent, true, |calls| {
        for _ in 0..3 {
            begin_turn(None);
            text(&many("reg"));
        }
        assert_eq!(asked(calls, "reg_"), LEGACY_IDS_PER_TURN);
    });
}

fn queue() -> Queue {
    Queue::new(
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap(),
    )
}

#[test]
fn only_a_few_lookups_run_at_once() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let queue = queue();
    let (running, most) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let (done, finished) = std::sync::mpsc::channel();
    for _ in 0..40 {
        let (running, most, done) = (running.clone(), most.clone(), done.clone());
        queue.run(Priority::Batch, async move {
            most.fetch_max(running.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(5)).await;
            running.fetch_sub(1, Ordering::SeqCst);
            done.send(()).unwrap();
        });
    }
    for _ in 0..40 {
        finished.recv_timeout(Duration::from_secs(10)).unwrap();
    }
    assert_eq!(most.load(Ordering::SeqCst), REQUESTS_AT_ONCE);
}

#[test]
fn waiting_legacy_lookups_do_not_hold_up_later_ones() {
    let queue = queue();
    let release = Arc::new(Semaphore::new(0));
    let (started, starts) = std::sync::mpsc::channel();
    let run = |priority, name: &'static str| {
        let (started, release) = (started.clone(), release.clone());
        queue.run(priority, async move {
            started.send(name).unwrap();
            release.acquire().await.unwrap().forget();
        });
    };
    let next = || starts.recv_timeout(Duration::from_secs(10)).unwrap();

    for _ in 0..LEGACY_IDS_PER_TURN {
        run(Priority::Legacy, "legacy");
    }
    for _ in 0..REQUESTS_AT_ONCE {
        assert_eq!(next(), "legacy");
    }
    run(Priority::Batch, "batch");
    run(Priority::Site, "site");
    for expected in ["site", "batch", "legacy"] {
        release.add_permits(1);
        assert_eq!(next(), expected);
    }

    release.add_permits(LEGACY_IDS_PER_TURN);
    for _ in REQUESTS_AT_ONCE + 1..LEGACY_IDS_PER_TURN {
        assert_eq!(next(), "legacy");
    }
}

#[test]
fn ids_in_quoted_and_indented_code_are_not_looked_up() {
    let quoted = format!("> ```\n> {PERSON}\n> ```\n");
    let indented = format!("Example:\n\n    {AGENT}\n");
    let nested = format!("- item\n\n  ~~~\n  {PERSON}\n  ~~~\n");
    with_source(Fake::Answers, true, |calls| {
        for (code, id) in [(&quoted, PERSON), (&indented, AGENT), (&nested, PERSON)] {
            assert!(visible(&markdown(code)).contains(id), "{code}");
        }
        assert!(calls.lock().unwrap().is_empty());
        let shown = markdown(&format!("{quoted}\nSee {AGENT}\n"));
        assert!(visible(&shown).contains("🤖 Verify the build"));
        assert_eq!(*calls.lock().unwrap(), [(vec![AGENT.to_string()], true)]);
    });
}

#[test]
fn a_vertical_bar_in_a_title_stays_in_its_table_cell() {
    with_source(Fake::Silent, true, |_| {
        let links = current().unwrap();
        links.arrived(Answer::Site(Some(SITE.into())));
        let item = Item {
            id: PERSON.into(),
            title: "Review | Deploy".into(),
            author: Author::Person,
        };
        links.arrived(Answer::Items {
            asked: vec![PERSON.into()],
            found: HashMap::from([(PERSON.into(), item)]),
        });
        let table =
            format!("Before\n\n| A | B |\n|---|---|\n| {PERSON} | second |\n\nAfter {PERSON}\n");
        let shown = visible(&output::capture_output(|| {
            output::print_markdown_source(&table, Theme::Dark)
        }));
        let row = shown.lines().find(|line| line.contains("second")).unwrap();
        let bars = |line: &str| line.matches('|').count();
        assert_eq!(bars(row), 4, "{shown}");
        assert!(row.contains("⚖️ Review | Deploy"), "{shown}");
        assert_eq!(shown.matches("Review | Deploy").count(), 2, "{shown}");
    });
}

#[test]
fn each_item_is_read_once_and_only_ids_are_sent() {
    with_source(Fake::Answers, true, |calls| {
        let content =
            format!("{PERSON} {AGENT} {PERSON}\n\n| {AGENT} |\n|---|\n| private words |\n");
        markdown(&content);
        text(&content);
        assert_eq!(
            *calls.lock().unwrap(),
            [(vec![PERSON.to_string(), AGENT.to_string()], true)]
        );
    });
}

#[test]
fn a_streamed_id_never_shows_in_part() {
    with_source(Fake::Answers, true, |_| {
        let reply = format!(
            "See {PERSON}, `compare {AGENT}` and [Hidden]({SITE}/decisions/{AGENT}) or {SITE}/work/eng-42 now, `said {STATEMENT}`.\n\n- eng-42 {STATEMENT}\n"
        );
        for size in [1, 3, 7] {
            let mut buffer = crate::session::streaming_buffer::MarkdownBuffer::new();
            let mut drawn = String::new();
            let chars: Vec<char> = reply.chars().collect();
            for chunk in chars.chunks(size) {
                if let Some(mut ready) = buffer.push(&chunk.iter().collect::<String>()) {
                    let rest = ready.split_off(unfinished(&ready));
                    buffer.hold(&rest);
                    drawn.push_str(&markdown(&ready));
                    assert_no_raw_id(&drawn);
                }
            }
            drawn.push_str(&markdown(&buffer.flush()));
            assert_no_raw_id(&drawn);
            assert_eq!(
                drawn.matches(&format!("{SITE}/decisions/{AGENT}")).count(),
                2
            );
            assert_eq!(drawn.matches(&format!("{SITE}/work/eng-42")).count(), 2);
        }
    });
}

#[test]
fn a_running_thought_hides_an_id_still_arriving() {
    with_source(Fake::Answers, true, |_| {
        let items = [GroupItem {
            id: "t".into(),
            detail: "Checking dec_0123".into(),
            description: None,
            status: CallStatus::Running,
        }];
        assert_eq!(
            visible(&render_group_line(GroupKind::Thinking, &items, Some(80))),
            "🤔 Checking"
        );
    });
}

#[test]
fn copying_keeps_the_original_text() {
    with_source(Fake::Answers, true, |_| {
        use crate::session::child_sessions::relay::md_span_begin_osc;
        let link = format!("[Hidden]({SITE}/decisions/{AGENT})");
        let code = format!("`see {PERSON}`");
        let shown = render_markdown(&format!("{PERSON} {link} {code}"), Theme::Dark, true, true);
        for raw in [PERSON, &link, &code] {
            assert!(shown.contains(&md_span_begin_osc(raw)), "{raw}");
        }
    });
}

#[test]
fn table_borders_line_up_around_linked_titles() {
    with_source(Fake::Answers, true, |_| {
        for cell in [
            PERSON.to_string(),
            format!("{PERSON} {}", "word ".repeat(40)),
        ] {
            let shown = markdown(&format!("| Name | B |\n|---|---|\n| {cell} | **x** |\n"));
            let widths: HashSet<usize> = shown
                .trim_end()
                .lines()
                .map(console::measure_text_width)
                .collect();
            assert_eq!(widths.len(), 1, "{shown}");
            for line in shown.lines() {
                let opened = line.matches("\x1b]8;;http").count();
                assert_eq!(opened, line.matches("\x1b]8;;\x1b\\").count(), "{line:?}");
            }
        }
    });
}

#[test]
fn a_cut_row_never_shows_part_of_an_id_or_address() {
    for labeled in [true, false] {
        with_source(Fake::Answers, labeled, |_| {
            for width in 10..80 {
                let items = [GroupItem {
                    id: "t".into(),
                    detail: format!("Following {PERSON} and {AGENT} closely"),
                    description: None,
                    status: CallStatus::Done,
                }];
                let row = render_group_line(GroupKind::Thinking, &items, Some(width));
                assert_no_raw_id(&row);
                assert!(!visible(&row).contains("http"));
                assert!(console::measure_text_width(&row) <= width);
                assert_eq!(row.matches("\x1b]8;;").count() % 2, 0);
            }
        });
    }
}

#[test]
fn machine_text_without_a_terminal_is_unchanged() {
    // Test output is not a terminal, so the printing path is the piped one.
    with_source(Fake::Answers, true, |_| {
        let message = Message::assistant().with_text(format!("See {PERSON} now\n"));
        let before = serde_json::to_string(&message).unwrap();
        let shown = output::capture_output(|| output::render_message(&message, false));
        assert!(shown.contains(PERSON));
        assert_eq!(serde_json::to_string(&message).unwrap(), before);
    });
    LINKS.with(|links| assert!(links.borrow().is_none()));
    assert_eq!(text(PERSON), PERSON);
    assert_eq!(unfinished("See dec_01"), "See dec_01".len());
}

fn rows(groups: Value) -> Value {
    json!({"scoped_by": "ids", "groups": groups, "history": []})
}

#[test]
fn records_are_read_by_exact_id_with_their_own_author() {
    let payload = rows(json!([{
        "representative": {"id": PERSON, "kind": "decision", "title": "Original",
            "plain_title": " Keep\nthe review ", "author_kind": "human"},
        "members": [{"id": PERSON, "author_kind": "human"}, {"id": AGENT, "author_kind": "agent"}],
    }, {
        "representative": {"id": "eng-42", "kind": "work", "title": "Build the app", "author_kind": "human"},
    }]));
    let asked = [PERSON, AGENT, "eng-42", HIDDEN].map(String::from);
    let found = found_items(&payload, &asked).unwrap();
    assert_eq!(found[PERSON].title, "Keep the review");
    assert_eq!(found[PERSON].author, Author::Person);
    assert_eq!(found[AGENT].author, Author::Agent);
    assert_eq!(found["eng-42"].author, Author::Other);
    assert!(!found.contains_key(HIDDEN));
    assert_eq!(found_items(&json!({"items": []}), &asked), None);

    let legacy = [LEGACY.to_string()];
    let renamed = rows(
        json!([{"representative": {"id": "eng-42", "kind": "work", "title": "Build the app"}}]),
    );
    assert_eq!(found_items(&renamed, &legacy).unwrap()[LEGACY].id, "eng-42");
}

#[test_case(AGENT; "a decision")]
#[test_case(LEGACY; "a legacy id")]
#[test_case(STATEMENT; "an owner statement")]
fn a_title_that_names_an_id_is_neutral_and_still_opens(named: &str) {
    let row = json!({"id": PERSON, "kind": "decision", "title": format!("From {named}"), "author_kind": "human"});
    let asked = [PERSON.to_string()];
    let found = found_items(&rows(json!([{"representative": row}])), &asked).unwrap();
    for labeled in [true, false] {
        with_source(Fake::Silent, labeled, |_| {
            let links = current().unwrap();
            links.arrived(Answer::Site(Some(SITE.into())));
            links.arrived(Answer::Items {
                asked: asked.to_vec(),
                found: found.clone(),
            });
            let address = format!("{SITE}/decisions/{PERSON}");
            for shown in [text(PERSON), markdown(PERSON)] {
                assert_no_raw_id(&shown);
                assert!(
                    visible(&shown).starts_with("🌿 Kory Source item"),
                    "{shown:?}"
                );
                assert!(shown.contains(&address), "{shown:?}");
            }
        });
    }
}

#[test_case("Follow up on eng-42", true; "its own id")]
#[test_case("Eng-42: follow up", true; "its own id in capitals")]
#[test_case("Follow up on eng-421", false; "a longer id")]
#[test_case("Use utf-8", false; "an ordinary word")]
fn a_work_title_that_names_its_own_id_is_neutral_and_still_opens(title: &str, hidden: bool) {
    let row = json!({"id": "eng-42", "kind": "work", "title": title});
    let asked = ["eng-42".to_string()];
    let found = found_items(&rows(json!([{"representative": row}])), &asked).unwrap();
    for labeled in [true, false] {
        with_source(Fake::Silent, labeled, |_| {
            let links = current().unwrap();
            links.arrived(Answer::Site(Some(SITE.into())));
            links.arrived(Answer::Items {
                asked: asked.to_vec(),
                found: found.clone(),
            });
            let shown = text("eng-42");
            let name = if hidden { ITEM } else { title };
            assert!(
                visible(&shown).starts_with(&format!("🌿 {name}")),
                "{shown:?}"
            );
            assert!(shown.contains(&format!("{SITE}/work/eng-42")), "{shown:?}");
        });
    }
}

#[test]
fn a_hostile_title_cannot_reach_the_terminal() {
    let titled = |title: &str| {
        let row = json!({"id": PERSON, "kind": "decision", "title": title, "author_kind": "agent"});
        item(&row, &row).map(|item| item.title)
    };
    assert_eq!(
        titled("Good\x1b]8;;https://evil.example\x07 link\x1b[2J\u{202e}\r\nnext").as_deref(),
        Some("Good link next")
    );
    assert_eq!(titled("\x1b[2J"), None);
}

#[test_case(json!({"id": PERSON, "url": format!("{SITE}/decisions/{PERSON}")}), Some(SITE); "own address")]
#[test_case(json!({"id": PERSON, "url": format!("{SITE}/base/decisions/{PERSON}")}), Some("https://source.example/base"); "site under a path")]
#[test_case(json!({"id": PERSON}), None; "no address")]
#[test_case(json!({"id": PERSON, "url": format!("{SITE}/decisions/{AGENT}")}), None; "another record")]
#[test_case(json!({"id": PERSON, "url": format!("http://source.example/decisions/{PERSON}")}), None; "not encrypted")]
#[test_case(json!({"id": PERSON, "url": format!("javascript:x/decisions/{PERSON}")}), None; "not a page")]
#[test_case(json!({"id": PERSON, "url": format!("https://u:p@source.example/decisions/{PERSON}")}), None; "credentials")]
#[test_case(json!({"id": PERSON, "url": format!("https://source.example/\x1b/decisions/{PERSON}")}), None; "control characters")]
fn the_site_comes_only_from_a_rows_own_address(row: Value, site: Option<&str>) {
    assert_eq!(site_of(&json!({"items": [row]})).as_deref(), site);
}

#[test_case(&[("TERM_PROGRAM", "iTerm.app"), ("TERM_PROGRAM_VERSION", "3.5.1")], true)]
#[test_case(&[("TERM_PROGRAM", "iTerm.app"), ("TERM_PROGRAM_VERSION", "3.0")], false)]
#[test_case(&[("TERM_PROGRAM", "vscode"), ("TERM_PROGRAM_VERSION", "1.96.2")], true)]
#[test_case(&[("TERM_PROGRAM", "WezTerm")], true)]
#[test_case(&[("TERM_PROGRAM", "ghostty")], true)]
#[test_case(&[("TERM_PROGRAM", "Apple_Terminal")], false)]
#[test_case(&[("TERM", "xterm-kitty")], true)]
#[test_case(&[("TERM", "alacritty")], true)]
#[test_case(&[("TERM", "foot")], true)]
#[test_case(&[("WT_SESSION", "x")], true)]
#[test_case(&[("VTE_VERSION", "7600")], true)]
#[test_case(&[("KONSOLE_VERSION", "230804")], true)]
#[test_case(&[("TERM", "xterm-256color")], false)]
#[test_case(&[("TERM", "tmux-256color"), ("WT_SESSION", "x")], false)]
#[test_case(&[("TMUX", "/tmp/x"), ("TERM_PROGRAM", "WezTerm")], false)]
#[test_case(&[("STY", "1.x"), ("VTE_VERSION", "7600")], false)]
#[test_case(&[("TMUX", "/tmp/x"), ("FORCE_HYPERLINK", "1")], true)]
#[test_case(&[("TERM_PROGRAM", "WezTerm"), ("FORCE_HYPERLINK", "0")], false)]
fn terminals_known_to_label_links(env: &[(&str, &str)], labeled: bool) {
    let read = |name: &str| {
        env.iter()
            .find(|(key, _)| *key == name)
            .map(|(_, value)| value.to_string())
    };
    assert_eq!(labels_links(read), labeled);
}
