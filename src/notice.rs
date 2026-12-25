//! A few words for the guests that the call is recorded and transcribed, for the invitation or the chat of the call. The
//! user pastes them, Meety sends nothing. They only say what is known: how long Hex keeps the sound comes from Hex, and
//! the AI is not named where it gets nothing. That names are noted they say in doubt as well.

use rune::{ClipboardContent, El, TextEdit, Tx, col, text};
use rune_kit::{Kit, TextArea};

use crate::ai::Receiver;
use crate::calendar::{self, Attendee};
use crate::db;
use crate::language;
use crate::live::{self, Hex, Kept};
use crate::manage::Note;
use crate::meet;
use crate::ui::State;
use crate::unsaved::Place;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Notice {
    Invitation,
    Chat,
}

pub const ALL: [Notice; 2] = [Notice::Invitation, Notice::Chat];

/// What becomes of a recording.
#[derive(Clone, Debug, PartialEq)]
pub struct Facts {
    /// `None`: Hex does not say.
    sound: Option<Kept>,
    /// Who gets the transcript for the summary, if anybody.
    ai: Option<Receiver>,
    /// Hex sends it to a service of its own. `None`: it does not say.
    hex: Option<bool>,
    /// The browser may say who speaks: it does so for every call in Google Meet, whatever Meety knows of the call.
    names: bool,
}

impl Facts {
    /// As long as Hex has not answered.
    pub const UNKNOWN: Facts = Facts { sound: None, ai: None, hex: None, names: false };

    /// Runs the CLI, so not for the UI thread.
    pub fn of(hex: &Hex, ai: Option<Receiver>, names: bool) -> Self {
        Facts { sound: hex.keeps_sound(), ai, hex: hex.sends(), names }
    }
}

impl Notice {
    /// Setting: the user's own words. Without it, Meety uses its own.
    pub const fn key(self) -> &'static str {
        match self {
            Notice::Invitation => "notice_invitation",
            Notice::Chat => "notice_chat",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Notice::Invitation => "Copy notice for invitation",
            Notice::Chat => "Copy notice for chat",
        }
    }

    /// What the user must know the words leave out, as Hex did not say.
    fn left_out(self, facts: &Facts) -> Option<&'static str> {
        match (self == Notice::Invitation && facts.sound.is_none(), facts.hex.is_none()) {
            (true, true) => Some(
                "Hex didn’t say how long it keeps the audio, or whether it sends the transcript to an AI service. The \
                 notice leaves both out.",
            ),
            (true, false) => Some("Hex didn’t say how long it keeps the audio. The notice leaves that out."),
            (false, true) => {
                Some("Hex didn’t say whether it sends the transcript to an AI service. The notice leaves that out.")
            }
            (false, false) => None,
        }
    }

    fn standard(self, facts: &Facts, german: bool) -> String {
        let to = facts.ai.as_ref().map(|ai| receiver(ai, german)).unwrap_or_default();
        let sent = facts.ai.is_some();
        match (self, german) {
            (Notice::Invitation, true) => {
                let sound = match facts.sound {
                    Some(Kept::Days(1)) => "Die Tonaufnahme kommt dort nach einem Tag in den Papierkorb, das",
                    Some(Kept::Days(7)) => "Die Tonaufnahme kommt dort nach einer Woche in den Papierkorb, das",
                    Some(Kept::Days(_)) => "Die Tonaufnahme kommt dort nach einem Monat in den Papierkorb, das",
                    Some(Kept::Forever) => "Die Tonaufnahme bleibt dort, bis ich sie lösche, das",
                    None => "Das",
                };
                let summary = if sent { format!("; zur Zusammenfassung geht es {to}") } else { String::new() };
                let hex = match (facts.hex == Some(true), sent) {
                    (true, true) => " Mein Aufnahmeprogramm Hex schickt es außerdem an einen weiteren KI-Dienst.",
                    (true, false) => " Mein Aufnahmeprogramm Hex schickt es an einen KI-Dienst.",
                    _ => "",
                };
                let record = match facts.names {
                    true => "aufzeichnen, automatisch mitschreiben lassen und festhalten, wer spricht",
                    false => "aufzeichnen und automatisch mitschreiben lassen",
                };
                format!(
                    "Ich möchte dieses Gespräch auf meinem Mac {record}. {sound} Transkript behalte ich{summary}.{hex} \
                     Wer das nicht möchte, sagt mir bitte vorher oder im Gespräch Bescheid, dann zeichne ich nicht auf."
                )
            }
            (Notice::Invitation, false) => {
                let sound = match facts.sound {
                    Some(Kept::Days(1)) => "The audio goes to the Trash there after a day, and I keep",
                    Some(Kept::Days(7)) => "The audio goes to the Trash there after a week, and I keep",
                    Some(Kept::Days(_)) => "The audio goes to the Trash there after a month, and I keep",
                    Some(Kept::Forever) => "The audio stays there until I delete it, and I keep",
                    None => "I keep",
                };
                let summary = if sent { format!("; it goes {to} for a summary") } else { String::new() };
                let hex = match (facts.hex == Some(true), sent) {
                    (true, true) => " Hex, the app I record with, also sends it to another AI service.",
                    (true, false) => " Hex, the app I record with, sends it to an AI service.",
                    _ => "",
                };
                let record = match facts.names {
                    true => "on my Mac, have it transcribed automatically and note who speaks",
                    false => "on my Mac and have it transcribed automatically",
                };
                format!(
                    "I would like to record this meeting {record}. {sound} the \
                     transcript{summary}.{hex} If you would rather not be recorded, please tell me beforehand or during \
                     the meeting, and I will not record."
                )
            }
            (Notice::Chat, true) => {
                let record = match facts.names {
                    true => "auf, lasse es automatisch mitschreiben und halte fest, wer spricht",
                    false => "auf und lasse es automatisch mitschreiben",
                };
                let sent = match (sent, facts.hex == Some(true)) {
                    (true, true) => {
                        format!("das Transkript geht zur Zusammenfassung {to} und über Hex an einen weiteren KI-Dienst")
                    }
                    (true, false) => format!("das Transkript geht zur Zusammenfassung {to}"),
                    (false, true) => "das Transkript geht über mein Aufnahmeprogramm Hex an einen KI-Dienst".into(),
                    (false, false) => String::new(),
                };
                let first = format!("Ich zeichne dieses Gespräch auf meinem Mac {record}");
                chat(facts, first, ", ", &sent, "wer das nicht möchte, sagt bitte kurz Bescheid.")
            }
            (Notice::Chat, false) => {
                let record = match facts.names {
                    true => "on my Mac, having it transcribed automatically and noting who speaks",
                    false => "on my Mac and having it transcribed automatically",
                };
                let sent = match (sent, facts.hex == Some(true)) {
                    (true, true) => {
                        format!("the transcript goes {to} for a summary and through Hex to another AI service")
                    }
                    (true, false) => format!("the transcript goes {to} for a summary"),
                    (false, true) => "Hex, the app I record with, sends the transcript to an AI service".into(),
                    (false, false) => String::new(),
                };
                let first = format!("I am recording this meeting {record}");
                chat(facts, first, ", and ", &sent, "if you would rather not be recorded, please say so.")
            }
        }
    }
}

/// With its “to”, for the words of the guests.
fn receiver(ai: &Receiver, german: bool) -> String {
    match (ai, german) {
        (Receiver::Anthropic, true) => "an Anthropic (Claude)".into(),
        (Receiver::Anthropic, false) => "to Anthropic (Claude)".into(),
        (Receiver::OpenAi, true) => "an OpenAI (ChatGPT)".into(),
        (Receiver::OpenAi, false) => "to OpenAI (ChatGPT)".into(),
        (Receiver::ThisMac, true) => "an ein KI-Programm auf meinem Mac".into(),
        (Receiver::ThisMac, false) => "to an AI program on my Mac".into(),
        (Receiver::Provider(None) | Receiver::Server(None), true) => "an einen KI-Dienst".into(),
        (Receiver::Provider(None) | Receiver::Server(None), false) => "to an AI service".into(),
        (Receiver::Provider(Some(name)), true) => format!("an den KI-Anbieter {name}"),
        (Receiver::Provider(Some(name)), false) => format!("to the AI provider {name}"),
        (Receiver::Server(Some(host)), true) => format!("an den KI-Server {host}"),
        (Receiver::Server(Some(host)), false) => format!("to the AI server {host}"),
    }
}

/// One sentence, or two if it also says that the names are noted: that would be too long for one.
fn chat(facts: &Facts, first: String, and: &str, sent: &str, end: &str) -> String {
    let rest = if sent.is_empty() { end.to_owned() } else { format!("{sent}; {end}") };
    match (facts.names, sent.is_empty()) {
        (true, _) => format!("{first}. {}{}", rest[..1].to_uppercase(), &rest[1..]),
        (false, true) => format!("{first}; {rest}"),
        (false, false) => format!("{first}{and}{rest}"),
    }
}

/// The guests get it in German if the title or one of them is German, in English if that is as clear, and in doubt in
/// the language of this Mac.
fn german(title: &str, guests: &[Attendee], mac_is_german: bool) -> bool {
    let title_in = language::guess(title);
    let from = |ends: &[&str]| {
        let mut mails = guests.iter().filter(|g| !g.is_me).filter_map(|g| g.email.as_deref());
        mails.any(|m| m.rsplit_once('.').is_some_and(|(_, end)| ends.iter().any(|e| end.eq_ignore_ascii_case(e))))
    };
    if title_in.as_deref() == Some("de") || from(&["de", "at"]) {
        return true;
    }
    // "Weekly" and "Kick-off" are said in German as well.
    let english = title_in.as_deref() == Some("en") && title.split_whitespace().count() >= 3;
    !english && !from(&["uk", "us", "ie", "au", "nz"]) && mac_is_german
}

/// What fits this page: nothing once the call is over.
pub fn offered(s: &State, page: &str) -> &'static [Notice] {
    if s.record.is_open(page) {
        &ALL[1..]
    } else if live::is_event(page) && s.event_of(page).is_some() {
        &ALL
    } else {
        &[]
    }
}

impl State {
    /// `page`: that of the event or the recording.
    pub fn copy_notice(&mut self, which: Notice, page: &str, tx: &mut Tx) {
        tx.instant();
        let event = self.event_of(page).map(|u| &u.event);
        let (title, guests, link) =
            event.map(|e| (e.title.clone(), e.attendees.clone(), e.link.clone())).unwrap_or_default();
        let recording = self.record.is_current(page).then(|| page.to_owned());
        let ai = (!self.no_ai(page)).then(|| self.ai.choice.receiver());
        let Some(back) = &self.back else { return };
        let (app, hex) = (back.app.clone(), back.hex.clone());
        // On the writer, so that what was just typed in the settings counts.
        back.store.run(move |conn| {
            let read = || db::Result::Ok((db::setting(conn, which.key())?, db::setting(conn, meet::ON)?.is_some()));
            let read = read().map_err(|e| e.to_string());
            std::thread::spawn(move || {
                let ready = read.map(|(own, names)| {
                    own.map(|own| (own, None)).unwrap_or_else(|| {
                        let app = recording.and_then(|id| hex.app(&id)).flatten();
                        let names = names && calendar::may_be_meet(app.as_deref(), link.as_deref());
                        let facts = Facts::of(&hex, ai, names);
                        let words = which.standard(&facts, german(&title, &guests, language::mac_is_german()));
                        (words, Some(facts))
                    })
                });
                app.update(move |s: &mut State, tx: &mut Tx| match ready {
                    Ok((words, facts)) => s.notice_ready(which, words, facts, tx),
                    Err(e) => s.failed(format!("The notice can’t be read: {e}"), tx),
                });
            });
        });
    }

    fn notice_ready(&mut self, which: Notice, words: String, facts: Option<Facts>, tx: &mut Tx) {
        self.copy(which.key().into(), ClipboardContent::new(words), tx);
        let left_out = facts.and_then(|facts| which.left_out(&facts));
        if which == Notice::Chat && self.record.hud.notice_copied(left_out) {
            return;
        }
        match left_out {
            // Not just a hint: it is longer, and must not get lost next to an Undo.
            Some(words) => {
                let text = format!("Copied. {words}");
                self.note(Note { text, undo: None, instead: None, next: None, until: 0.0 }, tx);
            }
            None => self.hint("Copied. Paste it for your guests.", tx),
        }
    }

    /// For the settings, which show the standard words.
    pub fn load_notice_facts(&self) {
        let Some(back) = &self.back else { return };
        let (app, hex) = (back.app.clone(), back.hex.clone());
        std::thread::spawn(move || {
            let facts = Facts::of(&hex, None, false);
            app.update(move |s: &mut State, _: &mut Tx| {
                if let Some(settings) = &mut s.settings {
                    settings.facts = Some(facts);
                }
            });
        });
    }

    pub fn keep_notice(&mut self, which: Notice, words: &str) {
        self.keep(Place::Setting(which.key()), (!words.is_empty()).then(|| words.to_owned()));
    }
}

/// The part of the settings page. `facts`: `None` as long as Hex has not answered. `names`: these are noted.
pub fn setting(edits: &[(String, TextEdit); 2], facts: Option<&Facts>, ai: Receiver, names: bool, k: &Kit) -> El {
    let shown = Facts { ai: Some(ai), names, ..facts.cloned().unwrap_or(Facts::UNKNOWN) };
    let german = language::mac_is_german();
    let field = |i: usize, name: &str| {
        let which = ALL[i];
        let label = text(name.to_owned()).font(k.ty.ui).color(k.c.text_muted);
        let field = TextArea::new(&edits[i].1)
            .width(None)
            .auto_grow(2, 12)
            .return_inserts_newline(true)
            .line_home_end(true)
            .scroll_bar(true)
            .label(name)
            .placeholder(which.standard(&shown, german))
            .on_edit_opt(move |s: &mut State| Some(&mut s.settings.as_mut()?.notices.as_mut()?[i].1))
            .on_change(move |s: &mut State, tx: &mut Tx| s.settings_changed(which.key(), tx))
            .build(k)
            .key(which.key());
        // The user's own words say what they say.
        let left_out = facts.filter(|_| edits[i].1.text.is_empty()).and_then(|facts| which.left_out(facts));
        let left_out = left_out.map(|words| {
            let line = text(words).font(k.ty.ui).color(k.c.text_muted).wrap();
            line.key(format!("{}-left-out", which.key()))
        });
        col().w_full().gap(6.0).child(label).child(field).children(left_out)
    };
    col().w_full().pt(10.0).gap(14.0).child(field(0, "For the invitation")).child(field(1, "For the chat of the call"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::live::tests::{answer, fake};

    const FACTS: Facts =
        Facts { sound: Some(Kept::Days(7)), ai: Some(Receiver::Anthropic), hex: Some(false), names: false };

    #[test]
    fn says_only_what_is_true() {
        for german in [true, false] {
            let words = |which: Notice, facts| which.standard(&facts, german);
            for which in ALL {
                let all = words(which, FACTS);
                assert!(all.contains("Anthropic") && !all.contains("Hex"), "{all}");
                assert!(!words(which, Facts { ai: None, ..FACTS }).contains("Anthropic"));
                let both = words(which, Facts { hex: Some(true), ai: None, ..FACTS });
                assert!(both.contains("Hex") && !both.contains("Anthropic"), "{both}");
            }
            assert_eq!(words(Notice::Invitation, FACTS).matches(". ").count(), 2, "three sentences");
            assert_eq!(words(Notice::Chat, FACTS).matches(". ").count(), 0, "one");
            for (which, sentences) in [(Notice::Invitation, 2), (Notice::Chat, 1)] {
                for (sent, hex) in [(true, false), (true, true), (false, true), (false, false)] {
                    let plain = Facts { ai: sent.then_some(Receiver::Anthropic), hex: Some(hex), ..FACTS };
                    let names = words(which, Facts { names: true, ..plain.clone() });
                    let noted = |words: &str| words.contains("wer spricht") || words.contains("who speaks");
                    assert!(noted(&names) && !noted(&words(which, plain)), "{names}");
                    let extra = usize::from(which == Notice::Invitation && hex);
                    assert_eq!(names.matches(". ").count(), sentences + extra, "{names}");
                    assert!(names.split(". ").all(|s| s.starts_with(char::is_uppercase)), "{names}");
                }
            }
            let unknown = words(Notice::Invitation, Facts { sound: None, ..FACTS });
            assert!(!["Ton", "audio", "Trash"].iter().any(|w| unknown.contains(w)), "{unknown}");
        }
    }

    #[test]
    fn names_who_gets_it() {
        let words = |ai, german| Notice::Chat.standard(&Facts { ai: Some(ai), ..FACTS }, german);
        let host = || Receiver::Server(Some("ai.nordwind.example".into()));
        assert!(words(host(), true).contains("geht zur Zusammenfassung an den KI-Server ai.nordwind.example"));
        assert!(words(host(), false).contains("goes to the AI server ai.nordwind.example for a summary"));
        for german in [true, false] {
            assert!(words(Receiver::OpenAi, german).contains("OpenAI"));
            for ai in [Receiver::OpenAi, Receiver::ThisMac, Receiver::Provider(Some("acme".into())), host()] {
                assert!(!words(ai, german).contains("Anthropic"));
            }
        }
    }

    #[test]
    fn says_what_is_left_out() {
        let silent = Facts { sound: None, hex: None, ..FACTS };
        for which in ALL {
            assert_eq!(which.left_out(&FACTS), None);
            assert!(which.left_out(&Facts { hex: None, ..FACTS }).unwrap().contains("AI service"));
            assert!(which.left_out(&silent).unwrap().contains("AI service"));
        }
        assert!(Notice::Invitation.left_out(&silent).unwrap().contains("audio"));
        // On the page, although there is an Undo.
        let (mut rt, _dir) = crate::prep::tests::start("notice-silent");
        let hex = fake("notice-silent-hex");
        answer(&hex, 3, "");
        rt.state.back.as_mut().unwrap().hex = hex;
        for which in ALL {
            rt.update(|s, tx| {
                (s.copied, s.manage.note) = (None, None);
                s.copy_notice(which, "event-a", tx);
            });
            crate::ui::tests::wait(&mut rt, |s| s.manage.note.is_some());
            let said = &rt.state.manage.note.as_ref().unwrap().text;
            assert!(said.starts_with("Copied.") && said.contains("AI service"), "{said}");
        }
        // And in the settings, below the words.
        rt.update(|s, tx| s.open_settings_at(crate::settings::Area::Recording, tx));
        crate::ui::tests::wait(&mut rt, |s| {
            s.settings.as_ref().is_some_and(|s| s.facts.is_some() && s.notices.is_some())
        });
        rt.frame(1.0 / 60.0);
        assert!(rt.find("notice_chat-left-out").is_some());
        rt.update(|s, _| s.settings.as_mut().unwrap().facts = Some(FACTS));
        rt.frame(1.0 / 60.0);
        assert!(rt.find("notice_chat-left-out").is_none());
    }

    #[test]
    fn the_language_is_that_of_the_guests() {
        let guest = |mail: &str| Attendee {
            name: None,
            email: Some(mail.into()),
            is_me: mail.starts_with("me@"),
            reply: crate::calendar::Reply::Accepted,
        };
        let is =
            |title: &str, mails: &[&str], mac| german(title, &mails.iter().map(|m| guest(m)).collect::<Vec<_>>(), mac);
        assert!(is("Besprechung der neuen Angebote mit dem Kunden", &["a@x.com"], false));
        assert!(is("Weekly", &["a@x.de"], false) && is("Weekly", &["a@x.com"], true));
        assert!(!is("Quarterly planning with the product team", &["a@x.com"], true));
        assert!(!is("Weekly", &["a@x.co.uk", "me@x.de"], true), "one’s own address says nothing about the guests");
        assert!(!is("", &[], false) && is("", &[], true));
    }

    #[test]
    fn the_shorter_time_counts_and_nothing_is_guessed() {
        let hex = fake("notice-kept");
        let kept = |value: &str| {
            answer(&hex, 0, &format!(r#"{{"status":"settings","settings":[{{"value":"{value}"}}]}}"#));
            hex.keeps_sound()
        };
        assert_eq!(kept("day"), Some(Kept::Days(1)));
        assert_eq!(kept("none"), Some(Kept::Days(7)), "follows the meetings, which stay a week by default");
        assert_eq!(kept("forever"), Some(Kept::Forever));
        answer(&hex, 0, r#"{"status":"settings","settings":[{"value":null}]}"#);
        assert_eq!(hex.keeps_sound(), Some(Kept::Days(7)), "the same without a value");
        assert_eq!(kept("fortnight"), None);
        answer(&hex, 3, "");
        assert_eq!(hex.keeps_sound(), None);
        assert!(Kept::Days(30) < Kept::Forever);
    }

    #[test]
    fn is_copied_from_the_page_and_the_own_words_win() {
        let (mut rt, dir) = crate::prep::tests::start("notice-page");
        crate::prep::tests::tap(&mut rt, "event-a");
        assert_eq!(offered(&rt.state, "event-a"), ALL);
        assert!(offered(&rt.state, "m1").is_empty() && offered(&rt.state, "draft-1").is_empty());
        let board = rune::clipboard::memory();
        rt.use_clipboard(&board);
        let copied = |rt: &mut rune::Runtime<State>, which: Notice| {
            rt.update(move |s, tx| {
                s.copied = None;
                s.copy_notice(which, "event-a", tx);
            });
            crate::ui::tests::wait(rt, |s| s.copied.is_some());
            {
                rt.frame(1.0 / 60.0);
                board.content().unwrap().text().to_owned()
            }
        };
        let noted = |words: String| words.contains("wer spricht") || words.contains("who speaks");
        let chat = copied(&mut rt, Notice::Chat);
        assert!(chat.contains("Anthropic") && !noted(chat), "a call in Meet, but the names are off");
        rt.update(|s, _| s.keep(Place::Setting(meet::ON), Some("on".into())));
        assert!(noted(copied(&mut rt, Notice::Chat)) && noted(copied(&mut rt, Notice::Invitation)));
        let link = |rt: &mut rune::Runtime<State>, to: &str| {
            let to = Some(to.to_owned());
            rt.update(move |s, _| s.today.list.iter_mut().for_each(|u| u.event.link = to.clone()));
        };
        link(&mut rt, "https://zoom.us/j/1");
        assert!(!noted(copied(&mut rt, Notice::Chat)) && !noted(copied(&mut rt, Notice::Invitation)));
        rt.update(|s, _| s.keep_notice(Notice::Chat, "My own words"));
        assert_eq!(copied(&mut rt, Notice::Chat), "My own words");
        crate::gate::set_meeting(&db::open(&dir).unwrap(), "event-a", true).unwrap();
        rt.update(|s, _| s.reload());
        crate::ui::tests::wait(&mut rt, |s| s.no_ai("event-a"));
        assert!(!copied(&mut rt, Notice::Invitation).contains("Anthropic"));
    }

    /// Then the names are noted all the same.
    #[test]
    fn names_are_mentioned_unless_it_is_surely_another_service() {
        let (mut rt, _dir) = crate::prep::tests::start("notice-app");
        let hex = fake("notice-app-hex");
        rt.state.back.as_mut().unwrap().hex = hex.clone();
        rt.update(|s, _| s.keep(Place::Setting(meet::ON), Some("on".into())));
        let board = rune::clipboard::memory();
        rt.use_clipboard(&board);
        let apps = [("null", true), (r#""Helium""#, true), (r#""Google Meet""#, true), (r#""Microsoft Teams""#, false)];
        for (i, (app, noted)) in apps.into_iter().enumerate() {
            let id = format!("9-{i}");
            let dir = hex.dir.join(&id);
            std::fs::create_dir_all(&dir).unwrap();
            let manifest = format!(r#"{{"id":"{id}","status":"recording","app":{app}}}"#);
            std::fs::write(dir.join("manifest.json"), manifest).unwrap();
            let status = live::Status::Recording;
            let r = live::Recording { id: id.clone(), title: None, started_at_ms: crate::record::now(), status };
            rt.update(|s, tx| {
                s.recorded(live::Event::Changed(r), tx);
                s.copied = None;
                s.copy_notice(Notice::Chat, &id, tx);
            });
            crate::ui::tests::wait(&mut rt, |s| s.copied.is_some());
            rt.frame(1.0 / 60.0);
            let words = board.content().unwrap().text().to_owned();
            assert_eq!(words.contains("wer spricht") || words.contains("who speaks"), noted, "{app}: {words}");
        }
    }
}
