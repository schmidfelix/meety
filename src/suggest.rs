//! Folder suggestions by the AI. It only suggests; the user files. One small call for many meetings.

use std::collections::HashSet;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use rusqlite::{Connection, TransactionBehavior, params};

use crate::chat::Ask;
use crate::db::{self, Result, split_lines};
use crate::filing::{self, Folder};
use crate::gate::{self, About};
use crate::ui::fold;
use crate::{ai, first, summary};

/// Meetings per call. A series counts once.
const BATCH: usize = 40;
/// The import and the calendar go first, they know more about the meetings.
const START: Duration = Duration::from_secs(20);
const POLL: Duration = Duration::from_secs(5);
/// This many answers that make no sense, then a meeting gets no suggestion.
const MAX_ATTEMPTS: u32 = 3;
/// After an error; nobody is waiting for this.
const REST: Duration = Duration::from_secs(60 * 60);

struct Due {
    id: String,
    series: Option<String>,
    attempts: u32,
    /// What the AI gets to see.
    text: String,
}

/// Runs as long as the app. `done` is called after new suggestions.
pub fn watch(conn: &mut Connection, ask: &Ask, done: impl Fn()) {
    let mut next = Instant::now() + START;
    loop {
        std::thread::sleep(POLL);
        // Summaries first: they are what a suggestion is based on.
        if Instant::now() < next || !matches!(db::next_pending(conn), Ok(None)) {
            continue;
        }
        match suggest(conn, ask) {
            Ok(false) => {}
            Ok(true) => done(),
            Err(e) => {
                eprintln!("Suggesting folders: {e}");
                next = Instant::now() + REST;
            }
        }
    }
}

/// Asks about one batch of meetings, each only once if the answer makes sense. `false`: nothing new.
pub fn suggest(conn: &mut Connection, ask: &Ask) -> Result<bool> {
    if first::is_waiting(conn)? {
        return Ok(false);
    }
    // One meeting speaks for its series, and what was once said about a series holds for later meetings.
    let inherited = conn.execute(
        "INSERT INTO suggestions (meeting_id, folder_id, name, dismissed)
         SELECT m.id, s.folder_id, s.name, max(s.dismissed) FROM meetings m
             JOIN meetings o ON o.series = m.series JOIN suggestions s ON s.meeting_id = o.id
         WHERE m.id NOT IN (SELECT meeting_id FROM suggestions) GROUP BY m.id",
        [],
    )? > 0;
    let before = gate::marked(conn)?;
    let due = due(conn)?;
    let mut seen = HashSet::new();
    // New ones first. After a useless answer in ever smaller groups (40, 10, 2), so that a meeting the AI can’t cope
    // with does not spoil it for the others.
    let attempts = due.iter().map(|d| d.attempts).min().unwrap_or_default();
    let batch: Vec<&Due> = due
        .iter()
        .filter(|d| d.attempts == attempts && d.series.as_ref().is_none_or(|s| seen.insert(s)))
        .take(BATCH >> (2 * attempts))
        .collect();
    if batch.is_empty() {
        return Ok(inherited);
    }
    let folders = filing::folders(conn)?;
    let suggested = suggested(conn)?;
    let request = ai::Request {
        system: &(ai::about(db::setting(conn, ai::ABOUT)?.as_deref()) + include_str!("../prompts/folders.md")),
        input: &(ai::block("own", &list_or_none(&own_domains(conn)?)) + &input(conn, &folders, &suggested, &batch)?),
        model: "sonnet",
        effort: "low",
        mcp: None,
    };
    // The network or the account say nothing about these meetings, so such an error does not count. After any other,
    // a pause is due as well.
    let mut error = None;
    let ids: Vec<String> = batch.iter().map(|d| d.id.clone()).collect();
    let about = About { meetings: &ids, folder: None, others: Some(&before), confirmed: false };
    let names = match gate::ask(ask, conn, &about, request, &AtomicBool::new(false), &mut |_| {}) {
        Ok(answer) => parse(&answer, batch.len()),
        Err(e) if ai::is_about_the_text(&e) => None,
        Err(e) if gate::is_refusal(&e) => return Ok(inherited),
        Err(e) if ai::is_outage(&e) => return Err(e.into()),
        Err(e) => {
            error = Some(e);
            None
        }
    };
    let same = |d: &Due| {
        let same = due.iter().filter(|o| o.id == d.id || o.series.is_some() && o.series == d.series);
        same.map(|o| o.id.clone()).collect::<Vec<_>>()
    };
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let Some(names) = names else {
        for id in batch.iter().flat_map(|d| same(d)) {
            tx.execute("UPDATE meetings SET folder_attempts = ?2 WHERE id = ?1", params![id, attempts + 1])?;
        }
        tx.commit()?;
        eprintln!("Suggesting folders: no usable answer about {} meetings, attempt {}", batch.len(), attempts + 1);
        return error.map_or(Ok(inherited), |e| Err(e.into()));
    };
    // Something it read is gone, for example because a passage was cleaned up, and the names may have it. Asked again.
    let (now, left) = (self::due(&tx)?, self::suggested(&tx)?);
    if !batch.iter().all(|d| now.iter().any(|n| (&n.id, &n.text) == (&d.id, &d.text)))
        || !suggested.iter().all(|name| left.contains(name))
    {
        return Ok(true);
    }
    let mut known = suggested;
    for (d, name) in batch.iter().zip(names) {
        let (folder, name) = match name.and_then(|n| settle(&n, &folders, &mut known)) {
            Some(Target::Folder(id)) => (Some(id), None),
            Some(Target::New(name)) => (None, Some(name)),
            None => (None, None),
        };
        for id in same(d) {
            // The folder may be gone by now.
            tx.execute(
                "INSERT OR IGNORE INTO suggestions (meeting_id, folder_id, name)
                 SELECT ?1, (SELECT id FROM folders WHERE id = ?2), ?3 FROM meetings WHERE id = ?1",
                params![id, folder, name],
            )?;
        }
    }
    tx.commit()?;
    Ok(true)
}

/// Meetings with a summary that are in no folder and were not asked about yet. One from before a passage was removed
/// waits until the user has settled what happens to it. A folder of the series and a choice
/// of the user settle the matter without AI.
fn due(conn: &Connection) -> Result<Vec<Due>> {
    let own = own_domains(conn)?;
    let clean = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ").replace('<', " ");
    let short = |s: &str, max: usize| clean(s).chars().take(max).collect::<String>();
    let mut q = conn.prepare(&format!(
        "SELECT id, series, {}, {}, attendees, companies, tags, html, keywords,
             (SELECT max(folder_attempts) FROM meetings o WHERE o.id = meetings.id OR o.series = meetings.series)
         FROM meetings JOIN summaries ON meeting_id = id
         WHERE html IS NOT NULL AND {} IS NULL AND NOT folder_by_user AND id NOT IN (SELECT meeting_id FROM suggestions)
             AND id NOT IN (SELECT id FROM no_ai) AND NOT stale AND folder_attempts < {MAX_ATTEMPTS}
         ORDER BY started_at_ms DESC, id",
        db::TITLE,
        db::PLANNED,
        db::FOLDER
    ))?;
    let rows = q.query_map([], |r| {
        let (title, planned): (String, Option<String>) = (r.get(2)?, r.get(3)?);
        let mut companies = split_lines(r.get(5)?);
        companies.retain(|c| !own.contains(c));
        let invited = split_lines(r.get(4)?).iter().map(|g| filing::guest_name_for_ai(g)).collect();
        let list = |l: Vec<String>, max| l.into_iter().take(max).collect::<Vec<_>>().join(", ");
        let summary = summary::plain(&r.get::<_, String>(7)?);
        let facts = [
            ("Title", short(&title, 120)),
            ("Calendar", short(&planned.filter(|p| *p != title).unwrap_or_default(), 120)),
            ("Invited", short(&list(invited, 8), 200)),
            ("Companies", short(&list(companies, 5), 120)),
            ("Tags", short(&list(split_lines(r.get(6)?), 5), 80)),
            ("Search terms", short(&r.get::<_, String>(8)?, 200)),
            ("Summary", short(&summary, 350)),
        ];
        let text = facts.iter().filter(|(_, v)| !v.is_empty()).map(|(k, v)| format!("{k}: {v}\n")).collect();
        Ok(Due { id: r.get(0)?, series: r.get(1)?, attempts: r.get(9)?, text })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// Names of new folders that are still waiting for the user.
fn suggested(conn: &Connection) -> Result<Vec<String>> {
    let mut q = conn.prepare(
        "SELECT DISTINCT name FROM suggestions JOIN meetings ON id = meeting_id
         WHERE name IS NOT NULL AND id NOT IN (SELECT id FROM no_ai)
             AND id NOT IN (SELECT meeting_id FROM summaries WHERE stale) ORDER BY name",
    )?;
    Ok(q.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?)
}

fn input(conn: &Connection, folders: &[Folder], suggested: &[String], batch: &[&Due]) -> Result<String> {
    let mut meetings = db::meetings(conn)?;
    // Their titles may be from before a passage was removed.
    let mut q = conn.prepare("SELECT meeting_id FROM summaries WHERE stale")?;
    let stale = q.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<HashSet<String>>>()?;
    meetings.retain(|m| !stale.contains(&m.id));
    let line = |f: &Folder| {
        let titles: Vec<&str> =
            meetings.iter().filter(|m| m.folder == Some(f.id) && !m.no_ai).map(|m| m.title.as_str()).take(5).collect();
        let titles = if titles.is_empty() { String::new() } else { format!(" (for example: {})", titles.join("; ")) };
        format!("- {}{titles}", f.name)
    };
    // The name can be that of a client nobody is to know about.
    let known = folders.iter().filter(|f| !f.no_ai).map(line).collect::<Vec<_>>().join("\n");
    let batch: Vec<String> = batch.iter().enumerate().map(|(i, d)| format!("Meeting {}\n{}", i + 1, d.text)).collect();
    Ok([("folders", known), ("suggested", list_or_none(suggested)), ("meetings", batch.join("\n"))]
        .iter()
        .map(|(tag, text)| ai::block(tag, if text.is_empty() { "(none)" } else { text }))
        .collect())
}

/// The folder name for each of the `count` meetings. Entries that make no sense count as "no suggestion"; `None` if
/// the whole answer is unusable.
fn parse(answer: &str, count: usize) -> Option<Vec<Option<String>>> {
    let json = answer.get(answer.find('[')?..=answer.rfind(']')?)?;
    let entries: Vec<serde_json::Value> = serde_json::from_str(json).ok()?;
    let mut names = vec![None; count];
    for e in &entries {
        let i = e["meeting"].as_u64().and_then(|n| usize::try_from(n).ok()?.checked_sub(1));
        if let Some(slot) = i.and_then(|i| names.get_mut(i)) {
            *slot = e["folder"].as_str().map(str::to_owned);
        }
    }
    Some(names)
}

#[derive(Debug, PartialEq)]
enum Target {
    Folder(i64),
    New(String),
}

/// Matches a name with the existing folders and those already suggested, so that no near duplicates arise.
fn settle(name: &str, folders: &[Folder], known: &mut Vec<String>) -> Option<Target> {
    let name = name.split_whitespace().collect::<Vec<_>>().join(" ");
    let key = key(&name);
    if key.is_empty() || name.chars().count() > 40 || name.contains(['<', '>', '{', '}', '\\']) {
        return None;
    }
    if let Some(f) = folders.iter().find(|f| self::key(&f.name) == key) {
        return Some(Target::Folder(f.id));
    }
    if let Some(same) = known.iter().find(|k| self::key(k) == key) {
        return Some(Target::New(same.clone()));
    }
    known.push(name.clone());
    Some(Target::New(name))
}

/// What a name has in common with its other spellings: "Nord-Wind GmbH & Co. KG" and "Nordwind" are the same.
fn key(name: &str) -> String {
    const LEGAL: [&str; 16] =
        ["gmbh", "mbh", "ag", "kg", "ug", "ohg", "gbr", "se", "ev", "co", "inc", "ltd", "llc", "corp", "sarl", "bv"];
    let folded = fold(name).replace("e.v.", "ev").replace("e. v.", "ev");
    let words: Vec<&str> = folded.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).collect();
    let mut rest = &words[..];
    // Only at the end, and never the whole name.
    while let [_, .., last] = rest
        && LEGAL.contains(last)
    {
        rest = &rest[..rest.len() - 1];
    }
    rest.concat()
}

/// Key of the setting with the user's own domains, one per line.
const OWN: &str = "own-domains";

/// Known from the event itself. If the calendar never says who the user is, a domain found in more than half of the
/// meetings with guests counts, as colleagues are invited most often.
pub fn own_domains(conn: &Connection) -> Result<Vec<String>> {
    let known = split_lines(db::setting(conn, OWN)?);
    if !known.is_empty() {
        return Ok(known);
    }
    let mut q = conn.prepare("SELECT companies FROM meetings WHERE companies <> ''")?;
    let all: Vec<Vec<String>> = q.query_map([], |r| Ok(split_lines(r.get(0)?)))?.collect::<rusqlite::Result<_>>()?;
    let mut domains = all.concat();
    domains.sort();
    domains.dedup();
    domains.retain(|d| all.len() >= 5 && all.iter().filter(|m| m.contains(d)).count() * 2 > all.len());
    Ok(domains)
}

fn list_or_none(list: &[String]) -> String {
    if list.is_empty() { "(none)".into() } else { list.join("\n") }
}

pub fn remember_own_domain(conn: &Connection, domain: &str) -> Result<()> {
    let mut own = split_lines(db::setting(conn, OWN)?);
    if own.iter().any(|d| d == domain) {
        return Ok(());
    }
    own.push(domain.to_owned());
    db::set_setting(conn, OWN, Some(&own.join("\n")))
}

/// The company behind an address; `None` for mailboxes anyone can have.
pub fn company(email: &str) -> Option<String> {
    const ANYONE: [&str; 24] = [
        "gmail.com",
        "googlemail.com",
        "outlook.com",
        "outlook.de",
        "hotmail.com",
        "hotmail.de",
        "live.com",
        "live.de",
        "msn.com",
        "icloud.com",
        "me.com",
        "mac.com",
        "yahoo.com",
        "yahoo.de",
        "gmx.de",
        "gmx.net",
        "gmx.at",
        "gmx.ch",
        "web.de",
        "t-online.de",
        "freenet.de",
        "posteo.de",
        "mailbox.org",
        "proton.me",
    ];
    let domain = email.rsplit_once('@')?.1.trim().to_lowercase();
    // Calendars that invite themselves as a guest.
    let machine = domain.ends_with("calendar.google.com");
    (domain.contains('.') && !machine && !ANYONE.contains(&domain.as_str())).then_some(domain)
}

/// The user does not want these suggestions, or does after all.
pub fn dismiss(conn: &Connection, ids: &[String], dismissed: bool) -> Result<()> {
    for id in ids {
        conn.execute("UPDATE suggestions SET dismissed = ?2 WHERE meeting_id = ?1", params![id, dismissed])?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::filing::Scope;
    use crate::gate::Checked;

    fn setup(name: &str, count: i64) -> Connection {
        let mut conn = db::open(&crate::hex::tests::temp_dir(name)).unwrap();
        for i in 1..=count {
            let id = format!("m{i}");
            db::save(&mut conn, &db::tests::meeting(&id, i * 1000)).unwrap();
            db::begin_summary(&conn, &id, 1).unwrap();
            db::finish_summary(&mut conn, &id, "<p>Text</p>", Some(&format!("Titel {i}")), "", false, None).unwrap();
        }
        conn
    }

    fn answer(text: &str) -> Box<Ask> {
        let text = text.to_owned();
        Box::new(move |_, _, _| Ok(text.clone()))
    }

    fn open(conn: &Connection) -> Vec<(String, String)> {
        let all = db::meetings(conn).unwrap().into_iter();
        let mut open: Vec<_> = all.filter_map(|m| Some((m.id, m.suggested?))).collect();
        open.sort();
        open
    }

    fn pairs(list: &[(&str, &str)]) -> Vec<(String, String)> {
        list.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect()
    }

    #[test]
    fn the_user_and_the_series_come_before_the_ai() {
        let mut conn = setup("vorschlag-vorrang", 7);
        let garden = filing::create_folder(&conn, "Garten GmbH").unwrap();
        // m1 filed by hand, m2 taken out on purpose, m3 through its series, m4 and m5 in a series without a folder.
        filing::place(&mut conn, &["m1".into(), "m2".into()], Some(garden), Scope::Auto).unwrap();
        filing::place(&mut conn, &["m2".into()], None, Scope::Auto).unwrap();
        conn.execute("UPDATE meetings SET folder_by_user = 1 WHERE id = 'm2'", []).unwrap();
        conn.execute("UPDATE meetings SET series = 'a' WHERE id = 'm3'", []).unwrap();
        conn.execute("INSERT INTO series VALUES ('a', ?1)", [garden]).unwrap();
        conn.execute("UPDATE meetings SET series = 'b' WHERE id IN ('m4', 'm5')", []).unwrap();
        let ids: Vec<_> = due(&conn).unwrap().into_iter().map(|d| d.id).collect();
        assert_eq!(ids, ["m7", "m6", "m5", "m4"]);

        db::set_setting(&conn, ai::ABOUT, Some("Mia Berg")).unwrap();
        // m7, m6 and one for the series.
        let ask = |r: &Checked, _: &AtomicBool, _: &mut dyn FnMut(ai::Event)| {
            assert!(r.input.contains("- Garten GmbH (for example: Titel 3; Titel 1)"), "{}", r.input);
            assert!(r.system.starts_with("<about>\nMia Berg") && r.system.contains("You suggest folders"));
            assert!(r.input.contains("Meeting 3") && !r.input.contains("Meeting 4"), "{}", r.input);
            Ok(r#"Sure: [{"meeting":1,"folder":"garten"},{"meeting":2,"folder":null},{"meeting":3,"folder":"Nordwind"}]"#.into())
        };
        assert!(suggest(&mut conn, &ask).unwrap());
        assert_eq!(open(&conn), pairs(&[("m4", "Nordwind"), ("m5", "Nordwind"), ("m7", "Garten GmbH")]));
        let never = |_: &Checked, _: &AtomicBool, _: &mut dyn FnMut(ai::Event)| panic!("asked again");
        assert!(!suggest(&mut conn, &never).unwrap());

        // Dismissed for good, also for later meetings of the series.
        dismiss(&conn, &["m4".into(), "m5".into()], true).unwrap();
        let mut late = db::tests::meeting("m8", 8000);
        late.title = "Later".into();
        db::save(&mut conn, &late).unwrap();
        conn.execute("UPDATE meetings SET series = 'b' WHERE id = 'm8'", []).unwrap();
        suggest(&mut conn, &never).unwrap();
        assert_eq!(open(&conn), pairs(&[("m7", "Garten GmbH")]));
        dismiss(&conn, &["m4".into(), "m5".into()], false).unwrap();
        assert_eq!(open(&conn).len(), 3);
    }

    #[test]
    fn accepting_follows_the_series_rule_and_can_be_undone() {
        let mut conn = setup("vorschlag-annehmen", 4);
        conn.execute("UPDATE meetings SET series = 'b' WHERE id IN ('m1', 'm2')", []).unwrap();
        let names = r#"[{"meeting":1,"folder":"Südwind"},{"meeting":2,"folder":"Süd-Wind AG"},{"meeting":3,"folder":"Nordwind"}]"#;
        suggest(&mut conn, &*answer(names)).unwrap();
        let all = open(&conn);
        assert_eq!(all, pairs(&[("m1", "Nordwind"), ("m2", "Nordwind"), ("m3", "Südwind"), ("m4", "Südwind")]));
        let undo = filing::accept(&mut conn, &all).unwrap().0;
        assert!(open(&conn).is_empty());
        let rule: i64 = conn.query_row("SELECT count(*) FROM series WHERE id = 'b'", [], |r| r.get(0)).unwrap();
        assert_eq!((rule, filing::folders(&conn).unwrap().len()), (1, 2));
        filing::undo(&mut conn, &undo).unwrap();
        assert_eq!((open(&conn), filing::folders(&conn).unwrap().len()), (all, 0), "new folders go again as well");
        // Once the folder exists, the suggestion means that one.
        filing::create_folder(&conn, "NORDWIND").unwrap();
        assert_eq!(open(&conn)[0].1, "NORDWIND");
    }

    #[test]
    fn taking_out_of_a_folder_is_a_choice_and_undo_brings_suggestions_back() {
        let mut conn = setup("vorschlag-heraus", 4);
        let names =
            r#"[{"meeting":1,"folder":"Nordwind"},{"meeting":2,"folder":"Nordwind"},{"meeting":3,"folder":"A"}]"#;
        let a = filing::create_folder(&conn, "A").unwrap();
        suggest(&mut conn, &*answer(names)).unwrap();
        let all = open(&conn);
        assert_eq!(all, pairs(&[("m2", "A"), ("m3", "Nordwind"), ("m4", "Nordwind")]));

        // Accepted, then taken out.
        let folder = filing::accept(&mut conn, &all[2..]).unwrap().2;
        let undo = filing::place(&mut conn, &["m4".into()], None, Scope::Auto).unwrap().0;
        assert_eq!(open(&conn), all[..2]);
        filing::undo(&mut conn, &undo).unwrap();
        assert_eq!(db::meetings(&conn).unwrap()[0].folder, Some(folder));

        // The folder is deleted: nobody is asked about it again, unless that is undone.
        let undo = filing::delete_folder(&mut conn, folder).unwrap();
        assert_eq!(open(&conn), all[..1]);
        filing::undo(&mut conn, &undo).unwrap();
        assert_eq!(open(&conn), all[..2]);
        // The same for a folder that was there before the suggestion.
        let undo = filing::delete_folder(&mut conn, a).unwrap();
        assert_eq!(open(&conn), all[1..2]);
        filing::undo(&mut conn, &undo).unwrap();
        assert_eq!(open(&conn), all[..2]);

        // Filed by hand before the AI was ever asked, then taken out.
        filing::place(&mut conn, &["m1".into()], Some(a), Scope::Auto).unwrap();
        conn.execute("DELETE FROM suggestions WHERE meeting_id = 'm1'", []).unwrap();
        filing::place(&mut conn, &["m1".into()], None, Scope::Auto).unwrap();
        assert!(due(&conn).unwrap().is_empty());
    }

    #[test]
    fn broken_answers_change_nothing() {
        let mut conn = setup("vorschlag-kaputt", 2);
        // No network: that is not the meetings' fault, and they are asked about again later.
        let offline =
            |_: &Checked, _: &AtomicBool, _: &mut dyn FnMut(ai::Event)| Err("No connection to Claude.".into());
        for _ in 0..5 {
            assert!(suggest(&mut conn, &offline).is_err());
        }
        assert_eq!(due(&conn).unwrap().iter().map(|d| d.attempts).collect::<Vec<_>>(), [0, 0]);
        for broken in ["Sorry, I can’t.", "[{\"meeting\": 1"] {
            assert!(!suggest(&mut conn, &*answer(broken)).unwrap(), "{broken}");
            assert_eq!(due(&conn).unwrap().len(), 2, "asked again later");
        }
        assert!(["", "] and [", "[1, 2"].iter().all(|broken| parse(broken, 2).is_none()));
        // Single nonsense counts as no suggestion, and nothing is asked twice.
        let long = "x".repeat(50);
        let odd = format!(
            r#"[{{"meeting":0,"folder":"A"}},{{"meeting":9,"folder":"B"}},{{"meeting":1,"folder":"{long}"}},7]"#
        );
        suggest(&mut conn, &*answer(&odd)).unwrap();
        assert!(open(&conn).is_empty() && due(&conn).unwrap().is_empty());
    }

    #[test]
    fn one_meeting_the_ai_fails_at_does_not_stop_the_others() {
        let mut conn = setup("vorschlag-stoerer", 50);
        conn.execute("UPDATE meetings SET ai_title = 'BAD' WHERE id = 'm20'", []).unwrap();
        static CALLS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let ask = |r: &Checked, _: &AtomicBool, _: &mut dyn FnMut(ai::Event)| {
            CALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if r.input.contains("BAD") {
                return Err("Claude declined the request.".into());
            }
            let count = r.input.matches("\nMeeting ").count() + 1;
            let entries: Vec<_> = (1..=count).map(|i| format!(r#"{{"meeting":{i},"folder":"Nordwind"}}"#)).collect();
            Ok(format!("[{}]", entries.join(",")))
        };
        for _ in 0..30 {
            suggest(&mut conn, &ask).unwrap();
        }
        assert!(due(&conn).unwrap().is_empty());
        assert!(open(&conn).len() >= 48, "{}", open(&conn).len());
        assert!(CALLS.load(std::sync::atomic::Ordering::Relaxed) <= 11);
    }

    #[test]
    fn the_ai_gets_names_but_no_addresses() {
        let conn = setup("vorschlag-adressen", 1);
        let guests =
            "anna.hoffmann@nordwind.example\nBen Kraus <ben@nordwind.example>\n12345@nordwind.example\nCarla Lind";
        conn.execute("UPDATE meetings SET attendees = ?1", [guests]).unwrap();
        let text = &due(&conn).unwrap()[0].text;
        assert!(text.contains("Invited: Anna Hoffmann, Ben Kraus, Someone without a name, Carla Lind\n"), "{text}");
        assert!(guests.lines().all(|g| !filing::guest_for_ai(g).contains('@')));
    }

    #[test]
    fn names_and_domains_are_matched() {
        for same in ["Nordwind", "nord-wind", "Nordwind GmbH & Co. KG", "NORDWIND e.V."] {
            assert_eq!(key(same), "nordwind", "{same}");
        }
        assert_ne!(key("Nordwind"), key("Nordwind Logistik"));
        assert_eq!(key("AG"), "ag");
        assert_eq!(company("a@Nordwind.example").as_deref(), Some("nordwind.example"));
        // Without the user's own address, the domain in most meetings is the own company.
        let conn = setup("domains", 5);
        for (i, companies) in
            ["own.example\na.example", "own.example", "own.example\nb.example", "a.example", "own.example"]
                .iter()
                .enumerate()
        {
            conn.execute("UPDATE meetings SET companies = ?2 WHERE id = ?1", params![format!("m{}", i + 1), companies])
                .unwrap();
        }
        assert_eq!(own_domains(&conn).unwrap(), ["own.example"]);
        assert!(due(&conn).unwrap().iter().all(|d| !d.text.contains("own.example")));
        remember_own_domain(&conn, "me.example").unwrap();
        assert_eq!(own_domains(&conn).unwrap(), ["me.example"]);
        for nobody in ["a@gmail.com", "x@group.calendar.google.com", "anna", "a@localhost"] {
            assert_eq!(company(nobody), None, "{nobody}");
        }
    }

    /// Asks the real AI once. MEETY_LIVE_FOLDERS holds made-up meetings as JSON:
    /// {"folders": {"Name": ["title", …]}, "meetings": [{"title", "planned", "invited", "companies", "summary", "want"}]}
    #[test]
    #[ignore]
    fn live_suggestions() {
        let path = std::env::var_os("MEETY_LIVE_FOLDERS").unwrap();
        let data: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        let list = data["meetings"].as_array().unwrap();
        let mut conn = setup("vorschlag-live", list.len() as i64);
        let text = |m: &serde_json::Value, key: &str| m[key].as_str().unwrap_or_default().replace(", ", "\n");
        for (i, m) in list.iter().enumerate() {
            conn.execute(
                "UPDATE meetings SET ai_title = ?2, event_title = nullif(?3, ''), attendees = ?4, companies = ?5 WHERE id = ?1",
                params![format!("m{}", i + 1), m["title"].as_str(), m["planned"].as_str().unwrap_or_default(), text(m, "invited"), text(m, "companies")],
            )
            .unwrap();
            conn.execute(
                "UPDATE summaries SET html = ?2 WHERE meeting_id = ?1",
                params![format!("m{}", i + 1), format!("<p>{}</p>", m["summary"].as_str().unwrap())],
            )
            .unwrap();
        }
        for (f, (name, titles)) in data["folders"].as_object().unwrap().iter().enumerate() {
            let folder = filing::create_folder(&conn, name).unwrap();
            for (i, title) in titles.as_array().unwrap().iter().enumerate() {
                let id = format!("f{f}-{i}");
                db::save(&mut conn, &db::tests::meeting(&id, 1)).unwrap();
                db::rename_meeting(&mut conn, &id, title.as_str().unwrap()).unwrap();
                filing::place(&mut conn, &[id], Some(folder), Scope::Auto).unwrap();
            }
        }
        suggest(&mut conn, &crate::jobs::ask_claude).unwrap();
        let got = open(&conn);
        let mut right = 0;
        for (i, m) in list.iter().enumerate() {
            let id = format!("m{}", i + 1);
            let name = got.iter().find(|(g, _)| *g == id).map(|(_, n)| n.as_str());
            let ok = name == m["want"].as_str();
            right += ok as usize;
            println!("{} {:?} -> {name:?}, wanted {}", if ok { "ok " } else { "BAD" }, m["title"], m["want"]);
        }
        println!("{right} of {}", list.len());
    }

    #[test]
    fn nothing_from_before_a_passage_was_removed_is_sent() {
        let mut conn = setup("suggest-stale", 4);
        // One to file, one in a folder, one with a suggestion, and one that has nothing to do with it.
        conn.execute("UPDATE meetings SET ai_title = 'Secret' WHERE id <> 'm4'", []).unwrap();
        conn.execute("UPDATE summaries SET stale = 1, html = 'Secret' WHERE meeting_id <> 'm4'", []).unwrap();
        let folder = filing::create_folder(&conn, "Garden").unwrap();
        filing::place(&mut conn, &["m2".into()], Some(folder), Scope::Auto).unwrap();
        conn.execute("INSERT INTO suggestions (meeting_id, name) VALUES ('m3', 'Secret')", []).unwrap();
        let ask = |r: &Checked, _: &AtomicBool, _: &mut dyn FnMut(ai::Event)| {
            assert!(r.input.contains("Titel 4") && r.input.contains("Garden") && !r.input.contains("Secret"));
            Ok("[]".to_owned())
        };
        assert!(suggest(&mut conn, &ask).unwrap());
        assert!(!suggest(&mut conn, &ask).unwrap(), "the first one waits");
        crate::trash::keep_leftovers(&conn, "m1").unwrap();
        assert_eq!(due(&conn).unwrap().len(), 1);
    }

    #[test]
    fn an_answer_from_before_cleaning_up_is_dropped() {
        for old in ["m1", "m2"] {
            let mut conn = setup(&format!("suggest-clean-{old}"), 2);
            let dir = std::path::Path::new(conn.path().unwrap()).parent().unwrap().to_owned();
            // Either the summary it reads goes, or a name that was suggested before.
            conn.execute("INSERT INTO suggestions (meeting_id, name) VALUES ('m2', 'Secret')", []).unwrap();
            let ask = move |_: &Checked, _: &AtomicBool, _: &mut dyn FnMut(ai::Event)| {
                let mut conn = db::open(&dir).unwrap();
                conn.execute("UPDATE summaries SET stale = 1 WHERE meeting_id = ?1", [old]).unwrap();
                assert!(crate::trash::clean(&mut conn, old, false, true).unwrap());
                Ok(r#"[{"meeting": 1, "folder": "Secret"}]"#.to_owned())
            };
            assert!(suggest(&mut conn, &ask).unwrap(), "asked again");
            let names = "SELECT count(*) FROM suggestions WHERE meeting_id = 'm1' OR meeting_id = ?1";
            assert_eq!(conn.query_row(names, [old], |r| r.get::<_, i64>(0)).unwrap(), 0, "{old}");
        }
    }
}
