//! Oberfläche: Zustand, Ansichten und Tasten. Abfragen laufen über `Latest` im Hintergrund.

use std::borrow::Cow;
use std::cell::Cell;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rune::tok::{Family, TextStyle};
use rune::{
    Anim, AppSpec, Color, Curve, Cx, Easing, El, GrowthSpec, Key, KeyEvent, Latest, ScrollSpec, Spring, SystemMaterial,
    TextEdit, Transition, Tx, col, el, hex, icon, row, text,
};
use rune_kit::shell::{
    self, PaneMotion, PaneState, Sidebar, SidebarHeader, SidebarPeek, SidebarRow, SidebarToggle, SplitView, Toolbar,
};
use rune_kit::{Callout, ControlSize, IconButton, IconButtonVariant, Kit, PaletteSeed, Radius, TextInput, glyphs};
use rusqlite::Connection;

use crate::db::{self, Meeting, Segment, Transcript};

/// Gemeinsame Leseverbindung; der Import schreibt über seine eigene.
pub type Reader = Arc<Mutex<Connection>>;
type Answer<T> = Result<T, String>;

const SEARCH_FIELD: &str = "suchfeld";
const TITLE: TextStyle = TextStyle::new(28.0, 500.0).family(Family::Named("ui-serif, Charter")).lh(36.0).tracking(-0.2);
/// Schlüssel der Meetingliste auf der Startseite.
const LIST: &str = "startseite";
/// So lange bleibt eine angesprungene Transkriptstelle hervorgehoben.
const MARK_SECONDS: f64 = 2.5;
/// Punkte je Druck auf eine Pfeiltaste im Transkript.
const LINE_STEP: f64 = 66.0;
/// Dauer der Bewegung, mit der eine Ansicht nach einem Klick erscheint.
const OPEN_SECONDS: f32 = 0.11;
/// Für Farbwechsel wie die Auswahl in der Seitenleiste.
const QUICK: Spring = Spring::new(0.1, 0.0);
const BODY: TextStyle = TextStyle::new(14.0, 400.0).lh(22.0);
const TIME: TextStyle = TextStyle::new(13.0, 400.0).lh(20.0).features("\"tnum\"");

pub struct State {
    reader: Option<Reader>,
    /// Datenbank ließ sich nicht öffnen: nichts anderes kann funktionieren.
    fatal: Option<String>,
    meetings: Vec<Meeting>,
    /// Zeilen der Startseite, nach `query` gefiltert: Tagesüberschriften und Verweise in `meetings`.
    home: Vec<HomeRow>,
    /// Der erste Importdurchlauf ist gelaufen.
    scanned: bool,
    problems: Vec<String>,
    query: TextEdit,
    open: Option<Open>,
    /// Gewähltes Meeting, als wievieltes der Liste.
    cursor: Option<usize>,
    /// Scrollstand der Liste, für den Rückweg aus einem Meeting.
    list_offset: Rc<Cell<f32>>,
    transcripts: Latest<(String, Answer<Transcript>)>,
    sidebar: PaneState,
    /// Erzwungene Darstellung; `None` folgt dem System.
    force_dark: Option<bool>,
    kits: [Rc<Kit>; 2],
}

enum HomeRow {
    Day(String),
    Meeting(usize),
}

/// Das geöffnete Meeting.
struct Open {
    id: String,
    /// Transkriptstelle (`Segment::seq`), zu der noch zu springen ist.
    target: Option<i64>,
    /// Hervorgehobene Stelle und wann ihre Markierung wieder verblasst.
    marked: Option<(i64, f64)>,
    /// Die Überschrift ist weggescrollt; dann steht der Titel in der Werkzeugleiste.
    title_hidden: bool,
    lines: Option<Answer<Transcript>>,
    /// Sprecher in der Reihenfolge ihres ersten Beitrags.
    people: Vec<String>,
}

impl State {
    pub fn new(reader: db::Result<Reader>, force_dark: Option<bool>) -> Self {
        let kit = |bg, fg, accent| {
            let c = |s| hex(s).expect("gültige Farbe");
            let mut kit = Kit::from_palette(PaletteSeed { bg: c(bg), fg: c(fg), accent: c(accent) });
            kit.radius = Radius { xs: 6.0, sm: 8.0, md: 10.0, lg: 14.0, xl: 18.0 };
            Rc::new(kit)
        };
        let mut s = State {
            reader: None,
            fatal: None,
            meetings: Vec::new(),
            home: Vec::new(),
            scanned: false,
            problems: Vec::new(),
            query: TextEdit::new(""),
            open: None,
            cursor: None,
            list_offset: Rc::default(),
            transcripts: Latest::default(),
            sidebar: PaneState::new(248.0).range(200.0, 380.0),
            force_dark,
            kits: [kit("#ffffff", "#1d1d1f", "#2a6ae0"), kit("#1c1c1e", "#ececee", "#7fb0ff")],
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
        self.meetings = meetings;
        self.filter();
    }

    /// Baut die Startseite aus den Meetings, deren Titel alle Suchwörter enthält.
    fn filter(&mut self) {
        let query = fold(&self.query.text);
        let words: Vec<&str> = query.split_whitespace().collect();
        self.home.clear();
        let mut day = None;
        for (i, m) in self.meetings.iter().enumerate() {
            let title = fold(&m.title);
            if !words.iter().all(|w| title.contains(w)) {
                continue;
            }
            if day != Some(&m.day) {
                self.home.push(HomeRow::Day(m.day.clone()));
                day = Some(&m.day);
            }
            self.home.push(HomeRow::Meeting(i));
        }
    }

    /// Ergebnis eines Importdurchlaufs; frischt auch das offene Meeting auf.
    pub fn imported(&mut self, meetings: Option<Vec<Meeting>>, changed: bool, problems: Vec<String>) {
        if let Some(meetings) = meetings {
            self.set_meetings(meetings);
        }
        self.scanned = true;
        self.problems = problems;
        if changed {
            self.load_transcript();
        }
    }

    /// Öffnet ein Meeting, mit `target` direkt an einer Transkriptstelle.
    fn open(&mut self, id: String, target: Option<i64>, tx: &mut Tx) {
        if let Some(open) = self.open.as_mut().filter(|o| o.id == id) {
            open.target = target;
            return self.reveal(tx);
        }
        self.open = Some(Open { id, target, marked: None, title_hidden: false, lines: None, people: Vec::new() });
        self.load_transcript();
    }

    /// Springt zur gewünschten Stelle, sobald das Transkript geladen ist.
    fn reveal(&mut self, tx: &mut Tx) {
        if let Some(open) = &mut self.open
            && open.lines.is_some()
            && let Some(seq) = open.target.take()
        {
            let until = tx.clock() + MARK_SECONDS;
            open.marked = Some((seq, until));
            tx.wake_at(until);
            tx.scroll_center_in_instant(detail_key(&open.id), line_key(seq));
        }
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

    fn go_home(&mut self, tx: &mut Tx) {
        self.open = None;
        self.query = TextEdit::new("");
        self.query_changed(tx);
    }

    fn query_changed(&mut self, tx: &mut Tx) {
        self.open = None;
        self.filter();
        // Beim Suchen ist der erste Treffer gewählt, die Eingabetaste öffnet ihn.
        self.cursor = (!self.query.text.trim().is_empty()).then_some(0);
        tx.scroll_to_y(LIST, 0.0);
    }

    /// Die sichtbaren Meetings, von oben nach unten.
    fn listed(&self) -> impl Iterator<Item = &Meeting> {
        self.home.iter().filter_map(|row| match row {
            HomeRow::Meeting(i) => Some(&self.meetings[*i]),
            HomeRow::Day(_) => None,
        })
    }

    fn chosen(&self) -> Option<&Meeting> {
        self.listed().nth(self.cursor?)
    }

    /// Pfeiltasten: Auswahl versetzen und in Sicht halten, ohne Animation.
    fn step(&mut self, by: isize, tx: &mut Tx) {
        let Some(last) = self.listed().count().checked_sub(1) else { return };
        let next = self.cursor.map_or(if by > 0 { 0 } else { last }, |i| i.saturating_add_signed(by).min(last));
        self.cursor = Some(next);
        tx.instant();
        if next == 0 {
            tx.scroll_to_y(LIST, 0.0);
        } else if let Some(m) = self.chosen() {
            tx.scroll_into_view_in(LIST, m.id.clone());
        }
    }

    /// Zurück zur Liste, an dieselbe Stelle.
    fn back(&mut self, tx: &mut Tx) {
        tx.instant();
        self.open = None;
        tx.scroll_to_y(LIST, self.list_offset.get());
    }
}

fn poll(s: &mut State, now: f64, tx: &mut Tx) -> bool {
    let mut changed = false;
    if let Some((id, lines)) = s.transcripts.take()
        && let Some(open) = s.open.as_mut().filter(|o| o.id == id)
    {
        open.people.clear();
        for line in lines.iter().flat_map(|t| &t.lines) {
            if !open.people.contains(&line.speaker) {
                open.people.push(line.speaker.clone());
            }
        }
        open.lines = Some(lines);
        s.reveal(tx);
        changed = true;
    }
    if let Some(open) = &mut s.open
        && open.marked.is_some_and(|(_, until)| now >= until)
    {
        open.marked = None;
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
        tx.focus_when_shown(SEARCH_FIELD, false);
    } else if let Some(open) = &s.open {
        match ev.key {
            Key::Escape => s.back(tx),
            _ if ev.is_command('[') => s.back(tx),
            Key::Down => tx.scroll_by_f64(detail_key(&open.id), None, Some(LINE_STEP)),
            Key::Up => tx.scroll_by_f64(detail_key(&open.id), None, Some(-LINE_STEP)),
            _ => return false,
        }
    } else {
        return list_key(s, ev, tx);
    }
    true
}

/// Tasten der Liste; das Suchfeld reicht sie durch, damit Tippen und Blättern zusammengehen.
fn list_key(s: &mut State, ev: &KeyEvent, tx: &mut Tx) -> bool {
    match ev.key {
        Key::Down => s.step(1, tx),
        Key::Up => s.step(-1, tx),
        Key::Enter => {
            let Some(id) = s.chosen().map(|m| m.id.clone()) else { return false };
            tx.instant();
            s.open(id, None, tx);
            tx.blur();
        }
        Key::Escape if !s.query.text.is_empty() => {
            tx.instant();
            s.go_home(tx);
        }
        _ => return false,
    }
    true
}

fn view(s: &State, cx: &mut Cx<State>) -> El {
    let k = &s.kits[s.force_dark.unwrap_or(cx.system_dark()) as usize];
    let main = if let Some(error) = &s.fatal {
        message(k, "Meety kann seine Datenbank nicht öffnen", error)
    } else if let Some(open) = &s.open {
        detail(s, open, k)
    } else {
        home(s, k)
    };
    let mut toolbar = Toolbar::new();
    if let Some(open) = &s.open {
        if open.title_hidden
            && let Some(m) = s.meetings.iter().find(|m| m.id == open.id)
        {
            toolbar = toolbar.title(m.title.clone());
        }
        toolbar = toolbar.leading(
            IconButton::new(&glyphs::CHEVRON_LEFT)
                .variant(IconButtonVariant::GhostMuted)
                .control_size(ControlSize::Large)
                .help("Zurück")
                .shortcut("esc")
                .build(k)
                .mount_whole()
                .on_press(|s: &mut State, tx: &mut Tx| s.back(tx))
                .key("zurueck"),
        );
    } else {
        // Hält den Platz des Zurück-Pfeils, damit die Leiste beim Öffnen nicht wächst.
        toolbar = toolbar.leading(el().size(28.0, 28.0).mount_whole().key("platz"));
    }
    // Steht ab dem ersten Bild voll da und rückt nur noch kurz nach; die alte Ansicht ist sofort weg.
    let main = main
        .transition(Transition::offset(0.0, 6.0))
        .transition_motion(Curve::tween(OPEN_SECONDS, Easing::EASE_OUT), Anim::INSTANT);
    let ms = Duration::from_millis;
    let shell = SplitView::new(main)
        .sidebar(&s.sidebar, |s: &mut State| &mut s.sidebar, sidebar(s, k))
        .main_min_width(420.0)
        .toolbar(toolbar)
        .toolbar_in_panel()
        .no_background()
        .titlebar_inset(cx.titlebar_inset())
        .sidebar_toggle(
            SidebarToggle::new()
                .size(ControlSize::Large)
                .past_lights(12.0)
                .labels("Seitenleiste einblenden", "Seitenleiste ausblenden"),
        )
        .sidebar_peek(SidebarPeek::new().edge(12.0, ms(60)).hold(12.0, ms(120)).spring(Spring::new(0.2, 0.0)))
        .pane_motion(PaneMotion::new().spring(Spring::new(0.3, 0.0)))
        .grip_labels("Breite der Seitenleiste", "")
        .region_labels("Seitenleiste", "")
        .reduced_motion(cx.is_reduced_motion())
        .build(k);
    // Das Fenster selbst ist die Glasfläche, die Inhaltskarte liegt deckend darauf. Das native
    // Glas ersetzt die Füllung seines Elements; der Schleier darüber hält Text lesbar.
    let window = el().w_full().h_full();
    if cx.system_reduced_transparency() {
        return window.fill(k.c.layer_01).child(shell);
    }
    let veil = k.c.layer_01.alpha(if k.dark { 0.75 } else { 0.7 });
    window
        .fill(k.c.layer_01)
        .system_material(SystemMaterial::Glass)
        .child(el().w_full().h_full().fill(veil).child(shell))
}

fn sidebar(s: &State, k: &Rc<Kit>) -> El {
    let mut search = TextInput::new(&s.query)
        .label("Meeting nach Titel suchen")
        .placeholder("Meeting suchen")
        .leading_icon(&glyphs::SEARCH)
        .width(None)
        .on_edit(|s: &mut State| &mut s.query)
        .on_change(|s: &mut State, tx: &mut Tx| s.query_changed(tx))
        .on_key(|s: &mut State, ev, tx: &mut Tx| list_key(s, ev, tx));
    if !s.query.text.is_empty() {
        search = search
            .clear_button()
            .clear_button_label("Suche leeren")
            .on_action(|s: &mut State, tx: &mut Tx| s.go_home(tx));
    }
    let search = search.build(k).key(SEARCH_FIELD);
    let at_home = s.open.is_none() && s.query.text.trim().is_empty();
    let start = SidebarRow::new("Alle Meetings")
        .icon(&glyphs::CALENDAR)
        .selected(at_home)
        .height(32.0)
        .on_select(|s: &mut State, tx: &mut Tx| s.go_home(tx))
        .build(k)
        .radius(16.0)
        .motion(QUICK)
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
                .on_select(move |s: &mut State, tx: &mut Tx| s.open(id.clone(), None, tx))
                .height(32.0)
                .build(k)
                .radius(16.0)
                .motion(QUICK)
                .key(format!("zuletzt-{}", m.id)),
        );
    }
    bar.build(k)
}

/// Scrollende Seite mit einer zentrierten Lesespalte.
fn page(k: &Kit, key: String, content: El) -> El {
    k.scroll_bar(scroller(key, content))
}

fn scroller(key: String, content: El) -> El {
    col()
        .key(key)
        .w_full()
        .h_full()
        .items_center()
        .scroll(ScrollSpec { stick_bottom: false })
        .scroll_edge_fade(20.0)
        .child(content.w_full().max_w(760.0).px(40.0).pt(8.0).pb(64.0))
}

fn rows(
    count: usize,
    height: f32,
    key: impl for<'a> Fn(&'a State, usize) -> Cow<'a, str> + 'static,
    build: impl Fn(&State, usize) -> El + 'static,
) -> El {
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
            message(
                k,
                "Noch keine Meetings",
                "Sobald Hex eine Aufnahme fertig transkribiert hat, erscheint sie hier von selbst.",
            )
        } else {
            message(k, "Meetings werden importiert", "Das dauert nur einen Moment.")
        };
    }
    if s.home.is_empty() && !s.query.text.trim().is_empty() {
        return message(k, "Kein Meeting gefunden", &format!("Kein Titel passt zu „{}“.", s.query.text.trim()));
    }
    let kit = k.clone();
    let chosen = s.chosen().map(|m| m.id.clone());
    let list = rows(
        s.home.len(),
        58.0,
        |s, i| match &s.home[i] {
            HomeRow::Day(day) => Cow::Owned(format!("tag/{day}")),
            HomeRow::Meeting(m) => Cow::Borrowed(&s.meetings[*m].id),
        },
        move |s, i| match &s.home[i] {
            HomeRow::Day(day) => {
                text(day.clone()).font(kit.ty.ui_medium).color(kit.c.text_muted).pt(22.0).pb(6.0).role("heading")
            }
            HomeRow::Meeting(m) => meeting_row(&s.meetings[*m], chosen.as_deref() == Some(&s.meetings[*m].id), &kit),
        },
    );
    let content = col()
        .child(text("Meetings").font(TITLE).color(k.c.text_base).role("heading"))
        .children(problems(s, k).map(|p| p.mt(16.0)))
        .child(list);
    let offset = s.list_offset.clone();
    k.scroll_bar(scroller(LIST.into(), content).on_scroll_offset(move |p| offset.set(p.offset[1])))
}

/// Anklickbare Zeile. Ihre Fläche ragt seitlich über die Lesespalte, der Inhalt fluchtet mit ihr.
fn pressable(line: El, chosen: bool, k: &Kit) -> El {
    let line =
        k.focus_ring(k.interactive(line.role("button").focusable(true)), 2.0, 0.0).radius(12.0).px(10.0).mx(-10.0);
    if chosen { line.fill(k.c.pressed) } else { line }
}

fn meeting_row(m: &Meeting, chosen: bool, k: &Kit) -> El {
    let id = m.id.clone();
    let facts = [m.app.clone(), m.duration_ms.map(duration)].into_iter().flatten().collect::<Vec<_>>().join(" · ");
    let tile = row()
        .size(36.0, 36.0)
        .radius(10.0)
        .center()
        .fill(if chosen { k.c.bg_base } else { k.c.layer_02 })
        .child(icon(&glyphs::FILE_TEXT, 16.0).color(k.c.icon_muted));
    let names = col()
        .grow(1.0)
        .min_w(0.0)
        .gap(1.0)
        .child(text(m.title.clone()).font(TextStyle::new(14.0, 500.0).lh(20.0)).color(k.c.text_base).truncate())
        .children((!facts.is_empty()).then(|| text(facts).font(k.ty.ui).color(k.c.text_muted).truncate()));
    let line = pressable(row(), chosen, k)
        .py(9.0)
        .gap(12.0)
        .center_y()
        .child(tile)
        .child(names)
        .child(text(m.time.clone()).font(k.ty.ui).color(k.c.text_muted))
        .on_press(move |s: &mut State, tx: &mut Tx| s.open(id.clone(), None, tx));
    col().w_full().child(line)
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
    let mut people = row().w_full().flex_wrap().gap(6.0).pt(14.0);
    for (i, name) in open.people.iter().enumerate() {
        people = people.child(
            row()
                .gap(6.0)
                .pr(10.0)
                .center_y()
                .child(row().size(8.0, 8.0).radius(4.0).fill(speaker_color(i, name, k)))
                .child(text(name.clone()).font(k.ty.ui).color(k.c.text_base)),
        );
    }
    let body = match &open.lines {
        None => col(),
        Some(Err(e)) => {
            Callout::danger().title("Das Transkript lässt sich nicht laden").description(e.clone()).build(k)
        }
        Some(Ok(t)) if t.lines.is_empty() => {
            text("Hex hat in diesem Meeting nichts Gesprochenes erkannt.").font(BODY).color(k.c.text_muted)
        }
        Some(Ok(Transcript { lines, .. })) => {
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
        .child(
            text(m.title.clone())
                .key("titel")
                .font(TITLE)
                .color(k.c.text_base)
                .wrap()
                .selectable(true)
                .role("heading")
                .on_visible(|s: &mut State, visible, _: &mut Tx| {
                    if let Some(open) = &mut s.open {
                        open.title_hidden = !visible;
                    }
                }),
        )
        .child(
            text(facts.into_iter().flatten().collect::<Vec<_>>().join(" · "))
                .font(k.ty.ui)
                .color(k.c.text_muted)
                .wrap()
                .pt(6.0),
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
    let lines = &open.lines.as_ref()?.as_ref().ok()?.lines;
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
    let mut said = text(l.text.clone()).font(BODY).color(k.c.text_base).py(1.0).wrap().selectable(true);
    if open.marked.is_some_and(|(seq, _)| seq == l.seq) {
        said = said.radius(8.0).px(8.0).mx(-8.0).fill(k.c.bg_accent.alpha(0.2));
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

/// Für die Titelsuche: Groß-/Kleinschreibung und Umlaute zählen nicht.
fn fold(s: &str) -> String {
    s.to_lowercase().replace('ä', "a").replace('ö', "o").replace('ü', "u").replace('ß', "ss")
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
        min_size: Some((480.0, 400.0)),
        families: ("system-ui", "ui-monospace"),
        setup: Some(|s, waker| {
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
    fn a_reference_opens_the_transcript_at_its_line() {
        let dir = crate::hex::tests::temp_dir("ui");
        let mut conn = db::open(&dir).unwrap();
        let segments = (0..900).map(|i| db::NewSegment {
            source: "microphone",
            speaker: None,
            start_ms: i * 1000,
            end_ms: i * 1000 + 900,
            text: format!("Satz Nummer {i}."),
        });
        let meeting = db::NewMeeting {
            id: "m1".into(),
            title: "Gartenrunde".into(),
            default_title: false,
            app: None,
            started_at_ms: 1_767_260_000_000,
            ended_at_ms: None,
            duration_ms: Some(900_000),
            source_stamp: String::new(),
            speakers: vec![],
            segments: segments.collect(),
        };
        db::save(&mut conn, &meeting).unwrap();

        let app = App::new(spec()).init(move || State::new(Ok(Arc::new(Mutex::new(conn))), None));
        let mut rt = app.headless_runtime((1080.0, 720.0), Env { system_dark: false, scale: 1.0 });
        rt.frame(0.0);
        assert!(rt.find("startseite").is_some());

        rt.update(|s, tx| s.open("m1".into(), Some(700), tx));
        wait(&mut rt, |s| s.open.as_ref().is_some_and(|o| o.lines.is_some()));
        for _ in 0..30 {
            rt.frame(1.0 / 60.0);
        }
        let (_, y) = rt.find(&line_key(700)).expect("Zeile 700 ist aufgebaut");
        assert!((100.0..620.0).contains(&y), "und liegt im Fenster: {y}");
        assert!(rt.find(&line_key(0)).is_none(), "entfernte Zeilen sind nicht aufgebaut");
        let marked = |rt: &Runtime<State>| rt.state.open.as_ref().unwrap().marked.map(|(seq, _)| seq);
        assert_eq!(marked(&rt), Some(700));
        for _ in 0..180 {
            rt.frame(1.0 / 60.0);
        }
        assert_eq!(marked(&rt), None, "die Markierung verblasst");

        // Zweiter Verweis ins schon offene Meeting.
        rt.update(|s, tx| s.open("m1".into(), Some(20), tx));
        rt.frame(1.0 / 60.0);
        rt.frame(1.0 / 60.0);
        assert!(rt.find(&line_key(20)).is_some());
    }

    #[test]
    fn keyboard_browses_and_returns_to_the_same_place() {
        let dir = crate::hex::tests::temp_dir("tastatur");
        let mut conn = db::open(&dir).unwrap();
        for i in 0..40 {
            let meeting = db::NewMeeting {
                id: format!("m{i}"),
                title: format!("Runde {i}"),
                default_title: false,
                app: None,
                started_at_ms: 1_767_260_000_000 - i * 60_000,
                ended_at_ms: None,
                duration_ms: None,
                source_stamp: String::new(),
                speakers: vec![],
                segments: vec![],
            };
            db::save(&mut conn, &meeting).unwrap();
        }
        let app = App::new(spec()).init(move || State::new(Ok(Arc::new(Mutex::new(conn))), None));
        let mut rt = app.headless_runtime((1080.0, 720.0), Env { system_dark: false, scale: 1.0 });
        let press = |rt: &mut Runtime<State>, key| {
            rt.key(KeyEvent { key, mods: Default::default() });
            for _ in 0..60 {
                rt.frame(1.0 / 60.0);
            }
        };
        rt.frame(0.0);
        rt.update(|s, tx| {
            s.query = TextEdit::new("RÜNDE 31");
            s.query_changed(tx);
        });
        assert_eq!(rt.state.listed().map(|m| m.id.as_str()).collect::<Vec<_>>(), ["m31"]);
        assert_eq!(rt.state.chosen().unwrap().id, "m31");
        press(&mut rt, Key::Escape);
        assert_eq!(rt.state.listed().count(), 40);
        for _ in 0..25 {
            press(&mut rt, Key::Down);
        }
        let (_, before) = rt.find("m24").expect("gewählte Zeile ist aufgebaut");
        assert!((0.0..720.0).contains(&before), "und in Sicht: {before}");
        press(&mut rt, Key::Enter);
        assert_eq!(rt.state.open.as_ref().unwrap().id, "m24");
        rt.key(KeyEvent { key: Key::Escape, mods: Default::default() });
        rt.frame(1.0 / 60.0);
        assert!(rt.find("titel").is_none(), "Zurück ist nach einem Bild fertig");
        rt.key(KeyEvent { key: Key::Enter, mods: Default::default() });
        rt.frame(1.0 / 60.0);
        assert!(rt.find("titel").is_some() && rt.find("m24").is_none(), "Öffnen per Taste auch");
        press(&mut rt, Key::Escape);
        assert!(rt.state.open.is_none());
        let (_, after) = rt.find("m24").expect("Zeile ist nach dem Zurück wieder da");
        assert!((before - after).abs() < 2.0, "an derselben Stelle: {before} und {after}");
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
            .replace("<b>", "<strong>")
            .replace("</b>", "</strong>")
            .replace("<i>", "<em>")
            .replace("</i>", "</em>")
            .replace("<li>Öl<ul><li>Rapsöl</li></ul></li>", "<li>Öl</li><ul><li>Rapsöl</li></ul>");
        assert_eq!(out, expected);
    }
}
