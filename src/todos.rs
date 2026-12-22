//! The to-dos of all meetings on one page. They live in the summaries and nowhere else: a tick here is the tick there.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use rune::{El, Key, KeyEvent, Tx, col, icon, row, text};
use rune_kit::{Kit, glyphs};
use rusqlite::Connection;

use crate::db::{self, Meeting, Result};
use crate::detail::{BOX, BOX_DONE};
use crate::folder;
use crate::manage::{MenuFor, Place, Tick, pressed_chip, short_day};
use crate::record::now;
use crate::summary::{self, Rest, Task, TaskKey};
use crate::ui::{ASK_ALL, BODY, LIST, State, TITLE, list_page, pressable, rows};
use crate::unsaved;

/// Older ones are folded in: what is still open after this time is rarely urgent.
const RECENT_MS: i64 = 14 * 24 * 60 * 60 * 1000;

#[derive(Default)]
pub struct Todos {
    /// By meeting. `None`: not read yet.
    tasks: Option<Tasks>,
    rows: Vec<Row>,
    /// Only those of this folder.
    pub folder: Option<i64>,
    with_done: bool,
    with_older: bool,
    /// Ticked on this visit. They stay in their place until one leaves the page.
    ticked: HashSet<(String, TaskKey)>,
    /// A row chosen with the arrow keys.
    cursor: Option<(String, TaskKey)>,
}

enum Row {
    Head(&'static str),
    Task {
        meeting: usize,
        task: Task,
    },
    /// Shows and hides the older ones, with their number.
    Older(usize),
}

type Tasks = HashMap<String, Vec<Task>>;

/// The tasks in all summaries, and what is left of the transcripts with a removed passage. Tasks that rest on such a
/// passage stay out.
pub fn read(conn: &Connection) -> std::result::Result<(Tasks, HashMap<String, Rest>), String> {
    let read = || -> Result<_> {
        let (mut tasks, mut rests) = (Tasks::new(), HashMap::new());
        for (id, html) in db::with_tasks(conn)? {
            let rest = db::rest(conn, &id)?;
            tasks.insert(id.clone(), parse(&html, rest.as_ref()));
            rests.extend(rest.map(|rest| (id, rest)));
        }
        Ok((tasks, rests))
    };
    read().map_err(|e| e.to_string())
}

fn parse(html: &str, rest: Option<&Rest>) -> Vec<Task> {
    let edit = summary::load(html);
    let mut tasks = summary::tasks(&edit, &summary::ai_lines(html));
    tasks.retain(|t| !rest.is_some_and(|rest| summary::rests_on_removed(&edit, t.range.start, rest)));
    tasks
}

fn row_key(id: &str, key: TaskKey) -> String {
    format!("todo-{id}-{key:?}")
}

impl State {
    pub fn at_todos(&self) -> bool {
        self.open.is_none()
            && self.settings.is_none()
            && self.full_talk().is_none()
            && self.manage.place == Place::Todos
            && !self.searching()
    }

    /// After changing the place.
    pub fn enter_todos(&mut self) {
        self.todos.ticked.clear();
        self.todos.cursor = None;
        if self.manage.place == Place::Todos {
            self.arrange_todos();
            self.reload();
        }
    }

    pub fn set_todos(&mut self, (mut tasks, rests): (Tasks, HashMap<String, Rest>)) {
        // What could not be written yet counts, not what the database has.
        for m in &self.meetings {
            if let Some(Some(html)) = self.unsaved.value(&unsaved::Place::Summary(m.id.clone())) {
                tasks.insert(m.id.clone(), parse(html, rests.get(&m.id)));
            }
        }
        self.todos.tasks = Some(tasks);
        self.arrange_todos();
    }

    /// Newest first, the user's own before those of others.
    pub fn arrange_todos(&mut self) {
        if self.todos.folder.is_some_and(|id| self.folder(Some(id)).is_none()) {
            self.todos.folder = None;
        }
        let todos = &mut self.todos;
        let Some(tasks) = &todos.tasks else { return };
        let since = now() - RECENT_MS;
        // Mine, those of others, older ones of mine and of others.
        let mut parts: [Vec<Row>; 4] = Default::default();
        for (meeting, m) in self.meetings.iter().enumerate() {
            if todos.folder.is_some() && m.folder != todos.folder {
                continue;
            }
            for task in tasks.get(&m.id).into_iter().flatten() {
                if task.done && !todos.with_done && !todos.ticked.contains(&(m.id.clone(), task.key)) {
                    continue;
                }
                let part = if m.started_at_ms < since { 2 } else { 0 } + !task.mine as usize;
                parts[part].push(Row::Task { meeting, task: task.clone() });
            }
        }
        let [mine, others, mut older, older_others] = parts;
        older.extend(older_others);
        todos.rows.clear();
        for (head, list) in [("For me", mine), ("For others", others)] {
            if !list.is_empty() {
                todos.rows.push(Row::Head(head));
                todos.rows.extend(list);
            }
        }
        if !older.is_empty() {
            todos.rows.push(Row::Older(older.len()));
            if todos.with_older {
                todos.rows.extend(older);
            }
        }
        if self.todos.cursor.is_some() && self.chosen_todo().is_none() {
            self.todos.cursor = None;
        }
    }

    fn todo_at(&self, i: usize) -> Option<(&Meeting, &Task)> {
        match self.todos.rows.get(i)? {
            Row::Task { meeting, task } => Some((self.meetings.get(*meeting)?, task)),
            _ => None,
        }
    }

    fn todos(&self) -> impl DoubleEndedIterator<Item = (&Meeting, &Task)> {
        (0..self.todos.rows.len()).filter_map(|i| self.todo_at(i))
    }

    fn chosen_todo(&self) -> Option<(&Meeting, &Task)> {
        let (id, key) = self.todos.cursor.as_ref()?;
        self.todos().find(|(m, t)| m.id == *id && t.key == *key)
    }

    /// What one can limit the page to: folders with open tasks, and the one chosen.
    pub fn todo_folders(&self) -> Vec<(Option<i64>, String)> {
        let tasks = self.todos.tasks.iter().flatten();
        let open: HashSet<&String> = tasks.filter(|(_, list)| list.iter().any(|t| !t.done)).map(|(id, _)| id).collect();
        let with: HashSet<i64> =
            self.meetings.iter().filter(|m| open.contains(&m.id)).filter_map(|m| m.folder).collect();
        let folders = self.manage.folders.iter().filter(|f| with.contains(&f.id) || self.todos.folder == Some(f.id));
        let label = |f: &crate::filing::Folder| match &f.emoji {
            Some(emoji) => format!("{emoji}  {}", f.name),
            None => f.name.clone(),
        };
        [(None, "All folders".to_owned())].into_iter().chain(folders.map(|f| (Some(f.id), label(f)))).collect()
    }

    pub fn todos_of(&mut self, folder: Option<i64>, tx: &mut Tx) {
        self.todos.folder = folder;
        self.show_todos(tx);
    }

    fn show_todos(&mut self, tx: &mut Tx) {
        tx.instant();
        self.todos.ticked.clear();
        self.arrange_todos();
        tx.scroll_to_y(LIST, 0.0);
    }

    fn toggle_task(&mut self, id: String, key: TaskKey, tx: &mut Tx) {
        let task = self.todos.tasks.iter_mut().flatten().find(|(m, _)| **m == id);
        let Some(task) = task.and_then(|(_, list)| list.iter_mut().find(|t| t.key == key)) else { return };
        task.done = !task.done;
        let (done, text) = (task.done, task.text.clone());
        self.todos.ticked.insert((id.clone(), key));
        self.arrange_todos();
        self.tick_task(&id, key, done, tx);
        self.ticked(Tick { id, task: key, done, text }, tx);
    }

    fn step_todo(&mut self, down: bool, tx: &mut Tx) {
        let all: Vec<_> = self.todos().map(|(m, t)| (m.id.clone(), t.key)).collect();
        let at = self.todos.cursor.as_ref().and_then(|c| all.iter().position(|t| t == c));
        let next = match at {
            Some(at) if down => (at + 1).min(all.len() - 1),
            Some(at) => at.saturating_sub(1),
            None if down => 0,
            None => all.len().saturating_sub(1),
        };
        let Some((id, key)) = all.get(next) else { return };
        tx.instant();
        // Or space would press the button clicked last.
        tx.blur();
        if next == 0 {
            tx.scroll_to_y(LIST, 0.0);
        } else {
            tx.scroll_into_view_in(LIST, row_key(id, *key));
        }
        self.todos.cursor = all.into_iter().nth(next);
    }
}

pub fn on_key(s: &mut State, ev: &KeyEvent, tx: &mut Tx) -> bool {
    if !s.at_todos() || ev.mods.cmd || ev.mods.alt || ev.mods.ctrl {
        return false;
    }
    match &ev.key {
        Key::Down => s.step_todo(true, tx),
        Key::Up => s.step_todo(false, tx),
        Key::Enter | Key::Text(_) => {
            let Some((id, key)) = s.chosen_todo().map(|(m, t)| (m.id.clone(), t.key)) else { return false };
            match &ev.key {
                Key::Enter => s.open_task(id, key, tx),
                Key::Text(t) if t == " " => s.toggle_task(id, key, tx),
                _ => return false,
            }
        }
        _ => return false,
    }
    true
}

pub fn page(s: &State, k: &Rc<Kit>, (width, height): (f32, f32), glass: bool) -> El {
    let todos = &s.todos;
    let kit = k.clone();
    let list = rows(
        todos.rows.len(),
        54.0,
        |s, i| match &s.todos.rows[i] {
            Row::Head(head) => Cow::Borrowed(*head),
            Row::Older(_) => Cow::Borrowed("older"),
            Row::Task { meeting, task } => Cow::Owned(row_key(&s.meetings[*meeting].id, task.key)),
        },
        move |s, i| match &s.todos.rows[i] {
            Row::Head(head) => heading(head, &kit),
            Row::Older(count) => older(*count, s.todos.with_older, &kit),
            Row::Task { meeting, task } => task_row(s, &s.meetings[*meeting], task, width, &kit),
        },
    );
    let empty = (todos.tasks.is_some() && todos.rows.is_empty()).then(|| {
        let hint = if todos.folder.is_some() { "Nothing open in this folder." } else { "Nothing open." };
        text(hint).font(BODY).color(k.c.text_muted).pt(20.0)
    });
    let content =
        col().child(head(s, k)).children(unsaved::notice(s, k).map(|p| p.mt(16.0))).child(list).children(empty);
    list_page(s, content, ASK_ALL, k, height, glass)
}

fn heading(label: &str, k: &Kit) -> El {
    text(label.to_owned()).font(k.ty.ui_medium).color(k.c.text_muted).pt(22.0).pb(6.0).role("heading")
}

fn head(s: &State, k: &Kit) -> El {
    let label = |t: &str, on: bool| {
        text(t.to_owned()).font(k.ty.ui).color(if on { k.c.text_accent } else { k.c.text_muted }).truncate().shrink()
    };
    let chosen = s.folder(s.todos.folder);
    let name = chosen.map_or("All folders", |f| &f.name);
    let mark = chosen.map(|f| folder::mark(f, 14.0, false, k.c.icon_muted, k));
    let arrow = icon(&glyphs::CHEVRON_DOWN, 12.0).color(k.c.icon_muted);
    let of = pressed_chip(row().children(mark).child(label(name, false)).child(arrow), false, k)
        .key("todo-folder")
        .max_w(240.0)
        .help("Limit to a folder")
        .on_press(|s: &mut State, tx: &mut Tx| {
            let at = tx.press_point().map(|p| (p.window_x, p.window_y));
            let (x, y) = at.unwrap_or((s.sidebar.width() + 40.0, 90.0));
            tx.instant();
            // Below the line, so that the choice stays in view.
            s.manage.menu = Some((MenuFor::Todos, x, y + 14.0));
        });
    let on = s.todos.with_done;
    let done = pressed_chip(row().child(label("Show done", on)), on, k).key("todo-done").checked(on).on_press(
        |s: &mut State, tx: &mut Tx| {
            s.todos.with_done ^= true;
            s.show_todos(tx);
        },
    );
    let title = text("To-dos").font(TITLE).color(k.c.text_base).truncate().role("heading");
    let line = row().key("filters").grow(1.0).min_w(0.0).justify_end().gap(2.0).mr(-8.0).child(of.shrink()).child(done);
    row().w_full().gap(8.0).center_y().child(title).child(line)
}

fn older(count: usize, open: bool, k: &Kit) -> El {
    let arrow = if open { &glyphs::CHEVRON_DOWN } else { &glyphs::CHEVRON_RIGHT };
    let line = row()
        .child(icon(arrow, 12.0).color(k.c.icon_muted))
        .child(text(format!("Older than two weeks  {count}")).font(k.ty.ui_medium).color(k.c.text_muted));
    let line = pressed_chip(line, false, k).key("show-older").expanded(open).ml(-8.0).on_press(
        |s: &mut State, tx: &mut Tx| {
            tx.instant();
            s.todos.with_older ^= true;
            s.arrange_todos();
        },
    );
    row().w_full().pt(19.0).pb(3.0).child(line)
}

fn task_row(s: &State, m: &Meeting, task: &Task, width: f32, k: &Kit) -> El {
    let (id, key) = (m.id.clone(), task.key);
    let chosen = s.todos.cursor.as_ref().is_some_and(|(id, key)| m.id == *id && task.key == *key);
    let (glyph, color) = if task.done { (&BOX_DONE, k.c.text_accent) } else { (&BOX, k.c.text_muted) };
    let tick = row()
        .key("tick")
        .size(28.0, 28.0)
        .ml(-6.0)
        .mt(-4.0)
        .radius(8.0)
        .center()
        .role("checkbox")
        .label(task.text.clone())
        .checked(task.done)
        .focusable(true);
    let tick = k
        .focus_ring(k.interactive(tick), 2.0, 0.0)
        .help(if task.done { "Not done" } else { "Done" })
        .child(icon(glyph, 16.0).color(color))
        .on_press({
            let id = id.clone();
            move |s: &mut State, tx: &mut Tx| {
                tx.instant();
                s.toggle_task(id.clone(), key, tx);
            }
        });
    // Under "For me", who it is for goes without saying.
    let what = match task.text.split_once(": ") {
        Some((_, what)) if task.mine && !what.trim().is_empty() => what,
        _ => &task.text,
    };
    let what = text(what.to_owned()).font(BODY).color(if task.done { k.c.text_faint } else { k.c.text_base }).wrap();
    let muted = |t: String| text(t).font(k.ty.ui).color(k.c.text_muted).truncate();
    let mut from = row()
        .w_full()
        .gap(6.0)
        .center_y()
        .child(muted(m.title.clone()).shrink())
        .child(muted(format!("·  {}", short_day(&m.day, false))));
    if let Some(f) = s.folder(m.folder).filter(|_| s.todos.folder.is_none() && width >= 420.0) {
        let mark = folder::mark(f, 14.0, false, k.c.icon_muted, k);
        from = from.child(row().grow(1.0).min_w(8.0)).child(mark).child(muted(f.name.clone()).max_w(140.0));
    }
    let line = pressable(row(), chosen, k)
        .key("task")
        .items_start()
        .gap(6.0)
        .py(8.0)
        .child(tick)
        .child(col().grow(1.0).min_w(0.0).gap(1.0).child(what).child(from))
        .on_press(move |s: &mut State, tx: &mut Tx| s.open_task(id.clone(), key, tx));
    col().w_full().child(line)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::tests::{opened, wait, write};
    use rune::{Mods, Runtime};
    use std::path::Path;

    fn press(rt: &mut Runtime<State>, key: Key, cmd: bool) {
        rt.key(KeyEvent { key, mods: Mods { cmd, ..Default::default() } });
        rt.frame(1.0 / 60.0);
    }

    /// Lines of the page, `x` in front of ticked ones.
    fn shown(s: &State) -> Vec<String> {
        let line = |row: &Row| match row {
            Row::Head(head) => format!("# {head}"),
            Row::Older(n) => format!("# {n} older"),
            Row::Task { task, .. } => format!("{}{}", if task.done { "x " } else { "" }, task.text),
        };
        s.todos.rows.iter().map(line).collect()
    }

    fn html(dir: &Path, id: &str) -> String {
        db::summary(&db::open(dir).unwrap(), id).unwrap().html.unwrap()
    }

    fn done(dir: &Path, id: &str) -> Vec<bool> {
        parse(&html(dir, id), None).iter().map(|t| t.done).collect()
    }

    const TWO: &str = "<h3>To-dos</h3>\
        <p><span data-pill=\"todo\">\u{2060}</span>Me: write the offer</p>\
        <p><span data-pill=\"todo\">\u{2060}</span>Anna: pictures</p>";

    fn setup(name: &str) -> (Runtime<State>, std::path::PathBuf, std::sync::mpsc::Sender<&'static str>) {
        let (mut rt, dir, say) = opened(name, "Text");
        let conn = db::open(&dir).unwrap();
        conn.execute("UPDATE summaries SET html = ?1 || '<!--ki:-->' WHERE meeting_id = 'm1'", [TWO]).unwrap();
        conn.execute("UPDATE meetings SET started_at_ms = ?1 WHERE id = 'm1'", [now()]).unwrap();
        rt.update(|s, _| s.reload());
        wait(&mut rt, |s| s.open.as_ref().is_some_and(|o| o.doc.text.contains("pictures")));
        (rt, dir, say)
    }

    fn enter(rt: &mut Runtime<State>) {
        rt.update(|s, tx| s.go(Place::Todos, tx));
        wait(rt, |s| s.todos.rows.len() >= 2);
    }

    #[test]
    fn a_tick_is_the_same_here_and_in_the_summary() {
        let (mut rt, dir, _say) = setup("todos-tick");
        enter(&mut rt);
        assert_eq!(shown(&rt.state), ["# For me", "Me: write the offer", "# For others", "Anna: pictures"]);

        for _ in 0..2 {
            press(&mut rt, Key::Down, false);
            press(&mut rt, Key::Text(" ".into()), false);
        }
        wait(&mut rt, |_| done(&dir, "m1") == [true, true]);
        assert_eq!(shown(&rt.state)[1], "x Me: write the offer", "stays in its place");
        let state = db::summary(&db::open(&dir).unwrap(), "m1").unwrap();
        assert!(!state.edited && parse(&state.html.unwrap(), None).len() == 2);
        // One by one.
        press(&mut rt, Key::Command('z'), true);
        wait(&mut rt, |_| done(&dir, "m1") == [true, false]);
        press(&mut rt, Key::Command('z'), true);
        wait(&mut rt, |_| done(&dir, "m1") == [false, false]);
        assert_eq!(html(&dir, "m1"), format!("{TWO}<!--ki:-->"), "as before, letter by letter");

        // In the meeting, and back.
        press(&mut rt, Key::Enter, false);
        wait(&mut rt, |s| s.open.as_ref().is_some_and(|o| o.doc.text.contains("pictures")));
        let key = rt.state.todos.cursor.as_ref().unwrap().1;
        rt.update(move |s, tx| s.tick_task("m1", key, true, tx));
        rt.update(|s, tx| s.back(tx));
        wait(&mut rt, |s| s.at_todos() && shown(s).last().unwrap() == "x Anna: pictures");
        rt.update(|s, tx| s.todos_of(None, tx));
        assert_eq!(shown(&rt.state), ["# For me", "Me: write the offer"]);
        rt.update(|s, tx| {
            s.todos.with_done = true;
            s.show_todos(tx);
        });
        assert_eq!(shown(&rt.state).last().unwrap(), "x Anna: pictures");
        // What is written in the meeting shows on the way back.
        rt.update(|s, tx| s.open("m1".into(), None, tx));
        wait(&mut rt, |s| s.open.as_ref().is_some_and(|o| o.doc.text.contains("pictures")));
        rt.update(|s, _| {
            let doc = &mut s.open.as_mut().unwrap().doc;
            let end = doc.text.find("the offer").unwrap();
            doc.set_caret(end);
        });
        write(&mut rt, "all of ");
        rt.update(|s, tx| s.back(tx));
        wait(&mut rt, |s| shown(s)[1] == "Me: write all of the offer");
        // Two weeks later nobody is hit over the head with it.
        db::open(&dir).unwrap().execute("UPDATE meetings SET started_at_ms = 1", []).unwrap();
        rt.update(|s, _| s.reload());
        wait(&mut rt, |s| shown(s) == ["# 2 older"]);
    }

    #[test]
    fn a_tick_and_unsaved_text_do_not_get_in_each_others_way() {
        let (mut rt, dir, _say) = setup("todos-unsaved");
        let key = parse(TWO, None)[0].key;
        // Written a moment ago, not saved yet.
        rt.update(|s, _| s.open.as_mut().unwrap().doc.set_caret(0));
        write(&mut rt, "My ");
        rt.update(move |s, tx| s.tick_task("m1", key, true, tx));
        enter(&mut rt);
        wait(&mut rt, |_| html(&dir, "m1").contains("My ") && done(&dir, "m1") == [true, false]);
        assert!(db::summary(&db::open(&dir).unwrap(), "m1").unwrap().edited);

        // Not writable: the tick shows, and nothing gets lost.
        let conn = db::open(&dir).unwrap();
        conn.execute_batch("CREATE TRIGGER full BEFORE UPDATE ON summaries BEGIN SELECT raise(ABORT, 'full'); END")
            .unwrap();
        rt.update(|s, tx| s.open("m1".into(), None, tx));
        wait(&mut rt, |s| s.open.as_ref().is_some_and(|o| o.doc.text.contains("pictures")));
        write(&mut rt, "New ");
        enter(&mut rt);
        wait(&mut rt, |s| s.unsaved.value(&unsaved::Place::Summary("m1".into())).is_some());
        rt.update(move |s, tx| s.toggle_task("m1".into(), key, tx));
        for _ in 0..30 {
            rt.frame(1.0 / 60.0);
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert_eq!(shown(&rt.state)[1], "Me: write the offer");
        conn.execute_batch("DROP TRIGGER full").unwrap();
        wait(&mut rt, |s| s.unsaved.value(&unsaved::Place::Summary("m1".into())).is_none());
        assert!(html(&dir, "m1").contains("New ") && done(&dir, "m1") == [false, false]);
    }

    /// `cargo test --release -- --ignored --nocapture reading_a_thousand`
    #[test]
    #[ignore]
    fn reading_a_thousand_summaries() {
        let html = format!("{}{TWO}<!--ki:-->", "<ul><li>One line with a bit of text in it</li></ul>".repeat(40));
        let start = std::time::Instant::now();
        assert_eq!((0..1000).map(|_| parse(&html, None).len()).sum::<usize>(), 2000);
        println!("{:?}", start.elapsed());
    }
}
