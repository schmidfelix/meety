//! Oberfläche: Zustand, Ansichten und Tasten. Abfragen laufen über `Latest` im Hintergrund.

use std::borrow::Cow;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rune::tok::{Family, TextStyle};
use rune::{
    AppSpec, Color, Cx, El, GrowthSpec, Key, KeyEvent, Latest, ScrollSpec, Span, TextEdit, Tx, col, hex, icon, rich, row,
    text,
};
use rune_kit::shell::{self, PaneState, Sidebar, SidebarHeader, SidebarRow, SidebarToggle, SplitView, Toolbar};
use rune_kit::{Callout, IconButton, IconButtonVariant, Kit, PaletteSeed, TextInput, glyphs};
use rusqlite::Connection;

use crate::db::{self, Hit, Meeting, Segment, Snippet};

/// Gemeinsame Leseverbindung; der Import schreibt über seine eigene.
pub type Reader = Arc<Mutex<Connection>>;
type Answer<T> = Result<T, String>;

const SEARCH_FIELD: &str = "suchfeld";
const TITLE: TextStyle = TextStyle::new(28.0, 500.0).family(Family::Named("New York, Charter, Georgia")).lh(36.0).tracking(-0.2);
const BODY: TextStyle = TextStyle::new(14.0, 400.0).lh(22.0);
const TIME: TextStyle = TextStyle::new(13.0, 400.0).lh(20.0).features("\"tnum\"");

pub struct State {
    reader: Option<Reader>,
    /// Datenbank ließ sich nicht öffnen: nichts anderes kann funktionieren.
    fatal: Option<String>,
    meetings: Vec<Meeting>,
    /// Zeilen der Startseite: Tagesüberschriften und Verweise in `meetings`.
    home: Vec<HomeRow>,
    /// Der erste Importdurchlauf ist gelaufen.
    scanned: bool,
    problems: Vec<String>,
    query: TextEdit,
    hits: Option<Answer<Vec<Hit>>>,
    open: Option<Open>,
    searches: Latest<Answer<Vec<Hit>>>,
    transcripts: Latest<(String, Answer<Vec<Segment>>)>,
    sidebar: PaneState,
    kits: [Rc<Kit>; 2],
}

enum HomeRow {
    Day(String),
    Meeting(usize),
}

/// Das geöffnete Meeting.
struct Open {
    id: String,
    /// Zeile, zu der ein Suchtreffer springt; bleibt markiert.
    target: Option<i64>,
    scroll_pending: bool,
    lines: Option<Answer<Vec<Segment>>>,
    /// Sprecher in der Reihenfolge ihres ersten Beitrags.
    people: Vec<String>,
}

impl State {
    pub fn new(reader: db::Result<Reader>) -> Self {
        let kit = |bg, fg, accent| {
            let c = |s| hex(s).expect("gültige Farbe");
            Rc::new(Kit::from_palette(PaletteSeed { bg: c(bg), fg: c(fg), accent: c(accent) }))
        };
        let mut s = State {
            reader: None,
            fatal: None,
            meetings: Vec::new(),
            home: Vec::new(),
            scanned: false,
            problems: Vec::new(),
            query: TextEdit::new(""),
            hits: None,
            open: None,
            searches: Latest::default().debounce(Duration::from_millis(60)),
            transcripts: Latest::default(),
            sidebar: PaneState::new(248.0).range(200.0, 380.0),
            kits: [kit("#fcfbf8", "#23221f", "#5d7031"), kit("#1b1b19", "#ecebe6", "#b3c57f")],
        };
        match reader {
            Ok(reader) => {
                // Eine kleine Tabelle, einmal vor dem ersten Bild: So startet die App gefüllt.
                let list = db::meetings(&reader.lock().unwrap());
                match list {
                    Ok(meetings) => s.set_meetings(meetings),
                    Err(e) => s.fatal = Some(e.to_string()),
                }
                s.reader = Some(reader);
            }
            Err(e) => s.fatal = Some(e.to_string()),
        }
        s
    }

    fn set_meetings(&mut self, meetings: Vec<Meeting>) {
        self.home.clear();
        for (i, m) in meetings.iter().enumerate() {
            if i == 0 || meetings[i - 1].day != m.day {
                self.home.push(HomeRow::Day(m.day.clone()));
            }
            self.home.push(HomeRow::Meeting(i));
        }
        self.meetings = meetings;
    }

    /// Ergebnis eines Importdurchlaufs; frischt auch offene Suche und offenes Meeting auf.
    pub fn imported(&mut self, meetings: Option<Vec<Meeting>>, changed: bool, problems: Vec<String>) {
        if let Some(meetings) = meetings {
            self.set_meetings(meetings);
        }
        self.scanned = true;
        self.problems = problems;
        if changed {
            self.search();
            self.load_transcript();
        }
    }

    fn search(&mut self) {
        let query = self.query.text.trim().to_owned();
        match &self.reader {
            Some(reader) if !query.is_empty() => {
                let reader = reader.clone();
                self.searches.request(query, move |q| db::search(&reader.lock().unwrap(), &q).map_err(|e| e.to_string()));
            }
            _ => {
                self.searches.cancel();
                self.hits = None;
            }
        }
    }

    fn open(&mut self, id: String, target: Option<i64>) {
        self.open = Some(Open { id, target, scroll_pending: target.is_some(), lines: None, people: Vec::new() });
        self.load_transcript();
    }

    fn load_transcript(&mut self) {
        if let (Some(open), Some(reader)) = (&self.open, &self.reader) {
            let reader = reader.clone();
            self.transcripts.request(open.id.clone(), move |id| {
                let lines = db::transcript(&reader.lock().unwrap(), &id).map_err(|e| e.to_string());
                (id, lines)
            });
        }
    }

    fn go_home(&mut self) {
        self.open = None;
        self.query = TextEdit::new("");
        self.search();
    }
}

fn poll(s: &mut State, _: f64, tx: &mut Tx) -> bool {
    let mut changed = false;
    if let Some(hits) = s.searches.take() {
        s.hits = Some(hits);
        changed = true;
    }
    if let Some((id, lines)) = s.transcripts.take()
        && let Some(open) = s.open.as_mut().filter(|o| o.id == id)
    {
        open.people.clear();
        for line in lines.iter().flatten() {
            if !open.people.contains(&line.speaker) {
                open.people.push(line.speaker.clone());
            }
        }
        open.lines = Some(lines);
        if std::mem::take(&mut open.scroll_pending)
            && let Some(seq) = open.target
        {
            tx.scroll_center_in_instant(detail_key(&id), line_key(seq));
        }
        changed = true;
    }
    changed
}

fn on_key(s: &mut State, ev: &KeyEvent, tx: &mut Tx) -> bool {
    if shell::is_sidebar_toggle(ev) {
        s.sidebar.toggle();
    } else if ev.is_command('k') || ev.is_command('f') {
        if !s.sidebar.is_open() {
            s.sidebar.toggle();
        }
        tx.focus(SEARCH_FIELD, true);
    } else if s.open.is_some() && (ev.key == Key::Escape || ev.is_command('[')) {
        s.open = None;
    } else {
        return false;
    }
    true
}

fn view(s: &State, cx: &mut Cx<State>) -> El {
    let k = &s.kits[cx.system_dark() as usize];
    let main = if let Some(error) = &s.fatal {
        message(k, "Meety kann seine Datenbank nicht öffnen", error)
    } else if let Some(open) = &s.open {
        detail(s, open, k)
    } else if s.query.text.trim().is_empty() {
        home(s, k)
    } else {
        results(s, k)
    };
    let mut toolbar = Toolbar::new();
    if s.open.is_some() {
        toolbar = toolbar.leading(
            IconButton::new(&glyphs::CHEVRON_LEFT)
                .variant(IconButtonVariant::GhostMuted)
                .help("Zurück")
                .shortcut("⌘[")
                .on_press(|s: &mut State| s.open = None)
                .build(k)
                .key("zurueck"),
        );
    }
    SplitView::new(main)
        .sidebar(&s.sidebar, |s: &mut State| &mut s.sidebar, sidebar(s, k))
        .toolbar(toolbar)
        .titlebar_inset(cx.titlebar_inset())
        .toolbar_in_panel()
        .background(Some(k.c.layer_01))
        .sidebar_toggle(SidebarToggle::new().labels("Seitenleiste einblenden", "Seitenleiste ausblenden"))
        .grip_labels("Breite der Seitenleiste", "")
        .region_labels("Seitenleiste", "")
        .reduced_motion(cx.is_reduced_motion())
        .build(k)
}

fn sidebar(s: &State, k: &Rc<Kit>) -> El {
    let mut search = TextInput::new(&s.query)
        .label("Meetings durchsuchen")
        .placeholder("Suchen")
        .leading_icon(&glyphs::SEARCH)
        .width(None)
        .on_edit(|s: &mut State| &mut s.query)
        .on_change(|s: &mut State, _: &mut Tx| {
            s.open = None;
            s.search();
        });
    if !s.query.text.is_empty() {
        search = search.clear_button().clear_button_label("Suche leeren").on_action(|s: &mut State, _| s.go_home());
    }
    let search = search.build(k).key(SEARCH_FIELD);
    let at_home = s.open.is_none() && s.query.text.trim().is_empty();
    let start = SidebarRow::new("Alle Meetings")
        .icon(&glyphs::CALENDAR)
        .selected(at_home)
        .on_select(|s: &mut State, _| s.go_home())
        .build(k)
        .key("start");
    let mut bar = Sidebar::new().label("Navigation").header_gap(8.0).header(search).header(start);
    if !s.meetings.is_empty() {
        bar = bar.child(SidebarHeader::new("Zuletzt").build(k).key("zuletzt"));
    }
    for m in s.meetings.iter().take(12) {
        let id = m.id.clone();
        bar = bar.child(
            SidebarRow::new(m.title.clone())
                .icon(&glyphs::FILE_TEXT)
                .selected(s.open.as_ref().is_some_and(|o| o.id == m.id))
                .on_select(move |s: &mut State, _| s.open(id.clone(), None))
                .build(k)
                .key(format!("zuletzt/{}", m.id)),
        );
    }
    bar.build(k)
}

/// Scrollende Seite mit einer zentrierten Lesespalte.
fn page(k: &Kit, key: String, content: El) -> El {
    k.scroll_bar(
        col()
            .key(key)
            .w_full()
            .h_full()
            .items_center()
            .scroll(ScrollSpec { stick_bottom: false })
            .child(content.w_full().max_w(760.0).px(40.0).pt(8.0).pb(64.0)),
    )
}

fn rows(count: usize, height: f32, key: impl for<'a> Fn(&'a State, usize) -> Cow<'a, str> + 'static, build: impl Fn(&State, usize) -> El + 'static) -> El {
    col().key("zeilen").w_full().growth(GrowthSpec::default()).virtual_rows(count, height, key, build)
}

fn message(k: &Kit, title: &str, body: &str) -> El {
    col()
        .w_full()
        .h_full()
        .center()
        .gap(8.0)
        .padding(40.0)
        .child(text(title.to_owned()).font(TextStyle::new(20.0, 500.0).family(TITLE.family)).color(k.c.text_base))
        .child(text(body.to_owned()).font(BODY).color(k.c.text_muted).align(rune::Align::Center).wrap().max_w(420.0))
}

fn problems(s: &State, k: &Kit) -> Option<El> {
    let title = match s.problems.len() {
        0 => return None,
        1 => "Beim Import gibt es ein Problem".to_owned(),
        n => format!("Beim Import gibt es {n} Probleme"),
    };
    let mut lines: Vec<&str> = s.problems.iter().take(3).map(String::as_str).collect();
    if s.problems.len() > lines.len() {
        lines.push("…");
    }
    Some(Callout::warning().title(title).description(lines.join("\n")).build(k).key("probleme"))
}

fn home(s: &State, k: &Rc<Kit>) -> El {
    if s.meetings.is_empty() && s.problems.is_empty() {
        return if s.scanned {
            message(k, "Noch keine Meetings", "Sobald Hex eine Aufnahme fertig transkribiert hat, erscheint sie hier von selbst.")
        } else {
            message(k, "Meetings werden importiert", "Das dauert nur einen Moment.")
        };
    }
    let kit = k.clone();
    let list = rows(
        s.home.len(),
        58.0,
        |s, i| match &s.home[i] {
            HomeRow::Day(day) => Cow::Owned(format!("tag/{day}")),
            HomeRow::Meeting(m) => Cow::Borrowed(&s.meetings[*m].id),
        },
        move |s, i| match &s.home[i] {
            HomeRow::Day(day) => text(day.clone()).font(kit.ty.ui_medium).color(kit.c.text_muted).pt(22.0).pb(6.0).role("heading"),
            HomeRow::Meeting(m) => meeting_row(&s.meetings[*m], &kit),
        },
    );
    let content = col()
        .child(text("Meetings").font(TITLE).color(k.c.text_base).role("heading"))
        .children(problems(s, k).map(|p| p.mt(16.0)))
        .child(list);
    page(k, "startseite".into(), content)
}

/// Anklickbare Zeile. Ihre Fläche ragt seitlich über die Lesespalte, der Inhalt fluchtet mit ihr.
fn pressable(line: El, k: &Kit) -> El {
    k.focus_ring(k.interactive(line.role("button").focusable(true)), 2.0, 0.0).radius(8.0).px(10.0).mx(-10.0)
}

fn meeting_row(m: &Meeting, k: &Kit) -> El {
    let id = m.id.clone();
    let facts = [m.app.clone(), m.duration_ms.map(duration)].into_iter().flatten().collect::<Vec<_>>().join(" · ");
    let tile = row().size(36.0, 36.0).radius(8.0).center().fill(k.c.layer_02).child(icon(&glyphs::FILE_TEXT, 16.0).color(k.c.icon_muted));
    let names = col()
        .grow(1.0)
        .min_w(0.0)
        .gap(1.0)
        .child(text(m.title.clone()).font(TextStyle::new(14.0, 500.0).lh(20.0)).color(k.c.text_base).truncate())
        .children((!facts.is_empty()).then(|| text(facts).font(k.ty.ui).color(k.c.text_muted).truncate()));
    let line = pressable(row(), k)
        .py(9.0)
        .gap(12.0)
        .center_y()
        .child(tile)
        .child(names)
        .child(text(m.time.clone()).font(k.ty.ui).color(k.c.text_muted))
        .on_press(move |s: &mut State| s.open(id.clone(), None));
    col().w_full().child(line)
}

fn results(s: &State, k: &Rc<Kit>) -> El {
    let hits = match &s.hits {
        None => return col(),
        Some(Err(e)) => return message(k, "Die Suche ist fehlgeschlagen", e),
        Some(Ok(hits)) if hits.is_empty() => {
            return message(k, "Nichts gefunden", &format!("Kein Titel und kein Transkript passt zu „{}“.", s.query.text.trim()));
        }
        Some(Ok(hits)) => hits,
    };
    let count = if hits.len() == 1 { "1 Meeting".to_owned() } else { format!("{} Meetings", hits.len()) };
    let kit = k.clone();
    let list = rows(
        hits.len(),
        150.0,
        |s, i| Cow::Borrowed(hit(s, i).map_or("", |h| &h.meeting.id)),
        move |s, i| hit(s, i).map_or_else(col, |h| hit_row(h, &kit)),
    );
    let content = col()
        .child(text(format!("Suche nach „{}“", s.query.text.trim())).font(TITLE).color(k.c.text_base).truncate().role("heading"))
        .child(text(count).font(k.ty.ui).color(k.c.text_muted).pt(4.0).pb(12.0).role("status"))
        .child(list);
    page(k, "suchergebnisse".into(), content)
}

fn hit(s: &State, i: usize) -> Option<&Hit> {
    s.hits.as_ref()?.as_ref().ok()?.get(i)
}

fn hit_row(h: &Hit, k: &Kit) -> El {
    let m = &h.meeting;
    let id = m.id.clone();
    let head = pressable(row().key("kopf"), k)
        .py(6.0)
        .gap(12.0)
        .center_y()
        .child(text(m.title.clone()).font(TextStyle::new(14.0, 500.0).lh(20.0)).color(k.c.text_base).grow(1.0).truncate())
        .child(text(format!("{}, {}", m.day, m.time)).font(k.ty.ui).color(k.c.text_muted))
        .on_press(move |s: &mut State| s.open(id.clone(), None));
    let more = h.count - h.snippets.len();
    col()
        .w_full()
        .py(10.0)
        .child(head)
        .children(h.snippets.iter().map(|x| snippet_row(&m.id, x, k)))
        .children((more > 0).then(|| {
            let label = if more == 1 { "1 weitere Stelle".into() } else { format!("{more} weitere Stellen") };
            text(label).font(k.ty.ui).color(k.c.text_faint).pl(60.0).pt(4.0)
        }))
}

fn snippet_row(id: &str, x: &Snippet, k: &Kit) -> El {
    let (id, seq) = (id.to_owned(), x.seq);
    let mark = |r: &std::ops::Range<usize>| Span {
        weight: Some(600.0),
        color: Some(k.c.text_base),
        bg: Some(k.c.bg_accent.alpha(0.22)),
        ..Span::new(r.start, r.end)
    };
    pressable(row().key(line_key(seq)), k)
        .py(5.0)
        .gap(12.0)
        .child(text(clock(x.start_ms)).font(TIME.lh(22.0)).color(k.c.text_faint).w(48.0))
        .child(rich(x.text.clone(), x.marks.iter().map(mark).collect()).font(BODY).color(k.c.text_muted).wrap().grow(1.0).min_w(0.0))
        .on_press(move |s: &mut State| s.open(id.clone(), Some(seq)))
}

fn detail_key(id: &str) -> String {
    format!("meeting-{id}")
}

fn line_key(seq: i64) -> String {
    format!("zeile-{seq}")
}

fn detail(s: &State, open: &Open, k: &Rc<Kit>) -> El {
    let Some(m) = s.meetings.iter().find(|m| m.id == open.id) else {
        return message(k, "Meeting nicht gefunden", "Es ist nicht mehr in der Meety-Datenbank.");
    };
    let facts = [Some(m.day.clone()), Some(format!("{} Uhr", m.time)), m.duration_ms.map(duration), m.app.clone()];
    let mut people = row().w_full().flex_wrap().gap(16.0).pt(14.0);
    for (i, name) in open.people.iter().enumerate() {
        people = people.child(
            row()
                .gap(6.0)
                .center_y()
                .child(row().size(8.0, 8.0).radius(4.0).fill(speaker_color(i, name, k)))
                .child(text(name.clone()).font(k.ty.ui).color(k.c.text_base)),
        );
    }
    let body = match &open.lines {
        None => col(),
        Some(Err(e)) => Callout::danger().title("Das Transkript lässt sich nicht laden").description(e.clone()).build(k),
        Some(Ok(lines)) if lines.is_empty() => {
            text("Hex hat in diesem Meeting nichts Gesprochenes erkannt.").font(BODY).color(k.c.text_muted)
        }
        Some(Ok(lines)) => {
            let kit = k.clone();
            rows(
                lines.len(),
                30.0,
                |s, i| Cow::Owned(line(s, i).map_or_else(String::new, |(_, l, _)| line_key(l.seq))),
                move |s, i| line(s, i).map_or_else(col, |(open, l, first)| line_row(open, l, first, &kit)),
            )
        }
    };
    let content = col()
        .child(text(m.title.clone()).font(TITLE).color(k.c.text_base).wrap().selectable(true).role("heading"))
        .child(
            text(facts.into_iter().flatten().collect::<Vec<_>>().join(" · ")).font(k.ty.ui).color(k.c.text_muted).wrap().pt(6.0),
        )
        .children((!open.people.is_empty()).then_some(people))
        .child(row().w_full().h(1.0).fill(k.c.border_muted).mt(20.0).mb(18.0))
        .child(text("Transkript").font(k.ty.ui_medium).color(k.c.text_muted).pb(4.0).role("heading"))
        .child(body);
    page(k, detail_key(&open.id), content)
}

/// Transkriptzeile `i` und ob mit ihr ein neuer Sprecherwechsel beginnt.
fn line(s: &State, i: usize) -> Option<(&Open, &Segment, bool)> {
    let open = s.open.as_ref()?;
    let lines = open.lines.as_ref()?.as_ref().ok()?;
    let l = lines.get(i)?;
    Some((open, l, i == 0 || lines[i - 1].speaker != l.speaker))
}

fn line_row(open: &Open, l: &Segment, first: bool, k: &Kit) -> El {
    let speaker = first.then(|| {
        let i = open.people.iter().position(|p| *p == l.speaker).unwrap_or(0);
        row()
            .gap(8.0)
            .pt(16.0)
            .pb(2.0)
            .child(text(l.speaker.clone()).font(k.ty.ui_medium).color(speaker_color(i, &l.speaker, k)))
            .child(text(clock(l.start_ms)).font(TIME).color(k.c.text_faint))
    });
    let mut said = text(l.text.clone()).font(BODY).color(k.c.text_base).w_full().py(1.0).wrap().selectable(true);
    if open.target == Some(l.seq) {
        said = said.radius(4.0).fill(k.c.bg_accent.alpha(0.2));
    }
    col().w_full().children(speaker).child(said)
}

fn speaker_color(i: usize, name: &str, k: &Kit) -> Color {
    match name {
        "Ich" => return k.c.text_accent,
        "Andere" => return k.c.text_muted,
        _ => {}
    }
    const HUES: [f32; 5] = [250.0, 40.0, 320.0, 190.0, 85.0];
    let (lightness, chroma) = if k.dark { (0.78, 0.09) } else { (0.5, 0.11) };
    rune::oklch(lightness, chroma, HUES[i % HUES.len()])
}

/// `4:05` oder `1:02:03`.
fn clock(ms: i64) -> String {
    let s = ms.max(0) / 1000;
    let (h, m, s) = (s / 3600, s / 60 % 60, s % 60);
    if h > 0 { format!("{h}:{m:02}:{s:02}") } else { format!("{m}:{s:02}") }
}

fn duration(ms: i64) -> String {
    match (ms + 30_000) / 60_000 {
        ..1 => "unter 1 Min.".into(),
        m @ 1..60 => format!("{m} Min."),
        m if m % 60 == 0 => format!("{} Std.", m / 60),
        m => format!("{} Std. {} Min.", m / 60, m % 60),
    }
}

/// Fensterbeschreibung ohne Zustand; den setzt `App::init`.
pub fn spec() -> AppSpec<State> {
    AppSpec {
        min_size: Some((720.0, 480.0)),
        setup: Some(|s, waker| {
            s.searches.set_waker(waker.clone());
            s.transcripts.set_waker(waker);
        }),
        poll: Some(poll),
        on_key: Some(on_key),
        ..AppSpec::new("Meety", (1080.0, 720.0), || unreachable!("App::init setzt den Zustand"), view)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rune::{App, Env, Runtime};

    /// Lässt Bilder laufen, bis `done` gilt; die Abfragen antworten von Hintergrundthreads.
    fn wait(rt: &mut Runtime<State>, done: impl Fn(&State) -> bool) {
        for _ in 0..500 {
            rt.frame(1.0 / 60.0);
            if done(&rt.state) {
                rt.frame(1.0 / 60.0);
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("Zeitüberschreitung");
    }

    #[test]
    fn a_hit_opens_the_meeting_at_its_line() {
        let dir = crate::hex::tests::temp_dir("ui");
        let mut conn = db::open(&dir).unwrap();
        let segments = (0..900).map(|i| db::NewSegment {
            source: "microphone",
            speaker: None,
            start_ms: i * 1000,
            end_ms: i * 1000 + 900,
            text: if i == 700 { "Die Gießkanne steht im Schuppen.".into() } else { format!("Satz Nummer {i}.") },
        });
        let meeting = db::NewMeeting {
            id: "m1".into(),
            title: "Gartenrunde".into(),
            app: None,
            started_at_ms: 1_767_260_000_000,
            ended_at_ms: None,
            duration_ms: Some(900_000),
            source_stamp: String::new(),
            speakers: vec![],
            segments: segments.collect(),
        };
        db::save(&mut conn, &meeting).unwrap();

        let app = App::new(spec()).init(move || State::new(Ok(Arc::new(Mutex::new(conn)))));
        let mut rt = app.headless_runtime((1080.0, 720.0), Env { system_dark: false, scale: 1.0 });
        rt.frame(0.0);
        assert!(rt.find("startseite").is_some());

        rt.update(|s, _| {
            s.query = TextEdit::new("gießk");
            s.search();
        });
        wait(&mut rt, |s| s.hits.is_some());
        let (x, y) = rt.find(&line_key(700)).expect("Trefferzeile");
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        wait(&mut rt, |s| s.open.as_ref().is_some_and(|o| o.lines.is_some()));
        for _ in 0..30 {
            rt.frame(1.0 / 60.0);
        }
        let (_, y) = rt.find(&line_key(700)).expect("Zeile 700 ist aufgebaut");
        assert!((100.0..620.0).contains(&y), "und liegt im Fenster: {y}");
        assert!(rt.find(&line_key(0)).is_none(), "entfernte Zeilen sind nicht aufgebaut");
    }

    /// Grundlage für Etappe 2: Übersteht eine Zusammenfassung den Editor?
    #[test]
    fn editor_html_round_trip() {
        let html = concat!(
            "<h2>Beschlüsse für März</h2><p>Größe <b>äußerst wichtig</b>, <i>später</i> prüfen.</p>",
            "<ul><li>Süßkartoffeln</li><li>Öl<ul><li>Rapsöl</li></ul></li></ul><ol><li>Erstens</li><li>Zweitens</li></ol>",
            "<h3>Offen</h3><p>Ende &amp; Schluss</p>",
        );
        let out = TextEdit::from_html(html).to_html();
        assert_eq!(TextEdit::from_html(&out).to_html(), out, "der zweite Rundweg ändert nichts mehr");
        // Bekannte Abweichungen: andere Tagnamen, und Unterlisten stehen neben ihrem `<li>` statt darin.
        let expected = html
            .replace("<b>", "<strong>").replace("</b>", "</strong>")
            .replace("<i>", "<em>").replace("</i>", "</em>")
            .replace("<li>Öl<ul><li>Rapsöl</li></ul></li>", "<li>Öl</li><ul><li>Rapsöl</li></ul>");
        assert_eq!(out, expected);
    }
}
