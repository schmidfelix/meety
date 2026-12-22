// Tries the extension and the receiver in a real browser: without a window, with an empty profile of its own, without
// the internet and without touching this Mac's browsers, Hex or Meety. Takes about three minutes.
//   cargo build && cd test/meet && npm ci --ignore-scripts && node run.mjs
import { execFileSync, spawn } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { DatabaseSync } from "node:sqlite";
import { people, serve } from "./call.mjs";

const BROWSER = process.env.BROWSER ?? "/Applications/Helium.app/Contents/MacOS/Helium";
const MEETY = process.env.MEETY ?? path.join(import.meta.dirname, "../../target/debug/meety");
const [PORT, DEBUG] = [8443, 9333];
const sleep = (s) => new Promise((r) => setTimeout(r, s * 1000));
let failed = false;
const check = (what, ok, more = "") => {
  failed ||= !ok;
  console.log(`${ok ? "ok    " : "FAILED"} ${what} ${more}`);
};

const dir = fs.mkdtempSync(path.join(os.tmpdir(), "meety-meet-"));
const [data, hex, browsers] = ["data", "hex", "browsers"].map((d) => path.join(dir, d));
// Where Meety looks for Helium, so that it is Meety that writes the file for the receiver.
const profile = path.join(browsers, "net.imput.helium");
for (const d of [hex, profile]) fs.mkdirSync(d, { recursive: true });
const env = { ...process.env, MEETY_DATA_DIR: data, MEETY_HEX_DIR: hex, MEETY_BROWSERS_DIR: browsers };
const snap = () => execFileSync(MEETY, ["--snap", path.join(dir, "app.png")], { env, stdio: "ignore" });

snap(); // creates the database
const db = new DatabaseSync(path.join(data, "meety.db"));
db.exec("PRAGMA busy_timeout = 5000");
const count = (table) => db.prepare(`SELECT count(*) AS n FROM ${table}`).get().n;
const status = () => JSON.parse(db.prepare("SELECT value FROM settings WHERE key = 'names_from_meet_status'").get()?.value ?? "null");
const manifest = path.join(profile, "NativeMessagingHosts/de.felix_schmid.meety.json");
check("nothing is installed while the switch is off", !fs.existsSync(manifest));
db.exec("INSERT INTO settings VALUES ('names_from_meet', 'on')");
snap(); // brings the files in line
check("the receiver and the extension are there", fs.existsSync(manifest) && fs.existsSync(path.join(data, "extension/hook.js")));

const [key, cert] = ["key", "cert"].map((f) => path.join(dir, f));
execFileSync("/usr/bin/openssl", ["req", "-x509", "-newkey", "rsa:2048", "-nodes", "-keyout", key, "-out", cert, "-days", "2", "-subj", "/CN=meet.google.com"], { stdio: "ignore" });
let seed = 5;
const random = () => (seed = (seed * 48271) % 2147483647) / 2147483647;
const truth = [];
const server = serve({ key: fs.readFileSync(key), cert: fs.readFileSync(cert), port: PORT, truth, random });

const browser = spawn(BROWSER, [
  "--headless=new", `--user-data-dir=${profile}`, "--use-mock-keychain", "--password-store=basic", "--no-first-run",
  "--mute-audio", "--autoplay-policy=no-user-gesture-required", "--ignore-certificate-errors",
  "--disable-component-update", "--disable-background-networking",
  `--host-resolver-rules=MAP meet.google.com:443 127.0.0.1:${PORT}, MAP * ~NOTFOUND`,
  `--remote-debugging-port=${DEBUG}`, `--load-extension=${path.join(data, "extension")}`,
  "https://meet.google.com/abc-defg-hij",
], { env, stdio: "ignore" });

const tabs = async () => (await fetch(`http://127.0.0.1:${DEBUG}/json/list`)).json();
async function ask(method, params) {
  const tab = (await tabs()).find((t) => t.url.startsWith("https://meet.google.com"));
  const ws = new WebSocket(tab.webSocketDebuggerUrl);
  await new Promise((r) => ws.addEventListener("open", r));
  ws.send(JSON.stringify({ id: 1, method, params }));
  const { result } = JSON.parse((await new Promise((r) => ws.addEventListener("message", r))).data);
  ws.close();
  return result;
}
const evaluate = async (expression) => (await ask("Runtime.evaluate", { expression })).result.value;
const visible = () => evaluate("!!document.querySelector('[data-meety]')");

const recording = path.join(hex, "r1");
const say = (status, started) => fs.writeFileSync(path.join(recording, "manifest.json"), JSON.stringify({ status, created_at_ms: started }));
let writing;
try {
  await sleep(15);
  check("reports itself without a recording", status()?.recording === false && status().counts.lines === 3, JSON.stringify(status()));
  check("takes nothing without a recording", count("heard") === 0 && count("heard_names") === 0);
  check("the call shows no notice", !(await visible()));

  fs.mkdirSync(recording);
  const from = Date.now();
  say("recording", from);
  writing = setInterval(() => fs.writeFileSync(path.join(recording, "system.wav"), ""), 1000);
  await sleep(10);
  check("the call shows that Meety listens", await visible());
  const shot = await ask("Page.captureScreenshot", { format: "png" });
  fs.writeFileSync(path.join(dir, "call.png"), Buffer.from(shot.data, "base64"));
  await sleep(50);
  const front = status().counts.beat;
  await fetch(`http://127.0.0.1:${DEBUG}/json/new?about:blank`, { method: "PUT" });
  await sleep(2);
  const hidden = await evaluate("document.visibilityState");
  await sleep(60);
  const last = status();
  // Timers of the page itself would come once a second by now.
  check(`keeps its pace in the background (${hidden})`, last.counts.beat > 0 && last.counts.beat < 500, `${last.counts.beat} ms, ${front} ms in front`);
  const to = Date.now() - 3000;

  say("complete", from);
  await sleep(10);
  check("the notice goes with the recording", !(await visible()) && status().recording === false);

  const names = db.prepare("SELECT voice, name, sure FROM heard_names").all();
  const right = names.filter((n) => people.some((p) => p.voice === n.voice && p.name === n.name));
  check("finds every name, none wrong", right.length === people.length && names.length === people.length, JSON.stringify(names.map((n) => [n.name, n.sure])));
  const slots = (list) => new Set(list.flatMap(([v, s, e]) => Array.from({ length: Math.max(0, Math.round((Math.min(e, to) - Math.max(s, from + 3000)) / 50)) }, (_, i) => `${v} ${Math.round(Math.max(s, from + 3000) / 50) + i}`)));
  const [real, got] = [slots(truth), slots(db.prepare("SELECT voice, start_ms, end_ms FROM heard").all().map((h) => [h.voice, h.start_ms, h.end_ms]))];
  const both = [...got].filter((s) => real.has(s)).length;
  check("knows who spoke when", both / real.size > 0.9 && both / got.size > 0.8, `${Math.round((100 * both) / real.size)} % found, ${Math.round((100 * both) / got.size)} % of it right`);
  check("the status names nobody", !people.some((p) => JSON.stringify(status()).includes(p.name.split(" ")[0])));

  db.exec("DELETE FROM settings WHERE key LIKE 'names_from_meet%'");
  await sleep(8);
  check("the switch ends it at once", status() === null);
  const hooked = () => evaluate("!RTCPeerConnection.toString().includes('RTCPeerConnection')");
  const before = await hooked();
  await ask("Page.reload");
  await sleep(12);
  check("keeps out of a call that begins with the switch off", before && !(await hooked()) && !(await visible()) && status() === null);
} finally {
  clearInterval(writing);
  browser.kill();
  server.closeAllConnections();
  server.close();
}
console.log(dir);
process.exit(failed ? 1 : 0);
