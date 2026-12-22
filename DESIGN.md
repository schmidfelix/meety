# Design

Calm, round, dense, with little color.

- **Two levels.** The window is the glass surface (`SystemMaterial::Glass` plus a veil) and carries the sidebar. Content lies on an opaque card. Reading text never sits on glass. With "Reduce transparency", the glass becomes opaque.
- **Color.** Neutral gray and one blue accent, only for focus, "Me" and highlights. Colors always come from the `Kit` (`k.c.…`), never as a fixed value in a view. `speaker_color` provides the speaker colors.
- **Type.** System font, page titles in serif (`TITLE`), body text 14/22 (`BODY`), times with tabular figures (`TIME`).
- **Language.** English, short, in the tone of macOS: sentence case, no exclamation marks, "…" only where something is still to be asked. 24-hour times.
- **Sizes.** Reading column at most 760 wide with a margin of 40. Radii: sidebar rows 16 (capsule, 32 high), content rows 12, tiles 10, highlights 8. Row surfaces extend sideways, their text aligns with the column (`pressable`).
- **Operation.** Everything works from the keyboard: ⌘K or ⌘F searches titles, arrows choose, Return opens, Esc returns to the same place, ⌘⇧B toggles the sidebar. Anything clickable needs hover, press and focus ring (`pressable` or Kit components).
- **Motion.** Content is fully visible from the first frame and never fades in. Views and popovers move for at most 0.12 s over a few points, without overshoot (`OPEN_SECONDS`). Closing and going back are immediate, and so are keyboard actions (`tx.instant()`). Only the sidebar springs longer (0.2 to 0.3 s), as it travels far. Rune's default (0.3 s cross-fade) explicitly does not apply to anything new. "Reduce motion" always applies.
- **Meeting.** The summary is the page, the transcript a column next to it (⌘T); below 700 points it replaces the summary. Progress, errors and offers are one line in the text, never a window. References are a symbol at the end of a line that only shows while the pointer is on the line (full width of the card) or the popover is open; it always keeps its space. ⌘E opens them for the line with the cursor. What the user wrote is never replaced without asking. `symbol` draws the app's own symbols in text.
- **AI or human.** Lines by the AI are gray (`ai_text`, at least 5.5:1), own and changed lines are in the text color, and so are all headings. What counts is the wording: ticking off, bold, splitting and moving change nothing, the first changed character makes a line the user's own, undo makes it the AI's again (`src/summary.rs`).
- **Titles.** The user's own beats the AI's, which beats the event's, which beats the one from Hex. If the event's title differs, it is shown below the title and stays searchable.
- **Folders and tags.** Folders come first and live in the sidebar, a meeting is in one at most. Tags are secondary: small filters above the list. Assign with ⌘O (folder) and ⇧⌘T (tags), by dragging or from the context menu, always for the whole selection. Every picker is the same field with a list below (`Picker` in `src/manage.rs`); typing filters or creates.
- **Series.** Filing one meeting files its whole series, including future events, until the series has a folder; after that it is an exception. The notice at the bottom says what happened and offers the other way and Undo (⌘Z). ⌥⌘← and ⌥⌘→ move through the events. Without a calendar, no series are guessed.
- **Calendar.** macOS only asks after a click on "Connect calendar". Certain matches are taken over, uncertain ones become a question with suggestions. A choice of the user is never overwritten.
- **Bars.** Buttons that act on the text never take its focus (`focusable(false)`, `preserve_focus_on_press`).
- **Popovers.** Glass above the content (`popover` in `src/detail.rs`), reading text in them on at least 72% opacity. Open and close with `tx.instant()`.
- **States.** Empty, loading and error are views of their own with one sentence saying what is going on. No buttons without a function.
- **Speed.** Database and files run through `Latest` or threads of their own, long lists through `rows` (virtual).
- **Checking.** Only without a window, see README. Look at every view in light, in dark and at 480 × 400. The user approves native glass in the real window.
