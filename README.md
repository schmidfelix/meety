# Meety

Turns the meeting transcripts from Hex into a searchable Mac app. Built in Rust with [Rune](https://github.com/anomalyco/rune). New recordings show up on their own once Hex has transcribed them. Meety only reads the Hex folder and never writes to it; everything it changes in Hex goes through the `hex` CLI.

Record (⌘N) starts a recording in Hex and opens a page for notes; from a folder, the meeting ends up in that folder. A recording started in Hex shows up by itself, as a red dot with the time that leads to it. During the meeting the transcript runs along in a column (⌘T), a few seconds behind, and ⌘J asks about what was said so far. Stop (⇧⌘S) ends the recording, and the summary then builds on the notes: your lines stay word for word, the AI adds to them in gray. The notes themselves remain (⇧⌘M) and can be changed to summarize again. If nothing comes of a recording, its notes stay in the list.

With a calendar, the next events of today are above the list. A click opens the page of an event before it begins, with what is known from earlier meetings and room for notes to prepare it; ⌘J asks about those meetings. Record on this page keeps the notes, and the summary sets apart what you had noted but nobody brought up. If Hex begins to record by itself, the notes only join on their own if the recording carries the name of the event at its time; otherwise Meety asks. Notes for an event that was never recorded stay in the list, under its title and date.

While Hex records, a small capsule with the time stays above all windows, also with the window closed and no matter where the recording was started. A click on the time opens the meeting, everything around it drags the capsule. Under the pointer it offers Stop, which asks once more. "Leave me out" keeps your own microphone out of the recording, for a word with someone in the room; it does not mute you in the call, the others still hear you. That button needs a version of Hex with `hex meetings mute` and, in Hex under Labs, "Mute the microphone while recording". The capsule takes the place of Hex's own indicator: Meety turns that off once and puts it back when "Recording overlay" in the settings is turned off. While Meety is not running, neither shows. The capsule asks macOS to stay out of screen sharing, which not every app respects, so it never shows a title.

Closing the window leaves Meety running, so imports, summaries and answers go on. The Dock icon brings the window back, ⌘Q quits. "New Meeting" and "Stop Recording" are also in the File menu, so they work without the window.

Meety summarizes every new meeting through the signed-in `claude` CLI, which sends the transcript to Anthropic, along with the event title and the names of the people invited if a calendar is connected. Summary, title and speaker names can be changed in the app; every bullet point carries its references from the transcript. ⇧⌘C copies the summary, formatted for mail and documents and as Markdown for the rest, without references; a selection and the answers in a chat can be copied the same way. Meetings are kept in folders and tags, and a series stays in its folder by itself. A folder can have an emoji and a color, a few sentences for the AI about the client or project, and its own template for summaries.

Below the summary, "Next steps" suggests at most three things to do, such as time for the offer you promised, a reminder or a mail. A card says all there is to it: click a value to change only that one, then "Add" does exactly what the card shows. A mail opens for review first. ⇧⌘A goes to them, and where nothing is worth suggesting there is nothing to see. For older meetings, "Suggest next steps" is behind "…". Free time is looked up within your working hours, which are in the settings. The settings also have the calendar for these blocks and the list for reminders. On "Automatic", blocks go to the calendar you added one to last, else to the one macOS uses for new events, and reminders to the default list of macOS. Another calendar chosen on a card is only for that card.

Ask questions about one meeting, a folder or all meetings, for example "What is still open from the last call with Nordwind, and how high was the offer?". Answers name the meetings and times they rest on, and a click opens them there. The chat floats above the page; ⇧⌘J makes it large and small again, Esc hides it, ⌘J brings it back. "/" in the empty field offers saved questions such as "Follow-up email"; they are answered in the language of the meeting. For meetings without a folder, the AI suggests one; nothing moves until you accept.

Tasks in a summary can be ticked, and a tick stays when the summary is written again.

If you turn it on, the chat also looks things up in Missive, Gmail, Google Calendar, Google Drive, Notion and Asana, as far as they are connected to your Claude account: "What did the client write after the call?" It can only read there.

⌘, opens the settings: a few lines about you (name, role, company, spellings), prompt templates, saved questions, calendar, the recording overlay, working hours, other services, the Claude account and the command that connects Claude Code. All of it is saved on this Mac.

### Deleting meetings and passages

⌘⌫ deletes the meetings selected in the list, or the open one; it is also in the context menu and behind "…" in a meeting. Undo (⌘Z) brings everything back as long as the notice is there. After that, summary, notes, transcript and the chats about the meeting are erased from the database; if Meety quits earlier, the next start does it. Three things stay:

- **Hex** keeps its own recording until it expires there; Meety never deletes anything in Hex. Meety only remembers the id, so that the meeting is not imported again.
- **Backups** from before an update (see below) can still contain deleted meetings until newer ones replace them.
- **Answers** in chats about a folder or all meetings, without a link to the meeting.

⌘F searches the transcript of the open meeting, also while it is recorded; Return and ⇧Return or ⌘G and ⇧⌘G step through the hits. Case and accents do not matter. The pencil next to the number of hits (⌥Return) corrects the spelling of the word everywhere in the meeting.

To remove a passage, select it in the transcript and choose "Remove from transcript" (⌘⌫). That always takes whole lines and has an undo; a thin line with the time stays in the transcript. The text leaves the transcript, search, the chat, the MCP server and every later summary; only when it was said stays, so that the import leaves it out even if Hex cuts the transcript differently. To be safe, it then also leaves out what the same side said within two seconds of the passage. Besides Hex and backups, these can still contain it, and Meety does not change them on its own: the summary, its earlier versions, title and search keywords, your notes, and chat answers. "Clean up…" above the summary writes summary, title and keywords again and removes the earlier versions by the AI; versions with your own changes only if you tick them. Your notes, a title of your own and chats stay as they are.

### Correcting names

Select a misheard name in the transcript and choose "Correct spelling…". That corrects the transcript of this meeting, also after a new import, and leaves the summary to "Summarize again". With "Teach Hex", the name also goes into the vocabulary of Hex, for all future recordings and dictation. That is off at first for ordinary words and for those that occur often, because Hex replaces them every time. Hex has to be running for it; the correction in Meety works without. Undo takes back both.

### What is sent to Anthropic

Everything goes through the `claude` CLI and its account. Guests are sent by name, never with their email address; if the calendar only knows the address, a name guessed from it and its web domain go instead. What you wrote under "About you" goes along with every request. What you wrote about a folder goes along, with its name, for summaries of its meetings and for questions about the folder or one of its meetings; never for other meetings, questions about all meetings or folder suggestions.

- **Summary**: transcript with speaker names, date, event title, people invited, your notes from the meeting, your template, and the tasks you ticked off if there was a summary before.
- **Question about one meeting**: its title, date, transcript and summary, the chat so far, your template. While it is being recorded: the transcript up to that moment and your notes.
- **Question before an event**: its title, time and guests, your notes for it, the chat so far, your template, and what Claude looks up in its last three meetings.
- **Question about a folder or all meetings**: the question, the chat so far, your template, and whatever Claude looks up for it: titles, dates, guests, folders, tags, summaries and transcripts.
- **Other services**, off by default and only for questions: what Claude finds in the services you turned on. Its search terms go to the service.
- **Folder suggestion**, once per meeting without a folder: its title, event title, people invited and their web domains, tags, search terms and the start of the summary; besides that the names of your folders with up to five meeting titles each, the folder names already suggested and the web domain of your own company. No transcript.
- **Briefing**, for events of the next three hours that have earlier meetings: title and guests of the event, and the summaries of its last three meetings with the transcript lines they refer to. Once per event, at most three times if those meetings change.
- **Suggested actions**, once after the summary of a new meeting and otherwise on request: transcript and summary, names of the people invited, about you, the folder's context, and the titles of suggestions already dealt with. Free time, calendars and addresses are looked up on this Mac and never sent.

### What Meety changes elsewhere

Only what you click to add, after you have seen all of it: a block of time in a calendar you choose, without guests, or a reminder. Undo removes it again unless it has been changed since. Mails open as a draft in your mail program; Meety never sends any.

## Install with Homebrew

For your own Apple silicon Macs with macOS 14 or later. This repository is private and doubles as the tap, so it takes SSH access to GitHub and a logged-in `gh`:

```sh
brew tap schmidfelix/meety git@github.com:schmidfelix/meety.git
brew install --cask schmidfelix/meety/meety
```

Meety is not notarized, so macOS blocks the first start. Allow it once under System Settings > Privacy & Security > Open Anyway. Homebrew carries that approval over to updates as long as the signing certificate stays the same, and so does macOS with the calendar permission.

```sh
brew update && brew upgrade --cask meety              # update
brew uninstall --cask meety                           # remove the app
```

Before an update changes the database, Meety saves a copy in `~/Library/Application Support/Meety/backups` and keeps the last three. To go back, quit Meety, install the older version, delete `meety.db-wal` and `meety.db-shm`, and put the copy in the place of `meety.db`.

Homebrew never touches your meetings, not even with `--zap`. To delete all of them, move `~/Library/Application Support/Meety` to the Trash yourself.

With nix-darwin and `homebrew.onActivation.cleanup = "zap"`, declare the tap and the cask, or the next `darwin-rebuild` removes the app again.

To let Claude Code read the meetings, register the installed app:

```sh
claude mcp remove --scope user meety                  # only if an older path is registered
claude mcp add --scope user meety -- /Applications/Meety.app/Contents/MacOS/meety mcp
```

### Release a new version

Raise `version` in `Cargo.toml`, run `nix develop -c cargo check` to update `Cargo.lock`, commit on `main`, then:

```sh
./release.sh --dry-run    # test, build and check, publish nothing
./release.sh              # tag, GitHub release, cask update, push; safe to run again after an interruption
```

## Build, run, test

All it takes is Nix, `flake.nix` brings the rest. The first build takes a few minutes.

```sh
nix develop -c cargo run            # start the app
nix develop -c cargo test           # tests, without a window
nix develop -c cargo clippy --all-targets
nix develop -c ./bundle.sh          # target/bundle/Meety.app, signed locally
```

`cargo run -- import` runs one import pass without a window and prints problems.

`meety calendar` shows the state of the calendar access and, if allowed, the events of the next few days. Only `meety calendar request` brings up the macOS dialog. The permission belongs to the app it is started from, so check through the bundle (the file contains real events, delete it afterwards):

```sh
open -W --stdout /tmp/calendar.txt target/bundle/Meety.app --args calendar request
```

| Variable | Meaning | Default |
| --- | --- | --- |
| `MEETY_DATA_DIR` | folder of `meety.db`; if only this is set, Meety leaves the indicator setting of Hex alone | `~/Library/Application Support/Meety` |
| `MEETY_HEX_DIR` | meetings from Hex; if set, Meety never controls the real Hex | `~/Library/Application Support/hex/meetings` |
| `MEETY_HEX_CLI` | debug only, together with `MEETY_HEX_DIR`: script that stands in for the `hex` CLI | none |
| `MEETY_APPEARANCE` | force `light` or `dark` | same as the system |
| `MEETY_TEST_CALENDAR` | debug only: `not-asked`, `denied` or a JSON file with made-up events; the macOS dialog then never appears | real calendar |
| `MEETY_TEST_REMINDERS` | debug only, with `MEETY_TEST_CALENDAR`: `not-asked` or `denied` | allowed |
| `MEETY_TEST_OPEN` | debug only, with `MEETY_TEST_CALENDAR`: file for the link that would open in the mail program or System Settings, which are never opened then | nothing opens |
| `MEETY_TEST_ANSWER` | debug only: file used instead of the AI's answer; if it starts with `ERROR`, the call fails | real AI |

## Meetings in Claude Code (MCP)

`meety mcp` is an MCP server over stdin and stdout. It only reads, opens no window and runs next to the app. The settings show the command that registers it. `--folder <id>` limits it to one folder, which is how questions about a folder work, and `--meetings <id>...` to these meetings, for questions before an event.

| Tool | Parameters |
| --- | --- |
| `search_meetings` | `queries` (1 to 30 alternatives), `sort` (`relevance`, `newest`), `folder`, `from`, `to`, `limit` (10, at most 50) |
| `list_meetings` | `folder`, `from`, `to`, `limit` (50, at most 100), `offset` |
| `get_transcript` | `id`, `start`, `end`; from about 40,000 characters in parts with `next_start` |
| `get_summary` | `id` |

Whatever Claude reads this way goes to Anthropic. After an app update that changes the database, an open Claude session needs a restart. `live_question` and `tool_times` in `src/mcp.rs` check answers of the real AI and response times, both only on request.

## Other services in the chat

They come from the connectors of the Claude account (claude.ai, Customize > Connectors); the CLI signs in to them. Servers added with `claude mcp add` cannot be used: their configuration would have to be read from `~/.claude.json`, credentials included, and nobody has checked which of their tools only read.

What keeps this read-only does not depend on the prompt:

- `--settings` with `allowedMcpServers` lets in only the services turned on and Meety's own server, by address and exact command.
- `src/connectors.rs` lists the tools that may run. With `--permission-mode dontAsk`, the CLI refuses all others, also new ones and those that call themselves read-only. A tool belongs on the list only if it cannot change, send, share or open web addresses.
- Tools that are not on the list are hidden from the AI as far as known. The settings note them whenever they are opened.
- The line "Also searched" below an answer comes from the calls, not from the AI.

In Notion, Claude can search and read comments but not open whole pages: the tool for that also opens public pages of strangers, and the CLI cannot limit it to IDs. Notion decides what its search covers. That can include notes of meetings taken there and, depending on the plan, sources connected to Notion.

What remains: text in a mail or transcript can still mislead the AI into a wrong answer or into searching for something, and search terms are visible to that service. A folder limits the meetings, not the services.

`cargo test -- --ignored --nocapture live_check` compares the list with the real services (free, reads no content); `live_services_can_only_be_read` tries forbidden calls against a made-up service (one small call to the AI). Run both after CLI updates.

## Check in the background

Do not open windows while developing, they steal the focus. Debug builds draw into a file without a window and report frame times:

```sh
MEETY_DATA_DIR=/tmp/meety-test target/debug/meety --snap home.png --theme dark
MEETY_DATA_DIR=/tmp/meety-test target/debug/meety --snap search.png --script input.json --realtime --at 1.8
```

`input.json` is a list such as `[{"t":0.6,"type":"key","name":"k","cmd":true},{"t":0.8,"type":"type","text":"plan"}]`. `--realtime` is needed as soon as the import or background queries are involved. Without `MEETY_TEST_ANSWER`, every run with `--realtime` really calls the AI for meetings that are due. Build with `--release --features rune/tooling` to measure. Native glass is not visible this way; an opaque color stands in for it.

The recording overlay is a window of its own: `--window recording` instead of the home page, with a made-up recording in `MEETY_HEX_DIR` and a script for `MEETY_HEX_CLI`.

Real meeting content does not belong in the repository, not even as a screenshot or test data.

## Structure

- `src/db.rs`: SQLite, migrations, full-text index
- `src/hex.rs`: import from the Hex folder
- `src/live.rs`: follows, starts and stops the recording in Hex, reads the transcript while it grows, keeps the user's notes. `live_notes` in `src/jobs.rs` checks a summary with notes with the real AI, only on request
- `src/record.rs`: the recording in the interface: start, stop, notes without a meeting
- `src/hud.rs`: the capsule above all windows during a recording, the microphone switch and Hex's own indicator
- `src/spelling.rs`: teaches misheard names to Hex and corrects them in existing meetings; the database keeps what Hex wrote
- `src/ai.rs`, `prompts/`: calling the `claude` CLI and taking its answer apart. Each purpose has a template (`*.md`) the user can replace and fixed rules (`*.rules.md`) that are always added; `about.rules.md` says what may become of the lines about the user
- `src/summary.rs`: the summary as editor text, references and checkboxes
- `src/mcp.rs`: MCP server `meety mcp`, search for the AI
- `src/filing.rs`: folders, tags, assignment to events and series
- `src/folder.rs`: emoji and color of a folder, its context for the AI and its template
- `src/suggest.rs`: folder suggestions by the AI. `live_suggestions` checks them with the real AI, only on request
- `src/briefing.rs`: what to know before an event, from its earlier meetings. `live_briefing` checks it with the real AI, only on request
- `src/today.rs`: the next events above the list, with their briefing
- `src/prep.rs`: the page of an event before its recording, and which recording its notes belong to
- `src/trash.rs`: deleting meetings and passages of a transcript, undo, and erasing them for good
- `src/find.rs`: search in the transcript of the open meeting
- `src/passage.rs`: what one can do with selected text in the transcript, and cleaning up after a removed passage
- `src/actions.rs`: suggestions for what to do after a meeting. `live_actions` checks them with the real AI, only on request
- `src/steps.rs`: these suggestions as cards below the summary
- `src/unsaved.rs`: what the user wrote and the database does not have yet; retries, and quitting waits for it
- `src/chat.rs`: questions and answers, references to meetings
- `src/questions.rs`: saved questions, their defaults are in `prompts/questions.json`
- `src/copy.rs`: copying summaries and answers without references
- `src/connectors.rs`: other services for the chat and which of their tools may run
- `src/jobs.rs`: writer and summarizing in the background
- `src/ui.rs`: state, list, search, keys
- `src/detail.rs`: page of a meeting
- `src/manage.rs`: sidebar folders, pickers, menus and notices for filing
- `src/settings.rs`: settings
- `src/calendar.rs`: read events from macOS and match meetings, add blocks and reminders. With `MEETY_TEST_CALENDAR`, a debug build reads made-up events from that file and writes to `….created.json` next to it; `MEETY_TEST_REMINDERS` is `not-asked` or `denied`
- `DESIGN.md`: design rules
