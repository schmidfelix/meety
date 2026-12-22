//! Copying summaries and answers: formatted for mail and documents, and as Markdown for everything else. References
//! only mean something inside Meety and stay behind.

use rune::{ClipboardContent, El, KeyEvent, LiveRegion, Tx, text};
use rune_kit::{ControlSize, IconButton, IconButtonVariant, Kit, glyphs};
use rune_markdown::{Event, Options, Parser, Tag, TagEnd};

use crate::chat;
use crate::connectors;
use crate::summary;
use crate::ui::State;

/// What was copied: the text of the open page, otherwise the answer with this key.
pub const PAGE: &str = "copy-page";
const SECONDS: f64 = 1.6;

/// Surrounds the label of a reference in an answer, so that it can be told from the text when part of an answer is
/// copied. Beginning and end differ, as a selection may begin in the middle of one.
const BEGIN: &str = "\u{2060}";
const END: &str = "\u{2060}\u{2060}";

/// A reference as a link in Markdown.
pub fn mark(label: &str, url: &str) -> String {
    format!("[{BEGIN}{label}{END}](<{url}>)")
}

/// The answer as it is shown, but without references and without what Meety added below.
pub fn without_marks(answer: &str) -> String {
    let answer = connectors::without_asked(answer).replace(&format!(" {}", chat::DELETED), "");
    let (open, mut out, mut rest) = (format!("[{BEGIN}"), String::new(), answer.as_str());
    while let Some((before, mark)) = rest.split_once(&open) {
        out += before.trim_end_matches(' ');
        rest = mark.split_once(">)").map_or("", |(_, rest)| rest);
    }
    out + rest
}

/// Part of an answer as it was selected.
fn selected(text: &str) -> String {
    let (mut out, mut rest) = (String::new(), text);
    while let Some((before, after)) = rest.split_once(BEGIN) {
        rest = match after.strip_prefix(BEGIN) {
            // Began in the middle of a label.
            Some(after) => after,
            None => {
                out += before.trim_end_matches(' ');
                after.split_once(END).map_or("", |(_, rest)| rest)
            }
        };
    }
    out += rest;
    out.trim_end().to_owned()
}

fn html(markdown: &str) -> String {
    let escaped = |s: &str| s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
    let name = |tag: &TagEnd| match tag {
        TagEnd::Paragraph => "p".into(),
        TagEnd::Heading(level) => format!("h{}", *level as usize),
        TagEnd::BlockQuote(_) => "blockquote".into(),
        TagEnd::CodeBlock => "pre".into(),
        TagEnd::List(true) => "ol".into(),
        TagEnd::List(false) => "ul".into(),
        TagEnd::Item => "li".into(),
        TagEnd::Table => "table".into(),
        TagEnd::TableHead | TagEnd::TableRow => "tr".into(),
        TagEnd::TableCell => "td".into(),
        TagEnd::Emphasis => "em".into(),
        TagEnd::Strong => "strong".into(),
        TagEnd::Strikethrough => "s".into(),
        // Links are never the AI's own.
        _ => String::new(),
    };
    let mut out = String::new();
    for event in Parser::new_ext(markdown, Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH) {
        out += &match event {
            Event::Start(Tag::List(Some(start))) => format!("<ol start=\"{start}\">"),
            Event::Start(tag) => match name(&tag.to_end()) {
                name if name.is_empty() => name,
                name => format!("<{name}>"),
            },
            Event::End(tag) => match name(&tag) {
                name if name.is_empty() => name,
                name => format!("</{name}>"),
            },
            Event::Code(text) => format!("<code>{}</code>", escaped(&text)),
            Event::SoftBreak => "\n".into(),
            Event::HardBreak => "<br>".into(),
            Event::Rule => "<hr>".into(),
            Event::Text(text) | Event::Html(text) | Event::InlineHtml(text) => escaped(&text),
            _ => String::new(),
        };
    }
    out
}

fn answer(answer: &str) -> ClipboardContent {
    let markdown = without_marks(answer);
    let html = html(&markdown);
    // What `Links::resolve` took the power of; in plain text it can do no harm.
    let plain = markdown.replace("  \n", "\n").replace("]\\(", "](").replace("]\\:", "]:").replace("\\<", "<");
    ClipboardContent::new(plain).with_html(html)
}

/// Copying a selection within an answer leaves out the references.
pub fn selectable(answer: El) -> El {
    answer.selection_copy(|selection| Some(selected(selection.text()))).selection_copy_html(|_| None)
}

impl State {
    /// Copies the summary or the notes that are shown.
    fn copy_page(&mut self, tx: &mut Tx) {
        let Some(open) = self.open.as_ref().filter(|o| !o.is_blank()) else { return };
        let content = summary::copied(&open.doc, 0..open.doc.text.len());
        self.copy(PAGE.into(), content, tx);
    }

    pub fn copy(&mut self, key: String, content: ClipboardContent, tx: &mut Tx) {
        let until = tx.clock() + SECONDS;
        self.copied = Some((key, until));
        tx.wake_at(until);
        tx.instant();
        tx.copy_rich(content);
        tx.announce("Copied", LiveRegion::Polite);
    }

    /// Runs every frame. `true`: something changed.
    pub fn copied_faded(&mut self, now: f64) -> bool {
        self.copied.take_if(|(_, until)| now >= *until).is_some()
    }
}

pub fn on_key(s: &mut State, ev: &KeyEvent, tx: &mut Tx) -> bool {
    if !ev.is_command('c') || !ev.mods.shift {
        return false;
    }
    match s.answer_to_copy() {
        Some((key, text)) => s.copy(key, answer(&text), tx),
        None => s.copy_page(tx),
    }
    true
}

/// Copies the page, or the answer with this key. For a moment it says that it did.
pub fn button(s: &State, key: &str, source: Option<std::sync::Arc<str>>, k: &Kit) -> El {
    if s.copied.as_ref().is_some_and(|(copied, _)| copied == key) {
        let label = text("Copied").font(k.ty.ui).color(k.c.text_muted);
        let icon = rune::icon(&glyphs::CHECK, 16.0).color(k.c.text_accent);
        return rune::row().key(key.to_owned()).h(28.0).px(6.0).gap(6.0).center_y().child(icon).child(label);
    }
    let (size, help) = if source.is_some() {
        (ControlSize::Regular, "Copy answer  ⇧⌘C")
    } else {
        (ControlSize::Large, "Copy  ⇧⌘C")
    };
    let icon = IconButton::new(&glyphs::COPY).variant(IconButtonVariant::GhostMuted).control_size(size).help(help);
    let id = key.to_owned();
    icon.build(k).key(key.to_owned()).on_press(move |s: &mut State, tx: &mut Tx| match &source {
        Some(text) => s.copy(id.clone(), answer(text), tx),
        None => s.copy_page(tx),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::tests::{opened, wait, write};
    use rune::{Key, Mods, Runtime};

    #[test]
    fn answers_are_copied_without_references() {
        let (a, b) = (mark("Beds \\[new\\] · 0:05", "meety:m1/0"), mark("0:09", "meety:m1/3"));
        let shown = format!(
            "**Beds** cost 5 < 6 & more. {a} {b}\n\n1. Dig {a}\n2. Sow\n   - *Soon* {b}\n\n| A | B |\n|---|---|\n| 1 | 2 |\n\n\
             [x]\\(http://a.example) {}\n\n*Also searched: Missive*",
            chat::DELETED
        );
        let copy = answer(&shown);
        let want = "**Beds** cost 5 < 6 & more.\n\n1. Dig\n2. Sow\n   - *Soon*\n\n| A | B |\n|---|---|\n| 1 | 2 |\n\n[x](http://a.example)";
        assert_eq!(copy.text().trim_end(), want);
        assert_eq!(
            copy.html().unwrap(),
            "<p><strong>Beds</strong> cost 5 &lt; 6 &amp; more.</p><ol start=\"1\"><li>Dig</li><li>Sow<ul><li><em>Soon\
             </em></li></ul></li></ol><table><tr><td>A</td><td>B</td></tr><tr><td>1</td><td>2</td></tr></table>\
             <p>[x](http://a.example)</p>"
        );
        // What a selection holds is the text as drawn.
        let drawn = |label: &str| format!("{BEGIN}{label}{END}");
        assert_eq!(selected(&format!("Dig. {} {}\nSow {}", drawn("0:05"), drawn("0:09"), drawn("x"))), "Dig.\nSow");
        assert_eq!(selected(&format!("05{END} and {} then{BEGIN}0:", drawn("0:09"))), " and then");
        assert_eq!(selected("Plain [text] "), "Plain [text]");
    }

    #[test]
    fn the_shortcut_copies_what_is_being_looked_at() {
        let (mut rt, _dir, _say) =
            opened("kopieren", "Preis <strong>42</strong><span data-pill=\"q1:1:0\">\u{2060}</span>");
        let key = |rt: &mut Runtime<State>, key: Key, shift: bool| {
            let cmd = matches!(key, Key::Command(_));
            rt.key(KeyEvent { key, mods: Mods { cmd, shift, ..Mods::default() } });
            rt.frame(1.0 / 60.0);
            rt.take_copy_request().map(|c| c.to_string())
        };
        assert_eq!(key(&mut rt, Key::Command('c'), true).unwrap(), "Preis 42");
        assert_eq!(rt.state.copied.as_ref().unwrap().0, PAGE);
        wait(&mut rt, |s| s.copied.is_none());
        // Only the selection, as everywhere.
        write(&mut rt, "!");
        rt.update(|s, _| s.open.as_mut().unwrap().doc.set_selection(0, 5));
        assert_eq!(key(&mut rt, Key::Command('c'), false).unwrap(), "Preis");
        assert_eq!(key(&mut rt, Key::Command('c'), true).unwrap(), "Preis 42!");

        key(&mut rt, Key::Command('j'), false);
        key(&mut rt, Key::Text("How much?".into()), false);
        key(&mut rt, Key::Enter, false);
        wait(&mut rt, answered);
        assert_eq!(key(&mut rt, Key::Command('c'), true).unwrap(), "Yes.");
        // Back in the text, that is what counts again.
        rt.update(|_, tx| tx.focus(crate::detail::DOC, false));
        rt.frame(1.0 / 60.0);
        assert_eq!(key(&mut rt, Key::Command('c'), true).unwrap(), "Preis 42!");
    }

    fn answered(s: &State) -> bool {
        s.floating_talk().is_some_and(|t| t.answered())
    }
}
