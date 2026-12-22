//! Saved questions: what people ask again and again. In a chat, "/" offers them; they are edited in the settings.

use rune::{El, Tx, col, el, icon, row, text};
use rune_kit::{Button, ButtonVariant, ControlSize, Kit, TextArea, TextInput, glyphs};
use serde::{Deserialize, Serialize};

use crate::chat::Scope;
use crate::ui::{BODY, State, card, card_row};
use crate::unsaved::Place;

pub const KEY: &str = "questions";
const NAME: &str = "question-name";

#[derive(Clone, Default, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Question {
    pub name: String,
    pub text: String,
    /// The answer is an email, which can become a draft; see reply_mail.rs.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub mail: bool,
    /// The chats it is offered in: "meeting", "folder", "all". Empty: every one.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub only: Vec<String>,
}

impl Question {
    pub fn label(&self) -> &str {
        if self.name.trim().is_empty() { &self.text } else { &self.name }
    }

    /// The words without the name, if they begin with it.
    pub fn more(&self) -> String {
        self.text.strip_prefix(self.label()).unwrap_or(&self.text).trim().replace('\n', " ")
    }

    pub fn fits(&self, scope: &Scope) -> bool {
        let scope = match scope {
            Scope::Meeting(_) => "meeting",
            Scope::Folder(_) => "folder",
            Scope::All => "all",
        };
        self.only.is_empty() || self.only.iter().any(|o| o == scope)
    }

    pub fn is_blank(&self) -> bool {
        self.name.trim().is_empty() && self.text.trim().is_empty()
    }
}

/// From the database. Nothing there, or nothing readable: the defaults.
pub fn saved(json: Option<&str>) -> Vec<Question> {
    let defaults = || serde_json::from_str(include_str!("../prompts/questions.json")).expect("valid defaults");
    json.and_then(|json| serde_json::from_str(json).ok()).unwrap_or_else(defaults)
}

/// The question being edited, with name and text.
pub type Editing = (usize, rune::TextEdit, rune::TextEdit);

impl State {
    pub fn keep_questions(&mut self) {
        let filled: Vec<_> = self.questions.iter().filter(|q| !q.is_blank()).collect();
        let json = serde_json::json!(filled).to_string();
        self.keep(Place::Setting(KEY), Some(json));
    }

    /// Opens a question for editing, or closes it. `None`: a new one.
    fn edit_question(&mut self, i: Option<usize>, tx: &mut Tx) {
        tx.instant();
        self.save_template();
        let Some(settings) = &mut self.settings else { return };
        let old = settings.question.take().map(|(i, ..)| i);
        let blank = old.filter(|i| self.questions.get(*i).is_some_and(Question::is_blank));
        if let Some(blank) = blank {
            self.questions.remove(blank);
            self.keep_questions();
        }
        if i.is_some() && i == old {
            return;
        }
        // The blank one was above it.
        let i = i.map(|i| i - blank.is_some_and(|blank| blank < i) as usize).unwrap_or_else(|| {
            self.questions.push(Question::default());
            self.questions.len() - 1
        });
        let (Some(q), Some(settings)) = (self.questions.get(i), &mut self.settings) else { return };
        settings.question = Some((i, rune::TextEdit::new(&q.name), rune::TextEdit::new(&q.text)));
        tx.focus_when_shown(NAME, false);
    }

    fn question_changed(&mut self, tx: &mut Tx) {
        let Some((i, name, text)) = self.settings.as_ref().and_then(|s| s.question.as_ref()) else { return };
        let Some(q) = self.questions.get_mut(*i) else { return };
        q.name = name.text.trim().to_owned();
        if q.text != text.text.trim() {
            q.text = text.text.trim().to_owned();
            // Now it is the user's own, which may be about anything.
            q.only.clear();
        }
        self.settings_changed(KEY, tx);
    }

    /// Puts a deleted question back in its place.
    pub fn restore_question(&mut self, i: usize, question: Question) {
        if let Some(settings) = &mut self.settings {
            settings.question = None;
        }
        self.questions.insert(i.min(self.questions.len()), question);
        self.keep_questions();
    }

    fn delete_question(&mut self, i: usize, tx: &mut Tx) {
        tx.instant();
        self.save_template();
        if let Some(settings) = &mut self.settings {
            settings.question = None;
        }
        if i >= self.questions.len() {
            return;
        }
        let question = self.questions.remove(i);
        self.keep_questions();
        if !question.is_blank() {
            self.question_deleted(i, question, tx);
        }
    }
}

/// The list in the settings.
pub fn section(s: &State, editing: Option<&Editing>, k: &Kit) -> El {
    let mut card = card(k);
    for (i, q) in s.questions.iter().enumerate() {
        let editing = editing.filter(|(open, ..)| *open == i);
        card = card.child(line(i, q, editing, k).key(format!("question-{i}")));
        card = card.child(el().w_full().h(1.0).fill(k.c.border_muted));
    }
    let add = Button::new("Add question")
        .variant(ButtonVariant::Neutral)
        .control_size(ControlSize::Regular)
        .on_press(|s: &mut State, tx: &mut Tx| s.edit_question(None, tx))
        .build(k)
        .key("add-question");
    card.child(row().w_full().px(14.0).py(10.0).child(add))
}

fn line(i: usize, q: &Question, editing: Option<&Editing>, k: &Kit) -> El {
    let title = if q.is_blank() { "New question" } else { q.label() };
    let names = col()
        .grow(1.0)
        .min_w(0.0)
        .child(text(title.to_owned()).font(BODY).color(k.c.text_base).truncate())
        .children(editing.is_none().then(|| text(q.more()).font(k.ty.ui).color(k.c.text_muted).truncate()));
    let arrow = if editing.is_some() { &glyphs::CHEVRON_UP } else { &glyphs::CHEVRON_DOWN };
    let head = row()
        .key("head")
        .w_full()
        .px(14.0)
        .py(10.0)
        .gap(12.0)
        .center_y()
        .label(title.to_owned())
        .child(names)
        .child(icon(arrow, 14.0).color(k.c.icon_muted));
    // Never the last one: the button to add another follows.
    let head =
        card_row(head, i == 0, false, k).on_press(move |s: &mut State, tx: &mut Tx| s.edit_question(Some(i), tx));
    let Some((_, name, question)) = editing else { return col().w_full().child(head) };
    let name = TextInput::new(name)
        .label("Name")
        .placeholder("Name")
        .width(None)
        .on_edit_opt(|s: &mut State| Some(&mut s.settings.as_mut()?.question.as_mut()?.1))
        .on_change(|s: &mut State, tx: &mut Tx| s.question_changed(tx))
        .build(k)
        .key(NAME);
    let field = TextArea::new(question)
        .width(None)
        .auto_grow(3, 12)
        .return_inserts_newline(true)
        .line_home_end(true)
        .scroll_bar(true)
        .label("Question")
        .placeholder("What Claude is asked. Without this, the question is not offered.")
        .on_edit_opt(|s: &mut State| Some(&mut s.settings.as_mut()?.question.as_mut()?.2))
        .on_change(|s: &mut State, tx: &mut Tx| s.question_changed(tx))
        .build(k)
        .key("question-text");
    let delete = Button::new("Delete")
        .variant(ButtonVariant::GhostMuted)
        .on_press(move |s: &mut State, tx: &mut Tx| s.delete_question(i, tx))
        .build(k)
        .key("delete-question");
    let mail = q.mail;
    let mail = crate::passage::checkbox("The answer is an email, offer to review it".into(), mail, "question-mail", k)
        .on_press(move |s: &mut State, tx: &mut Tx| s.set_question_mail(i, !mail, tx));
    let foot = row().w_full().gap(8.0).center_y().child(mail.grow(1.0).min_w(0.0).ml(-10.0)).child(delete);
    col()
        .w_full()
        .child(head)
        .child(col().key("edit").w_full().px(14.0).pt(4.0).pb(12.0).gap(8.0).child(name).child(field).child(foot))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db;
    use crate::ui::tests::{wait, with_ai};
    use rune::{Key, KeyEvent, Mods, Runtime};

    #[test]
    fn unreadable_questions_become_the_defaults_and_none_stay_none() {
        assert!(saved(None).len() >= 3 && saved(None).iter().all(|q| !q.is_blank()));
        assert_eq!(saved(Some("{")), saved(None));
        assert_eq!(saved(Some("[]")), []);
        let named = &saved(Some(r#"[{"text":"What? All of it."},{"text":"What? All of it.","name":"What?"}]"#));
        assert_eq!((named[0].label(), &*named[0].more(), &*named[1].more()), ("What? All of it.", "", "All of it."));
    }

    #[test]
    fn questions_are_offered_where_they_fit_and_changed_ones_everywhere() {
        let (mut rt, _dir, _say) = with_ai("fragen-wo");
        let offered = |rt: &mut Runtime<State>| {
            rt.update(|s, tx| s.pick_question(tx));
            let items = rt.state.items(rt.state.manage.picker.as_ref().unwrap());
            rt.update(|s, _| s.manage.picker = None);
            items.into_iter().map(|i| i.label).collect::<Vec<_>>()
        };
        let has = |list: &[String], name: &str| list.iter().any(|l| l == name);
        let all = offered(&mut rt);
        assert!(has(&all, "Where did I leave off?") && !has(&all, "Numbers and dates"), "{all:?}");
        let id = rt.state.meetings[0].id.clone();
        rt.update(|s, tx| s.open(id, None, tx));
        rt.frame(1.0 / 60.0);
        let one = offered(&mut rt);
        assert!(!has(&one, "Where did I leave off?") && has(&one, "Numbers and dates"), "{one:?}");

        rt.update(|s, tx| s.open_settings_at(crate::settings::Area::Chat, tx));
        wait(&mut rt, |s| s.settings.as_ref().unwrap().is_loaded());
        let at = rt.state.questions.iter().position(|q| q.name == "Where did I leave off?").unwrap();
        rt.update(|s, tx| s.edit_question(Some(at), tx));
        rt.update(|s, tx| s.question_changed(tx));
        assert!(!rt.state.questions[at].only.is_empty(), "nothing has changed");
        rt.update(|s, tx| {
            s.settings.as_mut().unwrap().question.as_mut().unwrap().2 = rune::TextEdit::new("Where are we?");
            s.question_changed(tx);
        });
        assert!(rt.state.questions[at].fits(&Scope::Meeting(String::new())));
    }

    #[test]
    fn whoever_changed_the_questions_keeps_exactly_those() {
        let own = r#"[{"name":"Decisions","text":"Which decisions were made?"},{"name":"","text":"Mine"}]"#;
        let kept = saved(Some(own));
        assert_eq!(serde_json::to_string(&kept).unwrap(), own);
        assert!(kept.iter().all(|q| q.fits(&Scope::All) && q.fits(&Scope::Meeting(String::new()))));
    }

    #[test]
    fn a_slash_finds_and_asks_a_question_edited_in_the_settings() {
        let (mut rt, dir, _say) = with_ai("fragen");
        let press = |rt: &mut Runtime<State>, key: Key| {
            rt.key(KeyEvent { key, mods: Mods::default() });
            rt.frame(1.0 / 60.0);
        };
        let stored = |rt: &Runtime<State>| {
            rt.state.back.as_ref().unwrap().store.flush();
            saved(db::setting(&db::open(&dir).unwrap(), KEY).unwrap().as_deref())
        };
        let count = rt.state.questions.len();
        rt.update(|s, tx| s.open_settings_at(crate::settings::Area::Chat, tx));
        wait(&mut rt, |s| s.settings.as_ref().unwrap().is_loaded());
        rt.update(|s, tx| s.edit_question(None, tx));
        rt.frame(1.0 / 60.0);
        rt.update(|s, tx| s.edit_question(Some(0), tx));
        assert_eq!(rt.state.questions.len(), count, "a blank one does not stay");
        rt.update(|s, tx| s.edit_question(None, tx));
        rt.frame(1.0 / 60.0);
        press(&mut rt, Key::Text("Risiken".into()));
        rt.update(|_, tx| tx.focus("question-text", false));
        rt.frame(1.0 / 60.0);
        press(&mut rt, Key::Text("Welche Risiken gibt es?".into()));
        rt.update(|s, tx| s.close_settings(tx));
        rt.frame(1.0 / 60.0);
        let own = Question { name: "Risiken".into(), text: "Welche Risiken gibt es?".into(), ..Question::default() };
        assert_eq!(stored(&rt).last(), Some(&own));

        press(&mut rt, Key::Command('j'));
        press(&mut rt, Key::Text("/".into()));
        assert!(rt.state.manage.picker.is_some());
        rt.frame(1.0 / 60.0);
        press(&mut rt, Key::Text("risik".into()));
        press(&mut rt, Key::Enter);
        assert!(rt.state.manage.picker.is_none());
        wait(&mut rt, |s| s.talk().is_some_and(|t| t.answered()));
        assert_eq!(rt.state.talk().unwrap().question(), own.text);
        // Anywhere but at the beginning, a slash is a slash.
        press(&mut rt, Key::Text("km".into()));
        press(&mut rt, Key::Text("/".into()));
        assert!(rt.state.manage.picker.is_none());

        rt.update(|s, tx| s.open_settings_at(crate::settings::Area::Chat, tx));
        rt.update(|s, tx| s.delete_question(count, tx));
        assert_eq!(stored(&rt).len(), count);
        rt.update(|s, tx| s.undo(tx));
        assert_eq!(stored(&rt).last(), Some(&own));
    }
}
