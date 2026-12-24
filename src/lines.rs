//! The text of a page as it is drawn: one column of signs that says where a line comes from, the time of its passage
//! in the margin, and what unfolds between two lines. All of that is laid out around the text and never part of it,
//! so it can't be saved, copied or sent anywhere.

use std::cell::RefCell;
use std::cmp::Reverse;
use std::collections::HashMap;
use std::ops::Range;

use rune::{
    Anim, Block, Color, Cx, El, Icon, InlineImage, LineLayout, Pixels, RichStyle, Side, Span, SpanStyle, TextEdit,
    TextHighlight, TextStyle, Tx, col, el, row, text, text_input,
};
use rune_kit::{Kit, glyphs};

use crate::db::Segment;
use crate::detail::{self, DOC, LIT, Open, QUOTE, doc_key, line_icon};
use crate::manage::{pressed_chip, small};
use crate::summary::{self, Source};
use crate::ui::{Axis, BODY, COLUMN, HEADING, State, TIME, clock};
use crate::{listen, live, moment, steps};

/// Signs stand at the left edge of the title, text begins this far to the right of it.
pub const INDENT: f32 = 26.0;
/// Kept free at the right for what closes the unfolded passages.
const ASIDE: f32 = 24.0;
/// Between two lines, half of it belongs to each.
const GAP: f32 = 8.0;
const SAID: TextStyle = TextStyle::new(13.0, 400.0).lh(20.0);

static TASK: Icon = line_icon(
    "task",
    r#"<rect x="0.7" y="0.7" width="14.6" height="14.6" rx="4.3" stroke="currentColor" stroke-width="1.4"/>"#,
);
static TASK_DONE: Icon = line_icon(
    "task-done",
    r##"<mask id="m"><rect width="16" height="16" fill="#fff"/><path d="M4.7 8.3L7 10.6L11.4 5.7" stroke="#000" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round"/></mask><rect width="16" height="16" rx="5" fill="currentColor" mask="url(#m)"/>"##,
);

/// Above a heading.
pub fn above_heading(axis: Axis) -> f32 {
    if axis.narrow { 26.0 } else { 32.0 }
}

/// What stands in front of a line.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Sign {
    None,
    /// By the AI, with the level of its list.
    Dot(u8),
    /// By the user.
    Own,
    Number(u32, bool),
}

struct Line {
    range: Range<usize>,
    block: Block,
    sign: Sign,
    /// Its first reference.
    source: Option<String>,
}

/// What a line rests on, unfolded below it. Halves of a line that was split have the same reference, so it takes its
/// place among those as well.
#[derive(PartialEq, Eq, Hash)]
pub struct Passage {
    pub id: String,
    nth: usize,
    count: usize,
}

impl Passage {
    /// `line`: any place in it.
    pub fn of(doc: &TextEdit, line: usize, id: &str) -> Self {
        let start = summary::paragraph(doc, line).start;
        let same = || doc.pills().filter(|(_, other)| *other == id);
        Passage { id: id.to_owned(), nth: same().filter(|(r, _)| r.start < start).count(), count: same().count() }
    }

    /// With one more or one less of them, nobody knows which one it was.
    pub fn still(&self, doc: &TextEdit) -> bool {
        doc.pills().filter(|(_, id)| *id == self.id).count() == self.count
    }
}

fn lines(doc: &TextEdit, own: impl Fn(usize) -> bool) -> Vec<Line> {
    let mut pills: HashMap<usize, Vec<(usize, String)>> = HashMap::new();
    let paragraphs = doc.paragraphs();
    for (range, id) in doc.pills() {
        let line = paragraphs.partition_point(|p| p.range.end < range.start);
        pills.entry(line).or_default().push((range.start, id.to_owned()));
    }
    let mut counts = [0; 256];
    paragraphs
        .into_iter()
        .map(|p| {
            let pills = pills.remove(&p.index).unwrap_or_default();
            // A checkbox or a flag is a sign itself.
            let marked = pills.iter().any(|(at, id)| *at == p.range.start && !id.starts_with('q'));
            let blank = doc.text[p.range.clone()].replace(summary::LABEL, "").trim().is_empty();
            let own = own(p.range.start);
            let sign = match p.block {
                Block::Numbered(level) => {
                    counts[level as usize + 1..].fill(0);
                    counts[level as usize] += 1;
                    Sign::Number(counts[level as usize], own)
                }
                _ => {
                    counts.fill(0);
                    match p.block {
                        Block::Paragraph | Block::Bullet(_) if marked || blank => Sign::None,
                        Block::Paragraph | Block::Bullet(_) if own => Sign::Own,
                        Block::Paragraph => Sign::Dot(0),
                        Block::Bullet(level) => Sign::Dot(level),
                        _ => Sign::None,
                    }
                }
            };
            let source = pills.into_iter().map(|(_, id)| id).find(|id| id.starts_with('q'));
            Line { range: p.range, block: p.block, sign, source }
        })
        .collect()
}

/// Where the text of a line begins, so that all of it stands in one column.
fn layout(line: &Line, marked: bool, notes: bool) -> LineLayout {
    let at = |first_line_x, wrap_x| LineLayout { first_line_x, wrap_x, nowrap: false };
    match line.block {
        Block::Paragraph if marked => at(0.0, INDENT),
        Block::Paragraph if notes => at(0.0, 0.0),
        Block::Paragraph => at(INDENT, INDENT),
        // Its own indentation is 20 for each level.
        Block::Bullet(_) | Block::Numbered(_) => at(INDENT - 20.0, INDENT - 20.0),
        _ => LineLayout::default(),
    }
}

/// `width`: of the card the reading column is centered in.
pub fn editor(s: &State, open: &Open, (axis, width): (Axis, f32), k: &Kit, cx: &Cx<State>) -> El {
    let input = |input: El| {
        input
            .placeholder(
                match open.notes {
                    true if live::is_event(&open.id) => "Notes to prepare…",
                    true => "Write notes…",
                    false => "Your notes",
                },
                k.c.text_faint,
            )
            .return_inserts_newline(true)
            .line_home_end(true)
            .on_edit_opt(|s: &mut State| s.open.as_mut().map(|o| &mut o.doc))
            .on_input_change(|s: &mut State, tx: &mut Tx| s.doc_edited(tx))
            .on_key_preview(doc_key)
            // Cutting takes the references along, as it usually is for moving a line.
            .on_input_copy(|s: &mut State, cut, _: &mut Tx| {
                let doc = &s.open.as_ref().filter(|o| !cut && !o.doc.has_extra_carets())?.doc;
                let (start, end) = doc.range();
                Some(summary::copied(doc, start..end))
            })
            .on_input_paste(|s: &mut State, content, tx: &mut Tx| {
                let Some(open) = s.open.as_mut().filter(|_| content.has_own_pills()) else { return false };
                open.doc.paste_html_with_pills(&summary::pasted(content.html().unwrap_or_default()), content.text());
                s.doc_edited(tx);
                true
            })
            .on_pill_press(|s: &mut State, id, at, tx| {
                if let Some(at) = moment::parse(id) {
                    s.go_to_moment(at, tx);
                    return true;
                }
                let reference = id.starts_with('q');
                tx.text_offset_at(DOC, at.x, at.y, move |s: &mut State, byte, tx| {
                    let Some(byte) = byte else { return };
                    if reference {
                        return s.toggle_sources(byte, tx);
                    }
                    let Some(open) = &mut s.open else { return };
                    if let Some(task) = summary::task_at(&open.doc, byte).filter(|_| !open.notes) {
                        return s.click_task(task, tx);
                    }
                    summary::toggle_todo(&mut open.doc, byte);
                    s.doc_edited(tx);
                });
                true
            })
    };
    // Up to the edges of the card, so that a line answers to the pointer across the full width.
    let side = ((width - COLUMN) / 2.0).max(0.0);
    let (left, right) = (axis.at + side, axis.right + side);
    laid_out(Some(s), &open.doc, open, DOC, axis, k, cx, input)
        .ml(-left)
        .pl(left)
        .mr(-right)
        .pr(right)
        .on_pointer_move_local(|_: &mut State, at, tx: &mut Tx| {
            tx.text_offset_at(DOC, at.window_x, at.window_y, |s: &mut State, byte, _| {
                if let Some(open) = &mut s.open {
                    open.hover = byte;
                }
            });
        })
        .on_hover_change(|s: &mut State, inside, _: &mut Tx| {
            if let Some(open) = s.open.as_mut().filter(|_| !inside) {
                open.hover = None;
            }
        })
}

/// What the AI is writing right now.
pub fn draft(doc: &TextEdit, open: &Open, axis: Axis, k: &Kit, cx: &Cx<State>) -> El {
    laid_out(None, doc, open, "draft", axis, k, cx, |input| input.read_only(true))
}

/// A symbol as an image, as wide as the column of signs: only images take clicks inside text.
fn symbol(icon: &'static Icon, color: Color) -> Pixels {
    thread_local!(static DRAWN: RefCell<HashMap<(&'static str, [u8; 4]), Pixels>> = RefCell::default());
    let byte = |v: f32| (v * 255.0).round() as u8;
    let srgb = |v: f32| if v <= 0.0031308 { v * 12.92 } else { 1.055 * v.powf(1.0 / 2.4) - 0.055 };
    let [r, g, b] = [color.r, color.g, color.b].map(|v| byte(srgb(v)));
    let color = [r, g, b, byte(color.a)];
    let draw = || {
        let svg = format!(
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="26" height="16" viewBox="0 0 26 16" fill="none">{}</svg>"#,
            icon.body
        );
        let options = rune_svg::SvgOptions { current_color: color, ..Default::default() };
        rune_svg::render_svg_rgba(svg.as_bytes(), 52, &options)
            .map_or_else(|_| Pixels::new(), |(w, h, _, rgba)| Pixels::from_rgba(w, h, rgba))
    };
    DRAWN.with_borrow_mut(|drawn| drawn.entry((icon.name, color)).or_insert_with(draw).clone())
}

/// The text with everything around it. `s` is missing where nothing can be done with it yet.
#[allow(clippy::too_many_arguments)]
fn laid_out(
    s: Option<&State>,
    doc: &TextEdit,
    open: &Open,
    key: &'static str,
    axis: Axis,
    k: &Kit,
    cx: &Cx<State>,
    with: impl FnOnce(El) -> El,
) -> El {
    let from_ai = |at| s.is_none() || summary::is_ai(doc, at, &open.ai);
    // On a page of notes everything is the user's, so nothing has to say it and plain text needs no column for signs.
    let notes = s.is_some() && open.notes;
    let mut lines = lines(doc, |at| !notes && !from_ai(at));
    for line in lines.iter_mut().filter(|l| notes && l.block == Block::Paragraph) {
        line.sign = Sign::None;
    }
    // Only those that say so at the end of their line; the others have their suggestion below them.
    let mut added = if s.is_some() { open.linked_tasks() } else { HashMap::new() };
    added.retain(|_, (_, card)| card.is_none());
    let pills: Vec<_> = doc.pills().collect();
    let layouts: Vec<_> = lines
        .iter()
        .map(|l| layout(l, pills.iter().any(|(r, id)| r.start == l.range.start && !id.starts_with('q')), notes))
        .collect();
    let lit = open.lit.iter().filter(|_| s.is_some()).flat_map(|(ranges, _)| ranges);
    let lit = lit.enumerate().map(|(i, r)| {
        let mark = TextHighlight::new(r.clone(), k.c.text_accent.alpha(0.3));
        if i == 0 { mark.key(LIT) } else { mark }
    });
    let (strong, accent) = (k.c.text_muted, k.c.text_accent);
    let input = text_input(doc, BODY)
        .key(key)
        .label(if open.notes { "Notes" } else { "Summary" })
        .w_full()
        .pr(ASIDE)
        .color(k.c.text_base)
        .caret_color(accent)
        .line_layouts(layouts)
        // The signs are drawn by `signs`, as those of the text itself can't differ from line to line.
        .rich_style(RichStyle { marker: Some(Color::TRANSPARENT), link: accent, ..RichStyle::default() })
        .text_highlights(lit)
        .pill_inline_image(move |id| {
            let (icon, color, label) = match id {
                summary::TODO => (&TASK, strong, "To do"),
                summary::DONE => (&TASK_DONE, strong, "Done"),
                _ if moment::parse(id).is_some() => (&moment::FLAG, accent, "Show this moment in the transcript"),
                _ => match added.get(id) {
                    Some((icon, _)) => (*icon, strong, "Next step added"),
                    // The time in the margin stands for it.
                    None => return Some(InlineImage::new(Pixels::new(), 0.01, 1.0, 0.0)),
                },
            };
            Some(InlineImage::new(symbol(icon, color), INDENT, 13.0, 3.0).label(label))
        })
        .pill_copy_text(|id| {
            Some(match id {
                summary::TODO => "☐ ".into(),
                summary::DONE => "☑ ".into(),
                _ => String::new(),
            })
        });
    let done = pills.iter().filter(|(_, id)| *id == summary::DONE);
    let done = done.filter_map(|(r, _)| lines.iter().find(|l| l.range.contains(&r.start)));
    let done = done.map(|l| Span::new(l.range.start, l.range.end).color(k.c.text_muted));
    // The symbol of a next step only wraps together with the word before it.
    let with_word = |start: usize| doc.text[..start].rfind(char::is_whitespace).map_or(0, |i| i + 1);
    let glued = pills.iter().filter(|(_, id)| id.starts_with('q')).map(|(r, _)| with_word(r.start)..r.end);
    let headings: Vec<_> = lines.iter().filter(|l| matches!(l.block, Block::Heading(_))).collect();
    let bold = headings.iter().map(|l| Span::new(l.range.start, l.range.end).weight(HEADING.weight));
    let spans: Vec<_> = bold.chain(done).collect();
    let headings = headings.iter().map(|l| SpanStyle::new(l.range.start, l.range.end).family(HEADING.family));
    let input = input.span_styles(headings.collect::<Vec<_>>());
    let mut input = with(input.spans(spans).no_wrap_ranges(glued.collect::<Vec<_>>()));

    // What stands between the lines. Its height is measured with the text, so nothing overlaps.
    let mut cards = s.map(|s| steps::at_tasks(s, open, axis, k)).unwrap_or_default();
    let shown = |l: &Line| {
        s.is_some() && l.source.as_ref().is_some_and(|id| open.quoted.contains(&Passage::of(doc, l.range.start, id)))
    };
    for (i, line) in lines.iter().enumerate() {
        let below = s.and_then(|s| {
            let quoted = shown(line).then(|| {
                let id = format!("quoted-{i}");
                // Only if it has to: the line that was clicked stays where it is.
                quotes(s, open, line.range.start, axis, k).key(id.clone()).on_mount(move |_: &mut State, tx| {
                    let id = id.clone();
                    tx.read_layout(id.clone(), move |_: &mut State, quoted, tx| {
                        tx.read_layout("dock", move |_: &mut State, dock, tx| {
                            if let (Some(quoted), Some(dock)) = (quoted, dock)
                                && quoted[1] + quoted[3] > dock[1]
                            {
                                tx.instant();
                                tx.scroll_into_view(id);
                            }
                        });
                    });
                })
            });
            let task = summary::task_at(doc, line.range.start).and(line.source.as_ref());
            let steps = task.and_then(|id| cards.remove(id)).unwrap_or_default();
            let any = quoted.is_some() || !steps.is_empty();
            any.then(|| {
                let list = col().grow(1.0).min_w(0.0).mr(-ASIDE).pl(INDENT).pt(4.0).gap(8.0);
                row().w_full().child(list.children(quoted).children(steps))
            })
        });
        let mut space = if below.is_some() { GAP + 4.0 } else { GAP };
        if let Some(below) = below {
            input = input.line_widget_auto(line.range.end, below.key(format!("{key}-in-{i}")));
        }
        space += if shown(line) { 4.0 } else { 0.0 };
        if let Some(next) = lines.get(i + 1) {
            space += if matches!(next.block, Block::Heading(_)) { above_heading(axis) - 4.0 } else { 0.0 };
        }
        // A click in it belongs to the text.
        input = input.line_widget(line.range.end, space, el().inert().key(format!("{key}-after-{i}")));
    }
    let (behind, above) = signs(s, open, &lines, key, axis, k, cx);
    col().key("text-area").child(el().w_full().child(behind).child(input).child(above))
}

/// Everything in front of and behind the lines, where they were laid out. Rune asks for the view again in the same
/// frame if that has moved, so it is never late.
fn signs(s: Option<&State>, open: &Open, lines: &[Line], key: &str, axis: Axis, k: &Kit, cx: &Cx<State>) -> (El, El) {
    let layer = || el().size(0.0, 0.0).absolute(0.0, 0.0).frame_motion(Anim::INSTANT);
    let (mut surfaces, mut behind, mut above) = (layer(), layer(), layer());
    let Some(page) = cx.layout_with(key, |r| (r[0], r[1], r[2])) else { return (behind, above) };
    let place = |key: String| cx.layout_with(&key, |r| (r[1], r[1] + r[3])).map(|(a, b)| (a - page.1, b - page.1));
    let hovered = |l: &Line| open.hover.is_some_and(|at| (l.range.start..=l.range.end).contains(&at));
    let mut top = 0.0;
    // Lines of the user that follow each other share one stroke.
    let mut stroke: Option<(usize, f32, f32)> = None;
    let mut strokes = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        let Some(after) = place(format!("{key}-after-{i}")) else { break };
        let unfolded = place(format!("{key}-in-{i}"));
        let bottom = unfolded.map_or(after.0, |u| u.0);
        match &mut stroke {
            Some((_, _, to)) if line.sign == Sign::Own => *to = bottom,
            _ if line.sign == Sign::Own => {
                strokes.extend(stroke.take());
                stroke = Some((i, top, bottom));
            }
            _ => strokes.extend(stroke.take()),
        }
        if unfolded.is_some() {
            strokes.extend(stroke.take());
        }
        match line.sign {
            Sign::Dot(level) => {
                let dot = el().size(4.0, 4.0).radius(2.0).fill(k.c.text_muted.alpha(0.6)).inert();
                let dot = dot.absolute(6.0 + 20.0 * level as f32, top + 9.0);
                behind = behind.child(dot.key(format!("sign-{i}")));
            }
            Sign::Number(n, own) => {
                let level = match line.block {
                    Block::Numbered(level) => level as f32,
                    _ => 0.0,
                };
                let color = if own { k.c.text_accent } else { k.c.text_muted };
                let n = row().w(20.0).justify_end().child(text(format!("{n}.")).font(TIME.lh(22.0)).color(color));
                behind = behind.child(n.inert().absolute(20.0 * level, top).key(format!("sign-{i}")));
            }
            Sign::None | Sign::Own => {}
        }
        if let (Some(_), Some(id)) = (s, &line.source) {
            let quoted = open.quoted.contains(&Passage::of(&open.doc, line.range.start, id));
            if quoted {
                let end = place(format!("quoted-{i}")).map_or(after.0, |q| q.1);
                let (left, right) = (if axis.narrow { 62.0 } else { 70.0 }, 12.0);
                let back = el().radius(12.0).fill(k.c.layer_02).inert().absolute(-left, top - 6.0);
                let back = back.w(left + page.2 + right).h(end - top + 10.0);
                surfaces = surfaces.child(back.key(format!("surface-{i}")));
                let close = small(&glyphs::CLOSE, "Close", &format!("quoted-close-{i}"), k);
                let byte = line.range.start;
                let close = close.on_press(move |s: &mut State, tx: &mut Tx| s.toggle_sources(byte, tx));
                above = above.child(close.absolute(page.2 - 16.0, top));
            }
            let time = time_of(open, line, i, quoted, quoted || hovered(line), k);
            let right = -axis.gap;
            let place = row().w(axis.at).h(30.0).justify_end().absolute(right - axis.at, top - 4.0);
            above = above.child(place.child(time).key(format!("said-{i}")));
        }
        top = after.1;
    }
    strokes.extend(stroke);
    for (i, from, to) in strokes {
        let stroke = el().w(3.0).h(to - from - 2.0).radius(1.5).fill(k.c.bg_accent).inert();
        behind = behind.child(stroke.absolute(6.5, from + 1.0).key(format!("sign-{i}")));
    }
    // Below all signs.
    (layer().child(surfaces).child(behind), above)
}

/// When what a line rests on was said. Only shows while one is at the line; its place is always kept.
fn time_of(open: &Open, line: &Line, i: usize, on: bool, shows: bool, k: &Kit) -> El {
    let start = line.source.as_deref().and_then(Source::parse).and_then(|source| {
        let current = matches!(&open.transcript, Some(Ok(t)) if t.version == source.version);
        source.seqs.iter().filter(|_| current).find_map(|seq| open.lines().iter().find(|l| l.seq == *seq))
    });
    let color = if on { k.c.text_accent } else { k.c.text_muted };
    let label = match start {
        Some(l) => {
            text(clock(l.start_ms)).font(TextStyle { weight: if on { 650.0 } else { 400.0 }, ..TIME }).color(color)
        }
        // Removed, or of an earlier transcript, which the unfolded line explains.
        None => rune::icon(&QUOTE, 14.0).color(color),
    };
    let byte = line.range.start;
    let said = start.map_or("References".into(), |l| format!("References, from {}", clock(l.start_ms)));
    let button = row().h(30.0).min_w(44.0).px(6.0).radius(7.0).center_y().justify_end().role("button").focusable(true);
    let button = if on { button } else { k.interactive(button) };
    let button = k.focus_ring(button, 2.0, -2.0).label(said).help("References  ⌘E").help_side(Side::Left).child(label);
    let button = button
        .key(format!("cite-{i}"))
        .preserve_focus_on_press(true)
        .on_press(move |s: &mut State, tx: &mut Tx| s.toggle_sources(byte, tx));
    el().hover_group().child(if shows { button } else { button.group_opacity(0.0, 1.0) })
}

/// The passages a line rests on, right below it.
fn quotes(s: &State, open: &Open, byte: usize, axis: Axis, k: &Kit) -> El {
    let note = |s: &str| text(s.to_owned()).font(SAID).color(k.c.text_muted).wrap().py(4.0);
    let mut list = col().w_full().pb(3.0);
    if !summary::is_ai(&open.doc, byte, &open.ai) && open.written.is_none() {
        list = list.child(note("You changed this line. The references are for the original wording."));
    }
    let sources: Vec<_> = summary::sources_at(&open.doc, byte).iter().filter_map(|(_, id)| Source::parse(id)).collect();
    let current = |source: &&Source| matches!(&open.transcript, Some(Ok(t)) if t.version == source.version);
    let seqs = sources.iter().filter(current).flat_map(|source| &source.seqs);
    let mut said: Vec<&Segment> = seqs.filter_map(|seq| open.lines().iter().find(|l| l.seq == *seq)).collect();
    said.sort_by_key(|l| l.seq);
    said.dedup_by_key(|l| l.seq);
    if !sources.iter().any(|source| current(&source)) {
        return list.child(note(
            "This reference is outdated: the transcript has been recreated since, so the lines can no longer be \
             matched reliably.",
        ));
    }
    if said.is_empty() {
        return list.child(note("You removed the passage this line rests on from the transcript."));
    }
    let longest = said.iter().map(|l| l.speaker.chars().count()).max().unwrap_or(0);
    let names = (longest as f32 * 7.5 + 12.0).clamp(52.0, 120.0);
    let (most, high) = if axis.low { (2, 2) } else { (3, 3) };
    let (said, left) = telling(said, most, s.listening.as_ref().map(|l| l.seq));
    for l in said {
        let quote = quote(s, open, l, (names, high), axis, k);
        list = list.child(quote).children(listen::below(s, l.seq, k).map(|b| b.pl(names)));
    }
    let more = left.first().map(|first| {
        let (id, seq) = (open.id.clone(), first.seq);
        let label = text(format!("{} more in the transcript", left.len())).font(k.ty.ui).color(k.c.text_muted);
        pressed_chip(row().child(label), false, k)
            .key(format!("quoted-more-{seq}"))
            .ml(-8.0)
            .on_press(move |s: &mut State, tx: &mut Tx| s.open(id.clone(), Some(seq), tx))
    });
    list.items_start().children(more)
}

/// What to quote and what is left, both in the order it was said. A line may rest on dozens of statements, which must
/// never bury the summary; the longest say the most, and `playing` always has its button to stop.
fn telling(said: Vec<&Segment>, most: usize, playing: Option<i64>) -> (Vec<&Segment>, Vec<&Segment>) {
    let mut by_length: Vec<_> = said.iter().map(|l| (playing != Some(l.seq), Reverse(l.text.len()), l.seq)).collect();
    by_length.sort_unstable();
    by_length.truncate(most);
    said.into_iter().partition(|l| by_length.iter().any(|(.., seq)| *seq == l.seq))
}

/// A quoted statement of at most `high` lines; a click jumps to the transcript.
fn quote(s: &State, open: &Open, l: &Segment, (names, high): (f32, usize), axis: Axis, k: &Kit) -> El {
    let (id, seq) = (open.id.clone(), l.seq);
    let name =
        text(l.speaker.clone()).font(TextStyle { weight: 600.0, ..SAID }).color(detail::speaker_color(&l.key, k));
    let time = text(clock(l.start_ms)).font(TIME).color(k.c.text_muted).nowrap();
    let left = axis.at + INDENT;
    let time = row().w(axis.at).justify_end().absolute(-axis.gap - 6.0 - left, 4.0).child(time);
    let line = k
        .focus_ring(k.interactive(row().radius(7.0).role("button").focusable(true)), 2.0, 0.0)
        .key(format!("reference-{seq}"))
        .help("Show in the transcript")
        .items_start()
        .py(4.0)
        .px(8.0)
        .ml(-8.0)
        .grow(1.0)
        .min_w(0.0)
        .child(name.truncate().w(names))
        .child(text(l.text.clone()).font(SAID).color(k.c.text_base).wrap().max_lines(high).grow(1.0).min_w(0.0))
        .on_press(move |s: &mut State, tx: &mut Tx| s.open(id.clone(), Some(seq), tx));
    let play = row().w(28.0).pt(3.0).justify_end().children(listen::shown(s, seq, k));
    row().w_full().items_start().child(time).child(line).child(play)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db;
    use crate::ui::tests::{opened, wait, write};
    use rune::{Key, KeyEvent, Mods, Runtime};

    fn frames(rt: &mut Runtime<State>) {
        (0..4).for_each(|_| _ = rt.frame(1.0 / 60.0));
    }

    fn press(rt: &mut Runtime<State>, key: Key, mods: Mods) {
        rt.key(KeyEvent { key, mods });
        frames(rt);
    }

    fn doc(rt: &Runtime<State>) -> &TextEdit {
        &rt.state.open.as_ref().unwrap().doc
    }

    /// Two lines, the first one resting on what was said.
    fn setup(name: &str) -> (Runtime<State>, std::path::PathBuf) {
        let (mut rt, dir, _say) = opened(name, "Text");
        let conn = db::open(&dir).unwrap();
        let version = db::transcript(&conn, "m1").unwrap().version;
        let pill = format!("<span data-pill=\"q{version}:{:x}:0\">{}</span>", summary::hash("First"), summary::LABEL);
        let html = format!("<ul><li>First{pill}</li><li>Second</li></ul><!--ki:-->");
        conn.execute("UPDATE summaries SET html = ?1 WHERE meeting_id = 'm1'", [html]).unwrap();
        rt.update(|s, _| s.reload());
        wait(&mut rt, |s| s.open.as_ref().is_some_and(|o| o.doc.text.contains("Second")));
        frames(&mut rt);
        (rt, dir)
    }

    fn unfold(rt: &mut Runtime<State>) {
        rt.update(|s, tx| s.toggle_sources(0, tx));
        frames(rt);
        assert!(rt.find("reference-0").is_some(), "the passage shows");
    }

    /// What the passage says; nowhere else in these texts.
    const SAID: &str = "Preisnachlass";

    #[test]
    fn what_unfolds_between_the_lines_is_never_part_of_the_text() {
        let (mut rt, dir) = setup("lines-apart");
        let (text, html) = (doc(&rt).text.clone(), doc(&rt).to_html());
        unfold(&mut rt);
        let segment = &rt.state.open.as_ref().unwrap().lines()[0];
        assert!(segment.text.contains(SAID));
        assert_eq!((&doc(&rt).text, doc(&rt).to_html()), (&text, html.clone()));
        // Copied, for the AI and for the search.
        let all = summary::copied(doc(&rt), 0..text.len());
        for out in [all.text().to_owned(), all.html().unwrap().into(), summary::markdown(&html), summary::plain(&html)]
        {
            assert!(out.contains("First") && !out.contains(SAID), "{out}");
        }
        // Written while it is open, and saved.
        let end = text.len();
        rt.update(move |s, _| s.open.as_mut().unwrap().doc.set_caret(end));
        write(&mut rt, " more");
        rt.update(|s, _| s.save());
        let conn = db::open(&dir).unwrap();
        let saved = || db::summary(&conn, "m1").unwrap().html.unwrap();
        wait(&mut rt, |_| saved().contains("Second more"));
        assert!(!saved().contains(SAID), "{}", saved());
        assert!(rt.find("reference-0").is_some(), "writing elsewhere leaves it open");
    }

    #[test]
    fn writing_around_what_is_unfolded_works_as_without_it() {
        // The same keys with and without it lead to the same text and the same cursor.
        let mut results = Vec::new();
        for open in [false, true] {
            let (mut rt, _dir) = setup(&format!("lines-write-{open}"));
            let html = doc(&rt).to_html();
            if open {
                unfold(&mut rt);
            }
            rt.update(|s, tx| {
                s.open.as_mut().unwrap().doc.set_caret(3);
                tx.focus(DOC, false);
            });
            frames(&mut rt);
            let mut seen = Vec::new();
            let shift = Mods { shift: true, ..Mods::default() };
            let cmd = Mods { cmd: true, ..Mods::default() };
            for (key, mods) in [
                (Key::Down, Mods::default()),
                (Key::Up, Mods::default()),
                (Key::Down, shift),
                (Key::Text("x".into()), Mods::default()),
                (Key::Command('z'), cmd),
                (Key::Right, Mods::default()),
            ] {
                press(&mut rt, key, mods);
                seen.push((doc(&rt).text.clone(), doc(&rt).range()));
            }
            rt.update(|s, _| (0..20).for_each(|_| s.open.as_mut().unwrap().doc.undo()));
            assert_eq!(doc(&rt).to_html(), html, "undone letter by letter");
            results.push(seen);
        }
        assert_eq!(results[0], results[1]);
        assert_ne!(results[1][0].1, results[1][1].1, "down goes past it into the next line");
    }

    #[test]
    fn it_closes_with_escape_and_opens_with_a_key() {
        let (mut rt, _dir) = setup("lines-keys");
        write(&mut rt, "");
        rt.update(|s, _| s.open.as_mut().unwrap().doc.set_caret(2));
        let cmd = Mods { cmd: true, ..Mods::default() };
        press(&mut rt, Key::Command('e'), cmd);
        assert!(rt.find("reference-0").is_some());
        press(&mut rt, Key::Escape, Mods::default());
        assert!(rt.find("reference-0").is_none() && rt.state.open.is_some(), "only that closes");
        press(&mut rt, Key::Command('e'), cmd);
        // The time in the margin does the same.
        rt.click("cite-0");
        frames(&mut rt);
        assert!(rt.find("reference-0").is_none());
        // So does Space with the keyboard focus on it.
        rt.update(|_, tx| tx.focus("cite-0", true));
        frames(&mut rt);
        press(&mut rt, Key::Text(" ".into()), Mods::default());
        assert!(rt.find("reference-0").is_some());
        rt.click("quoted-close-0");
        frames(&mut rt);
        assert!(rt.find("reference-0").is_none());
    }

    #[test]
    fn of_two_halves_only_one_unfolds() {
        let (mut rt, _dir) = setup("lines-halves");
        rt.update(|s, _| {
            let doc = &mut s.open.as_mut().unwrap().doc;
            *doc = summary::load(&format!("<ul><li>Above</li></ul>{}", doc.to_html()));
        });
        write(&mut rt, "");
        let caret = |rt: &mut Runtime<State>, before: &str| {
            let at = doc(rt).text.find(before).unwrap();
            rt.update(move |s, _| s.open.as_mut().unwrap().doc.set_caret(at));
        };
        let shown = |rt: &Runtime<State>| -> Vec<usize> {
            (0..6).filter(|i| rt.find(&format!("quoted-{i}")).is_some()).collect()
        };
        caret(&mut rt, "rst");
        press(&mut rt, Key::Enter, Mods::default());
        assert!(rt.find("cite-1").is_some() && rt.find("cite-2").is_some(), "both have the reference");
        // The cursor is in the second one.
        press(&mut rt, Key::Command('e'), Mods { cmd: true, ..Mods::default() });
        assert_eq!(shown(&rt), [2]);
        rt.click("cite-1");
        frames(&mut rt);
        assert_eq!(shown(&rt), [1, 2]);
        rt.click("cite-1");
        frames(&mut rt);
        assert_eq!(shown(&rt), [2]);
        // It moves along with what is written above it.
        caret(&mut rt, "Above");
        press(&mut rt, Key::Text("New".into()), Mods::default());
        press(&mut rt, Key::Enter, Mods::default());
        assert_eq!(shown(&rt), [3], "{:?}", doc(&rt).text);
        // The other half is gone: nobody knows which one was meant.
        let (from, to) = (doc(&rt).text.find("Fi").unwrap(), doc(&rt).text.find("rst").unwrap());
        rt.update(move |s, _| s.open.as_mut().unwrap().doc.set_selection(from, to));
        press(&mut rt, Key::Backspace, Mods::default());
        assert_eq!(shown(&rt), [0; 0], "{:?}", doc(&rt).text);
    }

    #[test]
    fn the_line_one_clicks_stays_where_it_is() {
        let (mut rt, dir) = setup("lines-still");
        let conn = db::open(&dir).unwrap();
        let version = db::transcript(&conn, "m1").unwrap().version;
        let line = |i: usize| {
            let line = format!("Point {i}");
            format!("<li>{line}<span data-pill=\"q{version}:{:x}:0\">\u{2060}</span></li>", summary::hash(&line))
        };
        let html = format!("<ul>{}</ul><!--ki:-->", (0..60).map(line).collect::<String>());
        conn.execute("UPDATE summaries SET html = ?1 WHERE meeting_id = 'm1'", [html]).unwrap();
        rt.update(|s, _| s.reload());
        wait(&mut rt, |s| s.open.as_ref().is_some_and(|o| o.doc.text.contains("Point 59")));
        frames(&mut rt);
        let y = |rt: &Runtime<State>, i: usize| rt.find(&format!("cite-{i}")).unwrap().1;
        let click = |rt: &mut Runtime<State>, i: usize| {
            let before = y(rt, i);
            rt.click(&format!("cite-{i}"));
            (0..30).for_each(|_| _ = rt.frame(1.0 / 60.0));
            assert!((y(rt, i) - before).abs() < 1.0, "line {i} went from {before} to {}", y(rt, i));
        };
        click(&mut rt, 0);
        click(&mut rt, 0);
        click(&mut rt, 0);
        click(&mut rt, 3);
        // And further down.
        rt.update(|_, tx| {
            tx.instant();
            tx.scroll_to_y(crate::detail::page_key("m1"), 300.0);
        });
        (0..30).for_each(|_| _ = rt.frame(1.0 / 60.0));
        let seen: Vec<_> = (4..60).filter(|i| (100.0..400.0).contains(&y(&rt, *i))).collect();
        click(&mut rt, seen[0]);
        click(&mut rt, seen[1]);
        click(&mut rt, seen[0]);
        // One that would unfold below the edge comes into view.
        let height = rt.find("ask-box").unwrap().1;
        let last = (6..60).rfind(|i| y(&rt, *i) < height - 40.0).unwrap();
        rt.click(&format!("cite-{last}"));
        (0..30).for_each(|_| _ = rt.frame(1.0 / 60.0));
        assert!(rt.find(&format!("quoted-{last}")).is_some_and(|q| q.1 + 20.0 < height));
    }

    #[test]
    fn a_line_that_rests_on_a_lot_never_buries_the_text() {
        let (mut rt, dir) = setup("lines-many");
        let mut m = db::tests::meeting("m1", 1_767_260_000_000);
        // Every other one says nothing, and three say the most.
        let said = |i: usize| match i {
            5 | 20 | 33 => "This is a long statement about the kitchen. ".repeat(40),
            _ if i.is_multiple_of(2) => "Yes, right.".into(),
            _ => "This is a long statement about the kitchen. ".repeat(20),
        };
        let line = |i: usize| db::NewSegment {
            source: db::ME,
            speaker: None,
            start_ms: i as i64 * 10_000,
            end_ms: i as i64 * 10_000 + 9_000,
            text: said(i),
        };
        m.segments = (0..40).map(line).collect();
        m.source_stamp = "many".into();
        let mut conn = db::open(&dir).unwrap();
        db::save(&mut conn, &m).unwrap();
        let version = db::transcript(&conn, "m1").unwrap().version;
        let all: Vec<_> = (0..40).map(|i| i.to_string()).collect();
        let pill =
            format!("<span data-pill=\"q{version}:{:x}:{}\">\u{2060}</span>", summary::hash("First"), all.join(","));
        let html = format!("<ul><li>First{pill}</li><li>Second</li></ul><!--ki:-->");
        conn.execute("UPDATE summaries SET html = ?1 WHERE meeting_id = 'm1'", [html]).unwrap();
        rt.update(|s, tx| {
            s.close();
            s.open("m1".into(), None, tx);
        });
        wait(&mut rt, |s| s.open.as_ref().is_some_and(|o| o.lines().len() == 40 && o.doc.text.contains("Second")));
        let shown = |rt: &Runtime<State>| -> Vec<usize> {
            (0..40).filter(|i| rt.find(&format!("reference-{i}")).is_some()).collect()
        };
        for (size, expected) in [((1080.0, 720.0), vec![5, 20, 33]), ((480.0, 400.0), vec![5, 20])] {
            rt.set_viewport(size, 1.0);
            rt.update(|s, tx| {
                s.close_sources(tx);
                s.toggle_sources(0, tx);
            });
            frames(&mut rt);
            assert_eq!(shown(&rt), expected, "the longest, in their order");
            let (tell, told) = std::sync::mpsc::channel();
            rt.update(move |_, tx| {
                tx.read_layout("quoted-0", move |_: &mut State, at, _| tell.send(at.unwrap()[3]).unwrap());
            });
            frames(&mut rt);
            let height: f32 = told.recv().unwrap();
            assert!(height < size.1 / 2.0, "{height} of {}", size.1);
        }
        // The rest is where it was said.
        assert!(!rt.state.transcript_open);
        rt.click("quoted-more-0");
        wait(&mut rt, |s| s.transcript_open && s.open.as_ref().is_some_and(|o| o.marked.is_some_and(|m| m.0 == 0)));
    }

    #[test]
    fn what_plays_is_always_quoted() {
        let said: Vec<_> = ["Yes", "A longer one", "Longer than that", "Hm"].iter().zip(0..).collect();
        let said: Vec<_> = said
            .into_iter()
            .map(|(t, seq)| Segment { seq, key: "me".into(), speaker: "Me".into(), start_ms: seq, text: t.to_string() })
            .collect();
        let of = |playing| {
            let (shown, left) = telling(said.iter().collect(), 2, playing);
            [shown, left].map(|l| l.iter().map(|l| l.seq).collect::<Vec<_>>())
        };
        assert_eq!(of(None), [[1, 2], [0, 3]]);
        assert_eq!(of(Some(3)), [[2, 3], [0, 1]]);
        assert_eq!(of(Some(9)), [[1, 2], [0, 3]], "of another line");
    }

    #[test]
    fn every_line_has_the_sign_of_who_wrote_it() {
        let html = "<h3>Head</h3><ul><li>By Claude</li><li>Mine</li></ul><p><span data-pill=\"todo\">\u{2060}</span>Task</p>\
                    <ol><li>One</li><li>Two</li></ol><p></p>";
        let edit = summary::load(html);
        let own = |at: usize| edit.text[at..].starts_with("Mine") || edit.text[at..].starts_with("Two");
        let signs: Vec<_> = lines(&edit, own).into_iter().map(|l| l.sign).collect();
        let numbers = [Sign::Number(1, false), Sign::Number(2, true)];
        assert_eq!(signs[..4], [Sign::None, Sign::Dot(0), Sign::Own, Sign::None]);
        assert_eq!(signs[4..6], numbers);
    }
}
