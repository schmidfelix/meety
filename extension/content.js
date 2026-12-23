// Finds out which name belongs to a voice: that of the tile whose look changes in step with it. No class name of
// Meet's is written down here, as those change; any class that comes and goes together with a voice will do. What is
// not clear stays without a name. Works only while Meety says that a recording is running.
const BEAT = 100; // ms between two looks at the voices, the pace set by worker.js
const PAUSE = 400; // shorter pauses do not end a turn
const LAGS = [0, 2, 4, 6]; // beats by which Meet may light up a tile too late
const ENOUGH = 40; // beats of talking before anything is concluded
const SURE = 0.6; // correlation a name needs, and by how much it must beat the next one
const AHEAD = 0.2;
const REPORT = 2000;

let port = null;
let answered = false; // Meety has answered since the page was loaded, so its switch was on
let later = 0; // not to ask before
let on = false;
let heard = []; // voices at the last look
let lines = 0;
let stopped = false; // hook.js has let go of the page, so there is nothing to hear until it is loaded again
let sounding = 0;
let sent = 0;
let beat = 0;
let beats = [];
const turns = new Map(); // voice -> its open turn
let done = [];
const voices = new Set();
const names = new Map(); // voice -> [name, how sure]
let best = 0; // the best correlation among voices without a name

const own = new Set(); // tiles of the user; Meet drops the mark for moments
const usual = new Map(); // tile -> its classes at the first look
const marks = new Map(); // tile -> classes that have come or gone since
const counts = new Map(); // voice, tile, class -> per lag how often [both, only voice, only class, neither]
const past = []; // voices of the last beats

const inCall = () => /^\/[a-z]{3}-[a-z]{4}-[a-z]{3}$/.test(location.pathname);

document.addEventListener("meety-answer", (e) => {
  try {
    const answer = JSON.parse(e.detail);
    heard = answer.heard.filter((v) => Number.isInteger(v)).slice(0, 100);
    lines = Number(answer.lines) || 0;
    sounding = Number(answer.sounding) || 0;
    stopped = answer.stopped === true;
  } catch {
    heard = [];
  }
  notice();
});

function tiles() {
  const found = new Map();
  // Meet can move the call into a small window of its own.
  for (const doc of [document, window.documentPictureInPicture?.window?.document]) {
    for (const tile of doc?.querySelectorAll("[data-participant-id]") ?? []) {
      // The list of people at the side uses the same mark, with a role.
      if (tile.parentElement?.closest("[data-participant-id]") || tile.getAttribute("role") === "listitem") continue;
      const id = tile.dataset.participantId;
      if (tile.matches("[data-self-name]") || tile.querySelector("[data-self-name]")) own.add(id);
      found.set(id, tile);
    }
  }
  for (const id of own) found.delete(id);
  return found;
}

function learn() {
  past.unshift(new Set(heard));
  past.length = Math.min(past.length, LAGS.at(-1) + 1);
  if (past.length <= LAGS.at(-1)) return;
  for (const [id, tile] of tiles()) {
    const now = new Set(tile.classList);
    for (const part of tile.querySelectorAll("[class]")) for (const name of part.classList) now.add(name);
    const first = usual.get(id) ?? usual.set(id, now).get(id);
    const marked = marks.get(id) ?? marks.set(id, new Set()).get(id);
    if (marked.size < 40) for (const name of now.symmetricDifference(first)) marked.add(name);
    for (const mark of marked) {
      for (const voice of voices) {
        const key = `${voice} ${id} ${mark}`;
        const count = counts.get(key) ?? counts.set(key, new Uint32Array(4 * LAGS.length)).get(key);
        LAGS.forEach((lag, i) => count[4 * i + (past[lag].has(voice) ? 0 : 2) + (now.has(mark) ? 0 : 1)]++);
      }
    }
  }
}

function correlation([both, voice, mark, neither]) {
  if (both + voice < ENOUGH || mark + neither < ENOUGH) return 0;
  const size = Math.sqrt((both + voice) * (mark + neither) * (both + mark) * (voice + neither));
  return size ? (both * neither - voice * mark) / size : 0;
}

function conclude() {
  const scores = new Map(); // voice -> tile -> best
  for (const [key, count] of counts) {
    const [voice, id] = key.split(" ");
    const score = Math.max(...LAGS.map((_, i) => correlation(count.subarray(4 * i, 4 * i + 4))));
    const of = scores.get(+voice) ?? scores.set(+voice, new Map()).get(+voice);
    of.set(id, Math.max(of.get(id) ?? 0, score));
  }
  best = 0;
  const shown = tiles();
  for (const [voice, of] of scores) {
    // Also one that turned out to be the user's in the meantime.
    const [first, second] = [...of].filter(([id]) => !own.has(id)).sort((a, b) => b[1] - a[1]);
    if (!first) continue;
    const name = shown.get(first[0])?.querySelector("span.notranslate")?.textContent?.trim();
    if (name && first[1] >= SURE && first[1] - (second?.[1] ?? 0) >= AHEAD) {
      names.set(voice, [name.slice(0, 80), Math.round(first[1] * 100) / 100]);
    } else if (!names.has(voice)) {
      best = Math.max(best, first[1]);
    }
  }
}

function look() {
  document.dispatchEvent(new CustomEvent("meety-ask"));
  const now = Date.now();
  for (const voice of heard) {
    voices.add(voice);
    const turn = turns.get(voice);
    if (turn) turn[2] = now;
    else turns.set(voice, [voice, now, now]);
  }
  for (const [voice, turn] of turns) {
    if (now - turn[2] < PAUSE) continue;
    done.push([voice, turn[1], turn[2] + BEAT]);
    turns.delete(voice);
  }
}

function report() {
  const now = Date.now();
  if (now - sent < (on ? REPORT : 5000)) return;
  sent = now;
  if (on) conclude();
  beats.sort((a, b) => a - b);
  const status = {
    lines,
    sounding,
    voices: voices.size,
    named: names.size,
    tiles: tiles().size,
    marks: [...marks.values()].filter((m) => m.size).length,
    beat: beats[beats.length >> 1] ?? 0,
    best: Math.round(best * 100) / 100,
  };
  beats = [];
  const message = { v: 1, version: chrome.runtime.getManifest().version, status, heard: [], names: [] };
  // Nothing about people leaves the page unless Meety asked for it.
  if (on) {
    message.heard = done.splice(0, 200);
    message.names = [...names].slice(0, 100).map(([voice, [name, sure]]) => [voice, name, sure]);
  }
  try {
    if (!port) connect();
    port.postMessage(message);
  } catch {
    port = null; // the extension was updated under this page
  }
}

function connect() {
  port = chrome.runtime.connect();
  port.onDisconnect.addListener(() => {
    port = null;
    set(false);
    later = Math.max(later, Date.now() + 15_000);
  });
  port.onMessage.addListener((m) => {
    if (m.off) {
      if (answered) return;
      // While the switch in Meety is off, the extension keeps out of the way as far as it can.
      document.dispatchEvent(new CustomEvent("meety-stop"));
      return void (later = Date.now() + 300_000);
    }
    if (typeof m.on === "boolean") {
      answered = true;
      return set(m.on);
    }
    // One beat. A tab in the background gets one timer a second, but messages arrive in time.
    const now = Date.now();
    if (beat) beats.push(now - beat);
    beat = now;
    look();
    learn();
    report();
  });
}

function set(now) {
  if (on === now) return;
  on = now;
  beat = 0;
  if (!on) {
    turns.clear();
    done = [];
  }
  notice();
}

// Shown in the call while Meety listens to who speaks, or would if it could. Only the user sees it. A click hides it
// for this call.
let pill = null;
let hidden = false;
function notice() {
  const what = !on || hidden ? null : stopped ? "reload" : lines ? "on" : null;
  if (what === (pill?.dataset.meety ?? null)) return;
  pill?.remove();
  pill = null;
  if (!what) return;
  pill = document.createElement("div");
  pill.dataset.meety = what;
  const button = document.createElement("button");
  button.textContent = stopped ? "Reload this page so that Meety notes who speaks" : "Meety notes who speaks";
  button.title = stopped
    ? "Names from Google Meet were off when this call began. Reloading leaves the call for a moment. Click to hide this."
    : "Names and times go to Meety on this Mac, no sound and no text. Click to hide this.";
  button.style.cssText =
    "all:initial;position:fixed;top:8px;left:8px;z-index:2147483647;padding:4px 10px;border-radius:12px;" +
    "font:12px system-ui;color:#fff;background:rgba(0,0,0,.6);cursor:pointer";
  button.addEventListener("click", () => {
    hidden = true;
    notice();
  });
  pill.attachShadow({ mode: "closed" }).append(button);
  document.documentElement.append(pill);
}

// Slow and by itself: notices a call, says that the extension is there and asks whether a recording is running.
setInterval(() => {
  if (!inCall()) {
    if (port) port.disconnect();
    port = null;
    return set(false);
  }
  if ((on && Date.now() - beat < 3000) || Date.now() < later) return;
  document.dispatchEvent(new CustomEvent("meety-ask"));
  report();
}, 1000);
