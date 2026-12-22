//! The next events of today above the list of meetings, with what there is to know before them. See `briefing.rs`.

use std::collections::HashMap;

use rune::{El, TextStyle, Tx, col, icon, row, text};
use rune_kit::{Kit, glyphs};

use crate::briefing::{Point, Upcoming};
use crate::detail::NOTES;
use crate::ui::{BODY, State, clock};
use crate::{manage, record, summary};

/// Events shown before "more".
const SHOWN: usize = 3;
/// In a lower window, the points only show on request, so that the list stays in view.
const ROOMY: f32 = 640.0;
const HOURS: f32 = 92.0;

#[derive(Default)]
pub struct Today {
    pub list: Vec<Upcoming>,
    all: bool,
    /// Events the user folded (`false`) or unfolded.
    unfolded: HashMap<String, bool>,
    /// Recordings made for an event, by its identifier, until the import knows them.
    pub recorded: HashMap<String, String>,
}

impl State {
    pub fn set_today(&mut self, list: Vec<Upcoming>) {
        self.today.list = list;
        self.refresh_event();
        self.filter();
    }

    /// Hides at once what rests on these meetings; `watch` brings back what is still true.
    pub fn forget_points(&mut self, ids: &[String]) {
        let open = self.open.iter_mut().filter_map(|o| o.event.as_deref_mut());
        for u in self.today.list.iter_mut().chain(open).filter(|u| u.meetings.iter().any(|m| ids.contains(m))) {
            (u.points, u.todos) = Default::default();
        }
    }

    /// Something changed that briefings may rest on.
    pub fn refresh_today(&self) {
        if let Some(back) = &self.back {
            _ = back.today.send(());
        }
    }
}

/// `None` where it does not belong, or if nothing is left for today.
pub fn block(s: &State, width: f32, height: f32, k: &Kit) -> Option<El> {
    let today = &s.today;
    if today.list.is_empty() || !s.at_all() || s.manage.tag.is_some() {
        return None;
    }
    // The list has to stay in view, also in the smallest window.
    let few = if height < 520.0 { 1 } else { SHOWN };
    // Only the next one that has something to say.
    let first = today.list.iter().take(few).find(|u| !points(u).is_empty()).filter(|_| height >= ROOMY);
    let shown = if today.all { today.list.len() } else { few };
    let events = today.list.iter().take(shown).map(|u| {
        let open = today.unfolded.get(&u.event.id).copied().unwrap_or(first.is_some_and(|f| f.event.id == u.event.id));
        event(s, u, open, width, k)
    });
    let more = today.list.len().saturating_sub(few);
    let more = (more > 0).then(|| {
        let label = if today.all { "Show less".into() } else { format!("{more} more") };
        let line = row().child(text(label).font(k.ty.ui).color(k.c.text_muted));
        manage::pressed_chip(line, false, k).key("today-more").on_press(|s: &mut State, tx: &mut Tx| {
            tx.instant();
            s.today.all = !s.today.all;
        })
    });
    let head = text("Today").font(k.ty.ui_medium).color(k.c.text_muted).pb(4.0).role("heading");
    let more = more.map(|m| row().w_full().pl(HOURS - 8.0).child(m));
    // Its text aligns with the rest of the column.
    let block = col().mt(14.0).px(14.0).py(10.0).mx(-14.0).radius(14.0).fill(k.c.layer_01);
    Some(block.child(head).children(events).children(more).key("today"))
}

pub fn points(u: &Upcoming) -> &[Point] {
    if u.points.is_empty() { &u.todos } else { &u.points }
}

fn event(s: &State, u: &Upcoming, open: bool, width: f32, k: &Kit) -> El {
    let id = &u.event.id;
    let foldable = !points(u).is_empty();
    let hours = if u.running { format!("until {}", &u.when[u.when.len() - 5..]) } else { u.when.clone() };
    let hours = text(hours).font(k.ty.ui).color(if u.running { k.c.text_accent } else { k.c.text_muted });
    let title = text(u.event.title.clone()).font(TextStyle::new(14.0, 500.0).lh(20.0)).color(k.c.text_base).truncate();
    let noted = s.notes_for(&u.event).is_some();
    let noted = noted.then(|| icon(&NOTES, 13.0).color(k.c.icon_muted).ml(6.0).label("With your notes"));
    let line = row().grow(1.0).min_w(0.0).min_h(30.0).center_y().radius(8.0);
    let line = line.child(row().w(HOURS).child(hours)).child(title.shrink()).children(noted);
    let of = u.event.clone();
    let line = k
        .focus_ring(k.interactive(line.role("button").focusable(true)), 2.0, 0.0)
        .key(format!("event-{id}"))
        .on_press(move |s: &mut State, tx: &mut Tx| s.open_event(&of, tx));
    let fold = foldable.then(|| {
        let arrow = if open { &glyphs::CHEVRON_DOWN } else { &glyphs::CHEVRON_RIGHT };
        let key = id.clone();
        let label = if open { "Hide what to know" } else { "Show what to know" };
        manage::small(arrow, label, &format!("fold-{id}"), k).expanded(open).on_press(
            move |s: &mut State, tx: &mut Tx| {
                tx.instant();
                s.today.unfolded.insert(key.clone(), !open);
            },
        )
    });
    let of = u.event.clone();
    let record = s.record.idle().then(|| {
        manage::small(&record::RECORD, "Record this meeting", &format!("record-{id}"), k)
            .on_press(move |s: &mut State, tx: &mut Tx| s.record_event(&of, tx))
    });
    let line = row().w_full().gap(4.0).center_y().child(line).children(fold).children(record);
    let points = points(u).iter().enumerate().filter(|_| open);
    let points = points.map(|(i, p)| point(s, u, i, p, width, k).pl(HOURS));
    col().w_full().child(line).children(points).key(format!("today-{id}"))
}

/// An own to-do needs no name.
pub fn wording(p: &Point) -> &str {
    p.text.split_once(':').filter(|_| summary::owner(&p.text) == "me").map_or(&*p.text, |(_, task)| task.trim())
}

/// The text leads to where it was said; next to it is when that was.
pub fn point(s: &State, u: &Upcoming, i: usize, p: &Point, width: f32, k: &Kit) -> El {
    let key = format!("point-{}-{i}", u.event.id);
    let sources = p.sources.iter().take(if width < ROOMY { 1 } else { 3 }).enumerate().map(|(n, source)| {
        let day = s.meetings.iter().find(|m| m.id == source.meeting).map(|m| manage::short_day(&m.day, false));
        let same = n > 0 && p.sources[n - 1].meeting == source.meeting;
        let small = |label: String| text(label).font(k.ty.small).color(k.c.text_muted).nowrap();
        let day = day.filter(|_| !same);
        let link = source.link();
        let chip = |label: El| {
            manage::pressed_chip(label, false, k)
                .gap(3.0)
                .px(5.0)
                .key(format!("{key}-{n}"))
                .help("Show where this was said")
                .on_press(move |s: &mut State, tx: &mut Tx| s.open_reference(&link, tx))
        };
        // The day once per meeting, then the places in it: marked, or they would read like a time of that day.
        let (day, place) = match source.line {
            Some((_, ms)) => {
                let mark = icon(&crate::detail::QUOTE, 11.0).color(k.c.icon_muted);
                (day.map(|day| small(day).px(5.0)), Some(chip(row().child(mark).child(small(clock(ms))))))
            }
            None => (None, day.map(|day| chip(row().child(small(day))))),
        };
        row().center_y().children(day).children(place)
    });
    let said = row().center_y().children(sources.collect::<Vec<_>>());
    let link = p.sources.first().map(|source| source.link());
    let content = text(wording(p).to_owned()).font(BODY).color(k.c.text_base).wrap().max_lines(2);
    let line = col().grow(1.0).min_w(0.0).radius(8.0).child(content);
    let line = k.focus_ring(line.role("button").focusable(true), 2.0, 0.0).key(key).on_press(
        move |s: &mut State, tx: &mut Tx| {
            if let Some(link) = &link {
                s.open_reference(link, tx);
            }
        },
    );
    row().w_full().py(3.0).gap(8.0).items_start().child(line).child(said)
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::briefing::Source;
    use crate::calendar::Event;
    use crate::detail::Open;
    use crate::ui::tests::{opened, wait};
    use crate::{db, manage::Place};

    pub fn upcoming(id: &str, text: &str) -> Upcoming {
        let event = Event {
            id: id.into(),
            series: None,
            title: format!("Event {id}"),
            start_ms: 0,
            end_ms: 1,
            all_day: false,
            canceled: false,
            attendees: vec![],
            link: None,
            calendar: String::new(),
            copies: vec![],
        };
        let source = Source { meeting: "m1".into(), version: 1, line: Some((0, 0)) };
        let points = Some(text).filter(|t| !t.is_empty()).map(|t| Point { text: t.into(), sources: vec![source] });
        Upcoming {
            event,
            when: "14:00–14:30".into(),
            running: false,
            folder: None,
            meetings: vec!["m1".into()],
            points: points.into_iter().collect(),
            todos: vec![],
            pending: false,
        }
    }

    #[test]
    fn shows_the_next_events_and_leads_to_what_was_said() {
        let (mut rt, dir, _say) = opened("today", "Text");
        let tap = |rt: &mut rune::Runtime<State>, key: &str| {
            rt.click(key);
            rt.frame(1.0 / 60.0);
        };
        rt.update(|s, tx| {
            s.go(Place::All, tx);
            s.set_today(vec![upcoming("a", ""), upcoming("b", "One"), upcoming("c", "Two"), upcoming("d", "Three")]);
        });
        rt.frame(1.0 / 60.0);
        let points =
            |rt: &rune::Runtime<State>| ["a", "b", "c", "d"].map(|e| rt.find(&format!("point-{e}-0")).is_some());
        assert_eq!(points(&rt), [false, true, false, false], "the first with something to say");
        assert!(rt.find("event-d").is_none());
        tap(&mut rt, "fold-c");
        tap(&mut rt, "fold-b");
        tap(&mut rt, "today-more");
        assert_eq!(points(&rt), [false, false, true, false]);
        assert!(rt.find("event-d").is_some());

        tap(&mut rt, "point-c-0");
        wait(&mut rt, |s| s.transcript_open && s.open.as_ref().is_some_and(|o| o.id == "m1" && o.marked.is_some()));
        rt.update(|s, tx| s.back(tx));
        // Deleted: gone at once, not with the next look.
        rt.update(|s, tx| s.delete(vec!["m1".into()], tx));
        rt.frame(1.0 / 60.0);
        assert_eq!(points(&rt), [false; 4]);

        tap(&mut rt, "record-d");
        assert_eq!(rt.state.open.as_ref().map(Open::title).as_deref(), Some("Event d"));
        wait(&mut rt, |_| {
            let sql = "SELECT group_concat(event_id) FROM notes";
            let events: Option<String> = db::open(&dir).unwrap().query_row(sql, [], |r| r.get(0)).unwrap();
            events.as_deref() == Some("d")
        });
        rt.update(|s, tx| s.back(tx));
        rt.update(|s, tx| s.go(Place::Folder(1), tx));
        rt.frame(1.0 / 60.0);
        assert!(rt.find("today").is_none());
    }
}
