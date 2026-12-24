//! The next events of today and those of tomorrow above the list of meetings, with what there is to know before them. See `briefing.rs`.

use std::collections::HashMap;

use rune::{El, TextStyle, Tx, col, el, icon, row, text};
use rune_kit::{Button, ButtonVariant, ControlSize, Kit, glyphs};

use crate::briefing::{Point, Upcoming};
use crate::calendar::{self, Event};
use crate::detail::NOTES;
use crate::ui::{self, Axis, BODY, EVENT, EVENT_NARROW, HEADING, State, TIME, clock, tones, zone_kit};
use crate::{call, manage, record, summary};

/// A window this low has no room for lists above what matters.
pub const LOW: f32 = 520.0;
/// Events shown before "more". In the smallest window as well: there each is one line, so the list stays in view.
const SHOWN: usize = 3;

#[derive(Default)]
pub struct Today {
    pub list: Vec<Upcoming>,
    all: bool,
    /// Work has ended for today.
    pub over: bool,
    /// The day the user folded (`false`) or unfolded, if it is not the one of today.
    ahead: Option<(String, bool)>,
    /// The event chosen with the arrow keys, as long as no meeting is. See `State::chosen_event`.
    pub chosen: Option<String>,
    /// Events the user folded (`false`) or unfolded.
    unfolded: HashMap<String, bool>,
    /// Recordings made for an event, by its identifier, until the import knows them.
    pub recorded: HashMap<String, String>,
}

impl Today {
    /// The events of today and tomorrow. Those after that are only known for their pages.
    pub fn near(&self) -> impl Iterator<Item = &Upcoming> {
        self.list.iter().filter(|u| !u.later)
    }
}

impl State {
    /// Of the events of today and those of the next day, how many show at first. 0: that day is folded.
    fn few_events(&self) -> (usize, usize) {
        let today = &self.today;
        let now = today.near().filter(|u| u.day.is_none()).count();
        let day = today.near().find_map(|u| u.day.as_ref());
        // Today comes first. The next day only takes room once today has little left to say, or on request.
        let unfolded = today.ahead.as_ref().filter(|(of, _)| Some(of) == day);
        let unfolded = unfolded.map_or(now == 0 || today.over, |(_, open)| *open);
        // Together with a notice, more of them would leave a low window nothing of the list.
        let shown = if self.height.get() < LOW && ui::asks(self) { 1 } else { SHOWN };
        (shown, if unfolded { shown.saturating_sub(now).max(1) } else { 0 })
    }

    /// The events in the block, from top to bottom.
    pub fn shown_events(&self) -> Vec<&Upcoming> {
        if !self.at_all() {
            return Vec::new();
        }
        let (few, ahead) = self.few_events();
        let shown = |few: usize| if self.today.all && few > 0 { usize::MAX } else { few };
        let of = |ahead: bool| self.today.near().filter(move |u| u.day.is_some() == ahead);
        of(false).take(shown(few)).chain(of(true).take(shown(ahead))).collect()
    }

    pub fn chosen_event(&self) -> Option<&Event> {
        let id = self.today.chosen.as_ref().filter(|_| self.cursor.is_none() && self.open.is_none())?;
        self.shown_events().into_iter().map(|u| &u.event).find(|e| e.id == *id)
    }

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
            _ = back.today.send(None);
        }
    }

    /// The page of an event of another day is open: its briefing is due now, not only on the day.
    pub fn want_briefing(&self) {
        let event = self.open.as_ref().and_then(|o| o.event.as_ref()).filter(|u| u.day.is_some());
        if let (Some(event), Some(back)) = (event, &self.back) {
            _ = back.today.send(Some(event.event.id.clone()));
        }
    }
}

/// There is something ahead, and this is where it belongs.
pub fn is_shown(s: &State) -> bool {
    s.today.near().next().is_some() && s.at_all()
}

/// Names what is ahead, as "Meetings" names what has been.
pub fn heading(k: &Kit) -> El {
    text("Upcoming").font(HEADING).color(k.c.text_muted).role("heading").key("upcoming")
}

/// What is still to come, on a surface of its own from edge to edge of the card. The list of what has been begins below.
pub fn block(s: &State, axis: Axis, k: &Kit) -> Option<El> {
    let today = &s.today;
    if !is_shown(s) {
        return None;
    }
    let (zone, k) = (tones(k), &zone_kit(k, false));
    let (few, ahead_few) = s.few_events();
    let unfolded = ahead_few > 0;
    // Only the next one that has something to say, and not where the list would go out of view.
    let (now, ahead): (Vec<&Upcoming>, Vec<&Upcoming>) = today.near().partition(|u| u.day.is_none());
    let visible = now.iter().take(few).chain(ahead.iter().take(ahead_few));
    let first = visible.copied().find(|u| !points(u).is_empty()).filter(|_| !axis.low);
    let next_up = now.first().filter(|u| !u.running).map(|u| &u.event.id);
    let line = |u: &&Upcoming| {
        let open = today.unfolded.get(&u.event.id).copied().unwrap_or(first.is_some_and(|f| f.event.id == u.event.id));
        // One button for the meeting to record now, the others show their own on demand.
        event(s, u, open, u.running || next_up == Some(&u.event.id), axis, k)
    };
    let shown = |few: usize| if today.all { usize::MAX } else { few };
    let events: Vec<El> = now.iter().take(shown(few)).map(line).collect();
    let more = now.len().saturating_sub(few) + if unfolded { ahead.len() - ahead_few.min(ahead.len()) } else { 0 };
    let chip = |line: El| manage::pressed_chip(line, false, k).ml(-8.0).min_h(if axis.low { 28.0 } else { 32.0 });
    let more = (more > 0).then(|| {
        let label = if today.all { "Show less".into() } else { format!("{more} more") };
        let line = row().child(text(label).font(k.ty.ui).color(k.c.text_muted));
        chip(line).key("today-more").on_press(|s: &mut State, tx: &mut Tx| {
            tx.instant();
            s.today.all = !s.today.all;
        })
    });
    let next = ahead.first().and_then(|u| u.day.as_ref()).map(|day| {
        let count = match ahead.len() {
            1 => "1 event".into(),
            n => format!("{n} events"),
        };
        let count = (!unfolded).then(|| text(count).font(k.ty.ui).color(k.c.text_muted));
        let noted = !unfolded && ahead.iter().any(|u| s.notes_for(&u.event).is_some());
        let noted = noted.then(|| icon(&NOTES, 14.0).color(k.c.icon_muted).label("With your notes"));
        let arrow = if unfolded { &glyphs::CHEVRON_DOWN } else { &glyphs::CHEVRON_RIGHT };
        let name = text(day.clone()).font(k.ty.ui_medium).color(k.c.text_muted).role("heading");
        let line =
            row().child(name).children(count).children(noted).child(icon(arrow, 16.0).color(k.c.icon_muted)).gap(8.0);
        let day = day.clone();
        chip(line).key("today-next").expanded(unfolded).on_press(move |s: &mut State, tx: &mut Tx| {
            tx.instant();
            s.today.ahead = Some((day.clone(), !unfolded));
        })
    });
    let later: Vec<El> = ahead.iter().take(if unfolded { shown(ahead_few) } else { 0 }).map(line).collect();
    let (before, after) = if unfolded { (None, more) } else { (more, None) };
    // With the sidebar gone, the search takes the toolbar, where this stands otherwise (`ui::home`).
    let head = (!s.wide.get() && !axis.low).then(|| heading(k).mb(4.0));
    let rows = col()
        .w_full()
        .items_start()
        .children(head)
        .children(events)
        .children(before)
        .children(next)
        .children(later)
        .children(after);
    let zoned = axis
        .column(rows)
        .pt(2.0)
        .pb(if axis.low { 8.0 } else { 14.0 })
        .border_sides([0.0, 0.0, 1.0, 0.0], zone.zone_line);
    // Goes on above, for when the list is pulled down past its beginning.
    let above = el().absolute(0.0, -400.0).w_full().h(400.0).fill(zone.zone);
    Some(zoned.fill(zone.zone).role("group").label("Upcoming").child(above).key("today"))
}

pub fn points(u: &Upcoming) -> &[Point] {
    if u.points.is_empty() { &u.todos } else { &u.points }
}

/// `now`: it is on, or the next one.
fn event(s: &State, u: &Upcoming, open: bool, now: bool, axis: Axis, k: &Kit) -> El {
    let id = &u.event.id;
    let foldable = !points(u).is_empty();
    let hours = if u.running {
        // Its room is that of one time.
        format!("{}{}", if axis.narrow { "–" } else { "until " }, &u.when[u.when.len() - 5..])
    } else if axis.narrow {
        u.when.chars().take(5).collect()
    } else {
        u.when.clone()
    };
    let (style, color) = match (u.running, now) {
        (true, _) => (k.ty.ui_medium.features(TIME.features), k.c.text_accent),
        (_, true) => (k.ty.ui_medium.features(TIME.features), k.c.text_base),
        _ => (TIME, k.c.text_muted),
    };
    let time = text(hours).font(style).color(color).nowrap().pt(if now { 3.0 } else { 1.0 });
    let title = text(u.event.title.clone()).color(k.c.text_base).grow(1.0).min_w(0.0);
    let title = match (now, axis.narrow) {
        (true, false) => title.font(EVENT).wrap().max_lines(2),
        (true, true) => title.font(EVENT_NARROW).wrap().max_lines(2),
        _ => title.font(TextStyle { weight: 500.0, ..BODY }).truncate(),
    };
    let noted = s.notes_for(&u.event).is_some();
    let noted = noted
        .then(|| icon(&NOTES, 14.0).color(k.c.icon_muted).label("With your notes").mt(if now { 6.0 } else { 4.0 }));
    let chosen = s.chosen_event().is_some_and(|e| e.id == *id);
    let fold = foldable.then(|| {
        let arrow = if open { &glyphs::CHEVRON_DOWN } else { &glyphs::CHEVRON_RIGHT };
        let key = id.clone();
        let label = if open { "Hide what to know" } else { "Show what to know" };
        let button = manage::small(arrow, label, &format!("fold-{id}"), k).expanded(open);
        button.label(format!("{label} for “{}”", u.event.title)).on_press(move |s: &mut State, tx: &mut Tx| {
            tx.instant();
            s.today.unfolded.insert(key.clone(), !open);
        })
    });
    // One that is on or about to begin has a call to join, all others only the circle.
    let call = now && (u.running || u.near) && calendar::join_link(&u.event).is_some();
    let of = u.event.clone();
    let join = |s: &mut State, of: &Event, tx: &mut Tx| s.join_and_record(of, tx);
    let what = format!("Join and record “{}”", u.event.title);
    let record = (s.record.idle() && u.day.is_none()).then(|| {
        if call {
            return Button::new("Join & record")
                .variant(ButtonVariant::Contrast)
                .control_size(ControlSize::Regular)
                .on_press(move |s: &mut State, tx: &mut Tx| join(s, &of, tx))
                .build(k)
                .label(what)
                .help("Open the call in your browser and record it")
                .key(format!("join-record-{id}"));
        }
        manage::small(&record::RECORD, "Record this meeting", &format!("record-{id}"), k)
            .label(format!("Record “{}”", u.event.title))
            .on_press(move |s: &mut State, tx: &mut Tx| s.record_event(&of, tx))
    });
    let record = record.map(|r| if now { r } else { r.group_opacity(0.0, 1.0) });
    let record = record.or_else(|| call.then(|| call::join_button(s, &u.event, k)).flatten());
    let buttons = row().h(if now { 26.0 } else { 22.0 }).gap(if now && !axis.narrow { 16.0 } else { 6.0 }).center_y();
    // The one that only shows under the pointer leaves no gap at the edge.
    let buttons =
        if now { buttons.children(fold).children(record) } else { buttons.mr(-3.0).children(record).children(fold) };
    let (py, least) = if axis.low {
        (4.0, 30.0)
    } else if now {
        (6.0, 38.0)
    } else {
        (5.0, 32.0)
    };
    let of = u.event.clone();
    let line = axis.row(Some(time), if axis.narrow { 58.0 } else { 118.0 }).hover_group().min_h(least).py(py);
    let line = line.child(title).children(noted.map(|n| n.ml(8.0))).child(buttons.ml(12.0));
    let line = k.focus_ring(k.interactive(line.role("button").focusable(true)), 2.0, -2.0);
    let line = if chosen { ui::chosen(line, k.c.pressed) } else { line };
    let line = line.key(format!("event-{id}")).on_press(move |s: &mut State, tx: &mut Tx| s.open_event(&of, tx));
    let points = points(u).iter().enumerate().map(|(i, p)| point(s, u, i, p, axis.narrow, k));
    let quiet = k.c.text_muted.alpha(0.45);
    // Clearly part of the event: farther in, smaller, at a line that begins at its title.
    let points =
        open.then(|| col().ml(3.0).pl(13.0).mb(8.0).border_sides([0.0, 0.0, 0.0, 1.0], quiet).children(points));
    col().w_full().child(line).children(points.filter(|_| foldable)).key(format!("today-{id}"))
}

/// An own to-do needs no name.
pub fn wording(p: &Point) -> &str {
    p.text.split_once(':').filter(|_| summary::owner(&p.text) == "me").map_or(&*p.text, |(_, task)| task.trim())
}

/// The text leads to where it was said; right behind it is when that was.
pub fn point(s: &State, u: &Upcoming, i: usize, p: &Point, narrow: bool, k: &Kit) -> El {
    let key = format!("point-{}-{i}", u.event.id);
    let sources = p.sources.iter().take(if narrow { 1 } else { 3 }).enumerate().map(|(n, source)| {
        let day = s.meetings.iter().find(|m| m.id == source.meeting).map(|m| near_day(&m.day, m.started_at_ms));
        // The day once per meeting, then the places in it.
        let same = n > 0 && p.sources[n - 1].meeting == source.meeting;
        let place = source.line.map(|(_, ms)| clock(ms));
        let label = day.filter(|_| !same).into_iter().chain(place).collect::<Vec<_>>().join(" · ");
        let link = source.link();
        let label = text(label).font(k.ty.small).color(k.c.text_muted).nowrap();
        manage::pressed_chip(row().child(label), false, k)
            .px(5.0)
            .py(1.0)
            .radius(6.0)
            .key(format!("{key}-{n}"))
            .help("Show where this was said")
            .on_press(move |s: &mut State, tx: &mut Tx| s.open_reference(&link, tx))
    });
    let said = row().center_y().children(sources.collect::<Vec<_>>());
    let link = p.sources.first().map(|source| source.link());
    let content = text(wording(p).to_owned()).font(TIME).color(k.c.text_muted).group_color(k.c.text_base);
    let content = content.wrap().max_lines(2).trailing_on_last_line(5.0, said);
    let dot = el().size(4.0, 4.0).radius(2.0).fill(k.c.text_muted).mt(8.0).a11y_hidden();
    let line = row().w_full().min_w(0.0).py(4.0).gap(9.0).radius(7.0).items_start().hover_group();
    let line = line.child(dot).child(content.shrink().min_w(0.0));
    k.focus_ring(line.role("button").focusable(true), 2.0, 0.0).key(key).on_press(move |s: &mut State, tx: &mut Tx| {
        if let Some(link) = &link {
            s.open_reference(link, tx);
        }
    })
}

/// "Tuesday" for the days one still knows by that name, else "Mar 2".
fn near_day(day: &str, at_ms: i64) -> String {
    let name = day.split_once(", ").map(|(name, _)| name).filter(|_| crate::briefing::now() - at_ms < 6 * 86_400_000);
    name.map_or_else(|| manage::short_day(day, false), str::to_owned)
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::briefing::Source;

    use crate::detail::Open;
    use crate::ui::tests::{opened, wait};
    use crate::{db, manage::Place};
    use rune::{Key, KeyEvent, Mods};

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
            day: None,
            later: false,
            running: false,
            near: false,
            folder: None,
            meetings: vec!["m1".into()],
            points: points.into_iter().collect(),
            todos: vec![],
            pending: false,
        }
    }

    /// The list with a tag to filter by and an event above.
    fn tagged(name: &str) -> (rune::Runtime<State>, std::path::PathBuf) {
        let (mut rt, dir, _say) = opened(name, "Text");
        rt.set_viewport((480.0, 300.0), 1.0);
        rt.update(|s, tx| {
            s.go(Place::All, tx);
            s.meetings[0].tags = vec!["lease".into()];
            s.set_today(vec![upcoming("a", "")]);
        });
        (0..5).for_each(|_| _ = rt.frame(1.0 / 60.0));
        (rt, dir)
    }

    const TAG: &str = "filter-lease";

    #[test]
    fn a_tag_stays_under_the_pointer() {
        let (mut rt, _dir) = tagged("today-tag-still");
        for scrolled in [0.0, 30.0] {
            rt.update(move |_, tx| tx.scroll_to_y(ui::LIST, scrolled));
            (0..30).for_each(|_| _ = rt.frame(1.0 / 60.0));
            assert_eq!(rt.state.list_offset.get(), scrolled);
            let before = rt.find(TAG).unwrap();
            for on in [true, false] {
                rt.click(TAG);
                (0..30).for_each(|_| _ = rt.frame(1.0 / 60.0));
                assert_eq!(rt.state.manage.tag.is_some(), on, "the second click hits it as well");
                assert_eq!(rt.find(TAG).unwrap(), before, "scrolled by {scrolled}");
            }
        }
    }

    #[test]
    fn what_has_the_focus_keeps_it_whatever_comes_or_goes_above() {
        let (mut rt, _dir) = tagged("today-focus");
        let press = |rt: &mut rune::Runtime<State>| {
            rt.key(KeyEvent { key: Key::Text(" ".into()), mods: Mods::default() });
            (0..5).for_each(|_| _ = rt.frame(1.0 / 60.0));
            rt.state.manage.tag.is_some()
        };
        rt.update(|_, tx| tx.focus(TAG, true));
        rt.frame(1.0 / 60.0);
        assert!(press(&mut rt));
        assert!(!press(&mut rt), "after filtering");
        // The event is over, another one comes, the toolbar changes its tone, a problem is reported.
        let changes: [fn(&mut State); 4] = [
            |s| s.set_today(vec![]),
            |s| s.set_today(vec![upcoming("b", "")]),
            |s| s.past_zone = true,
            |s| s.problems = vec!["Broken".into()],
        ];
        for (i, change) in changes.into_iter().enumerate() {
            rt.update(move |s, _| change(s));
            (0..5).for_each(|_| _ = rt.frame(1.0 / 60.0));
            assert!(press(&mut rt), "change {i}");
            assert!(!press(&mut rt), "change {i}");
        }
    }

    #[test]
    fn arrows_reach_the_coming_events_first() {
        let (mut rt, _dir, _say) = opened("today-keys", "Text");
        rt.update(|s, tx| {
            s.go(Place::All, tx);
            s.set_today(vec![upcoming("a", ""), upcoming("b", "")]);
        });
        let mut press = |key: Key, shift: bool| {
            rt.key(KeyEvent { key, mods: Mods { shift, ..Mods::default() } });
            rt.frame(1.0 / 60.0);
            let s = &rt.state;
            let page = s.open.as_ref().map(|o| o.id.clone());
            page.or(s.chosen_event().map(|e| e.id.clone())).or(s.chosen_id()).unwrap_or_default()
        };
        let mut down = || press(Key::Down, false);
        assert_eq!([down(), down(), down(), down(), down()], ["a", "b", "m1", "m2", "m2"]);
        assert_eq!([press(Key::Up, false), press(Key::Up, false)], ["m1", "b"]);
        assert_eq!(press(Key::Down, true), "m1", "events can’t be selected");
        assert_eq!(press(Key::Up, true), "m1");
        press(Key::Up, false);
        assert_eq!(press(Key::Enter, false), crate::live::event_notes("b"));
        // Out of the notes first.
        press(Key::Escape, false);
        assert_eq!(press(Key::Escape, false), "b", "back where it was");
        rt.update(|s, tx| s.go(Place::All, tx));
        assert!(rt.state.chosen_event().is_none());
    }

    #[test]
    fn the_next_day_takes_room_only_when_today_leaves_it() {
        let (mut rt, _dir, _say) = opened("today-next", "Text");
        let (asked, asks) = std::sync::mpsc::channel();
        let list = |today: &[&str]| {
            let mut list: Vec<_> = today.iter().map(|e| upcoming(e, "")).collect();
            for id in ["x", "y", "z", "zz"] {
                list.push(Upcoming { day: Some("Tomorrow, December 23".into()), ..upcoming(id, "Point") });
            }
            list
        };
        let show = |rt: &mut rune::Runtime<State>, today: &[&str], over: bool| {
            let list = list(today);
            rt.update(move |s, _| {
                s.today.over = over;
                s.set_today(list);
            });
            rt.frame(1.0 / 60.0);
            let there = |e: &&str| rt.find(&format!("event-{e}")).is_some();
            ["a", "b", "x", "y", "z", "zz"].into_iter().filter(there).collect::<Vec<_>>().join(" ")
        };
        rt.update(|s, tx| {
            s.back.as_mut().unwrap().today = asked;
            s.go(Place::All, tx);
        });
        assert_eq!(show(&mut rt, &["a", "b"], false), "a b", "only its line");
        assert!(rt.find("point-x-0").is_none() && rt.find("today-more").is_none());
        assert!(rt.find("upcoming").is_some());
        assert_eq!(show(&mut rt, &["a", "b"], true), "a b x", "work is over");
        assert_eq!(show(&mut rt, &[], false), "x y z", "nothing left today");
        assert!(rt.find("record-x").is_none() && rt.find("point-x-0").is_some());
        rt.click("today-more");
        assert_eq!(show(&mut rt, &[], false), "x y z zz");
        rt.click("today-next");
        assert_eq!(show(&mut rt, &[], false), "", "folded by hand");
        rt.click("today-next");
        assert_eq!(show(&mut rt, &["a"], false), "a x y z zz", "unfolded by hand");

        // Only opening it asks for its briefing.
        assert_eq!(asks.try_iter().flatten().count(), 0);
        rt.click("event-a");
        rt.update(|s, tx| s.back(tx));
        rt.frame(1.0 / 60.0);
        rt.click("event-x");
        rt.frame(1.0 / 60.0);
        assert_eq!(asks.try_iter().flatten().collect::<Vec<_>>(), ["x"]);
        assert!(rt.find("record").is_none(), "what is said now is not the meeting of tomorrow");
    }

    #[test]
    fn what_is_after_tomorrow_only_shows_its_notes() {
        let (mut rt, dir, _say) = opened("today-later", "Text");
        let event = upcoming("x", "Point").event;
        rt.update(|s, tx| {
            s.go(Place::All, tx);
            s.set_today(vec![Upcoming {
                day: Some("Thursday, December 31".into()),
                later: true,
                ..upcoming("x", "Point")
            }]);
        });
        rt.frame(1.0 / 60.0);
        assert!(["today", "upcoming", "today-next", "event-x"].iter().all(|key| rt.find(key).is_none()));
        assert!(rt.state.shown_events().is_empty());
        // Prepared earlier: the notes are in the list, and their page still knows the event.
        let page = crate::live::event_notes("x");
        let conn = db::open(&dir).unwrap();
        crate::live::save_notes(&conn, &page, "<p>Bring the plan</p>").unwrap();
        crate::live::plan(&conn, &page, &event).unwrap();
        rt.update(|s, _| s.reload());
        let row = format!("notes/{page}");
        wait(&mut rt, |s| s.record.loose.len() == 1);
        (0..3).for_each(|_| _ = rt.frame(1.0 / 60.0));
        assert!(rt.find(&row).is_some());
        rt.update(move |s, tx| s.open(page.clone(), None, tx));
        rt.frame(1.0 / 60.0);
        assert!(rt.state.open.as_ref().unwrap().event.as_ref().is_some_and(|u| u.event.id == "x"));
        rt.update(|s, tx| s.back(tx));
        // From the day before on.
        rt.update(|s, _| {
            s.set_today(vec![Upcoming { day: Some("Tomorrow, December 31".into()), ..upcoming("x", "Point") }]);
        });
        rt.frame(1.0 / 60.0);
        assert!(rt.find("event-x").is_some() && rt.find(&row).is_none());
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
