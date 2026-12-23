//! What makes a folder recognizable, an emoji and a color, and what the AI should know about its meetings.

use std::rc::Rc;

use rune::tok::TextStyle;
use rune::{Color, El, TextEdit, Tx, col, icon, row, text};
use rune_kit::{Button, ButtonVariant, ControlSize, Kit, Placement, TextArea, TextInput, glyphs};
use rusqlite::{Connection, OptionalExtension};

use crate::ai::{self, Prompt};
use crate::db::{self, Result};
use crate::detail;
use crate::filing::{self, Field, Folder};
use crate::manage::{Anchor, small};
use crate::settings::too_long;
use crate::ui::State;
use crate::unsaved::Place;

const EMOJI_FIELD: &str = "folder-emoji";
const CONTEXT_FIELD: &str = "folder-context";
/// Keys of the buttons next to the name of the folder.
const HEAD_MARK: &str = "folder-look";
const HEAD_CONTEXT: &str = "folder-about";

/// Names as stored, and their hue.
const COLORS: [(&str, f32); 6] =
    [("red", 25.0), ("orange", 60.0), ("green", 150.0), ("blue", 255.0), ("purple", 300.0), ("pink", 350.0)];
/// For one click; all others come from the field.
const EMOJIS: [&str; 32] = [
    "🏢", "🏠", "🏗️", "🏥", "🏫", "🏭", "🛒", "🍽️", "💼", "📈", "💰", "🧾", "⚖️", "🛠️", "💡", "🎯", "🚀", "✈️", "🚗",
    "🎨", "🎵", "📚", "💻", "🔒", "🌱", "🌍", "☀️", "🔥", "⚡", "⭐", "❤️", "🤝",
];

/// The folder whose popover is open.
pub struct Editing {
    id: i64,
    anchor: Anchor,
    part: Part,
}

enum Part {
    /// The field for other emojis.
    Look(Box<TextEdit>),
    /// Context and template.
    Texts(Box<[TextEdit; 2]>),
}

/// `None`: no color, or one from a newer version.
fn color(name: Option<&str>, k: &Kit) -> Option<Color> {
    let (_, hue) = COLORS.iter().find(|(n, _)| Some(*n) == name)?;
    Some(tone(*hue, k))
}

/// At least 3:1 on every surface, as symbols need it.
fn tone(hue: f32, k: &Kit) -> Color {
    let (lightness, chroma) = if k.dark { (0.76, 0.12) } else { (0.56, 0.15) };
    rune::oklch(lightness, chroma, hue)
}

/// The same as a surface behind an emoji.
fn soft(name: Option<&str>, k: &Kit) -> Color {
    let hue = COLORS.iter().find(|(n, _)| Some(*n) == name).map_or(0.0, |(_, hue)| *hue);
    if k.dark { rune::oklch(0.39, 0.055, hue) } else { rune::oklch(0.92, 0.042, hue) }
}

/// The last whole emoji in the text; one can consist of many characters.
fn emoji(text: &str) -> Option<String> {
    let whole = |g: &&str| {
        let drawn = g.chars().any(|c| rune_unicode::is_emoji_presentation(c) || c == '\u{fe0f}');
        // Digits count as emojis, too.
        (drawn || g.chars().any(|c| rune_unicode::is_emoji(c) && !c.is_ascii())) && g.len() <= 64
    };
    let found = rune_unicode::graphemes(text).filter(whole).last()?;
    let plain = !found.contains('\u{fe0f}') && !found.chars().any(rune_unicode::is_emoji_presentation);
    // Without the mark, a heart would be a black symbol.
    Some(if plain { format!("{found}\u{fe0f}") } else { found.to_owned() })
}

/// Stands for the folder wherever its name does: the emoji, on its color if it has one, or the folder symbol.
pub fn mark(f: &Folder, size: f32, open: bool, plain: Color, k: &Kit) -> El {
    let tint = color(f.color.as_deref(), k);
    let Some(emoji) = &f.emoji else {
        let glyph = if open { &glyphs::FOLDER_OPEN } else { &glyphs::FOLDER };
        return icon(glyph, size).color(tint.unwrap_or(plain));
    };
    let emoji = text(emoji.clone()).font(TextStyle::new(size * 0.9, 400.0).lh(size)).color(plain);
    let tile = row().size(size, size).center().a11y_hidden();
    match tint {
        // The tile extends beyond the space of the symbol so that the emoji keeps its size.
        Some(_) => {
            let back = row().absolute(-2.0, -2.0).size(size + 4.0, size + 4.0).radius((size + 4.0) * 0.28);
            tile.child(back.fill(soft(f.color.as_deref(), k))).child(emoji)
        }
        None => tile.child(emoji),
    }
}

/// In front of the name on the page of the folder. Without an emoji or a color there is nothing.
pub fn head_mark(f: &Folder, k: &Kit) -> Option<El> {
    if f.emoji.is_none() && f.color.is_none() {
        return None;
    }
    let id = f.id;
    let button = row().key(HEAD_MARK).size(28.0, 28.0).radius(8.0).center().role("button").focusable(true);
    let button = k.focus_ring(k.interactive(button), 2.0, 0.0).label("Icon and color").help("Icon and color");
    Some(button.child(mark(f, 20.0, false, k.c.icon_muted, k)).on_press(move |s: &mut State, tx: &mut Tx| {
        s.edit_look(id, Anchor::Key(HEAD_MARK.into()), tx);
    }))
}

pub fn context_button(id: i64, k: &Kit) -> El {
    small(&detail::NOTES, "Context and template", HEAD_CONTEXT, k)
        .on_press(move |s: &mut State, tx: &mut Tx| s.edit_context(id, Anchor::Key(HEAD_CONTEXT.into()), tx))
}

impl State {
    pub fn edit_look(&mut self, id: i64, anchor: Anchor, tx: &mut Tx) {
        tx.instant();
        self.dismiss();
        self.manage.folder = Some(Editing { id, anchor, part: Part::Look(Box::default()) });
        // So that the macOS panel for emojis has a place to type into.
        tx.focus_when_shown(EMOJI_FIELD, false);
    }

    pub fn edit_context(&mut self, id: i64, anchor: Anchor, tx: &mut Tx) {
        let Some(f) = self.folder(Some(id)) else { return };
        let edit = |text: &Option<String>| TextEdit::new(text.as_deref().unwrap_or_default());
        let part = Part::Texts(Box::new([edit(&f.context), edit(&f.template)]));
        tx.instant();
        self.dismiss();
        self.manage.folder = Some(Editing { id, anchor, part });
        tx.focus_when_shown(CONTEXT_FIELD, false);
    }

    fn set_folder(&mut self, id: i64, field: Field, value: Option<String>) {
        if let Some(f) = self.manage.folders.iter_mut().find(|f| f.id == id) {
            f.field(field).clone_from(&value);
        }
        self.keep(Place::Folder(id, field), value);
    }

    /// Takes the emoji out of what was typed or pasted; anything else stays in the field and does nothing.
    fn emoji_typed(&mut self) {
        let Some(Editing { id, part: Part::Look(field), .. }) = &mut self.manage.folder else { return };
        let Some(found) = emoji(&field.text) else { return };
        let id = *id;
        let focused = field.focused;
        **field = TextEdit::new("");
        field.focused = focused;
        self.set_folder(id, Field::Emoji, Some(found));
    }

    /// Too long is not saved, and the popover says so.
    // ponytail: writes with every keystroke, on its own thread. If that ever wears, wait for a pause as the settings do.
    fn text_typed(&mut self, field: Field) {
        let Some(Editing { id, part: Part::Texts(texts), .. }) = &self.manage.folder else { return };
        let [context, template] = &**texts;
        let (edit, max) = match field {
            Field::Template => (template, ai::MAX_TEMPLATE_CHARS),
            _ => (context, ai::MAX_ABOUT_CHARS),
        };
        let text = edit.text.trim();
        if text.chars().count() <= max {
            let (id, text) = (*id, (!text.is_empty()).then(|| text.to_owned()));
            self.set_folder(id, field, text);
        }
    }

    /// Something to start from: the template that applies so far.
    fn general_template(&mut self) {
        let (Some(Editing { id, .. }), Some(back)) = (&self.manage.folder, &self.back) else { return };
        let (asked, app) = (*id, back.app.clone());
        back.store.run(move |conn| {
            let own = db::setting(conn, Prompt::Summary.key()).ok().flatten();
            app.update(move |s: &mut State, _: &mut Tx| {
                if let Some(Editing { id, part: Part::Texts(texts), .. }) = &mut s.manage.folder
                    && *id == asked
                    && let template = &mut texts[1]
                    && template.text.trim().is_empty()
                {
                    *template = TextEdit::new(own.as_deref().unwrap_or(Prompt::Summary.template()).trim());
                    s.text_typed(Field::Template);
                }
            });
        });
    }
}

pub fn view(s: &State, editing: &Editing, k: &Rc<Kit>, (glass, height): (bool, f32), layer: &mut Vec<El>) {
    let Some(f) = s.folder(Some(editing.id)) else { return };
    let (label, width, content) = match &editing.part {
        Part::Look(field) => ("Icon and color", 304.0, look(f, field, k)),
        Part::Texts(texts) => ("Context and template", 440.0, about(f, texts, k)),
    };
    let content = col().w_full().max_h((height - 120.0).max(200.0)).scroll(Default::default()).child(content);
    let popover = detail::popover("folder", label, k, glass)
        .on_close_tx(|s: &mut State, tx: &mut Tx| {
            tx.instant();
            s.manage.folder = None;
        })
        .placement(Placement::BottomStart)
        .width(width)
        .child(content);
    let popover = match &editing.anchor {
        Anchor::Key(key) => popover.anchor_key(key.clone()).focus_return_key(key.clone()),
        Anchor::Point(x, y) => popover.at(*x, *y),
    };
    popover.build_overlay(k, layer);
}

fn look(f: &Folder, field: &TextEdit, k: &Kit) -> El {
    let id = f.id;
    let choice = |key: String, label: String, on: bool, side: f32| {
        let line = row().key(key).size(side, side).radius(8.0).center().role("button").label(label).checked(on);
        let line = k.focus_ring(k.interactive(line.focusable(true)), 2.0, 0.0);
        if on { line.fill(k.c.pressed) } else { line }
    };
    let colors = [None].into_iter().chain(COLORS.map(Some)).map(|c| {
        let name = c.map(|(name, _)| name);
        let label = name.map_or("No color".to_owned(), |n| n[..1].to_uppercase() + &n[1..]);
        let dot = row().size(16.0, 16.0).radius(8.0).center();
        let dot = match c {
            Some((_, hue)) => dot.fill(tone(hue, k)),
            None => dot.border(1.5, k.c.icon_muted),
        };
        let on = f.color.as_deref() == name;
        choice(format!("color-{}", name.unwrap_or("none")), label.clone(), on, 32.0)
            .help(label)
            .child(dot)
            .on_press(move |s: &mut State, _: &mut Tx| s.set_folder(id, Field::Color, name.map(str::to_owned)))
    });
    let emojis = EMOJIS.map(|e| {
        let on = f.emoji.as_deref() == Some(e);
        let sign = text(e).font(TextStyle::new(17.0, 400.0).lh(22.0)).color(k.c.text_base);
        choice(format!("emoji-{e}"), e.to_owned(), on, 34.0)
            .child(sign)
            .on_press(move |s: &mut State, _: &mut Tx| s.set_folder(id, Field::Emoji, Some(e.to_owned())))
    });
    let other = TextInput::new(field)
        .label("Another emoji")
        .placeholder("Another emoji  ⌃⌘Space")
        .width(None)
        .on_edit_opt(|s: &mut State| match &mut s.manage.folder.as_mut()?.part {
            Part::Look(field) => Some(field),
            Part::Texts(_) => None,
        })
        .on_change(|s: &mut State, _: &mut Tx| s.emoji_typed())
        .build(k)
        .key(EMOJI_FIELD);
    let remove = f.emoji.is_some().then(|| {
        Button::new("Remove")
            .variant(ButtonVariant::GhostMuted)
            .control_size(ControlSize::Regular)
            .on_press(move |s: &mut State, _: &mut Tx| s.set_folder(id, Field::Emoji, None))
            .build(k)
            .key("no-emoji")
            .help("Back to the folder symbol")
    });
    col()
        .w_full()
        .gap(8.0)
        .child(row().key("colors").gap(4.0).directional_focus().children(colors))
        .child(row().key("emojis").flex_wrap().gap(2.0).directional_focus().children(emojis))
        .child(row().key("other").w_full().gap(6.0).center_y().child(other.grow(1.0).min_w(0.0)).children(remove))
}

fn about(f: &Folder, [context, template]: &[TextEdit; 2], k: &Kit) -> El {
    let heading = |s: String| text(s).font(k.ty.ui_medium).color(k.c.text_base).wrap().role("heading");
    let note = |s: &str| text(s.to_owned()).font(k.ty.ui).color(k.c.text_muted).wrap();
    let area = |edit: &TextEdit, field: Field, label: &str, hint: &str, rows: (usize, usize)| {
        TextArea::new(edit)
            .width(None)
            .auto_grow(rows.0, rows.1)
            .return_inserts_newline(true)
            .line_home_end(true)
            .scroll_bar(true)
            .label(label)
            .placeholder(hint)
            .on_edit_opt(move |s: &mut State| match &mut s.manage.folder.as_mut()?.part {
                Part::Texts(texts) => Some(&mut texts[(field == Field::Template) as usize]),
                Part::Look(_) => None,
            })
            .on_change(move |s: &mut State, _: &mut Tx| s.text_typed(field))
            .build(k)
    };
    let start = template.text.trim().is_empty().then(|| {
        Button::new("Start from the general one")
            .variant(ButtonVariant::GhostMuted)
            .on_press(|s: &mut State, _: &mut Tx| s.general_template())
            .build(k)
            .key("general-template")
    });
    col()
        .w_full()
        .px(4.0)
        .gap(6.0)
        .child(heading(format!("About “{}”", f.name)))
        .child(note("Background for summaries and answers about the meetings in this folder, and only those."))
        .child(
            area(
                context,
                Field::Context,
                "Context",
                "For example: Contact is Ms Mayr. The project is the new shop, “Pebble” is its working title.",
                (3, 8),
            )
            .key(CONTEXT_FIELD),
        )
        .children(too_long(context, ai::MAX_ABOUT_CHARS, k))
        .child(heading("Template for summaries".into()).pt(8.0))
        .child(note("Takes the place of the general template. Meetings already summarized stay as they are."))
        .child(
            area(template, Field::Template, "Template for summaries", "Empty: the general template applies.", (2, 10))
                .key("folder-template"),
        )
        .children(too_long(template, ai::MAX_TEMPLATE_CHARS, k))
        .children(start.map(|start| row().w_full().justify_end().child(start)))
}

/// What the AI gets about the folder, for the system prompt, and the folder's own template. `None`: no folder.
pub fn for_ai(conn: &Connection, id: Option<i64>) -> Result<(String, Option<String>)> {
    let folder = filing::folders(conn)?.into_iter().find(|f| Some(f.id) == id);
    Ok(folder.map_or_else(Default::default, |f| (ai::folder(&f.name, f.context.as_deref()), f.template)))
}

/// The folder a meeting is in, or will be once its recording has ended.
pub fn of_meeting(conn: &Connection, id: &str) -> Result<Option<i64>> {
    let filed = conn.query_row(&format!("SELECT {} FROM meetings WHERE id = ?1", db::FOLDER), [id], |r| r.get(0));
    if let Some(folder) = filed.optional()? {
        return Ok(folder);
    }
    let planned = conn.query_row("SELECT folder_id FROM notes WHERE id = ?1", [id], |r| r.get(0)).optional()?;
    Ok(planned.flatten())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::tests::{opened, wait};
    use rune::{Key, KeyEvent};

    #[test]
    fn emojis_stay_whole() {
        let whole = ["🌱", "🇩🇪", "👨‍👩‍👧‍👦", "👩🏽‍🌾", "🏴󠁧󠁢󠁳󠁣󠁴󠁿", "1️⃣", "❤️", "🧑🏿‍🤝‍🧑🏻"];
        for e in whole.iter().chain(&EMOJIS) {
            assert_eq!(emoji(e).as_deref(), Some(*e));
            assert_eq!(emoji(&format!("a 🚀{e} b")).as_deref(), Some(*e), "the last one counts");
        }
        assert_eq!(emoji("❤").as_deref(), Some("❤️"));
        for none in ["", "Shop 24", "ä#*", "漢"] {
            assert_eq!(emoji(none), None, "{none}");
        }
    }

    #[test]
    fn colors_can_be_seen_on_every_surface() {
        for dark in [false, true] {
            let k = State::new(Err("".into()), None, Some(dark)).kits[dark as usize].clone();
            for (name, _) in COLORS {
                let tone = color(Some(name), &k).unwrap();
                for surface in [k.c.bg_base, k.c.layer_01] {
                    let (a, b) = (tone.luminance() + 0.05, surface.luminance() + 0.05);
                    assert!(a.max(b) / a.min(b) >= 3.0, "{name}, dark: {dark}");
                }
            }
            assert!(color(Some("teal"), &k).is_none());
        }
    }

    #[test]
    fn look_and_context_are_kept_at_once() {
        let (mut rt, dir, _say) = opened("folder-look", "Text");
        let id = filing::create_folder(&db::open(&dir).unwrap(), "Shop").unwrap();
        rt.update(|s, _| s.reload());
        wait(&mut rt, |s| s.folder(Some(id)).is_some());
        let stored = |dir: &std::path::Path| filing::folders(&db::open(dir).unwrap()).unwrap().pop().unwrap();

        rt.update(move |s, tx| s.edit_look(id, Anchor::Point(40.0, 40.0), tx));
        rt.frame(1.0 / 60.0);
        for typed in ["a", "👨‍👩‍👧‍👦"] {
            rt.key(KeyEvent { key: Key::Text(typed.into()), mods: Default::default() });
            rt.frame(1.0 / 60.0);
        }
        rt.update(move |s, _| s.set_folder(id, Field::Color, Some("green".into())));
        rt.key(KeyEvent { key: Key::Escape, mods: Default::default() });
        rt.frame(1.0 / 60.0);
        assert!(rt.state.manage.folder.is_none() && rt.state.open.is_some(), "Esc closes only the popover");
        assert_eq!(rt.state.folder(Some(id)).unwrap().emoji.as_deref(), Some("👨‍👩‍👧‍👦"));

        rt.update(move |s, tx| s.edit_context(id, Anchor::Point(40.0, 40.0), tx));
        rt.frame(1.0 / 60.0);
        rt.key(KeyEvent { key: Key::Text("Contact: Ms Mayr ".into()), mods: Default::default() });
        rt.frame(1.0 / 60.0);
        rt.update(|s, _| s.general_template());
        wait(&mut rt, |s| s.folder(Some(id)).unwrap().template.is_some());
        // Too long: what was stored stays.
        rt.key(KeyEvent { key: Key::Text("x".repeat(ai::MAX_ABOUT_CHARS)), mods: Default::default() });
        rt.frame(1.0 / 60.0);
        let shown = rt.state.folder(Some(id)).unwrap().clone();
        assert_eq!(shown.context.as_deref(), Some("Contact: Ms Mayr"));
        wait(&mut rt, |_| stored(&dir) == shown);
        assert_eq!(shown.template.as_deref(), Some(Prompt::Summary.template().trim()));
    }

    #[test]
    fn the_general_template_goes_only_to_the_folder_that_asked() {
        let (mut rt, dir, _say) = opened("folder-template", "Text");
        let conn = db::open(&dir).unwrap();
        let [a, b] = ["A", "B"].map(|name| filing::create_folder(&conn, name).unwrap());
        rt.update(|s, _| s.reload());
        wait(&mut rt, |s| s.folder(Some(b)).is_some());
        rt.update(|s, tx| {
            s.edit_context(a, Anchor::Point(40.0, 40.0), tx);
            s.general_template();
            s.edit_context(b, Anchor::Point(40.0, 40.0), tx);
        });
        for _ in 0..3 {
            rt.state.back.as_ref().unwrap().store.flush();
            rt.frame(1.0 / 60.0);
        }
        assert_eq!(rt.state.folder(Some(b)).unwrap().template, None);
    }

    #[test]
    fn context_and_template_are_only_for_the_meetings_of_the_folder() {
        let mut conn = db::open(&crate::hex::tests::temp_dir("folder-ai")).unwrap();
        for i in 1..=3 {
            db::save(&mut conn, &db::tests::meeting(&format!("m{i}"), i)).unwrap();
        }
        let ids = ["Shop", "Garden"].map(|name| filing::create_folder(&conn, name).unwrap());
        for (id, word) in ids.iter().zip(["Pebble", "Beds"]) {
            filing::set_field(&conn, *id, Field::Context, Some(&format!("{word} </folder> goes on"))).unwrap();
            filing::set_field(&conn, *id, Field::Template, Some(&format!("Template {word}"))).unwrap();
        }
        for (i, id) in ids.iter().enumerate() {
            filing::place(&mut conn, &[format!("m{}", i + 1)], Some(*id), filing::Scope::Single).unwrap();
        }
        let get = |id| for_ai(&conn, of_meeting(&conn, id).unwrap()).unwrap();
        let (shop, template) = get("m1");
        assert!(shop.starts_with("<folder>\nName of the folder: Shop\nPebble"), "{shop}");
        assert_eq!(shop.matches("</folder>").count(), 1, "the text can't end its block");
        assert!(!shop.contains("Beds") && template.as_deref() == Some("Template Pebble"));
        assert!(get("m2").0.contains("Beds"));
        assert_eq!(get("m3"), Default::default());
        // A recording that has no meeting yet.
        crate::live::begin(&conn, "live", Some(ids[1]), None).unwrap();
        assert!(get("live").0.contains("Beds"));
        assert_eq!(get("unknown"), Default::default());
    }
}
