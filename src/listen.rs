//! Plays what was said from the recording Hex keeps. Only reads there: nothing is copied or kept, and Hex decides for
//! how long there is any sound (`meetings.audio_retention`, a week by default).
//!
//! Both voices are files of their own, `microphone.wav` and `system.wav`: one channel of 32-bit float. They begin when
//! their first sound arrived, and the times of the transcript count from the earlier one of the two.

use std::fs::{self, File};
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rune::{AudioOutput, AudioOutputSpec, AudioOutputState, El, Icon, SampleFormat, Tx, WakeKey, icon, row, text};
use rune_kit::Kit;
use rusqlite::{Connection, OptionalExtension};
use serde::Deserialize;

use crate::db::{self, Removed, Result};
use crate::detail::line_icon;
use crate::lines::Passage;
use crate::live::{self, Status};
use crate::manage;
use crate::summary::Source;
use crate::ui::{State, TIME, clock};

/// Before and after a line.
const AROUND: i64 = 2000;
/// Hex's times are not exact to the word, so nothing sounds this close to a removed passage.
const MARGIN: i64 = 500;
/// Samples per millisecond that are played; the same as in Hex's files.
const PER_MS: i64 = 16;
/// So that a cut makes no click, in samples.
const FADE: i64 = 160;
const TICK: WakeKey = WakeKey::new(2);

static PLAY: Icon = line_icon("play", r#"<path d="M5.5 3.75V12.25L12.25 8Z" fill="currentColor"/>"#);
static STOP: Icon = line_icon("stop", r#"<rect x="4.5" y="4.5" width="7" height="7" rx="1.5" fill="currentColor"/>"#);

/// What sounds for a line, in the time of the transcript.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Clip {
    pub from_ms: i64,
    pub to_ms: i64,
    /// One can go on listening until here: a removed passage or the end.
    pub until_ms: i64,
}

/// `None`: the line itself lies in a removed passage, for example said by somebody else at the same time.
fn clip((start, end): (i64, i64), removed: &[Removed], length: i64) -> Option<Clip> {
    let mut removed: Vec<_> = removed.iter().map(|r| (r.start_ms - MARGIN, r.end_ms + MARGIN)).collect();
    removed.sort();
    // The first moment of the line that may be heard. Sorted, so one pass is enough.
    let first = removed.iter().fold(start.max(0), |at, (a, b)| if *a <= at && at < *b { *b } else { at });
    if first >= end.max(start + 1).min(length) {
        return None;
    }
    let before = removed.iter().map(|(_, b)| *b).filter(|b| *b <= first).max().unwrap_or(0);
    let until = removed.iter().map(|(a, _)| *a).filter(|a| *a > first).min().unwrap_or(length).min(length);
    Some(Clip { from_ms: before.max(start - AROUND), to_ms: until.min(end + AROUND), until_ms: until })
}

#[derive(Deserialize)]
struct Manifest {
    microphone: Option<Began>,
    system: Option<Began>,
}

#[derive(Deserialize)]
struct Began {
    first_arrival_us: Option<i64>,
}

struct Track {
    file: File,
    /// Where the samples are in the file, and how many.
    at: u64,
    samples: i64,
    /// Begins so much later than the transcript.
    offset_ms: i64,
}

impl Track {
    /// `None` for anything but the format Hex writes, and without a single sample.
    fn open(path: &Path) -> Option<Track> {
        let file = File::open(path).ok()?;
        let size = file.metadata().ok()?.len();
        let read = |at: u64| {
            let mut bytes = [0; 28];
            // The last chunk may be shorter.
            let n = file.read_at(&mut bytes, at).ok()?;
            (n >= 8).then_some(bytes)
        };
        let number = |b: &[u8]| b.iter().rev().fold(0, |n, b| n << 8 | u64::from(*b));
        let riff = read(0)?;
        let (mut at, mut fits) = ((&riff[..4], &riff[8..12]) == (b"RIFF", b"WAVE")).then_some((12, false))?;
        loop {
            let chunk = read(at)?;
            let length = number(&chunk[4..8]);
            match &chunk[..4] {
                b"fmt " => {
                    // 3 is float, 0xfffe names it further back.
                    let float = [3, 0xfffe].contains(&number(&chunk[8..10]));
                    let mono = (number(&chunk[10..12]), number(&chunk[20..22]), number(&chunk[22..24])) == (1, 4, 32);
                    fits = float && mono && number(&chunk[12..16]) == PER_MS as u64 * 1000;
                }
                b"data" => {
                    // Hex fills in the length at the end; it is missing if that did not happen.
                    let there = size - at - 8;
                    let samples = (if length == 0 { there } else { length.min(there) } / 4) as i64;
                    return (fits && samples > 0).then_some(Track { at: at + 8, samples, offset_ms: 0, file });
                }
                _ => {}
            }
            at += 8 + length + length % 2;
        }
    }

    /// Adds what this track has from sample `first` of the transcript on.
    fn add(&self, first: i64, out: &mut [f32]) {
        let start = first - self.offset_ms * PER_MS;
        let (from, to) = (start.max(0), (start + out.len() as i64).min(self.samples));
        if from >= to {
            return;
        }
        let mut bytes = vec![0; (to - from) as usize * 4];
        // Hex may be deleting it right now; then it is quiet.
        if self.file.read_exact_at(&mut bytes, self.at + from as u64 * 4).is_err() {
            return;
        }
        let (samples, _) = bytes.as_chunks::<4>();
        for (out, sample) in out[(from - start) as usize..].iter_mut().zip(samples) {
            *out += f32::from_le_bytes(*sample);
        }
    }
}

/// Both sides of a meeting.
struct Sound(Vec<Track>);

impl Sound {
    /// `None` if Hex has no sound (anymore).
    fn open(meeting: &Path) -> Option<Sound> {
        let manifest: Manifest = serde_json::from_slice(&fs::read(meeting.join("manifest.json")).ok()?).ok()?;
        let began = |b: Option<Began>| Some(b?.first_arrival_us? / 1000);
        let began = [("microphone.wav", began(manifest.microphone)), ("system.wav", began(manifest.system))];
        let origin = began.iter().filter_map(|(_, at)| *at).min().unwrap_or(0);
        let track = |(name, at): (&str, Option<i64>)| {
            let offset_ms = at.map_or(0, |at| at - origin);
            Some(Track { offset_ms, ..Track::open(&meeting.join(name))? })
        };
        Some(Sound(began.into_iter().filter_map(track).collect())).filter(|s| !s.0.is_empty())
    }

    fn length_ms(&self) -> i64 {
        self.0.iter().map(|t| t.offset_ms + t.samples / PER_MS).max().unwrap_or(0)
    }

    /// Fills `out` from `at` on, both in samples, up to `end`. Returns how many there were.
    fn render(&self, from: i64, at: i64, end: i64, out: &mut [f32]) -> usize {
        let n = usize::try_from(end - at).unwrap_or(0).min(out.len());
        let out = &mut out[..n];
        self.0.iter().for_each(|t| t.add(at, out));
        for (i, s) in out.iter_mut().enumerate() {
            let at = at + i as i64;
            let gain = (at - from + 1).min(end - at).min(FADE) as f32 / FADE as f32;
            *s = (*s * gain).clamp(-1.0, 1.0);
        }
        n
    }
}

/// Hex still has sound for this meeting.
pub fn available(hex_dir: &Path, meeting: &str) -> bool {
    Sound::open(&hex_dir.join(meeting)).is_some()
}

/// The line that is being played or was last.
pub struct Listening {
    pub seq: i64,
    number: i64,
    /// `None` for a moment, until the files are open.
    sound: Option<Player>,
}

struct Player {
    clip: Clip,
    output: AudioOutput,
    /// Where it stops, in the time of the transcript.
    stop_ms: Arc<AtomicI64>,
    /// It has got there.
    ended: Arc<AtomicBool>,
}

impl Listening {
    /// Still going on, or about to begin.
    pub fn playing(&self) -> bool {
        self.sound.as_ref().is_none_or(|p| !p.ended.load(Ordering::SeqCst))
    }

    /// The time in the transcript that sounds right now.
    pub fn at_ms(&self) -> Option<i64> {
        let p = self.sound.as_ref()?;
        let at = p.clip.from_ms + p.output.heard_duration().as_millis() as i64;
        Some(at.min(p.stop_ms.load(Ordering::SeqCst)))
    }

    /// There is more after the passage, see `State::listen_on`.
    pub fn has_more(&self) -> bool {
        self.sound.as_ref().is_some_and(|p| p.stop_ms.load(Ordering::SeqCst) < p.clip.until_ms)
    }
}

/// Opens what belongs to a line. Reads files, so not for the UI thread. `ended` is called every time there is nothing
/// more to play, with how long the device still has something.
fn prepare(
    reader: &Mutex<Connection>,
    hex_dir: &Path,
    meeting: &str,
    seq: i64,
    ended: impl Fn(Duration) + Send + Sync + 'static,
) -> Result<Player> {
    // Not for as long as it takes to open the device, which others would wait for.
    let (line, removed) = {
        let conn = reader.lock().unwrap();
        let sql = "SELECT start_ms, end_ms FROM segments WHERE meeting_id = ?1 AND seq = ?2";
        let line = conn.query_row(sql, (meeting, seq), |r| Ok((r.get(0)?, r.get(1)?))).optional()?;
        (line, db::removed(&conn, meeting)?)
    };
    let line = line.ok_or("This line is no longer in the transcript.")?;
    let sound = Sound::open(&hex_dir.join(meeting)).ok_or("Hex no longer has the sound of this meeting.")?;
    let clip = clip(line, &removed, sound.length_ms())
        .ok_or("There is nothing to hear here, or it belongs to a removed passage.")?;
    let (stop_ms, has_ended) = (Arc::new(AtomicI64::new(clip.to_ms)), Arc::new(AtomicBool::new(false)));
    let (stop, reached, from) = (stop_ms.clone(), has_ended.clone(), clip.from_ms * PER_MS);
    let spec = AudioOutputSpec::new(SampleFormat::F32, PER_MS as u32 * 1000, 1).app_name("Meety");
    let spec = spec.target_latency(Duration::from_millis(60)).on_render(move |out, info| {
        let at = from + info.frame_index() as i64;
        let n = sound.render(from, at, stop.load(Ordering::SeqCst) * PER_MS, out);
        if n == 0 && !reached.swap(true, Ordering::SeqCst) {
            ended(info.latency());
        }
        n
    });
    // Trying things out must not be heard.
    let trial = cfg!(test) || cfg!(debug_assertions) && std::env::var_os("MEETY_HEX_DIR").is_some();
    let output = if trial { AudioOutput::open_silent(spec) } else { AudioOutput::open(spec) };
    Ok(Player {
        clip,
        output: output.map_err(|e| format!("The sound can’t be played: {e}"))?,
        stop_ms,
        ended: has_ended,
    })
}

impl State {
    /// The lines of the open transcript can be played. Never while Hex records, which would record it as well.
    pub fn can_listen(&self) -> bool {
        let transcript = self.open.as_ref().and_then(|o| o.transcript.as_ref()?.as_ref().ok());
        transcript.is_some_and(|t| t.has_sound) && !self.hex_records()
    }

    fn hex_records(&self) -> bool {
        let r = &self.record;
        r.starting.is_some() || r.current.as_ref().is_some_and(|r| r.status != Status::Transcribing)
    }

    /// Plays a line of the open transcript with a little before and after it, in place of what is playing.
    pub fn listen(&mut self, seq: i64, tx: &mut Tx) {
        self.listening = None;
        let (true, Some(open), Some(back), Some(reader)) = (self.can_listen(), &self.open, &self.back, &self.reader)
        else {
            return;
        };
        let (meeting, number) = (open.id.clone(), live::micros());
        self.listening = Some(Listening { seq, number, sound: None });
        let (app, hex_dir, reader) = (back.app.clone(), back.hex.dir.clone(), reader.clone());
        std::thread::spawn(move || {
            let handle = app.clone();
            let ended = move |rest: Duration| {
                let handle = handle.clone();
                // The thread that plays must not wait.
                std::thread::spawn(move || {
                    std::thread::sleep(rest);
                    handle.update(move |s: &mut State, _| s.listened(number));
                });
            };
            let opened = prepare(&reader, &hex_dir, &meeting, seq, ended);
            app.update(move |s: &mut State, tx: &mut Tx| {
                // Stopped meanwhile, for one of the reasons in `stop_listening`.
                let Some(listening) = s.listening.as_mut().filter(|l| l.number == number) else { return };
                match opened {
                    Ok(player) => {
                        player.output.play();
                        listening.sound = Some(player);
                        s.listen_tick(tx);
                    }
                    Err(e) => {
                        s.listening = None;
                        s.failed(e.to_string(), tx);
                    }
                }
            });
        });
        tx.instant();
    }

    /// It has stopped by itself. The device is free, and `listen_on` begins where it was.
    fn listened(&mut self, number: i64) {
        let player = self.listening.as_ref().filter(|l| l.number == number).and_then(|l| l.sound.as_ref());
        // Unless the user has gone on right then.
        if let Some(p) = player.filter(|p| p.ended.load(Ordering::SeqCst)) {
            p.output.pause();
        }
    }

    /// Goes on after the passage, up to the next removed one or the end.
    pub fn listen_on(&mut self, tx: &mut Tx) {
        let allowed = self.can_listen();
        if let Some(p) = self.listening.as_ref().filter(|_| allowed).and_then(|l| l.sound.as_ref()) {
            p.stop_ms.store(p.clip.until_ms, Ordering::SeqCst);
            p.ended.store(false, Ordering::SeqCst);
            p.output.play();
            self.listen_tick(tx);
        }
    }

    /// Also when a recording begins, a passage is removed, or the page or the window closes.
    pub fn stop_listening(&mut self) {
        self.listening = None;
    }

    /// Keeps the shown place going. `true`: it may have changed.
    pub fn listen_tick(&mut self, tx: &mut Tx) -> bool {
        let lost = |l: &mut Listening| {
            l.sound.as_ref().is_some_and(|p| matches!(p.output.state(), AudioOutputState::DeviceLost(_)))
        };
        if self.listening.take_if(lost).is_some() {
            return true;
        }
        // Never without a way to stop it in view.
        let seq = self.listening.as_ref().map(|l| l.seq);
        let rests_on_it =
            |p: &Passage| Source::parse(&p.id).is_some_and(|s| seq.is_some_and(|seq| s.seqs.contains(&seq)));
        let quoted = self.open.as_ref().is_some_and(|o| o.quoted.iter().any(rests_on_it));
        if !quoted && !self.shows_transcript() && self.listening.take().is_some() {
            return true;
        }
        let playing = self.listening.as_ref().is_some_and(|l| l.sound.is_some() && l.playing());
        if playing && tx.window_visible() {
            tx.wake_after_key(TICK, Duration::from_millis(200));
        }
        playing
    }
}

// Views

/// At a line, on demand. Stops while it plays, then it is always there.
pub fn button(s: &State, seq: i64, k: &Kit) -> Option<El> {
    let playing = s.listening.as_ref().is_some_and(|l| l.seq == seq && l.playing());
    shown(s, seq, k).map(|button| if playing { button } else { button.group_opacity(0.0, 1.0) })
}

/// The same, always to see.
pub fn shown(s: &State, seq: i64, k: &Kit) -> Option<El> {
    if !s.can_listen() {
        return None;
    }
    let playing = s.listening.as_ref().is_some_and(|l| l.seq == seq && l.playing());
    let (glyph, label) = if playing { (&STOP, "Stop  Esc") } else { (&PLAY, "Listen to this") };
    let button = manage::small(glyph, label, &format!("listen-{seq}"), k).preserve_focus_on_press(true);
    Some(
        button.on_press(move |s: &mut State, tx: &mut Tx| if playing { s.stop_listening() } else { s.listen(seq, tx) }),
    )
}

/// Below the line that plays or was the last one: where it is, and a way to go on.
pub fn below(s: &State, seq: i64, k: &Kit) -> Option<El> {
    let l = s.listening.as_ref().filter(|l| l.seq == seq && s.can_listen())?;
    let more = l.has_more();
    if !l.playing() && !more {
        return None;
    }
    let at = l.at_ms().map(|ms| text(clock(ms)).font(TIME).color(k.c.text_accent));
    let on = more.then(|| {
        let label = text("Keep playing").font(k.ty.ui).color(k.c.text_muted);
        manage::pressed_chip(row().child(icon(&PLAY, 12.0).color(k.c.icon_muted)).child(label), false, k)
            .key("listen-on")
            .preserve_focus_on_press(true)
            .help("Go on after this line")
            .on_press(|s: &mut State, tx: &mut Tx| s.listen_on(tx))
    });
    Some(row().key("listening").min_h(28.0).gap(8.0).center_y().children(at).children(on))
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::hex::tests::temp_dir;
    use crate::live::{Event, Recording};
    use crate::steps::tests::click;
    use crate::ui::tests::{opened, wait};
    use std::path::PathBuf;

    /// A file as Hex writes it, where every sample tells its place: its millisecond divided by a million.
    fn wav(path: &Path, ms: i64, rate: i64, sign: f32) {
        let samples: Vec<u8> =
            (0..ms * rate / 1000).flat_map(|i| (sign * (i * 1000 / rate) as f32 / 1e6).to_le_bytes()).collect();
        let mut bytes = b"RIFF\0\0\0\0WAVEfmt \x10\0\0\0\x03\0\x01\0".to_vec();
        bytes.extend((rate as u32).to_le_bytes());
        bytes.extend((rate as u32 * 4).to_le_bytes());
        // A chunk nobody asked for, of an odd length.
        bytes.extend(b"\x04\0\x20\0LIST\x03\0\0\0abc\0data");
        bytes.extend((samples.len() as u32).to_le_bytes());
        bytes.extend(samples);
        fs::write(path, bytes).unwrap();
    }

    /// The other side arrives 150 ms before the microphone.
    pub fn sound(hex_dir: &Path, meeting: &str, ms: i64) -> PathBuf {
        let dir = hex_dir.join(meeting);
        fs::create_dir_all(&dir).unwrap();
        let manifest = r#"{"system":{"first_arrival_us":150000},"microphone":{"first_arrival_us":300400}}"#;
        fs::write(dir.join("manifest.json"), manifest).unwrap();
        wav(&dir.join("microphone.wav"), ms, 16_000, 1.0);
        wav(&dir.join("system.wav"), ms, 16_000, -1.0);
        dir
    }

    fn removed(start_ms: i64, end_ms: i64) -> Removed {
        Removed { source: "system".into(), start_ms, end_ms }
    }

    #[test]
    fn a_clip_never_reaches_into_a_removed_passage() {
        let of = |line, removed: &[Removed]| clip(line, removed, 60_000).map(|c| (c.from_ms, c.to_ms, c.until_ms));
        assert_eq!(of((10_000, 12_000), &[]), Some((8_000, 14_000, 60_000)));
        assert_eq!(of((1_000, 59_000), &[]), Some((0, 60_000, 60_000)));
        // Right before and after, however close.
        let around = [removed(12_100, 20_000), removed(5_000, 9_900)];
        assert_eq!(of((10_000, 12_000), &around), Some((10_400, 11_600, 11_600)));
        assert_eq!(of((10_000, 12_000), &[removed(13_000, 13_100)]), Some((8_000, 12_500, 12_500)));
        // Somebody else at the same time: only what is left of the line.
        assert_eq!(of((10_000, 20_000), &[removed(9_000, 15_000)]), Some((15_500, 22_000, 60_000)));
        assert_eq!(of((10_000, 20_000), &[removed(9_000, 12_000), removed(12_100, 15_000)]).unwrap().0, 15_500);
        assert_eq!(of((10_000, 20_000), &[removed(14_000, 15_000)]), Some((8_000, 13_500, 13_500)));
        assert_eq!(of((10_000, 12_000), &[removed(9_000, 13_000)]), None);
        assert_eq!(of((61_000, 62_000), &[]), None, "longer than the sound");
    }

    #[test]
    fn both_sides_sound_at_the_time_of_the_transcript() {
        let dir = sound(&temp_dir("listen-mix"), "m", 5_000);
        let s = Sound::open(&dir).unwrap();
        assert_eq!(s.length_ms(), 5_150);
        let play = |s: &Sound, ms: i64| {
            let mut out = [0.0; 2];
            assert_eq!(s.render(0, ms * PER_MS, 9_000 * PER_MS, &mut out), 2);
            (out[0] * 1e6).round()
        };
        // At 2 s: 2000 ms into the system, 1850 into the microphone.
        assert_eq!(play(&s, 2_000), 1_850.0 - 2_000.0);
        assert_eq!(play(&s, 100), -100.0, "the microphone has not begun");
        assert_eq!(play(&s, 5_100), 4_950.0, "the system is over");
        assert_eq!(play(&s, 9_000 - 1), 0.0, "both are");
        fs::remove_file(dir.join("microphone.wav")).unwrap();
        // Ends to the sample and without a click.
        let mut out = [9.0; 400];
        out.fill(0.0);
        let s = Sound::open(&dir).unwrap();
        assert_eq!(s.render(0, 32_000, 32_300, &mut out), 300);
        assert!(out[299].abs() < out[100].abs() / 50.0 && out[300..].iter().all(|s| *s == 0.0));
        assert_eq!(s.render(0, 32_300, 32_300, &mut out), 0);
    }

    #[test]
    fn without_usable_sound_there_is_none() {
        let hex = temp_dir("listen-none");
        assert!(!available(&hex, "m"));
        let dir = sound(&hex, "m", 100);
        assert!(available(&hex, "m"));
        // As with a meeting on the phone: an empty track.
        wav(&dir.join("system.wav"), 0, 16_000, 1.0);
        assert!(available(&hex, "m"));
        // Hex always writes 16 kHz.
        wav(&dir.join("microphone.wav"), 100, 48_000, 1.0);
        assert!(!available(&hex, "m"));
        for bytes in [&b""[..], b"RIFF", b"RIFF\0\0\0\0WAVEdata", b"something else that is no sound at all"] {
            fs::write(dir.join("microphone.wav"), bytes).unwrap();
            assert!(!available(&hex, "m"), "{bytes:?}");
        }
    }

    #[test]
    fn plays_goes_on_and_stops() {
        let (mut rt, dir, _say) = opened("listen", "Text");
        assert!(!rt.state.can_listen());
        let files = sound(&dir.join("hex"), "m1", 2_600);
        let all = |dir: &Path| {
            let mut files: Vec<_> = fs::read_dir(dir).unwrap().map(|f| f.unwrap().path()).collect();
            files.sort();
            files
                .into_iter()
                .map(|f| (fs::read(&f).unwrap(), fs::metadata(&f).unwrap().modified().unwrap()))
                .collect::<Vec<_>>()
        };
        let before = all(&files);
        rt.update(|s, tx| s.load_transcript(tx));
        wait(&mut rt, |s| s.can_listen());
        rt.state.transcript_open = true;
        rt.frame(1.0 / 60.0);
        click(&mut rt, "listen-0");
        rt.frame(1.0 / 60.0);
        // The same button stops it.
        click(&mut rt, "listen-0");
        assert!(rt.state.listening.is_none());
        rt.frame(1.0 / 60.0);
        click(&mut rt, "listen-0");
        wait(&mut rt, |s| s.listening.as_ref().unwrap().at_ms().is_some_and(|at| at > 100));
        wait(&mut rt, |s| !s.listening.as_ref().unwrap().playing());
        let l = rt.state.listening.as_ref().unwrap();
        assert!(l.has_more() && l.seq == 0 && l.at_ms().unwrap() > 1_800, "{:?}", l.at_ms());
        rt.frame(1.0 / 60.0);
        click(&mut rt, "listen-on");
        assert!(rt.state.listening.as_ref().unwrap().playing());
        wait(&mut rt, |s| !s.listening.as_ref().unwrap().playing());
        assert!(!rt.state.listening.as_ref().unwrap().has_more());
        assert!(all(&files) == before, "only read");

        // A recording begins, then nothing can be played until it is over.
        rt.update(|s, tx| s.listen(0, tx));
        let hex = |status| {
            Event::Changed(Recording { id: "x".into(), title: None, started_at_ms: crate::record::now(), status })
        };
        rt.update(|s, tx| s.recorded(hex(Status::Recording), tx));
        assert!(rt.state.listening.is_none() && !rt.state.can_listen());
        rt.update(|s, tx| s.listen(0, tx));
        assert!(rt.state.listening.is_none());
        rt.update(|s, tx| s.recorded(hex(Status::Transcribing), tx));
        rt.update(|s, tx| s.listen(0, tx));
        assert!(rt.state.listening.is_some());
        // Neither the transcript nor a reference is there to stop it.
        rt.state.transcript_open = false;
        rt.update(|s, tx| _ = s.listen_tick(tx));
        assert!(rt.state.listening.is_none());
        rt.state.transcript_open = true;
        rt.update(|s, tx| s.listen(0, tx));
        // The page closes.
        rt.update(|s, tx| s.back(tx));
        assert!(rt.state.listening.is_none());
        // Hex has deleted the sound since the page was opened.
        rt.update(|s, tx| s.open("m1".into(), None, tx));
        wait(&mut rt, |s| s.can_listen());
        fs::remove_dir_all(&files).unwrap();
        rt.update(|s, tx| s.listen(0, tx));
        wait(&mut rt, |s| s.listening.is_none());
    }
}
