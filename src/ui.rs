//! Oberfläche: Zustand, Ansichten und Tasten. Abfragen laufen über `Latest` im Hintergrund.

use std::borrow::Cow;
use std::cell::Cell;
use std::rc::Rc;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rune::tok::{Family, TextStyle};
use rune::{
    Anim, AppHandle, AppSpec, Curve, Cx, Easing, El, GrowthSpec, Key, KeyEvent, Latest, ScrollSpec, Spring,
    SystemMaterial, TextEdit, Transition, Tx, col, el, hex, icon, row, text,
};
use rune_kit::shell::{
    self, PaneMotion, PaneState, Sidebar, SidebarPeek, SidebarRow, SidebarToggle, SplitView, Toolbar,
};
use rune_kit::{Callout, ControlSize, IconButton, IconButtonVariant, Kit, PaletteSeed, Radius, TextInput, glyphs};
use rusqlite::Connection;

use crate::calendar::Access;
use crate::db::{self, Meeting, Transcript};
use crate::detail::{self, Live, Open, page_key, transcript_key};
use crate::filing::{self, Library};
use crate::jobs::Store;
use crate::manage::{self, Manage, Place};

/// Gemeinsame Leseverbindung; der Import schreibt über seine eigene.
pub type Reader = Arc<Mutex<Connection>>;
pub type Answer<T> = Result<T, String>;

const SEARCH_FIELD: &str = "suchfeld";
pub const TITLE: TextStyle =
    TextStyle::new(28.0, 500.0).family(Family::Named("ui-serif, Charter")).lh(36.0).tracking(-0.2);
/// Schlüssel der Meetingliste auf der Startseite.
const LIST: &str = "startseite";
/// Punkte je Druck auf eine Pfeiltaste im Transkript.
const LINE_STEP: f64 = 66.0;
/// Dauer der Bewegung, mit der eine Ansicht nach einem Klick erscheint.
const OPEN_SECONDS: f32 = 0.11;
/// Für Farbwechsel wie die Auswahl in der Seitenleiste.
pub const QUICK: Spring = Spring::new(0.1, 0.0);
pub const BODY: TextStyle = TextStyle::new(14.0, 400.0).lh(22.0);
pub const TIME: TextStyle = TextStyle::new(13.0, 400.0).lh(20.0).features("\"tnum\"");

/// Verbindung zu den Hintergrundaufträgen. Fehlt, wenn die Datenbank nicht aufgeht.
pub struct Back {
    pub app: AppHandle<State>,
    pub store: Store,
    /// Meetings, die der Nutzer jetzt zusammengefasst haben will.
    pub wanted: Sender<String>,
}

pub struct State {
    pub back: Option<Back>,
    reader: Option<Reader>,
    /// Datenbank ließ sich nicht öffnen: nichts anderes kann funktionieren.
    fatal: Option<String>,
    pub meetings: Vec<Meeting>,
    /// Zeilen der Startseite, nach `query` gefiltert: Tagesüberschriften und Verweise in `meetings`.
    home: Vec<HomeRow>,
    /// Der erste Importdurchlauf ist gelaufen.
    scanned: bool,
    pub problems: Vec<String>,
    query: TextEdit,
    pub open: Option<Open>,
    pub live: Option<Live>,
    /// Das Transkript ist eingeblendet; gilt für alle Meetings.
    pub transcript_open: bool,
    /// Gewähltes Meeting, als wievieltes der Liste.
    pub cursor: Option<usize>,
    pub manage: Manage,
    /// Scrollstand der Liste, für den Rückweg aus einem Meeting.
    list_offset: Rc<Cell<f32>>,
    transcripts: Latest<(String, Answer<Transcript>)>,
    pub sidebar: PaneState,
    /// Erzwungene Darstellung; `None` folgt dem System.
    force_dark: Option<bool>,
    kits: [Rc<Kit>; 2],
}

enum HomeRow {
    Day(String),
    Meeting(usize),
}

impl State {
    pub fn new(reader: db::Result<Reader>, back: Option<Back>, force_dark: Option<bool>) -> Self {
        let kit = |bg, fg, accent| {
            let c = |s| hex(s).expect("gültige Farbe");
            let mut kit = Kit::from_palette(PaletteSeed { bg: c(bg), fg: c(fg), accent: c(accent) });
            kit.radius = Radius { xs: 6.0, sm: 8.0, md: 10.0, lg: 14.0, xl: 18.0 };
            Rc::new(kit)
        };
        let mut s = State {
            back,
            reader: None,
            fatal: None,
            meetings: Vec::new(),
            home: Vec::new(),
            scanned: false,
            problems: Vec::new(),
            query: TextEdit::new(""),
            open: None,
            live: None,
            transcript_open: false,
            cursor: None,
            manage: Manage::default(),
            list_offset: Rc::default(),
            transcripts: Latest::default(),
            sidebar: PaneState::new(248.0).range(200.0, 380.0),
            force_dark,
            kits: [kit("#ffffff", "#1d1d1f", "#2a6ae0"), kit("#1c1c1e", "#ececee", "#7fb0ff")],
        };
        match reader {
            Ok(reader) => {
                // Eine kleine Tabelle, einmal vor dem ersten Bild: So startet die App gefüllt.
                let library = filing::library(&reader.lock().unwrap());
                match library {
                    Ok(library) => s.set_library(library),
                    Err(e) => s.fatal = Some(e.to_string()),
                }
                s.reader = Some(reader);
            }
            Err(e) => s.fatal = Some(e.to_string()),
        }
        s
    }

    pub fn set_library(&mut self, (meetings, folders): Library) {
        // Die Auswahl hängt an der Zeile, nicht an ihrer Nummer.
        let chosen = self.chosen().map(|m| m.id.clone());
        self.meetings = meetings;
        self.manage.folders = folders;
        if let Place::Folder(id) = self.manage.place
            && self.folder(Some(id)).is_none()
        {
            self.manage.place = Place::All;
        }
        self.filter();
        self.cursor = chosen.and_then(|id| self.listed().position(|m| m.id == id));
        let listed: std::collections::HashSet<String> = self.listed().map(|m| m.id.clone()).collect();
        self.manage.marked.retain(|id| listed.contains(id));
    }

    pub fn searching(&self) -> bool {
        !self.query.text.trim().is_empty()
    }

    /// Baut die Startseite: beim Suchen alle Meetings, deren Titel alle Suchwörter enthält, sonst die
    /// des gewählten Ordners und Tags.
    fn filter(&mut self) {
        let query = fold(&self.query.text);
        let words: Vec<&str> = query.split_whitespace().collect();
        self.home.clear();
        let mut day = None;
        for (i, m) in self.meetings.iter().enumerate() {
            let title = fold(&format!("{} {}", m.title, m.planned.as_deref().unwrap_or_default()));
            let fits = if words.is_empty() {
                let folder = match self.manage.place {
                    Place::All => true,
                    Place::Folder(id) => m.folder == Some(id),
                };
                folder && self.manage.tag.as_ref().is_none_or(|t| m.tags.contains(t))
            } else {
                words.iter().all(|w| title.contains(w))
            };
            if !fits {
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
    pub fn imported(&mut self, library: Option<Library>, access: Access, changed: bool, problems: Vec<String>) {
        if let Some(library) = library {
            self.set_library(library);
        }
        self.manage.access = Some(access);
        self.scanned = true;
        self.problems = problems;
        if changed {
            self.load_transcript();
            self.reload();
            self.load_choices();
        }
    }

    pub fn load_transcript(&mut self) {
        if let (Some(open), Some(reader)) = (&self.open, &self.reader) {
            let reader = reader.clone();
            self.transcripts.request(open.id.clone(), move |id| {
                let lines = db::transcript(&reader.lock().unwrap(), &id).map_err(|e| e.to_string());
                (id, lines)
            });
        }
    }

    pub fn go_home(&mut self, tx: &mut Tx) {
        self.query = TextEdit::new("");
        self.query_changed(tx);
    }

    /// Beim Beenden: alles auf die Platte, bevor der Prozess endet.
    pub fn quit(&mut self) {
        self.save();
        if let Some(back) = &self.back {
            back.store.flush();
        }
    }

    pub fn query_changed(&mut self, tx: &mut Tx) {
        self.close();
        self.manage.marked.clear();
        self.filter();
        // Beim Suchen ist der erste Treffer gewählt, die Eingabetaste öffnet ihn.
        self.cursor = self.searching().then_some(0);
        tx.scroll_to_y(LIST, 0.0);
    }

    /// Die sichtbaren Meetings, von oben nach unten.
    pub fn listed(&self) -> impl Iterator<Item = &Meeting> {
        self.home.iter().filter_map(|row| match row {
            HomeRow::Meeting(i) => Some(&self.meetings[*i]),
            HomeRow::Day(_) => None,
        })
    }

    pub fn chosen(&self) -> Option<&Meeting> {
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
        self.close();
        tx.scroll_to_y(LIST, self.list_offset.get());
    }
}

fn poll(s: &mut State, now: f64, tx: &mut Tx) -> bool {
    let loaded = s.transcripts.take();
    let changed = loaded.is_some();
    if let Some((id, transcript)) = loaded {
        s.transcript_loaded(&id, transcript, tx);
    }
    s.tick(now) | s.note_faded(now) | changed
}

fn on_key(s: &mut State, ev: &KeyEvent, tx: &mut Tx) -> bool {
    if shell::is_sidebar_toggle(ev) {
        s.sidebar.toggle();
    } else if ev.is_command('k') || ev.is_command('f') {
        if !s.sidebar.is_open() {
            s.sidebar.toggle();
        }
        tx.focus_when_shown(SEARCH_FIELD, false);
    } else if manage::on_key(s, ev, tx)
        || s.open.is_some() && detail::on_key(s, ev, tx)
        || manage::on_free_key(s, ev, tx)
    {
    } else if let Some(open) = &s.open {
        let key = if s.transcript_open { transcript_key(&open.id) } else { page_key(&open.id) };
        match ev.key {
            Key::Escape => s.back(tx),
            _ if ev.is_command('[') => s.back(tx),
            Key::Down => tx.scroll_by_f64(key, None, Some(LINE_STEP)),
            Key::Up => tx.scroll_by_f64(key, None, Some(-LINE_STEP)),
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
        Key::Down | Key::Up => {
            let from = s.chosen().map(|m| m.id.clone());
            s.step(if ev.key == Key::Down { 1 } else { -1 }, tx);
            if ev.mods.shift {
                s.extend_marks(from);
            }
        }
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
    let glass = !cx.system_reduced_transparency();
    let mut layer = Vec::new();
    let sidebar_width = if s.sidebar.is_open() { s.sidebar.width() } else { 0.0 };
    let main = if let Some(error) = &s.fatal {
        message(k, "Meety kann seine Datenbank nicht öffnen", error)
    } else if let Some(open) = &s.open {
        detail::view(s, open, k, cx.window_width() - sidebar_width, glass, &mut layer)
    } else {
        home(s, k)
    };
    let mut toolbar = Toolbar::new();
    if s.open.is_some() {
        if let Some(title) = detail::toolbar_title(s) {
            toolbar = toolbar.title(title);
        }
        toolbar = toolbar.trailing(detail::toolbar(s, k)).leading(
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
    manage::overlays(s, k, sidebar_width, glass, &mut layer);
    let main = enter(main, 0.0, 6.0);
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
    if !glass {
        return window.fill(k.c.layer_01).child(shell).children(layer);
    }
    let veil = k.c.layer_01.alpha(if k.dark { 0.75 } else { 0.7 });
    window
        .fill(k.c.layer_01)
        .system_material(SystemMaterial::Glass)
        .child(el().w_full().h_full().fill(veil).child(shell))
        .children(layer)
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
    let at_home = s.open.is_none() && !s.searching() && s.manage.place == Place::All;
    let start = SidebarRow::new("Alle Meetings")
        .icon(&glyphs::FILE_TEXT)
        .selected(at_home)
        .height(32.0)
        .on_select(|s: &mut State, tx: &mut Tx| s.go(Place::All, tx))
        .build(k)
        .radius(16.0)
        .motion(QUICK)
        .key("start");
    let bar = Sidebar::new().label("Navigation").header_gap(8.0).header(search).header(start);
    manage::sidebar(s, bar, k).build(k)
}

/// Eine Ansicht steht ab dem ersten Bild voll da und rückt nur noch kurz nach; geht sie, ist sie sofort weg.
pub fn enter(view: El, x: f32, y: f32) -> El {
    view.transition(Transition::offset(x, y))
        .transition_motion(Curve::tween(OPEN_SECONDS, Easing::EASE_OUT), Anim::INSTANT)
}

/// Scrollende Fläche mit einer zentrierten Lesespalte.
pub fn scroller(key: String, content: El) -> El {
    col()
        .key(key)
        .w_full()
        .h_full()
        .items_center()
        .scroll(ScrollSpec { stick_bottom: false })
        .scroll_edge_fade(20.0)
        .child(content.w_full().max_w(760.0).px(40.0).pt(8.0).pb(64.0))
}

pub fn rows(
    count: usize,
    height: f32,
    key: impl for<'a> Fn(&'a State, usize) -> Cow<'a, str> + 'static,
    build: impl Fn(&State, usize) -> El + 'static,
) -> El {
    col().key("zeilen").w_full().growth(GrowthSpec::default()).virtual_rows(count, height, key, build)
}

pub fn message(k: &Kit, title: &str, body: &str) -> El {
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
    if s.home.is_empty() && s.searching() {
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
            HomeRow::Meeting(m) => {
                let m = &s.meetings[*m];
                let folder = s.folder(m.folder).filter(|_| s.searching() || s.manage.place == Place::All);
                let chosen = chosen.as_deref() == Some(&m.id) || s.manage.marked.contains(&m.id);
                meeting_row(m, chosen, folder.map(|f| f.name.clone()), &kit)
            }
        },
    );
    let title = match s.manage.place {
        _ if s.searching() => "Suche".to_owned(),
        Place::Folder(id) => s.folder(Some(id)).map_or_else(String::new, |f| f.name.clone()),
        Place::All => "Meetings".to_owned(),
    };
    let content = col()
        .child(manage::home_head(s, text(title).font(TITLE).color(k.c.text_base).truncate().role("heading"), k))
        .children(problems(s, k).map(|p| p.mt(16.0)))
        .child(list)
        .children(s.home.is_empty().then(|| {
            text("Hier liegt noch nichts. Zieh Meetings auf den Ordner oder wähl sie aus und drück ⌘O.")
                .font(BODY)
                .color(k.c.text_muted)
                .wrap()
                .pt(20.0)
        }));
    let offset = s.list_offset.clone();
    k.scroll_bar(scroller(LIST.into(), content).on_scroll_offset(move |p| offset.set(p.offset[1])))
}

/// Anklickbare Zeile. Ihre Fläche ragt seitlich über die Lesespalte, der Inhalt fluchtet mit ihr.
pub fn pressable(line: El, chosen: bool, k: &Kit) -> El {
    let line =
        k.focus_ring(k.interactive(line.role("button").focusable(true)), 2.0, 0.0).radius(12.0).px(10.0).mx(-10.0);
    if chosen { line.fill(k.c.pressed) } else { line }
}

fn meeting_row(m: &Meeting, chosen: bool, folder: Option<String>, k: &Kit) -> El {
    let id = m.id.clone();
    let facts =
        [folder, m.duration_ms.map(duration), m.app.clone()].into_iter().flatten().collect::<Vec<_>>().join(" · ");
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
        .on_press(move |s: &mut State, tx: &mut Tx| s.row_pressed(id.clone(), tx));
    col().w_full().child(manage::row_actions(line, m))
}

/// Für die Titelsuche: Groß-/Kleinschreibung und Umlaute zählen nicht.
pub fn fold(s: &str) -> String {
    s.to_lowercase().replace('ä', "a").replace('ö', "o").replace('ü', "u").replace('ß', "ss")
}

/// `4:05` oder `1:02:03`.
pub fn clock(ms: i64) -> String {
    let s = ms.max(0) / 1000;
    let (h, m, s) = (s / 3600, s / 60 % 60, s % 60);
    if h > 0 { format!("{h}:{m:02}:{s:02}") } else { format!("{m}:{s:02}") }
}

pub fn duration(ms: i64) -> String {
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
    use crate::detail::line_key;
    use rune::{App, Env, Runtime};
    use std::sync::mpsc::channel;

    /// Lässt Bilder laufen, bis `done` gilt; die Abfragen antworten von Hintergrundthreads.
    #[track_caller]
    fn wait(rt: &mut Runtime<State>, done: impl Fn(&State) -> bool) {
        for _ in 0..500 {
            rt.frame(1.0 / 60.0);
            if done(&rt.state) {
                rt.frame(1.0 / 60.0);
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let titles: Vec<_> = rt.state.meetings.iter().map(|m| &m.title).collect();
        panic!("Zeitüberschreitung: {titles:?}, Text {:?}", doc(&rt.state));
    }

    /// App mit einem Meeting, laufendem Schreiber und einer KI, die nur auf Zuruf antwortet.
    fn with_ai(name: &str) -> (Runtime<State>, std::path::PathBuf, Sender<&'static str>) {
        let dir = crate::hex::tests::temp_dir(name);
        let mut conn = db::open(&dir).unwrap();
        db::save(&mut conn, &db::tests::meeting("m1", 1_767_260_000_000)).unwrap();
        db::save(&mut conn, &db::tests::meeting("m2", 1_767_250_000_000)).unwrap();
        let app = App::new(spec());
        let handle = app.handle();
        let store = Store::start(db::open(&dir).unwrap());
        let (wanted, requests) = channel();
        let (say, answers) = channel::<&str>();
        let (mut ai, updates) = (db::open(&dir).unwrap(), handle.clone());
        std::thread::spawn(move || {
            let ask = |_: &str, _: &_, on_text: &mut dyn FnMut(&str)| {
                std::thread::sleep(Duration::from_millis(70));
                on_text("TITEL: X\n\n- Entwurf");
                answers.recv().map(str::to_owned).map_err(|_| "Ende".into())
            };
            crate::jobs::summarize(&mut ai, &requests, ask, |id, progress| {
                let id = id.to_owned();
                updates.update(move |s, _| s.progress(&id, progress));
            })
        });
        let back = Some(Back { app: handle, store, wanted });
        let app = app.init(move || State::new(Ok(Arc::new(Mutex::new(conn))), back, None));
        let mut rt = app.headless_runtime((1080.0, 720.0), Env { system_dark: false, scale: 1.0 });
        rt.frame(0.0);
        (rt, dir, say)
    }

    fn doc(s: &State) -> &str {
        s.open.as_ref().map_or("", |o| &o.doc.text)
    }

    #[test]
    fn a_new_version_never_overwrites_what_is_being_written() {
        let (mut rt, dir, say) = with_ai("schutz");
        rt.update(|s, tx| s.open("m1".into(), None, tx));
        say.send("TITEL: Beratung\n\n- Nachlass steht ⟦1⟧").unwrap();
        wait(&mut rt, |s| doc(s).starts_with("Nachlass steht"));
        assert_eq!(rt.state.meetings[0].title, "Beratung");
        // Das zweite Meeting ist dran, danach auf Wunsch wieder das erste.
        say.send("TITEL: Zwei\n\n- Zwei ⟦1⟧").unwrap();
        rt.update(|s, tx| s.regenerate(false, tx));
        wait(&mut rt, |s| s.live.as_ref().is_some_and(|l| l.id == "m1"));
        rt.update(|_, tx| tx.focus("zusammenfassung", false));
        rt.frame(1.0 / 60.0);
        rt.key(KeyEvent { key: Key::Text("Mein ".into()), mods: Default::default() });
        rt.frame(1.0 / 60.0);
        assert!(doc(&rt.state).contains("Mein "), "{}", doc(&rt.state));
        say.send("TITEL: Neu\n\n- Neue Fassung ⟦1⟧").unwrap();
        wait(&mut rt, |s| s.live.is_none());
        rt.update(|s, _| s.save());
        wait(&mut rt, |s| matches!(&s.open.as_ref().unwrap().summary, Some(Ok(v)) if v.has_previous));
        assert!(doc(&rt.state).contains("Mein "), "der Nutzer gewinnt");
        // Eine bearbeitete Fassung wird erst nach Rückfrage neu erzeugt.
        rt.update(|s, tx| s.regenerate(false, tx));
        assert!(matches!(rt.state.open.as_ref().unwrap().overlay, Some(detail::Overlay::Regenerate)));
        rt.update(|s, _| s.swap());
        wait(&mut rt, |s| doc(s).starts_with("Neue Fassung"));
        rt.update(|s, _| s.swap());
        wait(&mut rt, |s| doc(s).contains("Mein "));
        let html = db::summary(&db::open(&dir).unwrap(), "m1").unwrap().html.unwrap();
        assert!(html.contains("Mein "), "und das steht auch in der Datenbank: {html}");
    }

    #[test]
    fn the_format_bar_leaves_focus_and_selection_alone() {
        let (mut rt, _, say) = with_ai("format");
        rt.update(|s, tx| s.open("m1".into(), None, tx));
        say.send("TITEL: Beratung\n\n- Nachlass steht ⟦1⟧").unwrap();
        wait(&mut rt, |s| doc(s).starts_with("Nachlass steht"));
        rt.update(|_, tx| tx.focus("zusammenfassung", false));
        rt.frame(1.0 / 60.0);
        rt.update(|s, _| s.open.as_mut().unwrap().doc.set_selection(0, 8));
        rt.frame(1.0 / 60.0);
        for button in ["format-h", "format-liste", "format-fett"] {
            let (x, y) = rt.find(button).expect("die Leiste ist da");
            rt.pointer_down(x, y);
            for _ in 0..12 {
                rt.frame(1.0 / 60.0);
                assert!(rt.find(button).is_some(), "{button} bleibt beim Drücken stehen");
            }
            rt.pointer_up(x, y);
            rt.frame(1.0 / 60.0);
            let doc = &rt.state.open.as_ref().unwrap().doc;
            assert!(doc.focused, "{button} nimmt den Fokus nicht");
            assert_eq!(doc.range(), (0, 8), "{button} lässt die Auswahl stehen");
        }
        assert!(rt.state.open.as_ref().unwrap().doc.has_mark(&rune::Mark::Bold));
        rt.key(KeyEvent { key: Key::Text("Rabatt".into()), mods: Default::default() });
        rt.frame(1.0 / 60.0);
        assert!(doc(&rt.state).starts_with("Rabatt steht"), "{}", doc(&rt.state));
    }

    #[test]
    fn meetings_are_filed_by_mouse_and_keyboard() {
        let (mut rt, dir, _say) = with_ai("filing-ui");
        let mut conn = db::open(&dir).unwrap();
        let garden = filing::create_folder(&conn, "Garden").unwrap();
        let event = crate::calendar::Event {
            id: "e".into(),
            series: Some("weekly".into()),
            title: "Weekly".into(),
            start_ms: 0,
            end_ms: 1,
            all_day: false,
            canceled: false,
            attendees: vec![],
            link: None,
            calendar: String::new(),
        };
        for id in ["m1", "m2"] {
            filing::link(&mut conn, id, Some(&event), false).unwrap();
        }
        rt.update(|s, _| s.reload());
        wait(&mut rt, |s| s.manage.folders.len() == 1);
        let folders = |s: &State| s.meetings.iter().map(|m| m.folder).collect::<Vec<_>>();
        let press = |rt: &mut Runtime<State>, key: Key, mods: rune::Mods| {
            rt.key(KeyEvent { key, mods });
            rt.frame(1.0 / 60.0);
        };
        let cmd = rune::Mods { cmd: true, ..Default::default() };
        let shift = rune::Mods { shift: true, ..Default::default() };

        // Dragging one meeting files its whole series, and undo takes that back.
        let (from, to) = (rt.find("m1").unwrap(), rt.find(&format!("ordner-{garden}")).unwrap());
        rt.pointer_down(from.0, from.1);
        for i in 1..=10 {
            let t = i as f32 / 10.0;
            rt.pointer_move(from.0 + (to.0 - from.0) * t, from.1 + (to.1 - from.1) * t);
            rt.frame(1.0 / 60.0);
        }
        rt.pointer_up(to.0, to.1);
        wait(&mut rt, |s| folders(s) == [Some(garden); 2]);
        assert!(rt.state.open.is_none(), "a drag does not open the meeting");
        press(&mut rt, Key::Command('z'), cmd);
        wait(&mut rt, |s| folders(s) == [None; 2]);

        // Select both with the keyboard, then type a new folder name.
        press(&mut rt, Key::Down, Default::default());
        press(&mut rt, Key::Down, shift);
        assert_eq!(rt.state.manage.marked.len(), 2);
        press(&mut rt, Key::Command('o'), cmd);
        rt.frame(1.0 / 60.0);
        press(&mut rt, Key::Text("Boats".into()), Default::default());
        press(&mut rt, Key::Enter, Default::default());
        wait(&mut rt, |s| s.manage.folders.len() == 2 && folders(s).iter().all(|f| f.is_some_and(|f| f != garden)));
        assert!(rt.state.manage.marked.is_empty() && rt.state.manage.picker.is_none());
    }

    #[test]
    fn edits_survive_leaving_and_quitting() {
        let (mut rt, dir, say) = with_ai("speichern");
        rt.update(|s, tx| s.open("m1".into(), None, tx));
        say.send("TITEL: Beratung\n\n- Nachlass steht ⟦1⟧\n- [ ] Ich: anrufen").unwrap();
        wait(&mut rt, |s| doc(s).starts_with("Nachlass steht"));
        let write = |rt: &mut Runtime<State>, field: &'static str, text: &str| {
            rt.update(move |_, tx| tx.focus(field, true));
            rt.frame(1.0 / 60.0);
            rt.key(KeyEvent { key: Key::Text(text.into()), mods: Default::default() });
            rt.frame(1.0 / 60.0);
        };
        write(&mut rt, "titel", " mit Anna");
        rt.update(|s, _| s.close());
        rt.update(|s, tx| s.open("m1".into(), None, tx));
        wait(&mut rt, |s| doc(s).starts_with("Nachlass steht") && s.meetings[0].title == "Beratung mit Anna");
        write(&mut rt, "zusammenfassung", "Alles neu");
        rt.update(|s, _| s.quit());
        let conn = db::open(&dir).unwrap();
        assert!(db::summary(&conn, "m1").unwrap().html.unwrap().contains("Alles neu"));
        assert_eq!(db::meetings(&conn).unwrap()[0].title, "Beratung mit Anna");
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
            tags: vec![],
            speakers: vec![],
            segments: segments.collect(),
        };
        db::save(&mut conn, &meeting).unwrap();

        let app = App::new(spec()).init(move || State::new(Ok(Arc::new(Mutex::new(conn))), None, None));
        let mut rt = app.headless_runtime((1080.0, 720.0), Env { system_dark: false, scale: 1.0 });
        rt.frame(0.0);
        assert!(rt.find("startseite").is_some());

        rt.update(|s, tx| s.open("m1".into(), Some(700), tx));
        wait(&mut rt, |s| s.open.as_ref().is_some_and(|o| o.transcript.is_some()));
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
                tags: vec![],
                speakers: vec![],
                segments: vec![],
            };
            db::save(&mut conn, &meeting).unwrap();
        }
        let app = App::new(spec()).init(move || State::new(Ok(Arc::new(Mutex::new(conn))), None, None));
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
