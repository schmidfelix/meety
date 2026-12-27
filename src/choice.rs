//! Which AI does the work: the choice in the settings and in the window of the first start. A new one counts at once, so
//! that nothing goes to the old one anymore. The address of an endpoint only counts once it is complete.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use rune::tok::{Family, TextStyle};
use rune::{ClipboardContent, El, TextEdit, Tx, col, el, icon, row, text};
use rune_kit::{Button, ButtonVariant, ControlSize, Kit, Select, SelectOption, SelectState, TextInput, glyphs};
use rusqlite::Connection;

use crate::ai::{self, Account, Choice, Which};
use crate::db;
use crate::endpoint::{self, Endpoint};
use crate::notice;
use crate::opencode;
use crate::record::now;
use crate::ui::{BODY, State, card, card_row};
use crate::unsaved::Place;

const ADDRESS: usize = 0;
const MODEL: usize = 1;
const KEY: usize = 2;
const COPY: &str = "ai-copy";

#[derive(Default)]
pub struct Ai {
    pub choice: Choice,
    /// Nobody has chosen yet.
    open: bool,
    /// Why the database did not say. Then nothing is sent anywhere.
    error: Option<String>,
    /// Address, model and key of the endpoint, as being typed.
    edits: [TextEdit; 3],
    /// Of the chosen one. `None`: still looking.
    account: Option<Account>,
    models: Vec<String>,
    /// The list of them is open.
    list: SelectState,
    /// A try is running. Turned on, it ends.
    running: Option<Arc<AtomicBool>>,
    /// What came of it: in words, and whether it works.
    report: Option<(String, bool)>,
    /// Only the answer to the last look or try counts.
    number: u64,
    /// The user has words of their own for guests, which may name another AI.
    own_words: bool,
}

impl Ai {
    pub fn of(conn: &Connection) -> Self {
        let (choice, error) = match Choice::of(conn) {
            Ok(choice) => (choice, None),
            Err(e) => (Choice::default(), Some(e.to_string())),
        };
        let edits = edits(&choice.endpoint);
        let open = db::setting(conn, Choice::KEY).is_ok_and(|saved| saved.is_none());
        Ai { choice, open, error, edits, ..Ai::default() }
    }

    /// Something in the fields does not count yet.
    fn is_typing(&self) -> bool {
        let e = &self.choice.endpoint;
        let typed = |i: usize| self.edits[i].text.trim();
        let same = typed(ADDRESS) == e.address || endpoint::address(typed(ADDRESS)).is_ok_and(|a| a == e.address);
        !same || typed(MODEL) != e.model || !typed(KEY).is_empty()
    }

    /// Typed for the endpoint, but neither saved nor refused yet.
    pub fn is_untried(&self) -> bool {
        self.choice.which == Which::Endpoint && self.report.is_none() && self.running.is_none() && self.is_typing()
    }

    fn stop(&mut self) {
        self.number += 1;
        self.report = None;
        if let Some(cancel) = self.running.take() {
            cancel.store(true, Ordering::Relaxed);
        }
    }

    /// `true`: the list was open.
    pub fn close_list(&mut self) -> bool {
        let open = self.list.is_open();
        self.list.close();
        open
    }
}

fn edits(e: &Endpoint) -> [TextEdit; 3] {
    [TextEdit::new(e.address.clone()), TextEdit::new(e.model.clone()), TextEdit::new("")]
}

impl State {
    /// Asks the chosen one whether it is ready. Costs nothing.
    pub fn look_at_ai(&mut self) {
        self.ai.account = None;
        let Some(back) = &self.back else { return };
        // Tests must not depend on the accounts of whoever runs them.
        if cfg!(test) && self.ai.choice.which != Which::Endpoint || self.ai.running.is_some() {
            return;
        }
        self.ai.number += 1;
        let (number, choice, app) = (self.ai.number, self.ai.choice.clone(), back.app.clone());
        std::thread::spawn(move || {
            let (account, models) = ai::look(&choice);
            app.update(move |s: &mut State, _: &mut Tx| {
                if s.ai.number == number {
                    (s.ai.account, s.ai.models) = (Some(account), models);
                }
            });
        });
    }

    /// At the first start, the first one that is on this Mac is chosen already. Without any, it stays Claude.
    pub fn suggest_ai(&mut self, is_installed: impl Fn(Which) -> bool, tx: &mut Tx) {
        let programs = [Which::Claude, Which::ChatGpt, Which::OpenCode];
        if let Some(first) = programs.into_iter().find(|w| is_installed(*w))
            && self.ai.open
            && first != self.ai.choice.which
        {
            self.choose_ai(first, tx);
            // Still no choice of the user.
            self.ai.open = true;
        }
    }

    fn choose_ai(&mut self, which: Which, tx: &mut Tx) {
        tx.instant();
        if self.ai.choice.which == which && self.ai.error.is_none() && !self.ai.open {
            return;
        }
        self.ai.stop();
        self.ai.models.clear();
        self.ai.edits = edits(&self.ai.choice.endpoint);
        self.ai.choice.which = which;
        if let Some(settings) = &mut self.settings {
            settings.copied = false;
        }
        self.save_ai();
        self.look_at_ai();
        self.check_services();
    }

    fn save_ai(&mut self) {
        (self.ai.error, self.ai.open) = (None, false);
        match serde_json::to_string(&self.ai.choice) {
            Ok(json) => self.keep(Place::Setting(Choice::KEY), Some(json)),
            Err(e) => return self.ai.error = Some(e.to_string()),
        }
        // Whatever held up the old one.
        self.trouble = None;
        let own = |conn: &mut Connection| -> db::Result<bool> {
            let mut own = false;
            for notice in notice::ALL {
                own |= db::setting(conn, notice.key())?.is_some();
            }
            Ok(own)
        };
        self.change(own, |s, own, _| s.ai.own_words = own);
    }

    fn choose_model(&mut self, model: &str, tx: &mut Tx) {
        tx.instant();
        self.ai.list.close();
        match self.ai.choice.which {
            Which::Claude => return,
            Which::ChatGpt => self.ai.choice.chatgpt = model.into(),
            Which::OpenCode => self.ai.choice.opencode = model.into(),
            // Together with the rest of it.
            Which::Endpoint => return self.ai.edits[MODEL] = TextEdit::new(model),
        }
        self.ai.stop();
        self.save_ai();
        self.look_at_ai();
    }

    /// Takes over what was typed for the endpoint, if anything was, and tries the chosen AI.
    pub fn try_ai(&mut self, tx: &mut Tx) {
        tx.instant();
        self.ai.stop();
        if self.ai.choice.which != Which::Endpoint || !self.ai.is_typing() {
            return self.start_try(self.ai.choice.clone(), None);
        }
        let old = &self.ai.choice.endpoint;
        let [address, model, key] = self.ai.edits.each_ref().map(|e| e.text.trim().to_owned());
        let valid = endpoint::address(&address)
            .and_then(|address| if key.is_empty() { Ok(address) } else { endpoint::check_key(&key).map(|()| address) });
        let address = match valid {
            Ok(address) => address,
            Err(e) => return self.ai.report = Some((e, false)),
        };
        let kept = old.key.filter(|_| endpoint::is_same_server(&old.address, &address));
        let new = Endpoint { address, model, key: if key.is_empty() { kept } else { Some(now()) }, tools: None };
        let choice = Choice { endpoint: new, ..self.ai.choice.clone() };
        self.start_try(choice, Some(key).filter(|k| !k.is_empty()));
    }

    /// `key`: a new one, which has to be in the keychain before anything counts.
    fn start_try(&mut self, choice: Choice, key: Option<String>) {
        let Some(back) = &self.back else { return };
        let cancel = Arc::new(AtomicBool::new(false));
        self.ai.running = Some(cancel.clone());
        let (number, app) = (self.ai.number, back.app.clone());
        std::thread::spawn(move || {
            let stored = key.map_or(Ok(()), |key| endpoint::store_key(&choice.endpoint.address, &key));
            let (new, failed) = (choice.clone(), stored.is_err());
            app.update(move |s: &mut State, _: &mut Tx| {
                if s.ai.number != number {
                    return;
                }
                match stored {
                    Ok(()) if s.ai.choice != new => {
                        s.ai.edits = edits(&new.endpoint);
                        // The key of a server that is no longer used goes with it.
                        let old = std::mem::replace(&mut s.ai.choice, new).endpoint;
                        if old.key.is_some() && !endpoint::is_same_server(&old.address, &s.ai.choice.endpoint.address) {
                            std::thread::spawn(move || endpoint::forget_key(&old.address));
                        }
                        s.save_ai();
                    }
                    Ok(()) => {}
                    Err(e) => (s.ai.running, s.ai.report) = (None, Some((e, false))),
                }
            });
            if failed {
                return;
            }
            let report = ai::check(&choice, &cancel);
            app.update(move |s: &mut State, tx: &mut Tx| {
                if s.ai.number != number {
                    return;
                }
                tx.instant();
                s.ai.running = None;
                if !report.models.is_empty() {
                    s.ai.models = report.models;
                }
                if let (Which::Endpoint, Ok(Some(tools))) = (choice.which, &report.works)
                    && s.ai.choice.endpoint.tools != Some(*tools)
                {
                    s.ai.choice.endpoint.tools = Some(*tools);
                    s.save_ai();
                }
                let words = in_words(choice.which, &report.works);
                tx.announce(words.clone(), rune::LiveRegion::Polite);
                s.ai.report = Some((words, report.works.is_ok()));
            });
        });
    }

    fn remove_key(&mut self, tx: &mut Tx) {
        tx.instant();
        self.ai.stop();
        let address = self.ai.choice.endpoint.address.clone();
        self.ai.choice.endpoint.key = None;
        self.save_ai();
        std::thread::spawn(move || endpoint::forget_key(&address));
    }
}

fn in_words(which: Which, works: &Result<Option<bool>, String>) -> String {
    match (works, which) {
        (Err(e), _) => e.clone(),
        (Ok(None), _) => "The server answers. Now choose a model.".into(),
        (Ok(Some(true)), Which::Endpoint) => "It works, and it can search your meetings.".into(),
        (Ok(Some(true)), _) => "It works.".into(),
        (Ok(Some(false)), _) => {
            "It works for summaries and for questions about one meeting. This model can’t use tools, \
                                 so it can’t search all your meetings."
                .into()
        }
    }
}

/// What a row says: the name, and where the transcripts go.
fn about(which: Which) -> (&'static str, &'static str) {
    match which {
        Which::Claude => ("Claude", "Through Claude Code on this Mac. Transcripts are sent to Anthropic."),
        Which::ChatGpt => ("ChatGPT", "Through Codex on this Mac. Transcripts are sent to OpenAI."),
        Which::OpenCode => {
            ("OpenCode", "With a model of your choice. Transcripts are sent to the company that provides it.")
        }
        Which::Endpoint => (
            "Your own endpoint",
            "A server of your company, a program on this Mac or an API with a key. Transcripts are sent there.",
        ),
    }
}

/// How the account stands, and whether the user has to do something.
fn standing(ai: &Ai) -> (String, bool) {
    let which = ai.choice.which;
    match (&ai.account, which) {
        (None, _) => ("Checking…".into(), false),
        (Some(Account::Ready(Some(name))), Which::ChatGpt) => {
            (format!("Signed in with {name}, so every request is billed there."), false)
        }
        (Some(Account::Ready(_)), Which::ChatGpt) => ("Signed in with ChatGPT.".into(), false),
        (Some(Account::Ready(_)), Which::OpenCode) if ai.choice.opencode.is_empty() => {
            ("Signed in for Meety. Now choose a model.".into(), false)
        }
        (Some(Account::Ready(_)), Which::OpenCode) => ("Signed in for Meety.".into(), false),
        (Some(Account::Ready(_)), Which::Endpoint) => ("The server answers.".into(), false),
        (Some(Account::Ready(name)), Which::Claude) => {
            (format!("Signed in{}.", name.iter().map(|n| format!(" as {n}")).collect::<String>()), false)
        }
        (Some(Account::SignedOut), Which::Claude) => {
            ("Not signed in. Run “claude auth login” in Terminal, then check again.".into(), true)
        }
        (Some(Account::SignedOut), Which::ChatGpt) => (
            "Not signed in. Run “codex login” in Terminal, then check again. Meety can’t see a sign-in that Codex keeps \
             in the keychain, only one in its file, which is the default."
                .into(),
            true,
        ),
        (Some(Account::SignedOut), Which::OpenCode) => (
            "Not signed in for Meety, which has a sign-in of its own in OpenCode. Run this once in Terminal, then check \
             again."
                .into(),
            true,
        ),
        (Some(Account::SignedOut), Which::Endpoint) => ("The server does not accept the key.".into(), true),
        (Some(Account::Missing), Which::Claude) => (
            "Claude Code is not installed. Get it at claude.com/claude-code and sign in there once, then check again."
                .into(),
            true,
        ),
        (Some(Account::Missing), Which::ChatGpt) => (
            "Codex is not installed. Get it at developers.openai.com/codex and run “codex login” in Terminal once, then \
             check again."
                .into(),
            true,
        ),
        (Some(Account::Missing), Which::OpenCode) => {
            ("OpenCode is not installed. Get it at opencode.ai, then check again.".into(), true)
        }
        (Some(Account::Missing), Which::Endpoint) => {
            ("Not set up yet, so nothing is sent and nothing is summarized.".into(), false)
        }
        (Some(Account::Unknown(e)), Which::Endpoint) => (e.clone(), true),
        (Some(Account::Unknown(e)), _) => (format!("Couldn’t check the sign-in: {e}"), true),
    }
}

/// The four of them, and below only what belongs to the chosen one.
pub fn section(s: &State, k: &Kit, layer: &mut Vec<El>) -> El {
    let (ai, which) = (&s.ai, s.ai.choice.which);
    let muted = |words: String| text(words).font(k.ty.ui).color(k.c.text_muted).wrap();
    let mut list = card(k).role("radiogroup").label("AI");
    for (i, one) in Which::ALL.into_iter().enumerate() {
        if i > 0 {
            list = list.child(el().w_full().h(1.0).fill(k.c.border_muted));
        }
        let on = one == which && ai.error.is_none();
        let dot = on.then(|| el().size(8.0, 8.0).radius(4.0).fill(k.c.bg_accent));
        let edge = if on { k.c.bg_accent } else { k.c.icon_muted };
        let sign = row().size(16.0, 16.0).center().radius(8.0).border(1.5, edge).children(dot).mt(3.0).a11y_hidden();
        let (name, words) = about(one);
        let missing = !ai::is_installed(one);
        let missing = missing.then(|| text("Not installed").font(k.ty.ui).color(k.c.text_muted).nowrap().pt(2.0));
        // Not tried with a real account yet.
        let beta = matches!(one, Which::ChatGpt | Which::OpenCode);
        let name = if beta { format!("{name} (beta)") } else { name.to_owned() };
        let names = col().grow(1.0).min_w(0.0).child(text(name.clone()).font(BODY).color(k.c.text_base));
        let line = row().w_full().px(14.0).py(9.0).gap(12.0).items_start().child(sign);
        let line = line.child(names.child(muted(words.into()))).children(missing);
        let line = card_row(line, i == 0, i + 1 == Which::ALL.len(), k).role("radio").checked(on);
        let line = line.label(format!("{name}. {words}")).key(format!("ai-{one:?}").to_lowercase());
        list = list.child(line.on_press(move |s: &mut State, tx: &mut Tx| s.choose_ai(one, tx)));
    }
    let error = ai.error.as_ref().map(|e| {
        let words = format!("{e}. Nothing is sent until you choose one.");
        text(words).font(k.ty.ui).color(k.c.danger.fg).wrap().pt(10.0).key("ai-error")
    });
    let own = ai.own_words.then(|| {
        muted("Your own notice for guests stays as it is. Check that it names the right AI, under “Recording”.".into())
            .pt(10.0)
            .key("ai-own-words")
    });
    let page = col().w_full().child(list).children(error).children(own);
    if ai.error.is_some() { page } else { page.child(details(ai, s, k, layer)) }
}

fn details(ai: &Ai, s: &State, k: &Kit, layer: &mut Vec<El>) -> El {
    let which = ai.choice.which;
    let button = |label: &str, key: &str| {
        let button = Button::new(label).variant(ButtonVariant::Neutral).control_size(ControlSize::Regular);
        button.build(k).key(key.to_owned())
    };
    let field = |i: usize, label: &str, hint: &str, key: &'static str| {
        let input = TextInput::new(&ai.edits[i]);
        let input = if i == KEY { input.secure() } else { input };
        let input = input
            .label(label)
            .placeholder(hint)
            .width(None)
            .on_edit_opt(move |s: &mut State| Some(&mut s.ai.edits[i]))
            .on_change(|s: &mut State, _: &mut Tx| s.ai.stop())
            .on_submit(|s: &mut State, tx: &mut Tx| s.try_ai(tx));
        let name = text(label.to_owned()).font(k.ty.ui).color(k.c.text_muted);
        col().w_full().gap(5.0).child(name).child(input.build(k).key(key))
    };
    let mut card = card(k).key("ai-details");
    let mut rows = Vec::new();
    let note = |words: &str| text(words.to_owned()).font(k.ty.ui).color(k.c.text_muted).wrap();
    if which == Which::Endpoint {
        let typed = ai.edits[ADDRESS].text.trim();
        let open = endpoint::address(typed).is_ok_and(|a| endpoint::is_open(&a));
        let open = open.then(|| {
            let words =
                "This address is not https, so whoever is on the way there can read your transcripts and the key.";
            text(words).font(k.ty.ui).color(k.c.danger.fg).wrap().key("ai-open")
        });
        let has_key = ai.choice.endpoint.key.is_some();
        let remove = has_key.then(|| {
            let remove = button("Remove", "ai-remove-key").label("Remove the key from the keychain");
            remove.on_press(|s: &mut State, tx: &mut Tx| s.remove_key(tx))
        });
        let hint = if has_key { "Saved in the keychain" } else { "If the server needs one" };
        let key = row().w_full().gap(8.0).items_end().child(field(KEY, "API key", hint, "ai-key").grow(1.0).min_w(0.0));
        let model = field(MODEL, "Model", "As the server calls it", "ai-model").grow(1.0).min_w(0.0);
        let pick = (!ai.models.is_empty()).then(|| models(ai, &ai.edits[MODEL].text, k, layer));
        // As high as the field next to it.
        let pick = pick.map(|pick| row().h(32.0).center_y().child(pick));
        let model = row().w_full().gap(8.0).items_end().child(model).children(pick);
        let fields = col().w_full().px(14.0).pt(10.0).pb(12.0).gap(10.0);
        let fields = fields.child(field(ADDRESS, "Address", "https://ai.example.org/v1", "ai-address")).children(open);
        rows.push(fields.child(model).child(key.children(remove)));
    }
    if which == Which::ChatGpt && !ai.models.is_empty() || which == Which::OpenCode && !ai.models.is_empty() {
        let (model, words) = match which {
            Which::ChatGpt => (&ai.choice.chatgpt, None),
            _ => {
                let free = ai.choice.opencode.starts_with(opencode::FREE);
                let words = if free {
                    "OpenCode runs this model for free. Read its terms first: what you send may be used for training."
                } else {
                    "Whoever provides the model gets the transcripts."
                };
                (&ai.choice.opencode, Some(note(words).key("ai-model-note")))
            }
        };
        let name = text("Model").font(BODY).color(k.c.text_base).nowrap().grow(1.0);
        let pick = models(ai, model, k, layer).min_w(0.0).shrink();
        let line = row().w_full().gap(12.0).center_y().child(name).child(pick);
        rows.push(col().w_full().px(14.0).py(10.0).gap(4.0).child(line).children(words));
    }
    let (words, again) = standing(ai);
    let typing = which == Which::Endpoint && ai.is_typing();
    let (words, color) = match &ai.report {
        _ if ai.running.is_some() => ("Trying it with a small made-up request…".into(), k.c.text_muted),
        Some((words, works)) => (words.clone(), if *works { k.c.text_base } else { k.c.danger.fg }),
        None if typing => {
            ("Not saved yet. Until then, the old address counts, if there was one.".into(), k.c.text_muted)
        }
        None => (words, k.c.text_base),
    };
    let checks = again && ai.report.is_none() && which != Which::Endpoint;
    let go = if checks {
        button("Check again", "ai-again").on_press(|s: &mut State, tx: &mut Tx| {
            tx.instant();
            s.look_at_ai();
        })
    } else {
        let label = if typing { "Save and check" } else { "Check" };
        let off = ai.running.is_some() || !typing && !ai.is_set_up();
        let go = button(label, "ai-try").disabled(off).opacity(if off { 0.5 } else { 1.0 });
        go.help("Sends a small made-up request, nothing of yours").on_press(|s: &mut State, tx: &mut Tx| s.try_ai(tx))
    };
    let words = text(words).font(BODY).color(color).wrap_anywhere().grow(1.0).min_w(0.0).selectable(true);
    let words = words.selection_color(k.selection()).key("ai-status");
    let works = ai.report.as_ref().is_some_and(|(_, works)| *works);
    let sign = works.then(|| icon(&glyphs::CHECK, 16.0).color(k.c.icon_muted).a11y_hidden());
    let said = row().grow(1.0).min_w(0.0).gap(8.0).center_y().children(sign).child(words);
    rows.push(row().w_full().px(14.0).py(10.0).gap(12.0).center_y().child(said).child(go));
    let command = (which == Which::OpenCode && matches!(ai.account, Some(Account::SignedOut)))
        .then(opencode::login_command)
        .flatten();
    if let Some(command) = command {
        let mono = TextStyle::new(12.0, 400.0).lh(18.0).family(Family::Mono);
        let copied = s.copied.as_ref().is_some_and(|(key, _)| key == COPY);
        let copy = button(if copied { "Copied" } else { "Copy" }, COPY).label("Copy the command");
        let words = text(command.clone()).font(mono).color(k.c.text_base).wrap_anywhere().selectable(true);
        let copy = copy.on_press(move |s: &mut State, tx: &mut Tx| {
            s.copy(COPY.into(), ClipboardContent::new(command.clone()), tx);
        });
        let words = words.selection_color(k.selection()).grow(1.0).min_w(0.0);
        rows.push(row().w_full().px(14.0).py(10.0).gap(12.0).center_y().child(words).child(copy).key("ai-command"));
    }
    for (i, row) in rows.into_iter().enumerate() {
        let border = (i > 0).then(|| el().w_full().h(1.0).fill(k.c.border_muted));
        card = card.children(border).child(row);
    }
    card
}

impl Ai {
    fn is_set_up(&self) -> bool {
        match self.choice.which {
            Which::Claude | Which::ChatGpt => true,
            Which::OpenCode => !self.choice.opencode.is_empty(),
            Which::Endpoint => !self.choice.endpoint.address.is_empty(),
        }
    }
}

fn models(ai: &Ai, model: &str, k: &Kit, layer: &mut Vec<El>) -> El {
    let which = ai.choice.which;
    let label = |m: &String| if m.starts_with(opencode::FREE) { format!("{m} (free)") } else { m.clone() };
    let standard = (which == Which::ChatGpt).then(|| SelectOption::new("", "Default of Codex"));
    let mut options: Vec<_> = standard.into_iter().collect();
    // One that was chosen and is gone since is still what counts.
    let gone = !model.is_empty() && which != Which::Endpoint && !ai.models.iter().any(|m| m == model);
    options.extend(gone.then(|| SelectOption::new(model, format!("{model} (not found)"))));
    options.extend(ai.models.iter().map(|m| SelectOption::new(m.clone(), label(m))));
    let there = which == Which::ChatGpt || !model.is_empty() && which != Which::Endpoint;
    Select::options("ai-models", options)
        .label("Model")
        .placeholder("Choose…")
        .current(there.then_some(model))
        .open(ai.list.is_open())
        .on_toggle_tx(|s: &mut State, tx: &mut Tx| {
            tx.instant();
            s.ai.list.toggle();
        })
        .on_close_tx(|s: &mut State, tx: &mut Tx| {
            tx.instant();
            s.ai.list.close();
        })
        .on_choose(|s: &mut State, model: &str, tx: &mut Tx| s.choose_model(model, tx))
        .build(k, layer)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::endpoint::tests::{says, stub};
    use crate::prep::tests::tap;
    use crate::ui::tests::{wait, with_ai, with_ai_after};
    use rune::{Key, KeyEvent, Mods, Runtime};
    use serde_json::json;

    fn write(rt: &mut Runtime<State>, field: &'static str, words: &str) {
        rt.update(move |_, tx| tx.focus(field, true));
        rt.frame(1.0 / 60.0);
        rt.key(KeyEvent { key: Key::Text(words.into()), mods: Mods::default() });
        rt.frame(1.0 / 60.0);
    }

    fn saved(rt: &Runtime<State>, dir: &std::path::Path) -> Choice {
        rt.state.back.as_ref().unwrap().store.flush();
        Choice::of(&db::open(dir).unwrap()).unwrap()
    }

    #[test]
    fn an_endpoint_counts_once_it_is_complete_and_its_key_is_not_in_the_database() {
        let (mut rt, dir, _say) = with_ai("choice-endpoint");
        rt.update(|s, tx| s.open_settings_at(crate::settings::Area::Ai, tx));
        rt.frame(1.0 / 60.0);
        assert!(rt.find("copy-mcp").is_some() && rt.find("ai-address").is_none());
        rt.update(|s, _| s.settings.as_mut().unwrap().copied = true);
        tap(&mut rt, "ai-opencode");
        assert!(rt.find("copy-mcp").is_some() && !rt.state.settings.as_ref().unwrap().copied, "another command");
        tap(&mut rt, "ai-endpoint");
        // At once, although it has no address yet: nothing more goes to the old one.
        assert_eq!(saved(&rt, &dir).which, Which::Endpoint);
        assert!(rt.find("copy-mcp").is_none());
        write(&mut rt, "ai-address", "https://ai.example.org/v1?x=1");
        tap(&mut rt, "ai-try");
        assert!(
            rt.state.ai.report.as_ref().is_some_and(|(_, works)| !works)
                && saved(&rt, &dir).endpoint.address.is_empty()
        );

        let list = (200, json!({ "data": [{ "id": "small" }] }).to_string());
        let (address, got) = stub(vec![list, says("yes")]);
        rt.update(|s, _| s.ai.edits[ADDRESS] = TextEdit::new(""));
        write(&mut rt, "ai-address", &address);
        write(&mut rt, "ai-model", "small");
        write(&mut rt, "ai-key", "sk-rare-4711");
        assert!(saved(&rt, &dir).endpoint.address.is_empty(), "half typed");
        rt.key(KeyEvent { key: Key::Enter, mods: Mods::default() });
        wait(&mut rt, |s| s.ai.report.is_some());
        let (words, works) = rt.state.ai.report.clone().unwrap();
        assert!(works && words.contains("can’t search"), "{words}");
        let e = saved(&rt, &dir).endpoint;
        assert_eq!((&*e.address, &*e.model, e.key.is_some(), e.tools), (&*address, "small", true, Some(false)));
        assert!(got.lock().unwrap().iter().all(|g| g.1.contains("Bearer sk-rare-4711")));
        assert!(!rt.state.ai.is_typing() && rt.state.ai.edits[KEY].text.is_empty());
        let files = std::fs::read_dir(&dir).unwrap().flatten().filter_map(|f| std::fs::read(f.path()).ok());
        assert!(!files.flatten().collect::<Vec<_>>().windows(12).any(|w| w == b"sk-rare-4711"));

        // The key does not go along to another server.
        rt.frame(1.0 / 60.0);
        rt.update(|s, tx| {
            s.ai.edits[ADDRESS] = TextEdit::new("http://127.0.0.1:1/v1");
            s.try_ai(tx);
        });
        wait(&mut rt, |s| s.ai.report.is_some());
        assert_eq!(saved(&rt, &dir).endpoint.key, None);
        assert_eq!(rt.state.ai.choice.receiver(), ai::Receiver::ThisMac);
    }

    #[test]
    fn a_choice_that_can_not_be_read_sends_nothing_and_is_made_anew() {
        let (mut rt, dir, _say) = with_ai_after("choice-broken", |conn| {
            db::set_setting(conn, Choice::KEY, Some("{\"which\":\"oracle\"}")).unwrap();
        });
        rt.state.ai = Ai::of(&db::open(&dir).unwrap());
        rt.update(|s, tx| s.open_settings_at(crate::settings::Area::Ai, tx));
        rt.frame(1.0 / 60.0);
        assert!(rt.find("ai-error").is_some() && rt.find("ai-details").is_none());
        tap(&mut rt, "ai-claude");
        assert_eq!(saved(&rt, &dir), Choice::default());
        assert!(rt.find("ai-error").is_none());
    }

    #[test]
    fn the_first_one_installed_is_suggested_until_the_user_chooses() {
        let (mut rt, dir, _say) = with_ai("choice-first");
        rt.state.ai = Ai::of(&db::open(&dir).unwrap());
        let mut suggest = |there: &'static [Which]| {
            rt.update(move |s, tx| s.suggest_ai(|w| there.contains(&w), tx));
            saved(&rt, &dir).which
        };
        assert_eq!(suggest(&[]), Which::Claude);
        assert_eq!(suggest(&[Which::OpenCode]), Which::OpenCode);
        assert_eq!(suggest(&[Which::OpenCode, Which::ChatGpt]), Which::ChatGpt, "installed in the meantime");
        assert_eq!(suggest(&Which::ALL), Which::Claude);
        // A click on what is suggested is a choice as well.
        rt.update(|s, tx| s.choose_ai(Which::Claude, tx));
        rt.update(|s, tx| s.suggest_ai(|w| w == Which::ChatGpt, tx));
        assert_eq!(saved(&rt, &dir).which, Which::Claude);
        assert!(!Ai::of(&db::open(&dir).unwrap()).open);
    }

    #[test]
    fn own_words_for_guests_are_not_forgotten() {
        let (mut rt, dir, _say) = with_ai("choice-words");
        db::set_setting(&db::open(&dir).unwrap(), notice::Notice::Chat.key(), Some("It goes to Anthropic.")).unwrap();
        rt.update(|s, tx| s.open_settings_at(crate::settings::Area::Ai, tx));
        rt.frame(1.0 / 60.0);
        tap(&mut rt, "ai-chatgpt");
        wait(&mut rt, |s| s.ai.own_words);
        rt.frame(1.0 / 60.0);
        assert!(rt.find("ai-own-words").is_some());
    }
}
