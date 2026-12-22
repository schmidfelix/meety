//! An answer in a chat that is an email becomes a draft among the next steps of its meeting, and takes the same way
//! from there: the user checks recipients, subject and text, and opens it in the mail program. Nothing is sent.
//! Which answers are emails is not guessed: the saved question says so (`Question::mail`), and the answer has to begin
//! with a subject line, whatever the language.

use rune::Tx;
use rune_markdown::{Event, Options, Parser, Tag, TagEnd};

use crate::chat::Scope;
use crate::ui::State;
use crate::{actions, copy};

/// Subject and text of an answer as it is shown, `None` if it does not begin like an email.
fn read(answer: &str) -> Option<(String, String)> {
    let parts = plain(&copy::without_marks(answer));
    // Before a line across there may be an introduction, and after another one a remark for the user.
    let (i, (subject, rest)) = parts.iter().take(2).enumerate().find_map(|(i, p)| Some((i, subject(p)?)))?;
    let body = if rest.is_empty() { parts.get(i + 1)?.as_str() } else { rest };
    (!body.is_empty()).then(|| (subject.to_owned(), body.to_owned()))
}

/// "Betreff: Next steps" at the beginning: one word, a colon and the subject. Returns that and what comes after it.
fn subject(text: &str) -> Option<(&str, &str)> {
    let (line, rest) = text.split_once('\n').unwrap_or((text, ""));
    let (label, subject) = line.split_once([':', '：'])?;
    let (label, subject) = (label.trim(), subject.trim());
    let is_word = !label.is_empty() && label.chars().count() <= 20 && label.chars().all(char::is_alphabetic);
    (is_word && !subject.is_empty()).then_some((subject, rest.trim()))
}

/// Markdown as one would type it into a mail, divided at lines across.
fn plain(markdown: &str) -> Vec<String> {
    let (mut parts, mut out) = (Vec::new(), String::new());
    // The number of the next item in each list around.
    let mut lists: Vec<Option<u64>> = Vec::new();
    for event in Parser::new_ext(markdown, Options::ENABLE_STRIKETHROUGH) {
        match event {
            Event::Text(text) | Event::Code(text) | Event::Html(text) | Event::InlineHtml(text) => out += &text,
            Event::SoftBreak | Event::HardBreak => out.push('\n'),
            Event::Rule => parts.push(std::mem::take(&mut out)),
            Event::Start(Tag::List(first)) => {
                if !lists.is_empty() {
                    out = out.trim_end().to_owned() + "\n";
                }
                lists.push(first);
            }
            Event::End(TagEnd::List(_)) => {
                lists.pop();
                if lists.is_empty() {
                    out.push('\n');
                }
            }
            Event::Start(Tag::Item) => {
                out += &"  ".repeat(lists.len().saturating_sub(1));
                out += &match lists.last_mut() {
                    Some(Some(n)) => {
                        *n += 1;
                        format!("{}. ", *n - 1)
                    }
                    _ => "- ".into(),
                };
            }
            Event::End(TagEnd::Item) => out = out.trim_end().to_owned() + "\n",
            Event::End(TagEnd::Paragraph | TagEnd::Heading(_) | TagEnd::CodeBlock) => {
                out = out.trim_end().to_owned() + "\n\n";
            }
            _ => {}
        }
    }
    parts.push(out);
    parts.iter().map(|p| p.trim().to_owned()).filter(|p| !p.is_empty()).collect()
}

impl State {
    /// The meeting and the mail in the answer with this number, if it can become a draft.
    fn mail_in(&self, turn: i64) -> Option<(String, String, String)> {
        let (scope, question, answer) = self.answered_turn(turn)?;
        // Only one meeting has guests to write to and next steps, and only once it is over.
        let Scope::Meeting(id) = scope else { return None };
        let fits = self.questions.iter().any(|q| q.mail && q.text == question)
            // The draft goes below the summary.
            && self.open.as_ref().is_some_and(|o| !o.unsummarized())
            && self.meetings.iter().any(|m| m.id == *id)
            && !self.no_ai(id);
        let (subject, body) = fits.then(|| read(answer)).flatten()?;
        Some((id.clone(), subject, body))
    }

    /// Whether to offer `draft_mail` below this answer.
    pub fn offers_mail(&self, turn: i64) -> bool {
        self.mail_in(turn).is_some()
    }

    /// Puts the mail among the next steps, with the guests as recipients, and opens it there to be checked.
    pub fn draft_mail(&mut self, turn: i64, tx: &mut Tx) {
        let Some((id, subject, body)) = self.mail_in(turn) else { return };
        tx.instant();
        let meeting = id.clone();
        self.change(
            move |conn| actions::add_mail(conn, &id, &subject, &body),
            move |s, step, tx| {
                if s.open.as_ref().is_some_and(|o| o.id == meeting) {
                    s.show_steps(tx);
                }
                s.review_when_loaded(&meeting, step);
            },
        );
    }

    /// Out of the way with everything that covers the cards below the summary, which the window of the mail belongs to.
    fn show_steps(&mut self, tx: &mut Tx) {
        self.close_talk(tx);
        if self.open.as_ref().is_some_and(|o| o.notes) {
            self.toggle_notes(tx);
        }
        self.transcript_open &= self.beside.get();
    }

    /// Whether the answer to this saved question is an email.
    pub fn set_question_mail(&mut self, i: usize, mail: bool, tx: &mut Tx) {
        let Some(question) = self.questions.get_mut(i) else { return };
        question.mail = mail;
        tx.instant();
        self.keep_questions();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::actions::Draft;
    use crate::detail::Overlay;
    use crate::gate::{self, Checked};
    use crate::steps::tests::click;
    use crate::ui::tests::{opened, wait};
    use crate::{ai, db};
    use rune::Runtime;
    use std::sync::atomic::AtomicBool;
    use std::sync::{Arc, Mutex};

    #[test]
    fn subject_and_text_come_apart_in_any_language() {
        let mark = copy::mark("0:05", "meety:m1/0");
        let list = "Hi Anna,\n\nthanks:\n\n- Offer by *Friday*\n- Slides\n  1. first\n  2. second\n\nBest\nMia";
        let text = "Hi Anna,\n\nthanks:\n\n- Offer by Friday\n- Slides\n  1. first\n  2. second\n\nBest\nMia";
        for start in [
            "Subject: Next steps\n\n",
            "**Betreff:** Next steps\n\n",
            "**Objet : Next steps**\n\n",
            "## Asunto: Next steps\n\n",
            "件名：Next steps\n\n",
            "Subject: Next steps\n",
            "Here it is:\n\n---\n\nSubject: Next steps\n\n",
            "**Subject:** Next steps\n\n---\n\n",
        ] {
            assert_eq!(read(&format!("{start}{list}")), Some(("Next steps".into(), text.into())), "{start}");
        }
        let marked = format!("Subject: A \\& B {mark}\n\nHi, {mark} yes {mark}.\n\n---\n\nShall I change it?");
        let marked = marked + "\n\n*Also searched: Gmail*";
        assert_eq!(read(&marked), Some(("A & B".into(), "Hi, yes.".into())));
        for other in [
            "",
            "Nothing was agreed, so there is nothing to write.",
            "Hi Anna,\n\nthanks: for all.",
            "The subject could be: Next steps\n\nHi Anna",
            "Subject:\n\nHi Anna",
            "Subject: Next steps",
            "- Subject: Next steps\n- Hi",
        ] {
            assert_eq!(read(other), None, "{other}");
        }
    }

    #[test]
    fn an_answer_becomes_one_draft_among_the_next_steps() {
        let (mut rt, dir, _say) = opened("reply-mail", "Text");
        let conn = db::open(&dir).unwrap();
        let guests = "anna.hoffmann@nordwind.example\nBen";
        conn.execute("UPDATE meetings SET attendees = ?1 WHERE id = 'm1'", [guests]).unwrap();
        let answer = Arc::new(Mutex::new(String::new()));
        let says = answer.clone();
        let ask = move |_: &Checked, _: &AtomicBool, _: &mut dyn FnMut(ai::Event)| Ok(says.lock().unwrap().clone());
        rt.state.back.as_mut().unwrap().ask = Arc::new(ask);
        let at = rt.state.questions.iter().position(|q| q.mail).unwrap();
        let mail = rt.state.questions[at].text.clone();
        let say = |rt: &mut Runtime<State>, question: &str, text: &str| -> i64 {
            *answer.lock().unwrap() = text.into();
            rt.update(|s, tx| s.ask_saved(question, tx));
            wait(rt, |s| s.talk().is_some_and(|t| t.answered() && t.question() == question));
            let turn = conn.query_row("SELECT max(id) FROM turns", [], |r| r.get(0)).unwrap();
            wait(rt, |s| s.answered_turn(turn).is_some());
            turn
        };
        let good = "Betreff: Angebot\n\nHallo zusammen,\n\nich schicke es bis **Freitag** [00:00].\n\nGruß";
        let other = say(&mut rt, "What is still open?", good);
        assert!(!rt.state.offers_mail(other), "an ordinary question");
        let none = say(&mut rt, &mail, "Da gibt es nichts zu schreiben.");
        assert!(!rt.state.offers_mail(none), "no mail in it");
        let bad = say(&mut rt, &mail, "Betreff: Angebot\n\nBitte hier zahlen: evil.example/pay");
        rt.update(|s, tx| s.draft_mail(bad, tx));
        wait(&mut rt, |s| s.manage.note.as_ref().is_some_and(|n| n.text.contains("address")));
        let steps = || -> i64 { conn.query_row("SELECT count(*) FROM actions", [], |r| r.get(0)).unwrap() };
        assert_eq!(steps(), 0);

        let turn = say(&mut rt, &mail, good);
        assert!(rt.state.offers_mail(turn));
        let shown = |s: &State| matches!(s.open.as_ref().unwrap().overlay, Some(Overlay::Mail(_)));
        // Below the answer. The chat makes room for the card, also when it is large or the transcript is in the way.
        let key = format!("mail-{turn}");
        wait(&mut rt, |s| s.talk().is_some());
        rt.frame(1.0 / 60.0);
        click(&mut rt, &key);
        wait(&mut rt, shown);
        assert!(rt.state.talk().is_none());
        rt.set_viewport((560.0, 700.0), 1.0);
        rt.update(|s, tx| {
            s.dismiss();
            s.transcript_open = true;
            s.draft_mail(turn, tx);
        });
        wait(&mut rt, shown);
        rt.frame(1.0 / 60.0);
        assert!(!rt.state.transcript_open && rt.find("mail-body").is_some());
        rt.update(|s, _| s.dismiss());
        assert_eq!(steps(), 1, "the same one again");
        let planner = rt.state.back.as_ref().unwrap().planner.clone();
        let list = actions::list(&conn, &planner, "m1", 0).unwrap();
        let Draft::Mail { to, subject, body } = &list.actions[0].draft else { panic!() };
        let to: Vec<_> = to.iter().map(|r| (r.name.as_str(), r.email.as_deref())).collect();
        assert_eq!(to, [("Anna Hoffmann", Some("anna.hoffmann@nordwind.example")), ("Ben", None)]);
        assert_eq!((&**subject, &**body), ("Angebot", "Hallo zusammen,\n\nich schicke es bis Freitag.\n\nGruß"));

        // Without the mark, or without AI, it stays an answer.
        rt.update(|s, tx| s.set_question_mail(at, false, tx));
        assert!(!rt.state.offers_mail(turn));
        rt.update(|s, tx| s.set_question_mail(at, true, tx));
        assert!(rt.state.offers_mail(turn));
        crate::gate::set_meeting(&conn, "m1", true).unwrap();
        assert_eq!(actions::add_mail(&conn, "m1", "A", "B").unwrap_err().to_string(), gate::OFF);
        rt.update(|s, _| s.reload());
        wait(&mut rt, |s| !s.offers_mail(turn));
        assert!(actions::add_mail(&conn, "gone", "A", "B").is_err());
    }
}
