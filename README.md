<img src="docs/icon.webp" alt="" width="96" height="96">

# Meety

Meety is a Mac app that turns the meetings [Hex](https://anoma.ly/hex) records into summaries you can check, search and ask questions about.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/meeting-dark.webp">
  <img src="docs/meeting-light.webp" alt="A meeting in Meety: the summary with its tasks, and three next steps, two of them right below the task they are about, each with a button">
</picture>

- **Summaries** of every meeting, with a reference to the transcript for each point
- **Notes** you write during a meeting, kept word for word and completed by the AI
- **Questions** about one meeting, a folder or all meetings, answered with links to where it was said
- **Next steps** after a meeting: time in the calendar, a reminder or a mail, added with one click
- **Your next events**, today and tomorrow, on top of the list, with what is still open from earlier meetings
- **Search** across titles, summaries, notes and transcripts
- **Folders**, tags and series, with suggestions where a meeting belongs
- **Recording overlay** with the time, a microphone switch and Stop above all windows
- **Before a call**, a reminder that joins and records it with one click
- **MCP server** so that Claude Code, Codex or OpenCode can read your meetings

Transcripts are stored on your Mac, but an AI writes the summaries and answers, and it gets the transcripts for that. You choose which one: Claude, ChatGPT, a model through OpenCode, or a server of your own, which may run on this Mac. [Privacy](#privacy) lists what is sent, and when. All pictures show made-up meetings.

## Requirements

- A Mac with Apple silicon and macOS 14 or later. Hex may need a newer one; its documentation currently says macOS 15.
- [Hex](https://anoma.ly/hex), which records and transcribes. Meety has no recorder of its own.
- One AI, chosen at the first start and in the settings under "AI". The first start suggests the first of these programs that is installed:
  - **Claude**: [Claude Code](https://claude.com/claude-code), signed in once with `claude auth login`. Meety uses its `claude` command and your account.
  - **ChatGPT** (beta): [Codex](https://developers.openai.com/codex), signed in once with `codex login`. The sign-in has to be in its file, which is the default; Meety can't see one that Codex keeps in the keychain.
  - **OpenCode** (beta): [OpenCode](https://opencode.ai) 2.6 or a later 2.x, with a provider and a model of your choice. Meety has a sign-in of its own there; it shows the command for it.
  - **Your own endpoint**: any server with an API like that of OpenAI (`/chat/completions`), such as one of your company, Ollama or LM Studio on this Mac, or a provider with a key. You enter address, model and, if it needs one, the key.

  Beta means: tested with stand-ins, but not yet with a real account. Please [report](https://github.com/schmidfelix/meety/issues) what doesn't work.
- Optional: calendars in the Calendar app of macOS, for titles, guests, series and what is coming up. For Google Calendar, add the account in the Calendar app.

## Install

This repository doubles as the Homebrew tap:

```sh
brew tap schmidfelix/meety https://github.com/schmidfelix/meety
brew trust --cask schmidfelix/meety/meety             # Homebrew 7 asks for this once
brew install --cask schmidfelix/meety/meety
```

Meety is not notarized, so macOS blocks the first start. Allow it once under System Settings > Privacy & Security > Open Anyway. Homebrew carries that approval over to updates as long as the signing certificate stays the same, and so does macOS with the calendar permission.

```sh
brew update && brew upgrade --cask meety              # update
brew uninstall --cask meety                           # remove the app
```

Before you remove the app, click "Put back" next to everything under "Recording" in its settings, in "Changed in Hex", or Hex keeps its own indicator and reminder turned off. What else you let Meety set up in Hex, such as how long it keeps transcripts, you change back in Hex. If you use names from Google Meet, turn that off too and remove the extension in the browser. Your meetings stay on the Mac, see [Backups and removing everything](#backups-and-removing-everything).

With nix-darwin and `homebrew.onActivation.cleanup = "zap"`, declare the tap and the cask, or the next `darwin-rebuild` removes the app again.

## First steps

1. Open Hex once, and only then start Meety. If Meety can't find Hex, it says so: "Get Hex" opens its website, and "Choose…" takes a Hex.app or `hex` command from another place.
2. A window says in two pages what Meety does; "Skip" passes over them. On the third, you choose the AI. "Check" sends it a small made-up request, so that the first real one isn't a meeting. On the last, Meety looks at the settings of Hex and shows which ones it would change for you, each from what to what and why: record meetings, keep transcripts, tell voices apart, the switch behind "Leave me out", and Hex's own indicator and reminder off. Untick what should stay and click "Set up Hex", or "Leave Hex as it is". Nothing in Hex changes before that. In the settings under "Recording", "Check" opens this page again and "Show" all four.
3. Meety imports the meetings Hex still has and asks once whether to summarize them, which sends their transcripts to the AI you chose, "Other AI…" changes it: "Summarize" does all of them, newest first, "Only new ones" those from then on. A meeting or folder you set to "Never send to the AI" before you answer stays out.
4. Click "Connect calendar" if you want titles, guests and the next events from your calendar.
5. Open the settings (⌘,) and write a few lines about yourself: name, role, company, names that are often misspelled.
6. Press ⌘N to record a meeting, or record in Hex as before. Both show up in Meety.

## Features

### Recording and notes

Record (⌘N) starts a recording in Hex and opens a page for notes; from a folder, the meeting ends up in that folder. Up to ten minutes before and after the start of an event, the recording belongs to it, and unless the event has a link to join, the button names it. A recording started in Hex shows up by itself, as a red ring with the time that leads to it. During the meeting the transcript runs along in a column (⌘T), a few seconds behind, and ⌘J asks about what was said so far. Once Hex has transcribed a recording, the meeting is in the list. Until then Hex takes no other one, which can be half a minute after a long meeting: Record then says "Not recording yet", in the window and in the overlay, and begins by itself as soon as Hex is done, unless you click "Don't record". If you are on another page by then, you stay there. If another recording begins in Hex before that, yours doesn't start, and Meety asks whether the notes you have written belong to it. If that takes longer than ten minutes, nothing starts by itself anymore, and the overlay says "Not recording" until you click "Record now" or "Don't record".

Stop (⇧⌘S) ends the recording, and the summary builds on your notes: your lines stay word for word and keep a coral bar in the margin, the AI adds its own with a gray dot. The notes themselves remain (⇧⌘M) and can be changed to summarize again. If nothing comes of a recording, its notes stay in the list.

For a call nobody records, such as one on the phone, "Notes only" in the menu next to "Record" opens an empty page (⌥⌘N, also in the File menu); from a folder, it belongs there. "Make it a meeting" below your notes turns them into a meeting with a summary, tasks and next steps like any other, marked "From your notes" and without a transcript. The button shows as soon as something is written, for an event once it has begun, and Undo turns the meeting back into notes.

Closing the window leaves Meety running, so imports, summaries and answers go on. With "Open at login" in the settings, macOS opens it after every login, without its window: only while Meety is running does it remind you of calls, show the overlay and stop a recording after its call. It stays on through updates; macOS lists it in System Settings under General, Login Items. The Dock icon brings the window back, ⌘Q quits. "New Meeting", "New Notes Without Recording", "Mark This Moment" and "Stop Recording" are in the File menu, so they work without the window.

### Recording overlay

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/overlay-dark.webp">
  <img src="docs/overlay-light.webp" width="560" alt="The recording overlay: a small capsule with the time and a red seal with an M, and the same capsule opened with Leave me out, Copy notice for chat, Mark this moment and Stop">
</picture>

While Hex records, a small capsule with the time and a red seal stays above all windows, also with the window of Meety closed and no matter where the recording was started. A click on the time opens the meeting, everything around it drags the capsule. Under the pointer it opens and offers Stop, which asks once more. The seal tells what goes on: filled while everything is recorded, only a ring while your microphone is left out, turning while a recording starts or stops.

- **Leave me out** keeps your own microphone out of the recording, for a word with someone in the room. It does not mute you in the call; the others still hear you. The button needs a version of Hex with `hex meetings mute`. It also needs "Mute the microphone while recording" in Hex, under Labs; if that is still off after the [setup](#first-steps), Meety turns it on with your first click.
- **Mark this moment** (also ⌘D in the window) puts a line with a flag and the time into your notes, also if the page is not open or there are no notes yet. The summary then takes care to cover what was said in the minute before it, without making more of it than was said. A click on the flag leads to that place in the transcript, where a small flag with the time stands at the moment itself, already during the recording. Delete the line and the mark is gone; what you write next to it is a note like any other.
  In a call, the browser is in front and ⌘D goes there. For that you can choose a shortcut of your own that works in every app, in the settings under "Recording". It is off at first and needs no permission. The capsule confirms the mark, Meety stays in the background. Meety only takes the shortcut while Hex records; before and after, it belongs to your other apps. If macOS reports it as taken, Meety says so, and it warns you if Hex dictates with it. It can't notice every app that listens for the same keys.
- **Copy notice for chat** copies a sentence that tells your guests about the recording, see [Telling your guests](#telling-your-guests).
- **If someone is missing**, the capsule says so once and calmly, instead of the summary after the call: the others for five minutes although you keep waiting for an answer, you for fifteen minutes (ten if you never said a word) or at once if Hex reports a silent microphone, or nobody for ten. It goes by what Hex has transcribed so far, so a late transcript or a microphone you left out raises nothing, and it goes away by itself as soon as they are heard, or with a click. Around one table, where only your microphone hears everyone, it can be wrong.
- **When the call is over** and the recording is not, the capsule says "Call seems over" and stops it a minute later. "Keep recording" settles it for the rest of this recording, and it takes the question back by itself as soon as somebody speaks or the call goes on. It never goes by one sign alone: the app or browser of the call has let go of microphone and sound for one and a half minutes (three while the event is still planned to go on) and nobody has spoken for one, or, around a table, nobody has spoken for ten minutes and the event ended five minutes ago. A page like that of Google Meet can keep the microphone after you have left; then it takes fifteen minutes in which nobody speaks, and either no sound from the browser all that time or an event that ended five minutes ago. In doubt it keeps recording, for example while another app uses the microphone. macOS tells which apps use the microphone without asking you, and nothing is listened to. Recordings Hex stops by itself are left to Hex. You can turn this off in the settings; without the capsule it does nothing.
- **When the summary of a call is there**, the capsule says "Summary ready" for eight seconds, with the number of next steps if there are any. A click opens the meeting. It makes no sound, names nothing, and keeps quiet during a recording, within five minutes before an event, for older meetings and if you are looking at the summary already.
- **Hex's own indicator** is replaced by the capsule: Meety turns it off once, on a new installation only if you agree, and puts it back when you turn off the overlay in the settings under "Recording". If you change it in Hex yourself, Meety leaves it alone from then on. While Meety is not running, neither shows.
- **Screen sharing**: the capsule asks macOS to stay out of it, which not every app respects, so it never shows a title.

### Telling your guests

Meety can't know whether your guests agree, so tell them. It has two notices to copy, and you paste them yourself; Meety sends nothing. "Copy notice for invitation" (three sentences) and "Copy notice for chat" (one or two) are behind "…" on the page of an event, the latter also on the page of a running recording and in the overlay.

- **What they say**: that you record on your Mac and have it transcribed, to whom the transcript goes for the summary, and that whoever minds should say so. The one for the invitation adds after which time Hex moves the audio to the Trash. Meety reads that from Hex and leaves it out if Hex doesn't say. For a meeting set to "Never send to the AI", that is not mentioned, and neither is a server on this Mac. If Hex itself sends transcripts to an AI service, they say that. If Hex doesn't say whether it does, they can't either; Meety then tells you so when you copy, and in the settings. If "Names from Google Meet" is on, they also say that you note who speaks, unless the call is surely in another service, going by the app Hex names or the link of the event.
- **Language**: German or English, going by the title of the event and the country in the guests' addresses, in doubt that of your Mac. This is worked out on the Mac.
- **Your own words**: in the settings under "Recording". They are copied as they are, for every meeting, so check that they are true. Empty the field to go back to those of Meety.

None of this is legal advice. A notice may not be enough where you or your guests are.

### Names from Google Meet

Off by default. Hex can tell voices apart, but not who they are. An extension for Helium, Chrome and other browsers based on Chromium knows: it sees which voice is audible in a call in Google Meet, and whose tile lights up along with it. After the call, Meety [suggests the names](#searching-a-transcript-and-correcting-names).

"Turn on" in the settings under "Recording", in "Names from Google Meet", puts the extension into `~/Library/Application Support/Meety/extension` and says how to load it. For every further browser: turn on "Developer mode" on its Extensions page, choose "Load unpacked" and then that folder, and reload the tab with the call. Updates of Meety bring a new version along, which the browser uses after a restart. The settings show when the extension was last heard from and how many voices have no name yet. "Copy status" copies the same in numbers, without names, in case something does not work.

- **What it passes on**: only while Hex records, the names in the call and when each voice was audible. No sound, no text, no picture, no address or title of the call. Without a recording, just a few numbers such as how many voices it could hear.
- **Where to**: to Meety on this Mac, and nowhere else. The extension may talk to Meety and look at meet.google.com, nothing more. Once you accept the names, they are part of the transcript, and [the AI gets that](#what-is-sent-to-the-ai).
- **What you see**: "Meety notes who speaks" in the upper left corner of the call while it does. If you turned the names on during the call, it asks you to reload the page instead, as nothing can be noted before that. A click hides either.
- **What the others see**: nothing, unless you share that tab. Tell them that you record and note who said what, and ask whether that is all right.

People choose their names in Meet themselves, so a name can be wrong. Several people at one microphone get one name. Names that could be mistaken for the labels in a transcript, such as "Me" or "Speaker 2", are left out. If you record something else while a call runs in a tab, the pauses do not match and Meety suggests nothing. If Google changes how Meet works, names stay away; the recording never depends on it.

### Before a call

One minute before an event with guests or a link to a call, the capsule offers "Join & record", "Join" and "Not now". Joining opens the link in your browser, a Google Meet with the account the invitation went to, recording uses the notes and the folder of that event. The same is on the page of the event, and as "Join & record" on the home page from ten minutes before the start. In the settings under "Recording" you can choose five minutes or turn it off.

- Nothing starts, stops or opens without a click. The reminder makes no sound, never takes the focus, comes once per event, also after a restart or if the event is in several calendars, and goes five minutes after the start.
- **While something is being recorded**, it says "Next call" without the name, as your screen may be shared. "Join" leaves the recording alone; "Stop, then record the next" ends it, and the next one begins once Hex has transcribed the last.
- **Not for** events that are canceled, declined, all day or without guests and link, nor for those of colleagues.
- **If Hex isn't running** or its meetings are turned off, the reminder says so and offers "Open Hex". It then offers to record by itself.
- **Links** only open if they lead to Google Meet, Zoom, Teams, Webex, Whereby or Jitsi with https. The address shows when the pointer rests on the button. Any other event has "Record" and "Open event".
- **Instead of Hex's reminder.** There are never two: Meety turns off the one in Hex once it can remind you itself, which takes the calendar and the recording overlay, and puts it back when one of these is gone or you turn off its own. If you turn the one in Hex on again, that counts for good: Meety stays quiet, and its settings offer to use its own instead. While Meety is not running, nobody reminds you, so it can open at login.

### Summaries

Every meeting with more than a few sentences gets a summary, a title and a list of tasks. All of it can be changed in the app, and so can the names of the speakers. A gray dot in the margin marks a line by the AI, a coral bar one of your own or one you changed.

- **Summarize again** (⌘R) writes a new version. "Summarize again, but…" in the "…" menu asks what should be different, such as "shorter", "more on the budget" or "in German", for this meeting only. A line below the summary says which wish it came of and what of it could not be done; a click on it changes the wish. If the transcript changes, the new version follows the same wish, and the next "Summarize again" without one is as usual. If you cancel, the wish is dropped; after an error, the next attempt still has it. The version before stays, with its own wish.
- **References**: with the pointer on a line, the time left of it says when it was said. A click on it unfolds who said what, right below the line (⌘E for the line with the cursor). That is only shown there and never part of your text.
- **Tasks** can be ticked, and a tick stays when the summary is written again.
- **Listen**: with the pointer on a line of the transcript or on a reference, a small triangle plays what was said there, with two seconds before and after. "Keep playing" goes on from there, Esc or the square stops. It plays the recording Hex keeps, a week by default, so older meetings have no triangle; nor does anything play while Hex records, or what you removed from the transcript.
- **Copy** (⇧⌘C) takes the summary along, formatted for mail and documents and as Markdown for the rest, without references. A selection and the answers in a chat can be copied the same way.
- **Templates**: the settings have the prompts for summaries and answers, and a folder can have its own for summaries. The format, references and safety rules come from Meety. What exists stays as it is. Whatever a template says, a meeting gets at most three tasks per person and eight in total.

### Next steps

Meety suggests at most three things to do, such as time for the offer you promised, a reminder or a mail: right below the task they are clearly about, else under "Next steps" below the summary. Where nothing is worth suggesting, there is nothing to see. A card says all there is to it: click a value to change only that one, then "Add" does exactly what the card shows. A mail opens for review first. As long as there are any, the line below the title says how many; a click on it or ⇧⌘A goes to the first.

Suggestions come by themselves for meetings of the last 24 hours; for older ones, "Suggest next steps" is behind "…". Free time is looked up within your working hours. These are in the settings under "Calendar & next steps", along with the calendar for blocks and the list for reminders. On "Automatic", blocks go to the calendar you added one to last, else to the one macOS uses for new events, and reminders to the default list of macOS. Another calendar chosen on a card is only for that card.

Once you tick a task off, the card below it goes, and it comes back as you left it when you take the tick back. What you already added to the calendar or your reminders stays either way, and adding a card does not tick the task.

### Coming up and preparing a meeting

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/home-dark.webp">
  <img src="docs/home-light.webp" alt="The home page: the next events with open tasks from earlier meetings, a line for those of tomorrow, and below them the list of meetings with their folders">
</picture>

With a calendar, the next three events of today are above the list, the rest behind "more", with what is still open from the earlier meetings that belong to them. Tomorrow is one line below and unfolds by itself once nothing is left today or your working hours are over. A click opens the page of an event before it begins, with room for notes to prepare it; ⌘J asks about those meetings. On the day itself, Record on this page keeps the notes, and the summary sets apart what you had noted but nobody brought up.

If Hex begins to record by itself, the notes only join on their own if the recording carries the name of an event of today at its time; otherwise Meety asks. Notes for an event that was never recorded stay in the list, under its title and date.

### Questions

Ask about one meeting, a folder or all meetings, for example "What is still open from the last call with Northwind, and how high was the offer?". Answers name the meetings and times they rest on, and a click opens them there. A chat about a folder never sees other meetings. If a single transcript is longer than about six hours of talking, the chat about it leaves out the middle.

The chat floats above the page: ⇧⌘J makes it large and small again, Esc hides it, ⌘J brings it back. The bookmark in the field, or "/" while it is empty, offers saved questions such as "Follow-up email"; they are answered in the language of the meeting and can be changed in the settings under "Chat". Two of them are about several meetings and only offered in the chat about a folder or all meetings: "What did I promise today?" and "Where did I leave off?", with one sentence for every client on the last two weeks that had meetings. Nothing asks them for you. Once you have changed the questions, yours stay as they are and new ones of Meety do not appear. The answer to "Follow-up email" has a button "Review as email": it becomes a card under "Next steps" with the guests as recipients, to check and open in your mail program. If you edited the summary, the draft says so: Claude does not get your changes for an email, so a corrected date or number may be missing. Your own questions can do that as well, with the check mark below their text.

With Claude as the AI, and if you turn it on, the chat also looks things up in Missive, Gmail, Google Calendar, Google Drive, Notion and Asana, as far as they are connected to your Claude account; the settings list those and keep the rest behind "More". For example: "What did the client write after the call?" It can only read there, see [Other services in the chat](#other-services-in-the-chat).

### Folders, tags and series

A meeting is in one folder at most and can have several tags; the home page offers tags as filters once there are any. The first time you file a meeting of a series, the whole series goes along, also its future events; a meeting you move after that is an exception. For meetings without a folder, the AI suggests one; nothing moves until you accept. An open meeting shows one such suggestion at a time: first which event it belongs to if that is unclear, then the folder, then a [name](#searching-a-transcript-and-correcting-names). A folder can have an emoji and a color, a few sentences for the AI about the client or project, and its own template for summaries.

### Search

⌘K finds meetings by title as you type. In a narrow window, the field is above the list instead of in the sidebar. From three letters on, "In meetings" below them lists others in which the words occur in the summary, your notes or the transcript, each with the best line and, for the transcript, who said it and when. Return or a click opens that very place. All words have to occur in the meeting; "quotes" keep words together, parts of words count, and case and accents do not matter. The search always covers all folders and stays on this Mac. If you type a whole question and nothing matches, "Ask the AI" takes it to the chat.

Guests of the event and speakers you gave a name count as well, together with other words or alone: "anna price" finds the meeting Anna was invited to in which the price came up, and the row says who matches. Names match from the start of a word.

Months ("October", "Oktober 2025"), years, "yesterday" and "last week" limit the search to that time, in English and German; without a year it is the last such month. The limit stands next to the field or the heading, and a click on it looks for the word itself.

Some of these words often mean something else: a year, April, August, June, March, May, "Mai". On their own, after "in", "im" or "last", or month and year together they are a time first, otherwise a word first: "August Müller" is looked for as it is. If that finds nothing, Meety tries the other way. If it does, "Only August 2026" next to the heading offers the time. Words in quotes are never a time.

### Searching a transcript and correcting names

⌘F searches the transcript of the open meeting, also while it is recorded. Case and accents do not matter. The pencil next to the number of hits (⌥Return) corrects the spelling of the word everywhere in the meeting. You can also select a misheard name in the transcript and choose "Correct spelling…".

Meety also notices by itself when a word sounds like a guest, or like a name in "About you" or the folder, but is spelled in another way. Above the transcript it then says "Maier → Mayr, 4 places": "Correct" does it for this meeting, "Teach Hex…" asks before Hex learns it as well, and the cross settles it. The same place asks whether the only other voice is the only guest. This works on your Mac without AI, one suggestion at a time, and changes nothing by itself.

If the browser told Meety who spoke when in a call in Google Meet, it asks there "Name the speakers from Meet?" once the transcript is in. With more than three names, "Show all" comes first, so that you have seen each one. "Name" puts the names on the lines where it is clear who spoke, and undo takes them off again. Where the browser was not there, a voice Hex tells apart gets the name it had in common with the browser, if the browser was there for a good part of what it says and hardly anybody else shares it. All other lines stay as they are, and so do voices you or Hex already gave a name. The summary knows the names after "Summarize again". Without the browser, nothing changes: "Speaker 1" if Hex tells the voices apart, else "Others". Who spoke when is only kept on your Mac until the recording is in the list, three days at most if it never gets there; after that, only the suggested or accepted name of each line is left.

That corrects the transcript of this meeting, also after a new import, and leaves the summary to "Summarize again". With "Teach Hex", the name also goes into the vocabulary of Hex, for all future recordings and dictation. That is off at first for ordinary words and for those that occur often, because Hex replaces them every time. Hex has to be running for it; the correction in Meety works without. Undo takes back both.

## Keyboard shortcuts

The six to remember:

| Keys | Where | What |
| --- | --- | --- |
| ⌘K | everywhere | search meetings: titles, also the one from the calendar, then people and what was said and written |
| ⌘J | everywhere | ask a question, or bring the chat back |
| ⌘N | everywhere | record, or show the running recording |
| ⇧⌘S | everywhere | stop the recording |
| ⌘D | everywhere | mark this moment of the recording |
| your choice, off at first | in every app, while Hex records | mark this moment of the recording |
| ⌘T | meeting | show or hide the transcript |

All others:

| Keys | Where | What |
| --- | --- | --- |
| ⌥⌘N | everywhere | notes without a recording |
| ⇧⌘J | chat | large or floating |
| / | empty question field | saved questions |
| ⌘O | meeting, list | move to a folder |
| ⇧⌘T | meeting, list | tags |
| ⇧⌘N | everywhere | new folder |
| ⌘1 to ⌘9 | everywhere | all meetings, then the first eight folders |
| ⌘⌫ | list, meeting, transcript | delete the meetings, or remove the selected passage |
| ⌘Z | everywhere | undo; in a text field, what was typed |
| ⇧⌘C | meeting, chat | copy the page or the answer |
| ⌘F | meeting | search the transcript; elsewhere like ⌘K |
| Return, ⇧Return or ⌘G, ⇧⌘G | transcript search | next and previous hit |
| ⌥Return | transcript search | correct the spelling of the hit |
| ⇧⌘M | meeting | your notes or the summary |
| ⌘R | meeting | summarize again |
| ⌘E | meeting | references of the line with the cursor, or its marked moment |
| ⇧⌘A | meeting | go to the next steps |
| ⇧⌘I | meeting | details: event, times, title from the calendar |
| ⇧⌘P | meeting | people and the names of the speakers |
| ⌥⌘← and ⌥⌘→ | meeting | previous and next meeting of the series |
| ↑ ↓, Return | list and coming events | choose and open; ⇧ with an arrow or a click selects several, ⌘ with a click one more, ⌘A all |
| Esc | everywhere | close what is on top, else go back |
| ⌘[ | everywhere | go back |
| ⇧⌘B | everywhere | show or hide the sidebar |
| ⌘, | everywhere | settings |
| ⌘Q | everywhere | quit; closing the window does not |

While the settings are open, ↑ and ↓ change between their areas, and of the others only ⌘K, ⌘F, ⌘N, ⇧⌘S, ⇧⌘B, ⌘Q, ⌘[ and Esc work.

## Privacy

Meety keeps its data in `~/Library/Application Support/Meety` on this Mac and has no server of its own. Two things leave the Mac: what the AI needs goes to the one you chose, and if you turn on other services for the chat, search terms go to those.

### What is sent to the AI

Everything goes to the one AI chosen in the settings, and never to another by itself, also not when the chosen one fails. If you change it, whatever is running is stopped: a summary goes to the new one instead, and a question you ask again. Finished summaries stay as they are. Without a sign-in or an address, nothing is sent.

| AI | Who gets it | How |
| --- | --- | --- |
| Claude | Anthropic | the `claude` command with your account |
| ChatGPT | OpenAI | the `codex` command with your account |
| OpenCode | whoever provides the model you chose | the `opencode` command with a sign-in only for Meety |
| Your own endpoint | whoever runs the server; if it is on this Mac, nothing leaves it unless that program sends it on | `curl`, straight to the address you entered |

Meety runs the three commands without your own settings, tools, hooks, plugins and project files. The AI can't run commands, open files or look at the web; in the chat it can search your meetings, and with Claude the services you turned on. Claude Code and Codex are told not to save the session. OpenCode always saves it, so Meety gives it a folder of its own, `opencode` in its data folder, and deletes the session after every request; if Meety crashes, the next start does it. Models marked "(free)" in OpenCode may use what you send for training; none is ever chosen for you.

The key of an endpoint is kept in the keychain of this Mac, not in Meety's database or its backups. Other programs that run as you can ask macOS for it as well. Meety follows no redirects and warns if the address is not https and not this Mac. A model that can't use tools still writes summaries and answers about one meeting; the chat then says that it can't search.

**By itself, without a click**, Meety sends summaries, folder suggestions, briefings and suggested actions as listed below. On a new installation it asks before the first time, and until you answer, only what you click is sent. After "Only new ones", older meetings get a summary only if you ask for it, and nothing of their content is sent before that, though their titles can go along with folder suggestions as below. Whoever used Meety before it had this question is not asked.

**Never send to the AI** in the "…" menu of a meeting or a folder keeps it out of all of this: no summary, suggestions or briefing by itself, no questions about it, and nothing of it in questions about other meetings or in the MCP server. It also works during a recording and on the page of an event. A folder decides for everything in it, and a meeting that leaves such a folder stays out. It holds from then on; what was sent before can't be taken back. Turning it off again asks first, because Meety then sends right away what is missing. The only exception is a summary you ask for on such a meeting: Meety says what it would send, and after your click sends it that one time.

- **Summary**, once per transcript, and again if you ask for it, also after changing your notes: transcript with speaker names, date, event title, people invited, your notes from the meeting, your template, the tasks you ticked off if there was a summary before, and what you asked to be different this time. Recordings with less than about 20 seconds of talking are left out. A meeting you make from your notes has no transcript, so once you click the button, the notes take its place here, for next steps, in chats and in Claude Code.
- **Folder suggestion**, once per meeting without a folder: its title, event title, people invited and their web domains, tags, search terms and the start of the summary; besides that the names of your folders with up to five meeting titles each, the folder names already suggested and the web domain of your own company. No transcript.
- **Briefing**, for events of today within the next three hours that have earlier meetings, and for one of another day only when you open its page: title, date and guests of the event, and the summaries of its last three meetings with their titles, dates and the transcript lines they refer to. Once per event, at most three times if those meetings change.
- **Suggested actions** (next steps), once per transcript after the summary of a meeting of the last 24 hours and otherwise on request: title, date, transcript and summary without your own notes and lines in it, names of the people invited, and the titles of suggestions already dealt with. What you wrote about the folder stays out, as the same answer has the emails. Free time, calendars and addresses are looked up on this Mac and never sent.

If a request was interrupted or its answer cannot be used, Meety may repeat it by itself, at most three times in all. Without network, without a signed-in account, with an endpoint that isn't set up or at its limit, it goes on trying every 15 minutes or, for folders, every hour. If the AI is missing or signed out, a line on the home page says so at once, and Meety goes on within a minute after you signed in; if the network or your limit holds summaries up for more than half an hour, it says that as well. The line goes by itself.

**Only when you ask a question:**

- **About one meeting**: its title, date, event title, people invited, transcript and summary, your notes, the chat so far, your template. While it is being recorded: the transcript up to that moment and your notes. For a question marked as an email, such as "Follow-up email", only title, date, event title, people invited, transcript and your template go along: what was just for you should not get into a mail. Without a recording, your notes go in place of the transcript, except those from before the meeting.
- **Before an event**: its title, time and guests, your notes for it, the chat so far, your template, and what the AI looks up in its last three meetings.
- **About a folder or all meetings**: the question, the name of the folder, the chat so far, your template, and whatever the AI looks up for it: titles, dates, guests, folders, tags, summaries and transcripts.
- **Other services**, only with Claude and off by default: what Claude finds in the services you turned on. Its search terms go to the service. With Claude chosen, opening the settings connects to all six through the CLI to see which are set up; that reads no content.

**About people, you and your folders:**

- Guests are sent by name, never with their email address from the calendar. If the calendar only knows the address, a name guessed from it goes instead, for summaries and lookups along with its web domain. An address that was said in a meeting or that you wrote yourself is part of that text.
- What you wrote under "About you" goes along with every request.
- What you wrote about a folder goes along, with its name, for summaries of its meetings and for questions about the folder, one of its meetings or an event of a series in it; never for other meetings, questions about all meetings, briefings, suggested actions or folder suggestions.

If you connect the [MCP server](#meetings-in-claude-code-codex-and-opencode-mcp), that program sends whatever it reads to its AI as well: Claude Code to Anthropic, Codex to OpenAI, OpenCode to the provider of your model. What was sent cannot be taken back by deleting it in Meety.

### What Meety changes elsewhere

- **Calendar and Reminders**: only what you click to add, after you have seen all of it: a block of time in a calendar you choose, without guests, or a reminder. Undo removes it again unless it has been changed since. Other events and reminders are never changed. Connecting the calendar allows Meety to read all calendars in the Calendar app.
- **Mail**: opens as a draft in your mail program. Meety never sends any.
- **Hex**: Meety only reads the Hex folder and never writes to it. Everything else goes through the `hex` CLI: starting and stopping a recording and leaving out your microphone when you click it, stopping a recording [after its call](#recording-overlay) unless you object, adding a name to the vocabulary if "Teach Hex" is on, changing what you ticked on the [first page](#first-steps), and three settings of Hex, each only once: its own recording indicator and [its reminder of calls](#before-a-call) go off, and "Leave me out" turns on the switch it needs. The settings of Meety list these three under "Recording", with "Put back". A new installation changes nothing in Hex before you have answered the first page, and leaves the indicator and the reminder alone for good if you unticked them there or left Hex as it is. Otherwise the two, and that stop, happen without a click: after an update from a version without that page, and for the reminder if you connect the calendar only later.
- **Browsers**: only if you turn on [names from Google Meet](#names-from-google-meet): a file `NativeMessagingHosts/de.felix_schmid.meety.json` in the folder of each Chromium browser on this Mac, by which the extension finds Meety. Turning it off removes the file. The extension stays in the browser until you remove it there: it is still loaded into pages of Google Meet and asks for Meety when a call begins and every five minutes from then on, but gets no answer and passes nothing on. If there is one that is not from Meety, it stays and the switch stays off. Remove the extension itself in the browser.
- **Other services** and **Claude Code**: nothing, both can only read.

### Deleting meetings

⌘⌫ deletes the meetings selected in the list, or the open one; it is also in the context menu and behind "…" in a meeting. Undo (⌘Z) brings everything back as long as the notice is there, about eight seconds. After that, summary, notes, transcript and the chats about the meeting are erased from the database; if Meety quits earlier, the next start does it. These stay:

- **Hex** keeps its own recording until it expires there; Meety never deletes anything in Hex. Meety only remembers the id, so that the meeting is not imported again.
- **Backups** from before an update (see below) can still contain deleted meetings until newer ones replace them.
- **Answers** in chats about a folder or all meetings, without a link to the meeting.
- **What you added elsewhere**: blocks, reminders, mails and names in the vocabulary of Hex.

### Removing a passage

Select it in the transcript and choose "Remove line from transcript" (⌘⌫). That always takes whole lines and has an undo; a thin line with the time stays in the transcript. The text leaves the transcript, search, the chat, the MCP server and every later summary; only when it was said stays, so that the import leaves it out even if Hex cuts the transcript differently. To be safe, it then also leaves out what the same side said within two seconds of the passage.

Besides Hex and backups, these can still contain it, and Meety does not change them on its own: the summary, its earlier versions, title and search keywords, the name of a suggested folder, next steps you changed, your notes, and chat answers. "Clean up…" above the summary writes summary, title and keywords again and removes the earlier versions by the AI and the suggested name; versions and next steps with your own changes only if you tick them. Your notes, a title of your own and chats stay as they are.

Until you clean up, the old summary still goes to the AI with questions in the chat, and to programs that use the MCP server; a briefing for the next meeting gets it without the lines that rest on the passage. New next steps do without it, and a folder suggestion for the meeting waits. Earlier questions and answers go to the AI again with the next question in the same chat, also after cleaning up; a new chat starts without them.

### Backups and removing everything

Before an update changes the database, Meety saves a copy in `~/Library/Application Support/Meety/backups` and keeps the last three. Meety makes no other backups. To go back, quit Meety, install the older version, delete `meety.db-wal` and `meety.db-shm`, and put the copy in the place of `meety.db`.

Homebrew never touches your meetings, not even with `--zap`. To delete all of them along with the backups, quit Meety and move `~/Library/Application Support/Meety` to the Trash yourself. With it goes the sign-in for OpenCode. The key of an endpoint is removed with "Remove" next to it in the settings.

## Meetings in Claude Code, Codex and OpenCode (MCP)

`meety mcp` is an MCP server over stdin and stdout. It only reads, opens no window and runs next to the app. The settings show the command that registers it with the program of the chosen AI, for the installed app:

```sh
claude mcp add --scope user meety -- /Applications/Meety.app/Contents/MacOS/meety mcp
codex mcp add meety -- /Applications/Meety.app/Contents/MacOS/meety mcp
opencode mcp add --global meety -- /Applications/Meety.app/Contents/MacOS/meety mcp
```

If Claude Code has an older path registered, remove it first:

```sh
claude mcp remove --scope user meety
```

`--folder <id>` limits it to one folder, which is how questions about a folder work, and `--meetings <id>...` to these meetings, for questions before an event.

| Tool | Parameters |
| --- | --- |
| `search_meetings` | `queries` (1 to 30 alternatives), `sort` (`relevance`, `newest`), `folder`, `from`, `to`, `limit` (10, at most 50) |
| `list_meetings` | `folder`, `from`, `to`, `limit` (50, at most 100), `offset` |
| `get_transcript` | `id`, `start`, `end`; from about 40,000 characters in parts with `next_start` |
| `get_summary` | `id` |

This is for those programs themselves and works whichever AI you chose for Meety; with an endpoint, the settings show no command. Whatever they read this way goes to their AI. After an app update that changes the database, an open session needs a restart. `live_question` and `tool_times` in `src/mcp.rs` check answers of the real AI and response times, both only on request.

## Other services in the chat

Only with Claude as the AI. They come from the connectors of the Claude account (claude.ai, Customize > Connectors); the CLI signs in to them. Servers added with `claude mcp add` cannot be used: their configuration would have to be read from `~/.claude.json`, credentials included, and nobody has checked which of their tools only read.

What keeps this read-only does not depend on the prompt:

- `--settings` with `allowedMcpServers` lets in only the services turned on and Meety's own server, by address and exact command.
- `src/connectors.rs` lists the tools that may run. With `--permission-mode dontAsk`, the CLI refuses all others, also new ones and those that call themselves read-only. A tool belongs on the list only if it cannot change, send, share or open web addresses.
- Tools that are not on the list are hidden from the AI as far as known. The settings note them whenever they are opened.
- The line "Also searched" below an answer comes from the calls, not from the AI.

In Notion, Claude can search and read comments but not open whole pages: the tool for that also opens public pages of strangers, and the CLI cannot limit it to IDs. Notion decides what its search covers. That can include notes of meetings taken there and, depending on the plan, sources connected to Notion.

What remains: text in a mail or transcript can still mislead the AI into a wrong answer or into searching for something, and search terms are visible to that service. A folder limits the meetings, not the services.

## About this project

Meety is a personal project, made for one Mac and shared as it is. Bugs and ideas are welcome as [issues](https://github.com/schmidfelix/meety/issues); please leave real meetings, names and transcripts out of them. There is no promise of support, and a pull request may stay unmerged, so ask in an issue before a larger one. Report a security problem [privately](https://github.com/schmidfelix/meety/security/advisories/new).

Meety is not affiliated with Hex, Anthropic, OpenAI, OpenCode or Google. It runs the unmodified `claude`, `codex` or `opencode` command you installed, with your own account and under your agreement with its provider. It never sees your password; the sign-in for OpenCode is in Meety's folder because OpenCode writes it there.

[MIT License](LICENSE). What the app contains besides is in [THIRD_PARTY_NOTICES.txt](THIRD_PARTY_NOTICES.txt), which is also in the app.

## Development

Meety is written in Rust with [Rune](https://github.com/anomalyco/rune). [DESIGN.md](DESIGN.md) has the rules for the interface.

### Build, run, test

All it takes is Nix, `flake.nix` brings the rest. Only `bundle.sh` also needs Xcode 26 or later, which compiles the icon. The first build takes a few minutes.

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
| `MEETY_BROWSERS_DIR` | folder with the folders of the browsers, for names from Google Meet. Without it, debug builds and copies with `MEETY_DATA_DIR` leave browsers alone | `~/Library/Application Support` |
| `MEETY_APPEARANCE` | force `light` or `dark` | same as the system |
| `MEETY_TEST_CALENDAR` | debug only: `not-asked`, `denied` or a JSON file with made-up events; the macOS dialog then never appears | real calendar |
| `MEETY_TEST_REMINDERS` | debug only, with `MEETY_TEST_CALENDAR`: `not-asked` or `denied` | allowed |
| `MEETY_TEST_OPEN` | debug only, with `MEETY_TEST_CALENDAR`: file for the link that would open in the mail program or System Settings, which are never opened then | nothing opens |
| `MEETY_TEST_ANSWER` | debug only: file used instead of the AI's answer; if it starts with `ERROR`, the call fails | real AI |

### Tests with the real AI and services

`nix develop -c cargo test -- --ignored --nocapture live_check` compares the list of allowed tools in `src/connectors.rs` with the real services (free, reads no content); `live_services_can_only_be_read` tries forbidden calls against a made-up service (one small call to the AI). Run both after CLI updates.

### Names from Google Meet in a real browser

`test/meet/` tries the extension and the receiver with a stand-in for Google Meet in Helium: no window, an empty profile, no internet, four minutes. It needs Node 24 or later; `BROWSER` names another browser.

```sh
nix develop -c cargo build && cd test/meet && npm ci --ignore-scripts && node run.mjs
```

It can't tell whether the real Meet still works the same way.

### A whole day of work

`test/day/` plays a day from 07:10 to the next morning in the finished app: calls back to back and around a table, Hex still busy with the last one, a crash, no network, sleep, a meeting that never goes to the AI. The clock runs faster than the real one, everything is made up and in a temporary folder, there is no window, and Hex, the `claude` command, calendar and sound are stand-ins. It needs the debug build, macOS and about 25 minutes, and stops at the first thing that is wrong.

```sh
nix develop -c cargo build && python3 test/day/day.py
```

It prints when what happened, with everything the overlay said. It can't tell whether the real Hex and macOS behave like the stand-ins, and it does not cover starting at login without a window.

### Check in the background

Do not open windows while developing, they steal the focus. Debug builds draw into a file without a window and report frame times:

```sh
MEETY_DATA_DIR=/tmp/meety-test target/debug/meety --snap home.png --theme dark
MEETY_DATA_DIR=/tmp/meety-test target/debug/meety --snap search.png --script input.json --realtime --at 1.8
```

`input.json` is a list such as `[{"t":0.6,"type":"key","name":"k","cmd":true},{"t":0.8,"type":"type","text":"plan"}]`. `--realtime` is needed as soon as the import or background queries are involved. Without `MEETY_TEST_ANSWER`, every run with `--realtime` really calls the AI for meetings that are due, and without `MEETY_HEX_DIR` these are your real ones. Build with `--release --features rune/tooling` to measure. Native glass is not visible this way; an opaque color stands in for it. A new folder starts with the [setup of Hex](#first-steps), until a click in the script answers it; without `MEETY_HEX_DIR`, a copy like this changes nothing in Hex.

The recording overlay is a window of its own: `--window recording` instead of the home page, with a made-up recording in `MEETY_HEX_DIR` and a script for `MEETY_HEX_CLI`.

Real meeting content does not belong in the repository, not even as a screenshot or test data.

### Structure

- `src/db.rs`: SQLite, migrations, full-text index
- `src/hex.rs`: import from the Hex folder
- `src/live.rs`: follows, starts and stops the recording in Hex, reads the transcript while it grows, keeps the user's notes. `live_notes` in `src/jobs.rs` checks a summary with notes with the real AI, only on request
- `src/record.rs`: the recording in the interface: start, stop, notes without a meeting
- `src/from_notes.rs`: a meeting nobody recorded, made from notes on request, and how the user adds it to a recording of the same event later
- `src/listen.rs`: plays a line of the transcript from the recording in the Hex folder, never into a removed passage or during a recording
- `src/hud.rs`: the capsule above all windows during a recording and the microphone switch
- `src/ending.rs`: when a call is over although it is still being recorded; `src/audio.rs` asks macOS which apps use the microphone. With `MEETY_TEST_AUDIO`, a debug build reads made-up ones from that file
- `src/call.rs`: the reminder before a call, joining and recording it
- `src/ready.rs`: "Summary ready" after a call
- `src/login.rs`: opening Meety at login, in the background. With `MEETY_TEST_LOGIN`, a debug build reads and writes "on", "off" or "denied" in that file; it never touches the real login items
- `src/setup.rs`: the window of the first start, which lets the user choose the AI and sets up Hex after a click; `src/intro.rs` has its first two pages and their pictures
- `src/takeover.rs`: the settings of Hex that Meety changes by itself, and putting them back
- `src/hotkey.rs`: the shortcut that marks a moment from any app, registered only while Hex records
- `src/moment.rs`: moments marked during the recording, as lines in the notes. `live_marked` in `src/jobs.rs` checks them with the real AI, only on request
- `src/spelling.rs`: teaches misheard names to Hex and corrects them in existing meetings; the database keeps what Hex wrote
- `src/notice.rs`: the notices for guests that a call is recorded, to copy
- `src/names.rs`: finds misheard names of guests and terms on this Mac, one suggestion per meeting, and the name for the only other voice
- `extension/`, `src/meet.rs`: the browser extension for names from Google Meet, and the receiver the browser starts for it. Its version follows from its files
- `src/voices.rs`: works out who said which line, from what the browser heard in Google Meet and the voices of Hex
- `src/gate.rs`: meetings and folders without AI, and the check every request to an AI passes. Whoever adds one adds it to the tests there
- `src/ai.rs`, `prompts/`: which AI does the work, calling the `claude` CLI and taking its answer apart. Each purpose has a template (`*.md`) the user can replace and fixed rules (`*.rules.md`) that are always added; `about.rules.md` says what may become of the lines about the user, `mail.rules.md` what may be in a text for others, `wish.rules.md` how far a wish for a summary goes
- `src/codex.rs`, `src/opencode.rs`: calling these two CLIs, closed off from the rest of the Mac. `live_closed` in each tries that with the real CLI against a stand-in for the server, only on request
- `src/endpoint.rs`: any server with an API like that of OpenAI, through `curl`, with Meety's own search and the key in the keychain
- `src/choice.rs`: the choice of the AI in the settings and at the first start
- `src/summary.rs`: the summary as editor text, references and checkboxes
- `src/mcp.rs`: MCP server `meety mcp`, search for the AI
- `src/filing.rs`: folders, tags, assignment to events and series
- `src/folder.rs`: emoji and color of a folder, its context for the AI and its template
- `src/suggest.rs`: folder suggestions by the AI. `live_suggestions` checks them with the real AI, only on request
- `src/briefing.rs`: what to know before an event, from its earlier meetings. `live_briefing` checks it with the real AI, only on request
- `src/today.rs`: the next events above the list, with their briefing
- `src/prep.rs`: the page of an event before its recording, and which recording its notes belong to
- `src/trash.rs`: deleting meetings and passages of a transcript, undo, and erasing them for good
- `src/search.rs`: search inside summaries, notes and transcripts for the field in the sidebar. `search_times` measures it with 1000 made-up meetings, only on request
- `src/find.rs`: search in the transcript of the open meeting
- `src/passage.rs`: what one can do with selected text in the transcript, and cleaning up after a removed passage
- `src/actions.rs`: suggestions for what to do after a meeting. `live_actions` checks them with the real AI, only on request
- `src/steps.rs`: these suggestions, at their task or below the summary
- `src/unsaved.rs`: what the user wrote and the database does not have yet; retries, and quitting waits for it
- `src/chat.rs`: questions and answers, references to meetings
- `src/questions.rs`: saved questions, their defaults are in `prompts/questions.json`
- `src/reply_mail.rs`: turns the answer to a saved question marked as an email into a draft among the next steps
- `src/copy.rs`: copying summaries and answers without references
- `src/connectors.rs`: other services for the chat and which of their tools may run
- `src/jobs.rs`: writer and summarizing in the background
- `src/language.rs`: which language a text is in, asked of macOS
- `src/quality.rs`, `test/quality/`: measures the summaries of made-up meetings with the real AI, only on request
- `src/ui.rs`: state, list, search, keys
- `src/detail.rs`: page of a meeting
- `src/lines.rs`: its text with the signs and times in the margin, and what unfolds between the lines
- `src/manage.rs`: sidebar folders, pickers, menus and notices for filing
- `src/settings.rs`: settings, divided into areas
- `src/calendar.rs`: read events from macOS and match meetings, add blocks and reminders. With `MEETY_TEST_CALENDAR`, a debug build reads made-up events from that file and writes to `….created.json` next to it; `MEETY_TEST_REMINDERS` is `not-asked` or `denied`
- `DESIGN.md`: design rules
- `notices.py`: writes `THIRD_PARTY_NOTICES.txt`, to be run after changing dependencies
- `Meety.icon`: the app icon, opens in Icon Composer (part of Xcode)
- `docs/`: the icon and the pictures in this file, made without a window from made-up meetings

### Release a new version

Raise `version` in `Cargo.toml`, run `nix develop -c cargo check` to update `Cargo.lock`, commit on `main`, then:

```sh
./release.sh --dry-run    # test, build and check, publish nothing
./release.sh              # tag, GitHub release, cask update, push; safe to run again after an interruption
```
