//! The two pages before the setup of Hex that say what Meety is. Their pictures are made of what the app itself is made
//! of: lines of a transcript, a summary, a passage that unfolds. All of it is invented and hidden from accessibility.

use std::rc::Rc;

use rune::{Anim, Curve, Easing, Edge, El, Transition, col, el, icon, row, text};
use rune_kit::Kit;

use crate::chat::SEND;
use crate::db;
use crate::detail::{BOX, SAID, speaker_color};
use crate::ui::{BODY, CARD_RADIUS, FACTS, FIGURE, HEADING, TIME, tones};

/// How large the pictures are drawn. With less room, they are drawn smaller as a whole.
const SIZE: (f32, f32) = (560.0, 304.0);
/// Fast at first and then settling, for all that comes in here and in the window around it.
pub const EASE: Easing = Easing::cubic(0.23, 1.0, 0.32, 1.0);
/// Any smaller, nobody can read them.
const LEAST: f32 = 0.6;

/// Title, what stands below it, and in small what one should know as well.
pub fn words(step: usize) -> (&'static str, &'static str, Option<&'static str>) {
    match step {
        0 => (
            "Welcome to Meety",
            "Hex records your calls on this Mac. Meety turns them into notes you can read, search and ask about, and picks out \
             who does what.",
            None,
        ),
        _ => (
            "Notes you can check",
            "A line of the summary leads back to what was said, and what you write yourself stays marked as yours. Ask \
             about one meeting, or about all of them.",
            Some(
                "Claude writes the summaries, through the claude program on this Mac. For that, transcripts are sent to \
                 Anthropic, but only once you agree.",
            ),
        ),
    }
}

/// `None`: there is no room.
fn scale((width, height): (f32, f32)) -> Option<f32> {
    let scale = ((width - 32.0) / SIZE.0).min((height - 28.0) / SIZE.1).min(1.0);
    (scale >= LEAST).then_some(scale)
}

/// What the pictures lie on. `round`: the upper corners.
pub fn ground(size: (f32, f32), round: f32, k: &Kit) -> Option<El> {
    scale(size)?;
    let ground = el().absolute(0.0, 0.0).w(size.0).h(size.1).corners([round, round, 0.0, 0.0]);
    Some(ground.fill(tones(k).zone).inert().a11y_hidden().key("setup-ground"))
}

/// `still`: everything is simply there.
pub fn picture(step: usize, size: (f32, f32), still: bool, k: &Rc<Kit>) -> Option<El> {
    let scale = scale(size)?;
    let drawn = if step == 0 { call(still, k) } else { passage(still, k) };
    let drawn = drawn.w(SIZE.0).h(SIZE.1).scale(scale);
    let drawn = drawn.absolute((size.0 - SIZE.0) / 2.0, (size.1 - SIZE.1) / 2.0);
    Some(el().w_full().h(size.1).inert().a11y_hidden().child(drawn).key(format!("picture-{step}")))
}

/// Comes in once, `after` so many seconds, and then rests.
fn comes(e: El, from: Transition, after: f32, still: bool) -> El {
    if still {
        return e;
    }
    let motion = Curve::tween(0.28, EASE);
    e.transition(from).transition_motion(motion, Anim::INSTANT).enter_in_instant().enter_delay(after)
}

fn sheet(k: &Kit) -> El {
    let shade = rune::Color::BLACK.alpha(if k.dark { 0.3 } else { 0.07 });
    el().radius(CARD_RADIUS).border(1.0, tones(k).zone_line).fill(k.c.bg_base).shadow(3.0, 14.0, shade)
}

fn said(name: &str, key: &str, words: &str, k: &Kit) -> [El; 2] {
    let name = text(name.to_owned()).font(rune::tok::TextStyle { weight: 600.0, ..SAID }).color(speaker_color(key, k));
    [name, text(words.to_owned()).font(SAID).color(k.c.text_base).wrap()]
}

/// A call becomes notes.
fn call(still: bool, k: &Kit) -> El {
    let voices = [
        ("0:12", "Lena", "", "So we move the server in March, over a weekend."),
        ("0:19", "Me", db::ME, "Good. Then I’ll send the offer by Friday."),
        ("0:25", "Ben", "", "And you get the logins from me on Monday."),
    ];
    let voices = voices.into_iter().enumerate().map(|(n, (at, name, key, words))| {
        let time = text(at).font(TIME).color(k.c.text_muted).nowrap();
        let line = row().w_full().items_start().gap(12.0).child(row().w(30.0).justify_end().child(time));
        let line = line.child(col().grow(1.0).min_w(0.0).children(said(name, key, words, k)));
        let from = Transition::offset(0.0, 8.0).combined(Transition::opacity());
        comes(line, from, 0.2 + 0.24 * n as f32, still).key(format!("voice-{n}"))
    });
    let notes =
        [(None, "The server moves in March"), (Some(()), "Me: Send the offer"), (Some(()), "Ben: Send the logins")];
    let notes = notes.into_iter().enumerate().map(|(n, (task, words))| {
        let sign = match task {
            Some(()) => icon(&BOX, 16.0).color(k.c.icon_muted),
            None => dot(k),
        };
        let line = row().gap(10.0).center_y().child(row().w(16.0).justify_center().child(sign));
        let line = line.child(text(words).font(BODY).color(k.c.text_base).nowrap());
        // Each from the side of the voices.
        let from = Transition::offset(-18.0, 0.0).combined(Transition::opacity());
        comes(line, from, 0.95 + 0.12 * n as f32, still).key(format!("note-{n}"))
    });
    let head = col().child(text("Nordwind: server move").font(HEADING).color(k.c.text_base).nowrap());
    let head = head.child(text("Today, 10:00  ·  28 min").font(FACTS).color(k.c.text_muted).nowrap());
    let page = sheet(k).w(264.0).absolute(296.0, 80.0);
    let page = page.child(col().px(20.0).pt(18.0).pb(20.0).gap(8.0).child(head.mb(4.0)).children(notes));
    // It stands on the edge of the page and listens.
    let figure = icon(&FIGURE, 44.0).absolute(316.0, 39.5);
    el().child(col().w(256.0).absolute(0.0, 50.0).gap(16.0).children(voices)).child(figure).child(page)
}

fn dot(k: &Kit) -> El {
    el().size(4.0, 4.0).radius(2.0).fill(k.c.text_muted.alpha(0.6))
}

/// A line of the summary with what it rests on, as on the page of a meeting.
fn passage(still: bool, k: &Kit) -> El {
    const FROM: f32 = 0.45;
    /// What unfolds, with the space around it.
    const FOLD: f32 = 64.0;
    let line = |sign: El, words: &str| {
        let line = row().h(30.0).center_y().child(row().w(26.0).pl(6.0).child(sign));
        line.child(text(words.to_owned()).font(BODY).color(k.c.text_base).nowrap())
    };
    let time = |at: &str, on: bool| {
        let font = rune::tok::TextStyle { weight: if on { 650.0 } else { 400.0 }, ..TIME };
        text(at.to_owned()).font(font).color(if on { k.c.text_accent } else { k.c.text_muted }).nowrap()
    };
    let aside = |e: El, top: f32| row().w(44.0).justify_end().absolute(12.0, top).child(e);
    let quotes = [
        ("0:12", "Lena", "So we move the server in March, over a weekend."),
        ("0:31", "Ben", "The first one is free."),
    ];
    let quotes = quotes.into_iter().enumerate().map(|(n, (at, name, words))| {
        let top = 28.0 * n as f32;
        let [name, words] = said(name, "", words, k);
        let words = row().absolute(98.0, top).child(name.w(44.0)).child(words.nowrap());
        el().child(aside(time(at, false), top)).child(words)
    });
    let quotes = el().w_full().h(FOLD).absolute(0.0, 84.0).children(quotes);
    let quotes = comes(quotes, Transition::reveal(Edge::Top), FROM, still).key("told");
    let ground = el().radius(12.0).fill(k.c.layer_02).absolute(8.0, 50.0).w(524.0).h(34.0 + FOLD - 4.0);
    let ground = comes(ground, Transition::reveal(Edge::Top), FROM, still).key("ground");
    let bar = el().w(3.0).h(20.0).radius(1.5).fill(k.c.bg_accent);
    let below = col().absolute(72.0, 84.0 + FOLD).child(line(dot(k), "Mail stays with the old host until then"));
    let below = below.child(line(bar, "ask what the old contract costs us"));
    let below = comes(below, Transition::offset(0.0, 4.0 - FOLD), FROM, still).key("below");
    let field = row().w_full().h(46.0).absolute(0.0, 226.0).pl(72.0).pr(18.0).center_y();
    let field = field.child(text("Ask about this meeting…").font(BODY).color(k.c.text_muted).grow(1.0));
    let field = field.child(icon(&SEND, 16.0).color(k.c.icon_muted));
    let page = sheet(k).w(540.0).h(272.0).absolute(10.0, 16.0);
    let page = page.child(ground).child(text("Server").font(HEADING).color(k.c.text_base).absolute(72.0, 18.0));
    let page = page
        .child(aside(time("0:12", true), 57.0))
        .child(line(dot(k), "The server moves in March").absolute(72.0, 52.0))
        .child(quotes)
        .child(below)
        .child(el().w_full().h(1.0).absolute(0.0, 226.0).fill(k.c.border_muted))
        .child(field);
    el().child(page)
}
