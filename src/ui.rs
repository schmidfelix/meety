//! Interface: state, views and keys. Queries run in the background through `Latest`.

use std::borrow::Cow;
use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rune::tok::{Family, TextStyle};
use rune::{
    Anim, AppHandle, AppSpec, Color, Curve, Cx, Easing, El, FileDialogOptions, GrowthSpec, Key, KeyEvent, Latest,
    ScrollSpec, Shadow, Spring, SystemMaterial, TextEdit, Transition, Tx, col, el, hex, icon, row, text,
};
use rune_kit::shell::{
    self, PaneMotion, PaneState, Sidebar, SidebarPeek, SidebarRow, SidebarToggle, SplitView, Toolbar,
};
use rune_kit::{
    Button, ButtonMetrics, ButtonVariant, BySize, Callout, ControlSize, FieldMetrics, IconButton, IconButtonMetrics,
    IconButtonVariant, Kit, Palette, PaletteFocus, PaletteSeed, Radius, StateColors, SwitchLook, TextInput, glyphs,
};
use rusqlite::Connection;

use crate::ai;
use crate::calendar::{Access, Planner};
use crate::call::Calls;
use crate::chat;
use crate::choice;
use crate::copy;
use crate::db::{self, Meeting, Transcript};
use crate::detail::{self, Live, Open, page_key, transcript_key};
use crate::filing::{self, Field, Library};
use crate::first;
use crate::from_notes::FROM_NOTES;
use crate::gate;
use crate::jobs::{Store, Wanted};
use crate::listen::{self, Listening};
use crate::live;
use crate::login::{self, Login};
use crate::manage::{self, Manage, Place};
use crate::moment;
use crate::passage;
use crate::questions::{self, Question};
use crate::record::{self, Recorder};
use crate::search::{self, Inside, Reading};
use crate::settings::{self, Settings};
use crate::setup::{self, Setup};
use crate::steps;
use crate::takeover::Changed;
use crate::today::{self, Today};
use crate::trouble::{self, Trouble};
use crate::unsaved::{self, Unsaved};

/// Shared read connection; the import writes through its own.
pub type Reader = Arc<Mutex<Connection>>;
pub type Answer<T> = Result<T, String>;

const SEARCH_FIELD: &str = "search-field";
/// The same on the page, in a window too narrow for the sidebar.
const SEARCH_HERE: &str = "search-here";
/// The round family of the icon (`assets/`), only for titles, headings and times that stand for "now". `HEADING` and
/// `NUMBER` are its other styles, everything else is the system font.
const ROUND: Family = Family::Named("Nunito Sans, system-ui");
static FONTS: &[&[u8]] = &[include_bytes!("../assets/NunitoSans.ttf")];
/// Title of a page.
pub const TITLE: TextStyle = TextStyle::new(24.0, 730.0).family(ROUND).lh(30.0).tracking(-0.29);
/// The same where the page is narrow.
pub const TITLE_NARROW: TextStyle = TextStyle::new(20.0, 730.0).family(ROUND).lh(26.0).tracking(-0.24);
/// Heading inside a page, and the title of a page that is a list (then in `text_muted`).
pub const HEADING: TextStyle = TextStyle::new(16.0, 720.0).family(ROUND).lh(24.0).tracking(-0.06);
/// The next event.
pub const EVENT: TextStyle = TextStyle::new(20.0, 750.0).family(ROUND).lh(26.0).tracking(-0.16);
pub const EVENT_NARROW: TextStyle = TextStyle::new(17.0, 750.0).family(ROUND).lh(24.0).tracking(-0.14);
/// Running time and the time of now.
pub const NUMBER: TextStyle = TextStyle::new(15.0, 780.0).family(ROUND).lh(20.0).features("\"tnum\"");
/// Key of the meeting list on the home page.
pub const LIST: &str = "home";
/// Least width of the page next to the sidebar.
const MAIN_MIN: f32 = 420.0;
/// Points per arrow key press in the transcript.
const LINE_STEP: f64 = 66.0;
/// The column a page has in the middle of its card. See `Axis`.
pub const COLUMN: f32 = 832.0;
/// Duration of the motion with which a view appears after a click.
const OPEN_SECONDS: f32 = 0.11;
pub const CARD_RADIUS: f32 = 12.0;
/// For color changes such as the selection in the sidebar.
pub const QUICK: Spring = Spring::new(0.1, 0.0);
pub const BODY: TextStyle = TextStyle::new(14.0, 400.0).lh(22.0);
pub const TIME: TextStyle = TextStyle::new(13.0, 400.0).lh(20.0).features("\"tnum\"");
/// The line below a title in a list.
pub const FACTS: TextStyle = TextStyle::new(12.5, 400.0).lh(18.0).features("\"tnum\"");

static ALL: rune::Icon = detail::line_icon(
    "all-meetings",
    r#"<path d="M2.5 4H13.5 M2.5 8H13.5 M2.5 12H9.5" stroke="currentColor" stroke-width="1.4" stroke-linecap="round"/>"#,
);
/// The creature of the app icon.
pub static FIGURE: rune::Icon = rune::Icon {
    name: "figure",
    view: 40.0,
    body: r##"<defs><linearGradient id="fg" x1="0" y1="0" x2="0" y2="1"><stop offset="0" stop-color="#ff8a66"/><stop offset="1" stop-color="#f2553d"/></linearGradient></defs><g transform="scale(0.0602) translate(-188 -208)"><path fill="url(#fg)" d="M188 800 V300 C188 210 268 176 330 240 L446 360 C482 396 542 396 578 360 L694 240 C756 176 836 210 836 300 V800 C836 850 800 872 760 872 H700 C664 872 640 850 640 812 C640 742 584 700 512 700 C440 700 384 742 384 812 C384 850 360 872 324 872 H264 C224 872 188 850 188 800 Z"/><ellipse cx="386" cy="536" rx="56" ry="68" fill="#3a1410"/><ellipse cx="638" cy="536" rx="56" ry="68" fill="#3a1410"/></g>"##,
};

/// Connection to the background jobs. Missing if the database does not open.
pub struct Back {
    pub app: AppHandle<State>,
    pub store: Store,
    /// Meetings the user wants summarized now.
    pub wanted: Sender<Wanted>,
    /// Briefings are to be looked at again.
    pub today: Sender<Option<String>>,
    /// Folder of the database; every chat opens a connection of its own.
    pub dir: PathBuf,
    pub hex: live::Hex,
    pub ask: Arc<chat::Ask>,
    /// Where blocks and reminders go.
    pub planner: Arc<Planner>,
}

pub struct State {
    pub back: Option<Back>,
    pub reader: Option<Reader>,
    /// The database could not be opened: nothing else can work.
    fatal: Option<String>,
    pub meetings: Vec<Meeting>,
    /// Rows of the home page after filtering: day headings and indices into `meetings`.
    home: Vec<HomeRow>,
    /// The window has the focus. While it is hidden, this is how it was before.
    pub front: Cell<bool>,
    /// The first import pass is done.
    scanned: bool,
    /// What Hex itself sends to a service, for pages that the AI never gets.
    pub elsewhere: Option<&'static str>,
    /// There is no Hex on this Mac.
    pub no_hex: bool,
    /// So many meetings wait for the answer to `first::question`.
    pub unasked: usize,
    pub problems: Vec<String>,
    pub unsaved: Unsaved,
    /// Key of the button that says "Copied", and until when.
    pub copied: Option<(String, f64)>,
    pub questions: Vec<Question>,
    pub query: TextEdit,
    pub open: Option<Open>,
    pub live: Option<Live>,
    pub record: Recorder,
    pub listening: Option<Listening>,
    /// Meetings the user wants summarized again and the AI has not finished yet.
    pub asked: HashSet<String>,
    /// Among them those whose versions with a removed passage go once it has; `true`: also those with own text.
    pub cleaning: HashMap<String, bool>,
    /// The transcript is shown; applies to all meetings.
    pub transcript_open: bool,
    /// Chosen meeting, by its position in the list.
    pub cursor: Option<usize>,
    pub manage: Manage,
    pub today: Today,
    pub calls: Calls,
    pub changed: Changed,
    pub login: Login,
    pub trouble: Option<Trouble>,
    /// Which AI does the work, and the choice of another one.
    pub ai: choice::Ai,
    pub chat: chat::Chats,
    /// Covers everything else while open.
    pub settings: Option<Settings>,
    /// Stands above everything else in the window, and takes all keys.
    pub setup: Option<Setup>,
    /// Scroll position of the list, for the way back from a meeting.
    pub list_offset: Rc<Cell<f32>>,
    /// Height of what is still to come, on top of the list, and whether it is scrolled out of view.
    zone: Rc<Cell<f32>>,
    pub past_zone: bool,
    /// Height of the window as last drawn.
    pub height: Cell<f32>,
    /// It has room for the sidebar.
    pub wide: Cell<bool>,
    /// The transcript has room next to the summary; else it takes its place.
    pub beside: Cell<bool>,
    pub inside: Inside,
    transcripts: Latest<(String, Answer<Transcript>)>,
    pub sidebar: PaneState,
    /// Forced appearance; `None` follows the system.
    force_dark: Option<bool>,
    pub kits: [Rc<Kit>; 2],
}

/// Colors the `Kit` has no name for. See `tones`.
#[derive(Clone, Copy)]
pub struct Tones {
    /// Behind a word that was found.
    pub hit: Color,
    /// What is still to come lies on this, with the line at its edge and the hover and the button on it.
    pub zone: Color,
    pub zone_line: Color,
    pub zone_hover: Color,
    pub zone_button: Color,
    /// A chat above the page lies on this, with this edge.
    pub raised: Color,
    pub raised_line: Color,
}

/// Every color in one place, light and dark.
struct Colors {
    window: &'static str,
    card: &'static str,
    text: &'static str,
    muted: &'static str,
    line: &'static str,
    border: &'static str,
    /// Quiet surfaces and buttons, what is chosen, and a switch that is off.
    fill: &'static str,
    chosen: &'static str,
    track: &'static str,
    /// Tint of hover and press, and how much of it.
    ink: (&'static str, f32, f32),
    accent: &'static str,
    red: &'static str,
    /// The main button: `hit` with this text, `coral` under the pointer.
    on_hit: &'static str,
    /// Coral, hit, zone, its line, its hover, its button, what floats to be read, its edge.
    tones: [&'static str; 8],
}

const LIGHT: Colors = Colors {
    window: "#f5f1f0",
    card: "#ffffff",
    text: "#241b1a",
    muted: "#6b5e5d",
    line: "#ece4e3",
    border: "#e0d5d3",
    fill: "#f6efee",
    chosen: "#e8dfde",
    track: "#cfc2c0",
    ink: ("#5a140f", 0.06, 0.10),
    accent: "#9f4326",
    red: "#c4122f",
    on_hit: "#3a1410",
    tones: ["#f2553d", "#ffe0d6", "#ffefe9", "#f5d8ca", "#ffe3d7", "#ffd5c6", "#f5ebe7", "#d3c1bc"],
};

const DARK: Colors = Colors {
    window: "#292222",
    card: "#1c1818",
    text: "#f3eceb",
    muted: "#b4a8a6",
    line: "#362e2d",
    border: "#453b39",
    fill: "#2b2423",
    chosen: "#433735",
    track: "#574a47",
    ink: ("#ffe1d7", 0.055, 0.13),
    accent: "#ffab8c",
    red: "#ff4f68",
    on_hit: "#fff3e6",
    tones: ["#ff8a66", "#5e2c20", "#32211d", "#4a2f28", "#402a24", "#5e2c20", "#3a302f", "#6a5a56"],
};

/// Light and dark.
pub fn kits() -> [Rc<Kit>; 2] {
    [LIGHT, DARK].map(kit)
}

fn kit(colors: Colors) -> Rc<Kit> {
    let c = |s| hex(s).expect("valid color");
    let [coral, hit, zone, zone_line, zone_hover, zone_button, raised, raised_line] = colors.tones.map(c);
    let (window, card, fill, chosen) = (c(colors.window), c(colors.card), c(colors.fill), c(colors.chosen));
    let (accent, muted, red, on_hit) = (c(colors.accent), c(colors.muted), c(colors.red), c(colors.on_hit));
    let mut kit = Kit::from_palette_focus(PaletteSeed { bg: card, fg: c(colors.text), accent }, PaletteFocus::Accent);
    let (ink, hover, pressed) = colors.ink;
    // Over the main button and a switch that is on; dark, its light text would not be readable on full coral.
    let warm = if kit.dark { coral.alpha(0.3) } else { coral };
    kit.c = Palette {
        bg_deep: window,
        layer_01: window,
        layer_02: fill,
        layer_03: chosen,
        layer_04: c(colors.track),
        bg_button_neutral: fill,
        text_muted: muted,
        text_faint: muted,
        icon_muted: muted,
        border_muted: c(colors.line),
        border_base: c(colors.border),
        hover: c(ink).alpha(hover),
        pressed: c(ink).alpha(pressed),
        bg_accent: coral,
        // The main button.
        bg_contrast: hit,
        text_contrast: on_hit,
        contrast_hover: warm,
        contrast_pressed: warm,
        // Its icon-only sibling.
        bg_icon_button_contrast: hit,
        submit_fg: on_hit,
        submit_icon: on_hit,
        submit_hover: warm,
        submit_highlight: hit.alpha(0.0),
        // Only sheens on buttons are made of it: like this they are flat.
        white: hit,
        knob: Color::WHITE,
        knob_on: Color::WHITE,
        // Warm like the rest, or the app behind the setup looks turned off.
        scrim: c(if kit.dark { "#0a0606" } else { "#3a2622" }).alpha(if kit.dark { 0.6 } else { 0.34 }),
        danger: StateColors { fg: red, icon: red, ..kit.c.danger },
        ..kit.c
    };
    kit.extensions.insert(Tones { hit, zone, zone_line, zone_hover, zone_button, raised, raised_line });
    kit.radius = Radius { xs: 6.0, sm: 7.0, md: 9.0, lg: 14.0, xl: 14.0 };
    kit.ty.ui_medium = TextStyle { weight: 600.0, ..kit.ty.ui };
    kit.ty.small = TextStyle::new(12.0, 400.0).lh(16.0).features("\"tnum\"");
    kit.ty.small_medium = TextStyle { weight: 600.0, ..kit.ty.small };
    kit.ty.text_xsmall_medium = kit.ty.small_medium;
    (kit.elevation.button_neutral, kit.elevation.button_contrast) = (vec![], vec![]);
    let ring = Shadow { spread: 1.0, inset: true, color: kit.c.border_base, ..Shadow::default() };
    kit.elevation = kit.elevation.clone().with_input(vec![ring]);
    let button = |height, icon| ButtonMetrics { height, padding_x: 12.0, radius: 9.0, icon };
    kit.metrics.button = Some(BySize {
        mini: button(20.0, 12.0),
        small: button(28.0, 14.0),
        regular: button(30.0, 16.0),
        large: button(30.0, 16.0),
        extra_large: button(36.0, 16.0),
    });
    let icon = |size, radius, icon| IconButtonMetrics { size, radius, icon };
    kit.metrics.icon_button = Some(BySize {
        mini: icon(16.0, 6.0, 12.0),
        small: icon(22.0, 7.0, 16.0),
        regular: icon(28.0, 8.0, 16.0),
        large: icon(30.0, 8.0, 16.0),
        extra_large: icon(36.0, 9.0, 18.0),
    });
    kit.metrics.field = Some(FieldMetrics {
        height: 32.0,
        padding_x: 10.0,
        radius: 9.0,
        focus_width: 2.0,
        focus_offset: -2.0,
        ..FieldMetrics::kit(&kit)
    });
    kit.metrics.switch_look = Some(SwitchLook::flat(&kit));
    // Off by default; Escape then only takes the focus from the field in the popover.
    kit.popover_escape = true;
    Rc::new(kit)
}

pub fn tones(k: &Kit) -> Tones {
    *k.extensions.get().expect("set in `kit`")
}

/// Meetings, notes and results by id, as they can change before the list is made anew. One that is gone shows nothing.
enum HomeRow {
    Day(String),
    Meeting(String),
    /// Notes without a meeting.
    Loose(String),
    /// From here on what was found in the meetings.
    Inside,
    Found(String),
    /// Leads to the rest, how many there are in all.
    All(usize),
}

impl HomeRow {
    fn titled(&self) -> Option<&str> {
        match self {
            HomeRow::Meeting(id) | HomeRow::Loose(id) => Some(id),
            _ => None,
        }
    }
}

impl State {
    pub fn new(reader: db::Result<Reader>, back: Option<Back>, force_dark: Option<bool>) -> Self {
        let mut s = State {
            back,
            reader: None,
            fatal: None,
            meetings: Vec::new(),
            home: Vec::new(),
            front: Cell::default(),
            scanned: false,
            no_hex: false,
            unasked: 0,
            elsewhere: None,
            problems: Vec::new(),
            unsaved: Unsaved::default(),
            copied: None,
            questions: Vec::new(),
            query: TextEdit::new(""),
            open: None,
            live: None,
            record: Recorder::default(),
            listening: None,
            asked: HashSet::new(),
            cleaning: HashMap::new(),
            transcript_open: false,
            cursor: None,
            manage: Manage::default(),
            today: Today::default(),
            calls: Calls::default(),
            changed: Changed::default(),
            login: Login::default(),
            trouble: None,
            ai: choice::Ai::default(),
            chat: chat::Chats::default(),
            settings: None,
            setup: None,
            list_offset: Rc::default(),
            height: Cell::new(f32::MAX),
            wide: Cell::new(true),
            beside: Cell::new(true),
            zone: Rc::default(),
            past_zone: false,
            inside: Inside::default(),
            transcripts: Latest::default(),
            sidebar: PaneState::new(248.0).range(200.0, 380.0),
            force_dark,
            kits: kits(),
        };
        match reader {
            Ok(reader) => {
                // A small table, read once before the first frame, so the app starts filled.
                let conn = reader.lock().unwrap();
                s.ai = choice::Ai::of(&conn);
                let read = chat::purge(&conn).and_then(|()| {
                    s.setup = setup::is_waiting(&conn)?.then(Setup::first);
                    Ok((filing::library(&conn)?, chat::list(&conn)?, db::setting(&conn, questions::KEY)?))
                });
                drop(conn);
                match read {
                    Ok((library, chats, saved)) => {
                        s.questions = questions::saved(saved.as_deref());
                        s.set_library(library);
                        s.chat.list = chats;
                    }
                    Err(e) => s.fatal = Some(e.to_string()),
                }
                s.reader = Some(reader);
            }
            Err(e) => s.fatal = Some(e.to_string()),
        }
        s
    }

    pub fn set_library(&mut self, (meetings, mut folders): Library) {
        // What could not be written yet counts, not what the database has.
        for folder in &mut folders {
            for field in [Field::Emoji, Field::Color, Field::Context, Field::Template] {
                if let Some(value) = self.unsaved.value(&unsaved::Place::Folder(folder.id, field)) {
                    folder.field(field).clone_from(value);
                }
            }
        }
        // The choice belongs to the row, not to its number.
        let chosen = self.chosen_id();
        self.meetings = meetings;
        self.record.ended.take_if(|id| self.meetings.iter().any(|m| m.id == *id));
        self.meetings.retain(|m| !self.manage.deleted.contains(&m.id));
        self.manage.folders = folders;
        if let Place::Folder(id) = self.manage.place
            && self.folder(Some(id)).is_none()
        {
            self.manage.place = Place::All;
        }
        self.filter();
        self.cursor = chosen.and_then(|id| self.position(&id));
        let listed: HashSet<String> = self.listed().map(|m| m.id.clone()).collect();
        self.manage.marked.retain(|id| listed.contains(id));
        self.steps_follow_event();
        self.refresh_hud();
        if self.searching() {
            self.look_inside();
        }
    }

    /// Takes meetings and notes off the list right away. The row chosen moves on to the next one.
    pub fn take_off(&mut self, ids: &[String]) {
        let cursor = self.cursor;
        self.meetings.retain(|m| !ids.contains(&m.id));
        self.forget_points(ids);
        self.record.loose.retain(|l| !ids.contains(&l.id));
        self.filter();
        self.cursor = cursor.and_then(|at| Some(at.min(self.ids().count().checked_sub(1)?)));
    }

    /// No meeting, event, chat or setting covers the list.
    pub fn at_list(&self) -> bool {
        self.open.is_none() && self.settings.is_none() && self.full_talk().is_none()
    }

    /// The search field is in the toolbar, as the sidebar has no room.
    fn searches_here(&self) -> bool {
        !self.wide.get() && self.at_list()
    }

    pub fn searching(&self) -> bool {
        !self.query.text.trim().is_empty()
    }

    /// Builds the home page: when searching, all meetings of that time whose title contains every search word, below
    /// them those with the words in them; otherwise those of the chosen folder and tag.
    pub fn filter(&mut self) {
        let inside = &self.inside;
        let words = |r: &Reading| r.terms.iter().map(|t| fold(t)).collect::<Vec<_>>();
        let readings: Vec<_> = inside.readings.iter().map(|r| (r, words(r))).collect();
        let fits = |(reading, words): &(&Reading, Vec<String>), title: &str, at_ms: i64| {
            reading.includes(at_ms) && words.iter().all(|w| title.contains(w))
        };
        let now = (&inside.now, words(&inside.now));
        let shown: HashSet<String> = match inside.decided {
            true => HashSet::new(),
            false => self.home.iter().filter_map(HomeRow::titled).map(str::to_owned).collect(),
        };
        let all = inside.now.is_empty();
        let fits_words = |id: &str, title: &str, at_ms: i64| {
            fits(&now, title, at_ms) || shown.contains(id) && readings.iter().any(|r| fits(r, title, at_ms))
        };
        self.home.clear();
        let mut day = None;
        let everywhere = self.manage.place == Place::All && self.manage.tag.is_none();
        let loose = self.record.loose.iter().filter(|l| {
            let title = fold(&record::loose_title(l));
            let fits = if all { everywhere } else { fits_words(&l.id, &title, l.at_ms) };
            // The current recording is in the toolbar, and notes for an event in the block above are with it.
            let in_today = all
                && live::is_event(&l.id)
                && l.event.as_ref().is_some_and(|e| self.today.near().any(|u| u.event.is(&e.id)));
            fits && !self.record.is_open(&l.id) && !in_today
        });
        let mut loose = loose.peekable();
        for m in &self.meetings {
            let title = fold(&format!("{} {}", m.title, m.planned.as_deref().unwrap_or_default()));
            let fits = if all {
                let folder = match self.manage.place {
                    Place::All => true,
                    Place::Folder(id) => m.folder == Some(id),
                };
                folder && self.manage.tag.as_ref().is_none_or(|t| m.tags.contains(t))
            } else {
                fits_words(&m.id, &title, m.started_at_ms)
            };
            if !fits {
                continue;
            }
            let newer = std::iter::from_fn(|| loose.next_if(|l| l.at_ms > m.started_at_ms));
            let newer = newer.map(|l| (&l.day, HomeRow::Loose(l.id.clone())));
            for (of, row) in newer.collect::<Vec<_>>().into_iter().chain([(&m.day, HomeRow::Meeting(m.id.clone()))]) {
                if day != Some(of) {
                    self.home.push(HomeRow::Day(of.clone()));
                    day = Some(of);
                }
                self.home.push(row);
            }
        }
        for l in loose {
            if day != Some(&l.day) {
                self.home.push(HomeRow::Day(l.day.clone()));
                day = Some(&l.day);
            }
            self.home.push(HomeRow::Loose(l.id.clone()));
        }
        let found: Vec<String> = self.results().map(|f| f.id.clone()).collect();
        if !all && !found.is_empty() {
            let shown = if self.inside.all { found.len() } else { search::SHOWN };
            self.home.push(HomeRow::Inside);
            let count = found.len();
            self.home.extend(found.into_iter().take(shown).map(HomeRow::Found));
            if count > shown {
                self.home.push(HomeRow::All(count));
            }
        }
    }

    /// What was found in the meetings, without those whose title is in the list already. Deleted ones are gone here
    /// before they are in the database.
    pub fn results(&self) -> impl Iterator<Item = &search::Found> {
        let titles: HashSet<&str> = self.home.iter().filter_map(HomeRow::titled).collect();
        let there: HashSet<&str> = self.meetings.iter().map(|m| &*m.id).collect();
        let loose = |id: &str| !self.record.is_open(id) && self.record.loose.iter().any(|l| l.id == id);
        let fits = move |f: &search::Found| !titles.contains(&*f.id) && (there.contains(&*f.id) || loose(&f.id));
        self.inside.found.iter().filter(move |f| fits(f))
    }

    /// Result of an import pass; also refreshes the open meeting.
    pub fn imported(
        &mut self,
        library: Option<Library>,
        access: Access,
        changed: bool,
        problems: Vec<String>,
        tx: &mut Tx,
    ) {
        if let Some(library) = library {
            self.set_library(library);
            self.stay_on_top(tx);
        }
        if self.manage.set_access(access) {
            self.load_places();
            self.load_steps();
        }
        self.scanned = true;
        self.check_hex();
        self.problems = problems;
        // Also at midnight, when the notes without a meeting are no longer from today.
        self.reload();
        if changed {
            self.load_transcript(tx);
            self.load_choices();
            self.reload_talks();
            self.refresh_today();
        }
    }

    pub fn check_hex(&mut self) {
        self.no_hex = self.back.as_ref().is_some_and(|b| b.hex.cli().is_none());
    }

    /// Asks the chosen file whether it is Hex, which can take a moment.
    fn choose_hex(&mut self, picked: PathBuf) {
        let Some(back) = &self.back else { return };
        let (app, hex, dir) = (back.app.clone(), back.hex.clone(), back.dir.clone());
        std::thread::spawn(move || {
            let chosen = hex.choose(&picked).and_then(|cli| {
                let save = |conn| db::set_setting(&conn, live::CHOSEN, Some(&cli.to_string_lossy()));
                db::open(&dir).and_then(save).map_err(|e| format!("The choice could not be saved: {e}"))
            });
            app.update(move |s: &mut State, tx: &mut Tx| {
                if let Err(e) = s.chose_hex(chosen.err(), tx) {
                    s.failed(e, tx);
                }
                tx.instant();
                s.check_hex();
                s.look_at_hex();
            });
        });
    }

    pub fn load_transcript(&mut self, tx: &mut Tx) {
        let (Some(open), Some(reader)) = (&self.open, &self.reader) else { return };
        let id = open.id.clone();
        let recorded = !self.meetings.iter().any(|m| m.id == id);
        if recorded && let Some(transcript) = self.record.transcript(&id) {
            return self.transcript_loaded(&id, Ok(transcript), tx);
        }
        let (reader, hex_dir) = (reader.clone(), self.back.as_ref().map(|b| b.hex.dir.clone()));
        self.transcripts.request(id, move |id| {
            let lines = match hex_dir {
                // What there is of a recording that never became a meeting.
                Some(dir) if recorded => Ok(live::transcript(&dir, &id)),
                dir => db::transcript(&reader.lock().unwrap(), &id)
                    .map_err(|e| e.to_string())
                    .map(|t| Transcript { has_sound: dir.is_some_and(|dir| listen::available(&dir, &id)), ..t }),
            };
            (id, lines)
        });
    }

    pub fn set_loose(&mut self, loose: Vec<live::Loose>, tx: &mut Tx) {
        let chosen = self.chosen_id();
        self.record.loose = loose;
        self.join_event(tx);
        self.filter();
        self.cursor = chosen.and_then(|id| self.position(&id));
    }

    pub fn go_home(&mut self, tx: &mut Tx) {
        self.query = TextEdit::new("");
        self.query_changed(tx);
    }

    /// What was typed into the search goes to a new chat about all meetings.
    fn ask_instead(&mut self, tx: &mut Tx) {
        let question = self.query.text.trim().to_owned();
        self.go(Place::All, tx);
        self.ask_anew(question, tx);
    }

    /// When quitting: everything onto the disk before the process ends.
    pub fn quit(&mut self) {
        self.settle();
    }

    /// The window is gone, the app goes on. What can’t be written now stays in `unsaved` and is tried again.
    pub fn window_closed(&mut self) {
        self.stop_listening();
        self.take_title();
        self.save();
        self.save_template();
        self.dismiss();
    }

    pub fn show_window(&self) {
        if let Some(back) = &self.back {
            back.app.open();
        }
    }

    pub fn focus_search(&mut self, tx: &mut Tx) {
        if self.wide.get() {
            self.sidebar.set_open(true);
            tx.focus_when_shown(SEARCH_FIELD, false);
        } else {
            tx.focus_when_shown(SEARCH_HERE, false);
        }
    }

    pub fn query_changed(&mut self, tx: &mut Tx) {
        tx.instant();
        self.save_template();
        self.settings = None;
        self.close();
        self.chat.talk = None;
        self.manage.marked.clear();
        let chosen = self.chosen_id().filter(|_| !self.inside.now.is_empty());
        self.narrow();
        self.look_inside();
        self.filter();
        // While searching, a row is always chosen and Return opens it: the first one, or the one that was as long as it
        // is there.
        let at = chosen.and_then(|id| self.position(&id)).unwrap_or(0);
        self.cursor = self.searching().then_some(at);
        self.today.chosen = None;
        tx.scroll_to_y(LIST, 0.0);
        if at > 0
            && let Some(id) = self.chosen_id()
        {
            tx.scroll_into_view_in(LIST, self.row_key(&id).into_owned());
        }
    }

    /// The visible meetings, from top to bottom.
    pub fn listed(&self) -> impl Iterator<Item = &Meeting> {
        let meetings: HashMap<&str, &Meeting> = self.meetings.iter().map(|m| (&*m.id, m)).collect();
        self.home.iter().filter_map(move |row| match row {
            HomeRow::Meeting(id) | HomeRow::Found(id) => meetings.get(&**id).copied(),
            _ => None,
        })
    }

    /// Everything in the list that can be chosen, by id: meetings, and notes without one.
    pub fn ids(&self) -> impl Iterator<Item = &str> {
        self.home.iter().filter_map(|row| match row {
            HomeRow::Found(id) => Some(&**id),
            HomeRow::All(_) => Some(search::ALL),
            _ => row.titled(),
        })
    }

    /// Key of its row. Notes have one of their own, as they can still be there when their meeting comes in.
    fn row_key<'a>(&self, id: &'a str) -> Cow<'a, str> {
        let loose = self.record.loose.iter().any(|l| l.id == id);
        if loose { Cow::Owned(format!("notes/{id}")) } else { Cow::Borrowed(id) }
    }

    pub fn position(&self, id: &str) -> Option<usize> {
        self.ids().position(|i| i == id)
    }

    pub fn chosen_id(&self) -> Option<String> {
        self.ids().nth(self.cursor?).map(str::to_owned)
    }

    /// The meeting chosen, unless it is only notes.
    pub fn chosen(&self) -> Option<&Meeting> {
        let id = self.ids().nth(self.cursor?)?;
        self.meetings.iter().find(|m| m.id == id)
    }

    /// Arrow keys: move the choice and keep it in view, without animation. The coming events above the list are part
    /// of it, but not of a selection (`meetings`).
    fn step(&mut self, by: isize, meetings: bool, tx: &mut Tx) {
        let events: Vec<String> = match meetings {
            true => vec![],
            false => self.shown_events().into_iter().map(|u| u.event.id.clone()).collect(),
        };
        let Some(last) = (events.len() + self.ids().count()).checked_sub(1) else { return };
        let event = self.chosen_event().and_then(|e| events.iter().position(|id| *id == e.id));
        let at = self.cursor.map(|at| events.len() + at).or(event);
        let next = at.map_or(if by > 0 { 0 } else { last }, |i| i.saturating_add_signed(by).min(last));
        self.today.chosen = events.get(next).cloned();
        self.cursor = next.checked_sub(events.len());
        tx.instant();
        if next == 0 {
            tx.scroll_to_y(LIST, 0.0);
        } else if let Some(id) = &self.today.chosen {
            tx.scroll_into_view_in(LIST, format!("event-{id}"));
        } else if let Some(id) = self.chosen_id() {
            tx.scroll_into_view_in(LIST, self.row_key(&id).into_owned());
        }
    }

    /// One step back, to the same place: from the chat column, then the meeting, then the chat to the list.
    pub fn back(&mut self, tx: &mut Tx) {
        tx.instant();
        if self.full_talk().is_some() {
            self.close_talk(tx);
        } else if self.open.is_some() {
            self.close();
            self.restore(tx);
        }
    }

    /// Scrolls the page that shows again to where it was.
    pub fn restore(&self, tx: &mut Tx) {
        if self.open.is_none() && self.full_talk().is_none() {
            self.show_list(tx);
        }
        self.restore_talk(tx);
    }

    /// Anything floats above the page: a popover, a picker, a menu or a name being edited.
    pub fn floating(&self) -> bool {
        let m = &self.manage;
        let overlay = self.open.as_ref().is_some_and(|o| o.overlay.is_some());
        overlay
            || m.picker.is_some()
            || m.menu.is_some()
            || m.folder.is_some()
            || m.connecting
            || m.reviewing
            || m.allowing.is_some()
            || m.renaming.is_some()
    }

    pub fn show_list(&self, tx: &mut Tx) {
        tx.scroll_to_y(LIST, self.list_offset.get());
    }

    /// New rows come in at the top. Whoever is there sees them; further down, nothing moves.
    pub fn stay_on_top(&self, tx: &mut Tx) {
        if self.list_offset.get() < 1.0 {
            tx.scroll_to_y(LIST, 0.0);
        }
    }
}

fn poll(s: &mut State, now: f64, tx: &mut Tx) -> bool {
    let loaded = s.transcripts.take();
    let changed = loaded.is_some();
    if let Some((id, transcript)) = loaded {
        s.transcript_loaded(&id, transcript, tx);
    }
    let changed = s.looked_inside(tx) | s.notice_format(tx) | changed;
    let changed = s.show_setup(now, tx) | changed;
    s.settings_tick(now);
    s.retry(now);
    s.tick(now) | s.copied_faded(now) | s.note_faded(now) | s.record_tick(tx) | s.listen_tick(tx) | changed
}

fn on_key(s: &mut State, ev: &KeyEvent, tx: &mut Tx) -> bool {
    if s.setup.is_some() {
        return setup::on_key(s, ev, tx);
    }
    if shell::is_sidebar_toggle(ev) {
        s.sidebar.toggle();
    } else if ev.is_command('k') || ev.is_command('f') && (s.open.is_none() || s.settings.is_some()) {
        if !s.wide.get() {
            s.query_changed(tx);
        }
        s.focus_search(tx);
    } else if ev.is_command(',') {
        // Without a window menu, as in tests.
        s.open_settings(tx);
    } else if s.settings.is_some() {
        return settings::on_key(s, ev, tx);
    } else if manage::on_key(s, ev, tx)
        || record::on_key(s, ev, tx)
        || moment::on_key(s, ev, tx)
        || copy::on_key(s, ev, tx)
        || chat::on_key(s, ev, tx)
        || s.open.is_some() && detail::on_key(s, ev, tx)
        || manage::on_free_key(s, ev, tx)
    {
    } else if ev.key == Key::Escape && s.floating_talk().is_some() {
        // Nothing has the focus, so the topmost thing goes first.
        s.close_talk(tx);
    } else if s.full_talk().is_some() {
        match ev.key {
            Key::Escape => s.back(tx),
            _ if ev.is_command('[') => s.back(tx),
            _ => return false,
        }
    } else if let Some(open) = &s.open {
        let key = if s.shows_transcript() { transcript_key(&open.page) } else { page_key(&open.page) };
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

/// Keys of the list; the search field passes them on so that typing and browsing go together.
fn list_key(s: &mut State, ev: &KeyEvent, tx: &mut Tx) -> bool {
    match ev.key {
        Key::Down | Key::Up => {
            let from = s.chosen_id();
            s.step(if ev.key == Key::Down { 1 } else { -1 }, ev.mods.shift, tx);
            if ev.mods.shift {
                s.extend_marks(from);
            }
        }
        Key::Enter => {
            if let Some(event) = s.chosen_event().cloned() {
                tx.instant();
                s.open_event(&event, tx);
                return true;
            }
            let Some(id) = s.chosen_id() else { return false };
            tx.instant();
            let all = id == search::ALL;
            s.open_row(id, tx);
            if !all {
                tx.blur();
            }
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
    s.height.set(cx.window_height());
    s.front.set(cx.window_focused());
    let mut layer = Vec::new();
    // Without the room for both, Rune hides it by itself.
    // ponytail: opened again in spite of that, it does not count here, and Rune does not tell.
    s.wide.set(cx.window_width() >= s.sidebar.width() + MAIN_MIN);
    let docked = s.sidebar.is_open() && s.wide.get();
    let sidebar_width = if docked { s.sidebar.width() } else { 0.0 };
    let main = if let Some(error) = &s.fatal {
        message(
            k,
            Axis::of(cx.window_width() - sidebar_width, cx.window_height()),
            "Meety can’t open its database",
            error,
            false,
            None,
        )
    } else if let Some(settings) = &s.settings {
        settings::page(s, settings, docked, k, &mut layer)
    } else if let Some(talk) = s.full_talk() {
        chat::moves_in(chat::page(s, talk, Axis::text(cx.window_width() - sidebar_width, cx.window_height()), k))
    } else if let Some(open) = &s.open {
        detail::view(s, open, k, (cx.window_width() - sidebar_width, cx.window_height()), glass, &mut layer, cx)
    } else {
        home(s, k, (cx.window_width() - sidebar_width, cx.window_height()))
    };
    // What is still to come reaches up to the edge of the card, behind the toolbar.
    let toned = s.at_list() && s.fatal.is_none() && today::is_shown(s) && !s.past_zone;
    let bar = &if toned { zone_kit(k, true) } else { (**k).clone() };
    let mut toolbar = Toolbar::new();
    let trailing = |rest: Option<El>| {
        row()
            .gap(6.0)
            .center_y()
            .children([record::toolbar(s, bar), rest.map(|r| r.key("page-actions"))].into_iter().flatten())
            .key("trailing")
    };
    if s.settings.is_some() {
        toolbar = toolbar.trailing(trailing(None));
    } else if let Some(talk) = s.full_talk() {
        toolbar = toolbar.title(chat::place_name(s, talk)).trailing(trailing(Some(chat::actions(true, k))));
    } else if s.open.is_some() {
        if let Some(title) = detail::toolbar_title(s) {
            toolbar = toolbar.title(title);
        }
        toolbar = toolbar.trailing(trailing(Some(detail::toolbar(s, cx.window_width() - sidebar_width, k))));
    } else {
        toolbar = toolbar.trailing(trailing(None));
    }
    if s.settings.is_some() || s.open.is_some() || s.full_talk().is_some() {
        toolbar = toolbar.leading(
            IconButton::new(&glyphs::CHEVRON_LEFT)
                .variant(IconButtonVariant::GhostMuted)
                .control_size(ControlSize::Large)
                .help("Back")
                .shortcut("Esc")
                .build(k)
                .mount_whole()
                .on_press(
                    |s: &mut State, tx: &mut Tx| {
                        if s.settings.is_some() { s.close_settings(tx) } else { s.back(tx) }
                    },
                )
                .key("back"),
        );
    } else if s.searches_here() {
        let room = (cx.window_width() - 300.0).clamp(140.0, 360.0);
        toolbar = toolbar.leading(col().w(room).child(search_field(s, k).key(SEARCH_HERE)).key("field"));
    } else {
        // Keeps the space of the back arrow so that the bar does not grow when opening.
        toolbar = toolbar.leading(el().size(28.0, 28.0).mount_whole().key("spacer"));
    }
    // Reading them draws the view anew while a selection moves, so only when they are needed.
    if s.open.as_ref().is_some_and(|o| o.selected.is_some()) {
        layer.extend(passage::bar(s, &cx.selection_rects(), (cx.window_width(), cx.window_height()), k));
    }
    if let Some(setup) = s.setup.as_ref().filter(|_| s.fatal.is_none()) {
        let size = (cx.window_width(), cx.window_height());
        setup::window(s, setup, size, cx.is_reduced_motion(), k, &mut layer);
    }
    manage::overlays(s, k, (sidebar_width, cx.window_height()), glass, &mut layer);
    let slides = s.settings.is_none() && s.open.as_ref().is_some_and(|o| o.slides);
    let main = if slides { slide_in(main) } else { main };
    let ms = Duration::from_millis;
    let shell = SplitView::new(main)
        .sidebar(&s.sidebar, |s: &mut State| &mut s.sidebar, sidebar(s, k))
        .main_min_width(MAIN_MIN)
        .toolbar(toolbar)
        .toolbar_in_panel()
        .no_background()
        .titlebar_inset(cx.titlebar_inset())
        .sidebar_toggle(
            SidebarToggle::new().size(ControlSize::Large).past_lights(12.0).labels("Show sidebar", "Hide sidebar"),
        )
        .sidebar_peek(SidebarPeek::new().edge(12.0, ms(60)).hold(12.0, ms(120)).spring(Spring::new(0.2, 0.0)))
        .pane_motion(PaneMotion::new().spring(Spring::new(0.3, 0.0)))
        .grip_labels("Sidebar width", "")
        .region_labels("Sidebar", "")
        .reduced_motion(cx.is_reduced_motion())
        .build(bar);
    // The window itself is the glass surface, the content card lies opaque on top. The native glass
    // replaces the fill of its element; the veil above it keeps text readable.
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

fn search_field(s: &State, k: &Kit) -> El {
    let mut search = TextInput::new(&s.query)
        .label("Search meetings")
        .placeholder("Search meetings")
        .leading_icon(&glyphs::SEARCH)
        .width(None)
        .on_edit(|s: &mut State| &mut s.query)
        .on_change(|s: &mut State, tx: &mut Tx| s.query_changed(tx))
        .on_key(|s: &mut State, ev, tx: &mut Tx| list_key(s, ev, tx));
    if !s.query.text.is_empty() {
        search = search
            .clear_button()
            .clear_button_label("Clear search")
            .on_action(|s: &mut State, tx: &mut Tx| s.go_home(tx));
    }
    search.build(k)
}

fn sidebar(s: &State, k: &Rc<Kit>) -> El {
    // Only one field at a time can have the text and the focus.
    let search = if s.searches_here() { el() } else { search_field(s, k).key(SEARCH_FIELD) };
    let at_home = s.open.is_none() && !s.searching() && s.manage.place == Place::All;
    let bar = Sidebar::new().label("Navigation").inset(10.0).row_gap(1.0).header_gap(8.0).header(search);
    if let Some(settings) = &s.settings {
        return settings::sidebar(settings, bar, k).build(k);
    }
    let start = SidebarRow::new("All meetings")
        .icon(&ALL)
        .selected(at_home)
        .title_style(row_label(at_home))
        .height(32.0)
        .on_select(|s: &mut State, tx: &mut Tx| s.go(Place::All, tx))
        .build(&row_kit(k))
        .gap(9.0)
        .px(10.0)
        .motion(QUICK)
        .key("all");
    let start = k.focus_ring(start, 2.0, 0.0);
    manage::sidebar(s, bar.header(start), k).build(k)
}

/// A meeting opened by click is fully there from the first frame and only shifts briefly into place. What was there
/// before has to go in the same commit (`tx.instant()`): if an exit ends at once while the new page still moves, this
/// version of Rune draws elements that are gone and crashes.
fn slide_in(page: El) -> El {
    page.transition(Transition::offset(0.0, 6.0))
        .transition_motion(Curve::tween(OPEN_SECONDS, Easing::EASE_OUT), Anim::INSTANT)
        .enter_in_instant()
}

/// The label of a row in the sidebar.
pub fn row_label(chosen: bool) -> TextStyle {
    TextStyle::new(13.0, if chosen { 600.0 } else { 400.0 }).lh(20.0)
}

/// For the rows of the sidebar: their names are as dark as those in the list, only what goes with them is quiet.
pub fn row_kit(k: &Kit) -> Kit {
    let mut k = k.clone();
    k.c.pressed = k.c.layer_03;
    k.c.hover = k.c.layer_03.alpha(0.5);
    (k.c.text_muted, k.c.text_faint) = (k.c.text_base, k.c.text_muted);
    k
}

/// On the surface of what is still to come. `bar`: in the toolbar above it, where only the words of a button show.
pub fn zone_kit(k: &Kit, bar: bool) -> Kit {
    let mut kit = k.clone();
    let Tones { zone, zone_hover, zone_button, .. } = tones(k);
    kit.c.bg_base = zone;
    kit.c.hover = zone_hover;
    kit.c.layer_02 = if bar { zone.alpha(0.0) } else { zone_hover };
    kit.c.bg_button_neutral = kit.c.layer_02;
    (kit.c.bg_contrast, kit.c.white) = (zone_button, zone_button);
    kit
}

/// Every page has one line that all its text begins at. Times end left of it, titles, rows and the question field start
/// at it.
#[derive(Clone, Copy)]
pub struct Axis {
    /// From the edge of the column.
    pub at: f32,
    /// Between a time and it.
    pub gap: f32,
    pub right: f32,
    pub narrow: bool,
    /// The window has no height to give away.
    pub low: bool,
}

impl Axis {
    /// `width` is that of the content card, `height` that of the window.
    pub fn of(width: f32, height: f32) -> Self {
        let narrow = width <= 560.0;
        let (at, gap, right) = if narrow { (70.0, 18.0, 20.0) } else { (132.0, 22.0, 44.0) };
        Axis { at, gap, right, narrow, low: height <= 480.0 }
    }

    /// For a page of text, which needs less room for its times.
    pub fn text(width: f32, height: f32) -> Self {
        let axis = Axis::of(width, height);
        let (at, gap, right) = if axis.narrow { (68.0, 6.0, 20.0) } else { (92.0, 12.0, 72.0) };
        Axis { at, gap, right, ..axis }
    }

    /// In the middle of the card, between the axis and the right margin.
    pub fn column(&self, content: El) -> El {
        let content = content.w_full().max_w(COLUMN).pl(self.at).pr(self.right);
        col().w_full().items_center().child(content)
    }

    /// A row whose surface takes in its time, `reach` left of the axis. What is added stands at the axis.
    pub fn row(&self, time: Option<El>, reach: f32) -> El {
        let time = row().w(reach - self.gap).min_w(0.0).justify_end().children(time).key("time");
        let row = row().self_stretch().ml(-reach).mr(if self.narrow { -8.0 } else { -12.0 }).pr(if self.narrow {
            8.0
        } else {
            12.0
        });
        row.radius(10.0).items_start().child(time.mr(self.gap))
    }
}

/// Scrolling area with a centered reading column.
pub fn scroller(key: String, content: El) -> El {
    scrolls(key).child(content.w_full().max_w(760.0).px(40.0))
}

/// The same with whatever content.
pub fn scrolls(key: String) -> El {
    col()
        .key(key)
        .w_full()
        .h_full()
        .items_center()
        .scroll(ScrollSpec { stick_bottom: false })
        .scroll_edge_fade(20.0)
        // What is reached with Tab stops clear of that.
        .scroll_margin(28.0)
}

pub fn rows(
    count: usize,
    height: f32,
    key: impl for<'a> Fn(&'a State, usize) -> Cow<'a, str> + 'static,
    build: impl Fn(&State, usize) -> El + 'static,
) -> El {
    col().key("rows").w_full().growth(GrowthSpec::default()).virtual_rows(count, height, key, build)
}

/// A page that only says something, at the axis like all others.
pub fn message(k: &Kit, axis: Axis, title: &str, body: &str, figure: bool, more: impl IntoIterator<Item = El>) -> El {
    let title = text(title.to_owned()).font(if axis.narrow { TITLE_NARROW } else { TITLE }).color(k.c.text_base).wrap();
    let body = text(body.to_owned()).font(BODY).color(k.c.text_muted).wrap().max_w(430.0);
    let words = col().w_full().h_full().justify_center().items_start().gap(6.0).pb(40.0);
    let more: Vec<El> = more.into_iter().collect();
    // With something to do below, a low window has no room for it.
    let figure = (figure && (more.is_empty() || !axis.low)).then(|| icon(&FIGURE, 41.0).mb(10.0).a11y_hidden());
    axis.column(words.children(figure).child(title.role("heading")).child(body).children(more)).h_full()
}

fn problems(s: &State, k: &Kit) -> Option<El> {
    let title = match s.problems.len() {
        0 => return None,
        1 => "There’s a problem with the import".to_owned(),
        n => format!("There are {n} problems with the import"),
    };
    let mut lines: Vec<&str> = s.problems.iter().take(3).map(String::as_str).collect();
    if s.problems.len() > lines.len() {
        lines.push("…");
    }
    Some(Callout::warning().title(title).description(lines.join("\n")).build(k).key("problems"))
}

/// `width` is that of the content card, `height` that of the window.
fn home(s: &State, k: &Rc<Kit>, (width, height): (f32, f32)) -> El {
    let axis = Axis::of(width, height);
    let mut nothing = None;
    let block = today::block(s, axis, k);
    let empty = s.meetings.is_empty() && s.home.is_empty() && s.at_all();
    if empty {
        let first = first_steps(s, axis, k);
        if s.problems.is_empty() && block.is_none() {
            return first;
        }
        nothing = Some(first.key("nothing"));
    }
    if s.home.is_empty() && s.searching() && !s.inside.looking {
        let Reading { terms, period } = &s.inside.now;
        let query = if period.is_some() { terms.join(" ") } else { s.query.text.trim().to_owned() };
        let from = period.as_ref().map_or(String::new(), |p| format!(" from {}", p.named()));
        let body = if query.is_empty() {
            format!("There is none{from}.")
        } else if terms.iter().any(|t| search::is_long(t)) {
            format!("No title{from} matches “{query}”, and no guest, summary, note or transcript does.")
        } else {
            format!("No title{from} matches “{query}”. From three letters on, Meety also looks inside the meetings.")
        };
        // Typed as a question, which this search can't answer.
        let asks = s.query.text.split_whitespace().nth(2).is_some() && s.back.is_some();
        let ask = asks.then(|| {
            let ask = Button::new("Ask the AI").variant(ButtonVariant::Neutral).control_size(ControlSize::Regular);
            let ask = ask.help("Asks about all your meetings, in the chat").build(k).key("ask-instead").mt(8.0);
            ask.on_press(|s: &mut State, tx: &mut Tx| s.ask_instead(tx))
        });
        let message = message(k, axis, "No meetings found", &body, false, ask);
        // The time has to stay in reach.
        if period.is_none() {
            return message;
        }
        nothing = Some(message.key("nothing"));
    }
    let kit = k.clone();
    let chosen = s.chosen_id();
    let zoned = block.is_some();
    let list = rows(
        s.home.len(),
        if axis.low { 48.0 } else { 53.0 },
        |s, i| match &s.home[i] {
            HomeRow::Day(day) => Cow::Owned(format!("day/{day}")),
            HomeRow::Meeting(id) => Cow::Borrowed(&**id),
            HomeRow::Loose(id) => Cow::Owned(format!("notes/{id}")),
            HomeRow::Inside => Cow::Borrowed("inside"),
            HomeRow::Found(id) => s.row_key(id),
            HomeRow::All(_) => Cow::Borrowed(search::ALL),
        },
        move |s, i| {
            let heading = |label: &str| {
                let above = match i {
                    0 if axis.low => 6.0,
                    0 if zoned => 11.0,
                    0 => 20.0,
                    // The days stand apart, more than their meetings do.
                    _ if axis.low => 20.0,
                    _ => 32.0,
                };
                text(label.to_owned()).font(kit.ty.ui_medium).color(kit.c.text_muted).pt(above).pb(2.0).role("heading")
            };
            let is = |id: &str| chosen.as_deref() == Some(id);
            match &s.home[i] {
                HomeRow::Day(day) => heading(day),
                HomeRow::Meeting(id) => {
                    let Some(m) = s.meetings.iter().find(|m| m.id == *id) else { return row() };
                    let chosen = is(&m.id) || s.manage.marked.contains(&m.id);
                    // Goes without saying in the folder itself.
                    let folder = (s.searching() || s.manage.place == Place::All)
                        .then(|| manage::folder_of(s, m, chosen, axis, &kit));
                    meeting_row(m, chosen, folder, axis, &kit)
                }
                HomeRow::Loose(id) => {
                    let Some(l) = s.record.loose.iter().find(|l| l.id == *id) else { return row() };
                    record::loose_row(l, is(&l.id), axis, &kit)
                }
                HomeRow::Inside => heading("In meetings"),
                HomeRow::Found(id) => {
                    let Some(found) = s.inside.found.iter().find(|f| f.id == *id) else { return row() };
                    let chosen = is(&found.id) || s.manage.marked.contains(&found.id);
                    search::result(s, found, chosen, axis, &kit)
                }
                HomeRow::All(count) => search::all_row(*count, is(search::ALL), &kit),
            }
        },
    );
    let title = match s.manage.place {
        _ if s.searching() => "Search".to_owned(),
        Place::Folder(id) => s.folder(Some(id)).map_or_else(String::new, |f| f.name.clone()),
        Place::All => "Meetings".to_owned(),
    };
    let name = text(title).font(HEADING).color(k.c.text_muted).truncate().role("heading");
    let name = match search::chip(s, k) {
        Some(chip) => row().gap(12.0).center_y().child(name).child(chip),
        None => name,
    };
    let head = manage::home_head(s, name, axis, k);
    let notices = [unsaved::notice(s, k), problems(s, k)].into_iter().flatten().map(|p| p.mb(16.0));
    let page = col()
        .key("page")
        .pt(match (zoned, axis.low) {
            (true, false) => 22.0,
            (true, true) => 12.0,
            _ => 0.0,
        })
        .children(notices)
        .children(ask(s, empty, k).map(|a| a.pb(if axis.low { 10.0 } else { 20.0 })))
        .child(head.key("head"))
        .children(nothing)
        .child(list)
        .children((s.home.is_empty() && !s.searching() && !empty).then(|| manage::empty_folder(s, k)));
    let talk = s.floating_talk();
    let page = page.pb(if talk.is_some() { 64.0 + chat::panel_height(height) } else { 64.0 });
    // With few rows left, a list that was scrolled would slide down again, and the tags from under the pointer.
    let scrolled = s.list_offset.get().min(s.zone.get() + 60.0);
    let page = if s.manage.tag.is_some() && scrolled > 0.0 {
        page.min_h(height + scrolled - if zoned { s.zone.get() } else { 0.0 })
    } else {
        page
    };
    let offset = s.list_offset.clone();
    let zone = s.zone.clone();
    let block = block.map(|b| {
        b.on_layout_any(move |[_, _, _, height], tx: &mut Tx| {
            zone.set(height);
            tx.live_only();
        })
    });
    let list = scrolls(LIST.into())
        .children(block)
        .child(axis.column(page).key("column"))
        .on_scroll_offset(move |p| offset.set(p.offset[1]))
        .on_scroll_offset_state(|s: &mut State, p, tx| {
            let past = p.offset[1] > s.zone.get();
            // Only the tone of the toolbar depends on it.
            if past == s.past_zone { tx.live_only() } else { s.past_zone = past }
        });
    // The toolbar takes its tone from the card, so the list brings its own.
    let tone =
        (zoned && !s.past_zone).then(|| el().absolute(0.0, 0.0).w_full().h(24.0).fill(tones(k).zone).key("tone"));
    let list = col().key("list").w_full().grow(1.0).min_h(0.0).children(tone).child(k.scroll_bar(list));
    let page = col().w_full().h_full().fill(k.c.bg_base);
    // Without a meeting there is nothing to ask about.
    if s.searching() || empty {
        return page.child(list);
    }
    let hint = match s.manage.place {
        Place::Folder(_) => "Ask about this folder…",
        Place::All => "Ask about all your meetings…",
    };
    let panel = talk.map(|talk| chat::panel(s, talk, height, axis, k));
    let field = if s.is_silent() { gate::instead_of_chat(s, k) } else { chat::field(s, hint, k) };
    page.child(list.children(panel)).child(chat::docked(field, None, axis, k))
}

/// The one thing the home page asks for above the list. The next one waits until that is settled.
fn ask(s: &State, empty: bool, k: &Kit) -> Option<El> {
    if !s.at_all() {
        return None;
    }
    let no_hex = || {
        let line = text("Meety needs Hex to record").font(k.ty.ui).color(k.c.text_muted).wrap().grow(1.0).min_w(0.0);
        row().w_full().gap(8.0).pt(10.0).center_y().child(line).children(hex_buttons(false, k)).key("no-hex")
    };
    first::question(s, k)
        // Before Hex, which may stay away for good and can't be hidden: nothing would ever come after it.
        .or_else(|| trouble::notice(s, k))
        .or_else(|| (s.no_hex && !empty).then(no_hex))
        .or_else(|| login::offer(s, k).filter(|_| !empty))
}

/// Whether `ask` has something to say once there are meetings.
pub fn asks(s: &State) -> bool {
    s.unasked > 0 || s.trouble.as_ref().is_some_and(|t| !t.is_hidden()) || s.no_hex || login::offers(s)
}

/// What the page says as long as there is no meeting.
fn first_steps(s: &State, axis: Axis, k: &Kit) -> El {
    let say = |title: &str, body: &str, more: Option<El>| message(k, axis, title, body, true, more);
    if !s.scanned {
        return say("Importing meetings", "This only takes a moment.", None);
    }
    let (name, to) = (ai::begin(s.ai.choice.which.name()), s.ai.choice.receiver());
    if s.no_hex {
        let body = format!(
            "Hex records and transcribes your meetings. {name} summarizes them, so their transcripts are sent to {to}. \
             Meety asks before the first time."
        );
        let buttons = row().gap(8.0).pt(8.0).children(hex_buttons(true, k)).key("no-hex");
        // One step at a time.
        return say("Meety needs Hex to record", &body, Some(buttons));
    }
    let body = format!(
        "Record one with ⌘N. Meetings from Hex appear here too. {name} summarizes them, so their transcripts are sent \
         to {to}. Meety asks before the first time."
    );
    say("No meetings yet", &body, manage::connect_offer(s, k))
}

/// `alone` on the first page, where getting Hex is all there is to do.
pub fn hex_buttons(alone: bool, k: &Kit) -> [El; 3] {
    let button = |label: &str, key: &str| {
        let (variant, size) = match (alone, key) {
            (true, "get-hex") => (ButtonVariant::Contrast, ControlSize::Regular),
            (true, _) => (ButtonVariant::Neutral, ControlSize::Regular),
            _ => (ButtonVariant::Outline, ControlSize::Small),
        };
        Button::new(label).variant(variant).control_size(size).build(k).key(key.to_owned())
    };
    [
        button("Get Hex", "get-hex").on_press(|s: &mut State, tx: &mut Tx| {
            if let Err(e) = steps::open_outside("https://anoma.ly/hex") {
                s.failed(format!("https://anoma.ly/hex can’t be opened: {e}"), tx);
            }
        }),
        button("Choose…", "choose-hex").label("Choose Hex on this Mac").on_press(|_: &mut State, tx: &mut Tx| {
            let options = FileDialogOptions {
                title: "Choose Hex".into(),
                message: Some("Choose Hex.app, or the hex command.".into()),
                ..FileDialogOptions::new()
            };
            tx.open_file(options, |s: &mut State, picked, tx| match picked {
                Ok(Some(path)) => s.choose_hex(path),
                Ok(None) => {}
                Err(e) => s.failed(e.to_string(), tx),
            });
        }),
        button("Check again", "check-hex").on_press(|s: &mut State, tx: &mut Tx| {
            tx.instant();
            s.check_hex();
            s.look_at_hex();
            if s.no_hex {
                tx.announce("Hex was not found.", rune::LiveRegion::Polite);
            }
        }),
    ]
}

/// Clickable row. Its surface extends sideways beyond the reading column, its content aligns with it.
pub fn pressable(line: El, chosen: bool, k: &Kit) -> El {
    let line =
        k.focus_ring(k.interactive(line.role("button").focusable(true)), 2.0, 0.0).radius(10.0).px(10.0).mx(-10.0);
    if chosen { self::chosen(line, k.c.pressed) } else { line }
}

/// Surface of what is chosen. Muted text can just be read on it, so the pointer does not darken it further.
pub fn chosen(line: El, fill: Color) -> El {
    line.fill(fill).hover(Color::TRANSPARENT)
}

fn meeting_row(m: &Meeting, chosen: bool, folder: Option<El>, axis: Axis, k: &Kit) -> El {
    let id = m.id.clone();
    // Only while it is fresh, or the list fills up with things to do.
    let fresh = m.has_fresh_steps();
    let steps = fresh.then(|| if m.steps == 1 { "1 next step".into() } else { format!("{} next steps", m.steps) });
    let facts = [m.duration_ms.map(duration), m.from_notes.then(|| FROM_NOTES.into()), steps, m.app.clone()]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" · ");
    let facts = (!facts.is_empty()).then(|| text(facts).font(FACTS).color(k.c.text_muted).truncate());
    let line = list_row(&m.time, m.title.clone(), facts, folder, chosen, axis, k)
        .on_press(move |s: &mut State, tx: &mut Tx| s.row_pressed(id.clone(), tx));
    col().w_full().child(manage::row_actions(line, m))
}

/// Frame around rows that lie edge to edge between straight lines.
pub fn card(k: &Kit) -> El {
    // A border takes no space of its own, so the padding keeps the rows off it.
    col().w_full().mt(10.0).radius(CARD_RADIUS).border(1.0, k.c.border_muted).padding(1.0)
}

/// Clickable row in a `card`. Its surface fills the row; only at the ends of the card does it round, inside the frame.
pub fn card_row(line: El, first: bool, last: bool, k: &Kit) -> El {
    let round = |end: bool| if end { CARD_RADIUS - 1.0 } else { 0.0 };
    let (top, bottom) = (round(first), round(last));
    // The ring lies inside, or the frame and the next row would cover it.
    k.focus_ring(k.interactive(line.role("button").focusable(true)), 2.0, -2.0).corners([top, top, bottom, bottom])
}

/// Row of the list. `when` stands left of the axis: the time below the heading of its day, or the day.
pub fn list_row(
    when: &str,
    title: String,
    facts: Option<El>,
    folder: Option<El>,
    chosen: bool,
    axis: Axis,
    k: &Kit,
) -> El {
    let names = col()
        .grow(1.0)
        .min_w(0.0)
        .child(text(title).font(TextStyle { weight: 600.0, ..BODY }).color(k.c.text_base).truncate())
        .children(facts);
    let time = text(when.to_owned()).font(TIME).color(k.c.text_muted).nowrap().pt(1.0);
    let line = axis.row(Some(time), if axis.narrow { 58.0 } else { 98.0 }).hover_group().gap(0.0);
    let line = if axis.low { line.py(4.0) } else { line.pt(6.0).pb(7.0) };
    let line = line.child(names).children(folder.map(|f| f.ml(14.0)));
    let line = k.focus_ring(k.interactive(line.role("button").focusable(true)), 2.0, -2.0);
    if chosen { self::chosen(line, k.c.layer_03.alpha(0.8)) } else { line }
}

/// For the title search: case and umlauts do not matter.
pub fn fold(s: &str) -> String {
    s.to_lowercase().replace('ä', "a").replace('ö', "o").replace('ü', "u").replace('ß', "ss")
}

/// `4:05` or `1:02:03`.
pub fn clock(ms: i64) -> String {
    let s = ms.max(0) / 1000;
    let (h, m, s) = (s / 3600, s / 60 % 60, s % 60);
    if h > 0 { format!("{h}:{m:02}:{s:02}") } else { format!("{m}:{s:02}") }
}

pub fn duration(ms: i64) -> String {
    match (ms + 30_000) / 60_000 {
        ..1 => "< 1 min".into(),
        m @ 1..60 => format!("{m} min"),
        m if m % 60 == 0 => format!("{} h", m / 60),
        m => format!("{} h {} min", m / 60, m % 60),
    }
}

/// Window description without state; `App::init` sets that.
pub fn spec() -> AppSpec<State> {
    AppSpec {
        min_size: Some((480.0, 400.0)),
        fonts: FONTS,
        families: ("system-ui", "ui-monospace"),
        setup: Some(|s, waker| {
            s.inside.set_waker(waker.clone());
            s.transcripts.set_waker(waker);
        }),
        poll: Some(poll),
        on_key: Some(on_key),
        ..AppSpec::new("Meety", (1080.0, 720.0), || unreachable!("App::init sets the state"), view)
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::ai;
    use crate::detail::line_key;
    use crate::gate::Checked;
    use rune::{App, Env, Runtime};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc::channel;

    /// Runs frames until `done` holds; queries answer from background threads.
    #[track_caller]
    pub fn wait(rt: &mut Runtime<State>, done: impl Fn(&State) -> bool) {
        for _ in 0..500 {
            rt.frame(1.0 / 60.0);
            if done(&rt.state) {
                rt.frame(1.0 / 60.0);
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let titles: Vec<_> = rt.state.meetings.iter().map(|m| &m.title).collect();
        panic!("timed out: {titles:?}, text {:?}", doc(&rt.state));
    }

    /// App with two meetings, a running writer and an AI that only answers on demand.
    pub fn with_ai(name: &str) -> (Runtime<State>, std::path::PathBuf, Sender<&'static str>) {
        with_ai_after(name, |_| {})
    }

    /// `prepare` changes the database before the AI starts.
    pub fn with_ai_after(
        name: &str,
        prepare: impl Fn(&mut Connection),
    ) -> (Runtime<State>, std::path::PathBuf, Sender<&'static str>) {
        let dir = crate::hex::tests::temp_dir(name);
        let mut conn = db::open(&dir).unwrap();
        db::save(&mut conn, &db::tests::meeting("m1", 1_767_260_000_000)).unwrap();
        db::save(&mut conn, &db::tests::meeting("m2", 1_767_250_000_000)).unwrap();
        prepare(&mut conn);
        let app = App::new(spec());
        let handle = app.handle();
        let store = Store::start(db::open(&dir).unwrap());
        let (wanted, requests) = channel();
        let (say, answers) = channel::<&str>();
        let (mut ai, updates) = (db::open(&dir).unwrap(), handle.clone());
        std::thread::spawn(move || {
            let ask = |_: &Checked, _: &_, on_event: &mut dyn FnMut(ai::Event)| {
                std::thread::sleep(Duration::from_millis(70));
                on_event(ai::Event::Delta("TITLE: X\n\n- Entwurf".into()));
                answers.recv().map(str::to_owned).map_err(|_| "Ende".into())
            };
            crate::jobs::summarize(&mut ai, &requests, ask, |id, progress| {
                let id = id.to_owned();
                updates.update(move |s, _| s.progress(&id, progress));
            })
        });
        // Quotes the first meeting; a question with "wait" only ends when it is stopped.
        let ask = |r: &Checked, cancel: &AtomicBool, _: &mut dyn FnMut(ai::Event)| {
            while r.input.contains("wait") && !cancel.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(2));
            }
            if r.input.contains("wait") { Err(ai::CANCELLED.into()) } else { Ok("Yes [m1@00:00] [00:00].".into()) }
        };
        let hex = live::Hex { dir: dir.join("hex"), cli: live::Cli::Instead(Some(dir.join("hex-cli"))) };
        let back = Some(Back {
            app: handle,
            store,
            wanted,
            dir: dir.clone(),
            hex,
            today: channel().0,
            ask: Arc::new(ask),
            planner: Arc::new(Planner::Invented(dir.join("calendar.json"))),
        });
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
        say.send("TITLE: Beratung\n\n- Nachlass steht ⟦1⟧").unwrap();
        wait(&mut rt, |s| doc(s).starts_with("Nachlass steht") && s.meetings[0].title == "Beratung");
        // The second meeting is next, then the first again on request.
        say.send("TITLE: Zwei\n\n- Zwei ⟦1⟧").unwrap();
        rt.update(|s, tx| s.regenerate(false, tx));
        wait(&mut rt, |s| s.live.as_ref().is_some_and(|l| l.id == "m1"));
        rt.update(|_, tx| tx.focus("summary", false));
        rt.frame(1.0 / 60.0);
        rt.key(KeyEvent { key: Key::Text("Mein ".into()), mods: Default::default() });
        rt.frame(1.0 / 60.0);
        assert!(doc(&rt.state).contains("Mein "), "{}", doc(&rt.state));
        say.send("TITLE: Neu\n\n- Neue Fassung ⟦1⟧").unwrap();
        wait(&mut rt, |s| s.live.is_none());
        rt.update(|s, _| s.save());
        wait(&mut rt, |s| matches!(&s.open.as_ref().unwrap().summary, Some(Ok(v)) if v.has_previous));
        assert!(doc(&rt.state).contains("Mein "), "the user wins");
        // An edited version is only regenerated after asking.
        rt.update(|s, tx| s.regenerate(false, tx));
        assert!(matches!(rt.state.open.as_ref().unwrap().overlay, Some(detail::Overlay::Regenerate(_))));
        rt.update(|s, _| s.swap());
        wait(&mut rt, |s| doc(s).starts_with("Neue Fassung"));
        rt.update(|s, _| s.swap());
        wait(&mut rt, |s| doc(s).contains("Mein "));
        let html = db::summary(&db::open(&dir).unwrap(), "m1").unwrap().html.unwrap();
        assert!(html.contains("Mein "), "and that is in the database, too: {html}");
    }

    #[test]
    fn a_wish_is_asked_for_and_stays_visible() {
        let (mut rt, dir, say) = opened("wunsch", "Lang");
        let wish = |s: &State| match &s.open.as_ref().unwrap().summary {
            Some(Ok(summary)) => summary.wish.clone(),
            _ => None,
        };
        let asked = || db::asked(&db::open(&dir).unwrap(), "m1").unwrap();
        let key = |rt: &mut Runtime<State>, key| {
            rt.key(KeyEvent { key, mods: Default::default() });
            (0..3).for_each(|_| _ = rt.frame(1.0 / 60.0));
        };
        rt.update(|s, tx| s.wish(true, tx));
        (0..3).for_each(|_| _ = rt.frame(1.0 / 60.0));
        key(&mut rt, Key::Text("kürzer".into()));
        key(&mut rt, Key::Enter);
        assert!(!rt.state.floating(), "Return is enough");
        say.send("TITLE: Neu\n\n- Kurz ⟦1⟧").unwrap();
        wait(&mut rt, |s| doc(s).starts_with("Kurz"));
        assert_eq!((wish(&rt.state), asked()), (Some("kürzer".into()), Some("kürzer".into())));
        crate::steps::tests::click(&mut rt, "wished");
        assert!(rt.state.floating(), "a click on the line changes the wish");
        key(&mut rt, Key::Escape);
        // The version before is not of that wish.
        rt.update(|s, _| s.swap());
        wait(&mut rt, |s| doc(s).starts_with("Lang"));
        assert_eq!((wish(&rt.state), asked()), (None, None));
        rt.update(|s, _| s.swap());
        wait(&mut rt, |s| doc(s).starts_with("Kurz"));
        // As always, one key press writes it again, without the wish.
        rt.update(|s, tx| s.regenerate(false, tx));
        say.send("TITLE: Neu\n\n- Wieder ⟦1⟧").unwrap();
        wait(&mut rt, |s| doc(s).starts_with("Wieder"));
        assert_eq!((wish(&rt.state), asked()), (None, None));
    }

    #[test]
    fn the_other_version_leaves_a_waiting_wish_alone() {
        let (mut rt, dir, say) = opened("wunsch-wechsel", "Text");
        let mut conn = db::open(&dir).unwrap();
        db::save_summary(&mut conn, "m1", "<p>Mine</p>").unwrap();
        db::finish_summary(&mut conn, "m1", "<p>Other</p>", None, "", false, None).unwrap();
        rt.update(|s, _| s.reload());
        wait(&mut rt, |s| s.open.as_ref().unwrap().doc.text.starts_with("Mine"));
        // The queue is busy with another meeting: here, it is asked first.
        let id = rt.state.meetings.iter().find(|m| m.id != "m1").unwrap().id.clone();
        rt.state.back.as_ref().unwrap().wanted.send(crate::jobs::Wanted { id, confirmed: false }).unwrap();
        wait(&mut rt, |s| s.live.is_some());
        rt.update(|s, tx| s.summarize(Some("in German".into()), tx));
        rt.state.back.as_ref().unwrap().store.flush();
        rt.frame(1.0 / 60.0);
        rt.update(|s, _| s.swap());
        rt.state.back.as_ref().unwrap().store.flush();
        say.send("TITLE: A\n\n- One").unwrap();
        say.send("TITLE: A\n\n- Two").unwrap();
        wait(&mut rt, |s| s.live.is_none() && s.asked.is_empty());
        assert_eq!(db::summary(&conn, "m1").unwrap().wish.as_deref(), Some("in German"));
    }

    /// The first meeting with this summary, opened.
    pub fn opened(name: &str, text: &str) -> (Runtime<State>, std::path::PathBuf, Sender<&'static str>) {
        let (mut rt, dir, say) = with_ai_after(name, |conn| {
            for id in ["m1", "m2"] {
                db::begin_summary(conn, id, 1).unwrap();
                db::finish_summary(conn, id, &format!("<p>{text}</p>"), None, "", false, None).unwrap();
            }
        });
        rt.update(|s, tx| s.open("m1".into(), None, tx));
        wait(&mut rt, |s| !doc(s).is_empty() && s.open.as_ref().unwrap().transcript.is_some());
        (rt, dir, say)
    }

    pub fn write(rt: &mut Runtime<State>, text: &str) {
        rt.update(|_, tx| tx.focus("summary", false));
        rt.frame(1.0 / 60.0);
        rt.key(KeyEvent { key: Key::Text(text.into()), mods: Default::default() });
        rt.frame(1.0 / 60.0);
    }

    #[test]
    fn a_question_in_the_search_leads_to_the_chat() {
        let (mut rt, _dir, _say) = opened("ask-instead", "Text");
        rt.update(|s, tx| s.back(tx));
        let mut search = |words: &str| {
            let query = TextEdit::new(words);
            rt.update(|s, tx| {
                s.query = query;
                s.query_changed(tx);
            });
            wait(&mut rt, |s| !s.inside.looking);
            rt.frame(1.0 / 60.0);
            rt.find("ask-instead").is_some()
        };
        assert!(!search("Quarzig"), "no question");
        assert!(search("What did Quarzig say?"));
        crate::steps::tests::click(&mut rt, "ask-instead");
        assert_eq!(rt.state.talk().unwrap().question(), "What did Quarzig say?");
        assert!(!rt.state.searching());
    }

    #[test]
    fn a_first_start_says_what_is_missing_and_a_new_folder_opens() {
        let dir = crate::hex::tests::temp_dir("first");
        let conn = db::open(&dir).unwrap();
        let app = App::new(spec());
        let back = Some(Back {
            app: app.handle(),
            store: Store::start(db::open(&dir).unwrap()),
            wanted: channel().0,
            dir: dir.clone(),
            hex: live::Hex { dir: dir.join("hex"), cli: live::Cli::Instead(None) },
            today: channel().0,
            ask: Arc::new(|_: &_, _: &_, _: &mut dyn FnMut(ai::Event)| Err("".into())),
            planner: Arc::new(Planner::Invented(dir.join("calendar.json"))),
        });
        let app = app.init(move || State::new(Ok(Arc::new(Mutex::new(conn))), back, None));
        let mut rt = app.headless_runtime((1080.0, 720.0), Env { system_dark: false, scale: 1.0 });
        rt.update(|s, tx| s.imported(None, Access::NotAsked, false, vec![], tx));
        rt.frame(0.0);
        assert!(["get-hex", "choose-hex", "check-hex"].iter().all(|key| rt.find(key).is_some()));
        assert!(rt.find("connect-calendar").is_none(), "one step at a time");
        // Installed in the meantime.
        rt.state.back.as_mut().unwrap().hex.cli = live::Cli::Instead(Some("/hex".into()));
        crate::prep::tests::tap(&mut rt, "check-hex");
        rt.frame(1.0 / 60.0);
        assert!(rt.find("get-hex").is_none() && rt.find("connect-calendar").is_some());

        let mut conn = db::open(&dir).unwrap();
        for i in 0..3 {
            db::save(&mut conn, &db::tests::meeting(&format!("m{i}"), 1_767_260_000_000 + i)).unwrap();
        }
        rt.update(|s, _| s.reload());
        wait(&mut rt, |s| s.meetings.len() == 3);
        let press = |rt: &mut Runtime<State>, key: Key, mods: rune::Mods| {
            rt.key(KeyEvent { key, mods });
            (0..3).for_each(|_| _ = rt.frame(1.0 / 60.0));
        };
        press(&mut rt, Key::Command('n'), rune::Mods { cmd: true, shift: true, ..Default::default() });
        press(&mut rt, Key::Text("Garden".into()), Default::default());
        press(&mut rt, Key::Enter, Default::default());
        wait(&mut rt, |s| matches!(s.manage.place, Place::Folder(_)) && s.manage.folders.len() == 1);
        rt.frame(1.0 / 60.0);
        assert!(rt.find("add-context").is_some());
        // Too narrow for the sidebar, which has the field for the name.
        rt.set_viewport((480.0, 620.0), 1.0);
        rt.frame(1.0 / 60.0);
        press(&mut rt, Key::Command('n'), rune::Mods { cmd: true, shift: true, ..Default::default() });
        press(&mut rt, Key::Text("Shed".into()), Default::default());
        assert!(rt.state.sidebar.is_peeking() && rt.state.manage.folder_name.text == "Shed");
        press(&mut rt, Key::Escape, Default::default());
        assert!(!rt.state.sidebar.is_peeking() && rt.state.manage.renaming.is_none());
        rt.set_viewport((1080.0, 720.0), 1.0);
        rt.frame(1.0 / 60.0);
        crate::prep::tests::tap(&mut rt, "add-meetings");
        (0..3).for_each(|_| _ = rt.frame(1.0 / 60.0));
        press(&mut rt, Key::Enter, Default::default());
        press(&mut rt, Key::Down, Default::default());
        press(&mut rt, Key::Enter, Default::default());
        wait(&mut rt, |s| s.meetings.iter().filter(|m| m.folder.is_some()).count() == 2);
        assert!(rt.state.manage.picker.is_some(), "stays for more");
        press(&mut rt, Key::Enter, Default::default());
        wait(&mut rt, |s| s.meetings.iter().filter(|m| m.folder.is_some()).count() == 1);
    }

    #[test]
    fn the_home_page_asks_for_one_thing_at_a_time() {
        let (mut rt, _dir, _say) = opened("one-ask", "Text");
        rt.update(|s, _| {
            s.close();
            (s.unasked, s.no_hex) = (2, true);
            s.trouble("m1", Some(crate::ai::Outage::SignedOut));
        });
        let shown = |rt: &mut Runtime<State>| {
            rt.frame(1.0 / 60.0);
            ["first", "trouble", "no-hex"].map(|key| rt.find(key).is_some())
        };
        assert_eq!(shown(&mut rt), [true, false, false]);
        rt.update(|s, _| s.unasked = 0);
        assert_eq!(shown(&mut rt), [false, true, false], "also without Hex");
        crate::prep::tests::tap(&mut rt, "trouble-hide");
        assert_eq!(shown(&mut rt), [false, false, true]);
    }

    #[test]
    fn a_narrow_window_has_the_search_above_the_list() {
        let (mut rt, _dir, _say) = opened("narrow-search", "Text");
        rt.set_viewport((480.0, 620.0), 1.0);
        rt.frame(1.0 / 60.0);
        assert!(rt.find(SEARCH_HERE).is_none(), "not on the page of a meeting");
        rt.key(KeyEvent { key: Key::Command('k'), mods: rune::Mods { cmd: true, ..Default::default() } });
        (0..3).for_each(|_| _ = rt.frame(1.0 / 60.0));
        assert!(rt.state.open.is_none() && rt.find(SEARCH_HERE).is_some());
        rt.key(KeyEvent { key: Key::Text("zz".into()), mods: Default::default() });
        rt.frame(1.0 / 60.0);
        assert_eq!((rt.state.query.text.as_str(), rt.find(SEARCH_HERE).is_some()), ("zz", true), "also without hits");
        rt.key(KeyEvent { key: Key::Escape, mods: Default::default() });
        rt.frame(1.0 / 60.0);
        assert!(rt.find(SEARCH_HERE).is_some() && !rt.state.searching());
    }

    #[test]
    fn typing_works_while_the_pointer_rests_on_the_text() {
        let (mut rt, _dir, _say) = opened("hover", &"ü".repeat(60));
        (0..20).for_each(|_| _ = rt.frame(1.0 / 60.0));
        let (x, y) = rt.find("summary").unwrap();
        for x in [x - 200.0, x - 180.0] {
            rt.pointer_move(x, y);
            (0..3).for_each(|_| _ = rt.frame(1.0 / 60.0));
        }
        rt.update(|s, _| s.open.as_mut().unwrap().doc.set_caret(0));
        write(&mut rt, "a");
        (0..3).for_each(|_| _ = rt.frame(1.0 / 60.0));
        assert!(doc(&rt.state).starts_with("aü"));
    }

    #[test]
    fn asking_for_a_new_version_several_times_runs_once() {
        let (mut rt, _dir, say) = opened("twice", "Text");
        let mods = rune::Mods { cmd: true, ..Default::default() };
        for _ in 0..3 {
            rt.key(KeyEvent { key: Key::Command('r'), mods });
            rt.frame(1.0 / 60.0);
        }
        wait(&mut rt, |s| s.live.is_some());
        rt.key(KeyEvent { key: Key::Command('r'), mods });
        say.send("TITLE: A\n\n- First").unwrap();
        wait(&mut rt, |s| doc(s).starts_with("First"));
        for _ in 0..60 {
            rt.frame(1.0 / 60.0);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(rt.state.live.is_none() && rt.state.asked.is_empty(), "no second run");
        rt.key(KeyEvent { key: Key::Command('r'), mods });
        wait(&mut rt, |s| s.live.is_some());
        say.send("TITLE: A\n\n- Second").unwrap();
        wait(&mut rt, |s| doc(s).starts_with("Second"));
    }

    #[test]
    fn the_format_bar_leaves_focus_and_selection_alone() {
        let (mut rt, _, say) = with_ai("format");
        rt.update(|s, tx| s.open("m1".into(), None, tx));
        say.send("TITLE: Beratung\n\n- Nachlass steht ⟦1⟧").unwrap();
        wait(&mut rt, |s| doc(s).starts_with("Nachlass steht"));
        rt.update(|_, tx| tx.focus("summary", false));
        rt.frame(1.0 / 60.0);
        rt.update(|s, _| s.open.as_mut().unwrap().doc.set_selection(0, 8));
        rt.frame(1.0 / 60.0);
        for button in ["format-h", "format-list", "format-bold"] {
            let (x, y) = rt.find(button).expect("the bar is there");
            rt.pointer_down(x, y);
            for _ in 0..12 {
                rt.frame(1.0 / 60.0);
                assert!(rt.find(button).is_some(), "{button} stays while pressed");
            }
            rt.pointer_up(x, y);
            rt.frame(1.0 / 60.0);
            let doc = &rt.state.open.as_ref().unwrap().doc;
            assert!(doc.focused, "{button} does not take focus");
            assert_eq!(doc.range(), (0, 8), "{button} leaves the selection alone");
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
            copies: vec![],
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
        let (from, to) = (rt.find("m1").unwrap(), rt.find(&format!("folder-{garden}")).unwrap());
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
        say.send("TITLE: Beratung\n\n- Nachlass steht ⟦1⟧\n- [ ] Ich: anrufen").unwrap();
        wait(&mut rt, |s| doc(s).starts_with("Nachlass steht") && s.meetings[0].title == "Beratung");
        let write = |rt: &mut Runtime<State>, field: &'static str, text: &str| {
            rt.update(move |_, tx| tx.focus(field, true));
            rt.frame(1.0 / 60.0);
            rt.key(KeyEvent { key: Key::Text(text.into()), mods: Default::default() });
            rt.frame(1.0 / 60.0);
        };
        write(&mut rt, "title", " mit Anna");
        rt.update(|s, _| s.close());
        rt.update(|s, tx| s.open("m1".into(), None, tx));
        wait(&mut rt, |s| doc(s).starts_with("Nachlass steht") && s.meetings[0].title == "Beratung mit Anna");
        write(&mut rt, "summary", "Alles neu");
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
        assert!(rt.find("home").is_some());

        rt.update(|s, tx| s.open("m1".into(), Some(700), tx));
        wait(&mut rt, |s| s.open.as_ref().is_some_and(|o| o.transcript.is_some()));
        for _ in 0..30 {
            rt.frame(1.0 / 60.0);
        }
        let (_, y) = rt.find(&line_key(700)).expect("line 700 is built");
        assert!((100.0..620.0).contains(&y), "and inside the window: {y}");
        assert!(rt.find(&line_key(0)).is_none(), "distant lines are not built");
        let marked = |rt: &Runtime<State>| rt.state.open.as_ref().unwrap().marked.map(|(seq, _)| seq);
        assert_eq!(marked(&rt), Some(700));
        for _ in 0..180 {
            rt.frame(1.0 / 60.0);
        }
        assert_eq!(marked(&rt), None, "the highlight fades");

        // A second reference into the meeting that is already open.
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
        let (_, before) = rt.find("m24").expect("the chosen row is built");
        assert!((0.0..720.0).contains(&before), "and in view: {before}");
        press(&mut rt, Key::Enter);
        assert_eq!(rt.state.open.as_ref().unwrap().id, "m24");
        rt.key(KeyEvent { key: Key::Escape, mods: Default::default() });
        rt.frame(1.0 / 60.0);
        assert!(rt.find("title").is_none(), "going back takes one frame");
        rt.key(KeyEvent { key: Key::Enter, mods: Default::default() });
        rt.frame(1.0 / 60.0);
        assert!(rt.find("title").is_some() && rt.find("m24").is_none(), "so does opening by key");
        press(&mut rt, Key::Escape);
        assert!(rt.state.open.is_none());
        let (_, after) = rt.find("m24").expect("the row is back afterwards");
        assert!((before - after).abs() < 2.0, "at the same place: {before} and {after}");
    }

    /// Does a summary survive the editor?
    #[test]
    fn editor_html_round_trip() {
        let html = concat!(
            "<h2>Beschlüsse für März</h2><p>Größe <b>äußerst wichtig</b>, <i>später</i> prüfen.</p>",
            "<ul><li>Süßkartoffeln</li><li>Öl<ul><li>Rapsöl</li></ul></li></ul><ol><li>Erstens</li><li>Zweitens</li></ol>",
            "<h3>Offen</h3><p>Ende &amp; Schluss</p>",
        );
        let out = TextEdit::from_html(html).to_html();
        assert_eq!(TextEdit::from_html(&out).to_html(), out, "the second round trip changes nothing");
        // Known differences: other tag names, and nested lists sit next to their `<li>` instead of inside it.
        let expected = html
            .replace("<b>", "<strong>")
            .replace("</b>", "</strong>")
            .replace("<i>", "<em>")
            .replace("</i>", "</em>")
            .replace("<li>Öl<ul><li>Rapsöl</li></ul></li>", "<li>Öl</li><ul><li>Rapsöl</li></ul>");
        assert_eq!(out, expected);
    }

    #[test]
    fn escape_closes_the_topmost_layer_first_and_nothing_stays_open() {
        let (mut rt, dir, say) = with_ai("esc");
        let mut conn = db::open(&dir).unwrap();
        // The AI gives up on both meetings and is out of the way.
        drop(say);
        let failed = || conn.query_row("SELECT count(error) FROM summaries", [], |r| r.get::<_, i64>(0)).unwrap();
        wait(&mut rt, |s| failed() == 2 && s.live.is_none());
        let garden = filing::create_folder(&conn, "Garden").unwrap();
        db::begin_summary(&conn, "m1", 1).unwrap();
        db::finish_summary(&mut conn, "m1", "<p>One</p>", None, "", false, None).unwrap();
        conn.execute("UPDATE summaries SET edited = 1", []).unwrap();
        rt.update(|s, _| s.reload());
        wait(&mut rt, |s| s.manage.folders.len() == 1);
        let press = |rt: &mut Runtime<State>, key: Key, shift: bool| {
            let mods = rune::Mods { cmd: matches!(key, Key::Command(_)), shift, ..Default::default() };
            rt.key(KeyEvent { key, mods });
            (0..3).for_each(|_| _ = rt.frame(1.0 / 60.0));
        };
        let click = |rt: &mut Runtime<State>, key: &str, right: bool| {
            let (x, y) = rt.find(key).unwrap_or_else(|| panic!("{key} is there"));
            if right {
                rt.secondary_down(x, y);
                rt.secondary_up(x, y);
            } else {
                rt.pointer_down(x, y);
                rt.pointer_up(x, y);
            }
            (0..3).for_each(|_| _ = rt.frame(1.0 / 60.0));
        };
        let enter = |rt: &mut Runtime<State>| {
            (0..20).for_each(|_| _ = rt.frame(1.0 / 60.0));
            click(rt, "m1", false);
            wait(rt, |s| s.open.as_ref().is_some_and(|o| matches!(o.summary, Some(Ok(_))) && o.transcript.is_some()));
        };
        // How each layer opens in a meeting, by click or key, some with the cursor in a text.
        type Way<'a> = (&'a str, &'a dyn Fn(&mut Runtime<State>));
        let ways: &[Way] = &[
            ("folder", &|rt| click(rt, "pick-folder", false)),
            ("folder, typed", &|rt| {
                click(rt, "pick-folder", false);
                press(rt, Key::Text("Ga".into()), false);
            }),
            ("tags", &|rt| press(rt, Key::Command('t'), true)),
            ("event", &|rt| rt.update(|s, tx| s.pick(manage::Pick::Event, vec!["m1".into()], None, tx))),
            ("series", &|rt| rt.update(|s, tx| s.pick(manage::Pick::Series, vec!["m1".into()], None, tx))),
            ("speaker", &|rt| {
                let line = rt.state.open.as_ref().unwrap().speaker_anchor(false);
                if !rt.state.transcript_open {
                    press(rt, Key::Command('t'), false);
                }
                click(rt, &line, false);
            }),
            ("details", &|rt| click(rt, "meeting-info", false)),
            ("people", &|rt| press(rt, Key::Command('p'), true)),
            ("speaker, from people", &|rt| {
                click(rt, "meeting-people", false);
                let other = rt.state.open.as_ref().unwrap().speaker_anchor(true);
                click(rt, &other, false);
            }),
            ("again", &|rt| press(rt, Key::Command('r'), false)),
            ("again, with a wish", &|rt| rt.update(|s, tx| s.wish(true, tx))),
            ("again, while writing", &|rt| {
                click(rt, crate::detail::DOC, false);
                assert!(rt.state.open.as_ref().unwrap().doc.focused);
                press(rt, Key::Command('r'), false);
            }),
            ("again, while asking", &|rt| {
                press(rt, Key::Command('j'), false);
                press(rt, Key::Command('r'), false);
            }),
            ("menu", &|rt| click(rt, &format!("folder-{garden}"), true)),
            ("calendar", &|rt| rt.update(|s, _| s.manage.connecting = true)),
            ("folder name", &|rt| press(rt, Key::Command('n'), true)),
        ];
        for (name, way) in ways {
            enter(&mut rt);
            assert!(!rt.state.floating(), "{name}: nothing is open at first");
            way(&mut rt);
            (0..3).for_each(|_| _ = rt.frame(1.0 / 60.0));
            assert!(rt.state.floating(), "{name}: opens");
            press(&mut rt, Key::Escape, false);
            assert!(!rt.state.floating() && rt.state.open.is_some(), "{name}: closes, the meeting stays");
            // Whoever was writing is back in the text and leaves that first.
            let open = rt.state.open.as_ref().unwrap();
            if open.doc.focused || open.draft.focused {
                press(&mut rt, Key::Escape, false);
            }
            assert!(rt.state.open.is_some(), "{name}: leaving the text does not leave the meeting");
            press(&mut rt, Key::Escape, false);
            assert!(rt.state.open.is_none(), "{name}: then the meeting closes");

            // Leaving any other way closes everything as well.
            enter(&mut rt);
            way(&mut rt);
            rt.update(|s, tx| s.go(manage::Place::All, tx));
            enter(&mut rt);
            assert!(!rt.state.floating(), "{name}: opened again, nothing is open");
            rt.update(|s, tx| s.back(tx));
            rt.frame(1.0 / 60.0);
        }
        // On the home page: first the picker, then the selection.
        press(&mut rt, Key::Down, false);
        press(&mut rt, Key::Down, true);
        press(&mut rt, Key::Command('o'), false);
        press(&mut rt, Key::Escape, false);
        assert_eq!((rt.state.floating(), rt.state.manage.marked.len()), (false, 2));
        press(&mut rt, Key::Escape, false);
        assert!(rt.state.manage.marked.is_empty());
    }

    #[test]
    fn a_summary_that_failed_without_network_can_be_started_right_away() {
        let (mut rt, _, say) = with_ai("try-now");
        drop(say);
        rt.update(|s, tx| s.open("m1".into(), None, tx));
        let failed = |s: &State| match s.open.as_ref().map(|o| &o.summary) {
            Some(Some(Ok(summary))) => summary.pending && summary.error.is_some() && s.live.is_none(),
            _ => false,
        };
        wait(&mut rt, failed);
        (0..20).for_each(|_| _ = rt.frame(1.0 / 60.0));
        let (x, y) = rt.find("start-summary").expect("no need to wait for the next attempt");
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(1.0 / 60.0);
        assert!(!failed(&rt.state), "up next");
        wait(&mut rt, failed);
    }

    #[test]
    fn folders_and_suggestions_in_the_list_work_without_opening_the_meeting() {
        let (mut rt, dir, _say) = with_ai("vorschlag-liste");
        let conn = db::open(&dir).unwrap();
        for id in ["m1", "m2"] {
            conn.execute("INSERT INTO suggestions (meeting_id, name) VALUES (?1, 'Nordwind')", [id]).unwrap();
        }
        rt.update(|s, _| s.reload());
        wait(&mut rt, |s| s.meetings.iter().all(|m| m.suggested.is_some()));
        let click = |rt: &mut Runtime<State>, key: &str| {
            let (x, y) = rt.find(key).unwrap_or_else(|| panic!("{key} is there"));
            rt.pointer_down(x, y);
            rt.pointer_up(x, y);
            rt.frame(1.0 / 60.0);
        };
        let state =
            |s: &State| s.meetings.iter().map(|m| (m.folder.is_some(), m.suggested.is_some())).collect::<Vec<_>>();
        // One click files and creates the folder, undo takes both back.
        click(&mut rt, "folder-of-m1");
        wait(&mut rt, |s| state(s) == [(true, false), (false, true)] && s.manage.folders.len() == 1);
        click(&mut rt, "undo");
        wait(&mut rt, |s| state(s) == [(false, true); 2] && s.manage.folders.is_empty());
        // Declined, brought back, then everything at once from the overview.
        click(&mut rt, "decline-m2");
        wait(&mut rt, |s| state(s) == [(false, true), (false, false)]);
        click(&mut rt, "undo");
        wait(&mut rt, |s| state(s) == [(false, true); 2]);
        click(&mut rt, "review-suggestions");
        click(&mut rt, "accept-all");
        wait(&mut rt, |s| state(s) == [(true, false); 2] && !s.floating());
        // A filed meeting offers the picker in the same place.
        click(&mut rt, "folder-of-m1");
        assert!(rt.state.manage.picker.is_some() && rt.state.open.is_none());
    }
}
