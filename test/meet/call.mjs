// A stand-in for Google Meet at https://meet.google.com, on this Mac: a real WebRTC connection with three shared audio
// lines, where the contributing source (CSRC) of a packet says who speaks. As in Meet, tiles light up too late, the
// user's own tile now and then loses its mark, and the page forbids scripts and workers of others. Carries no sound:
// the loudness is in the header of every packet.
import https from "node:https";
import { MediaStreamTrack, RTCPeerConnection, RtpHeader, RtpPacket, useAudioLevelIndication } from "werift";

const NONCE = "bWVldHk";
const CSP = [
  "require-trusted-types-for 'script'",
  `script-src 'nonce-${NONCE}' 'strict-dynamic' https: http:;object-src 'none';base-uri 'self';worker-src 'none'`,
];
const SILENCE = Buffer.from([0xf8, 0xff, 0xfe]);
const LIT = "Zz9" + Math.random().toString(36).slice(2, 6); // Meet's class names change as well

export const people = ["Alma Test", "Bruno Test", "Clara Test", "Dino Test"].map((name, i) => ({ name, voice: 1000 + 37 * i }));

const tile = (id, name, own) =>
  `<div class="t" data-participant-id="spaces/x/devices/${id}">${own ? '<i data-self-name="Me"></i>' : ""}<div class="r"></div><span class="notranslate">${name}</span></div>`;
const page = `<!doctype html><title>Meet</title><body>${people.map((p) => tile(p.voice, p.name)).join("")}${tile(1, "Me", true)}
<script nonce="${NONCE}" type="module">
const pc = new RTCPeerConnection();
for (let i = 0; i < 3; i++) pc.addTransceiver("audio", { direction: "recvonly" });
pc.ontrack = (e) => { const a = new Audio(); a.srcObject = new MediaStream([e.track]); a.play(); };
new EventSource("/tiles").onmessage = (e) => {
  const [id, lit, own] = JSON.parse(e.data);
  const tile = document.querySelector('[data-participant-id$="/' + id + '"]');
  tile.querySelector(".r").classList.toggle("${LIT}", lit);
  if (own === false) tile.querySelector("i")?.removeAttribute("data-self-name");
};
await pc.setLocalDescription(await pc.createOffer());
await new Promise((r) => (pc.iceGatheringState === "complete" ? r() : setTimeout(r, 1000)));
pc.setRemoteDescription(await (await fetch("/offer", { method: "POST", body: JSON.stringify(pc.localDescription) })).json());
</script>`;

/** Starts the call; `truth` fills with [voice, start, end] in Unix time while it goes on. */
export function serve({ key, cert, port, truth, random }) {
  let tiles = null;
  const show = (...what) => setTimeout(() => tiles?.write(`data: ${JSON.stringify(what)}\n\n`), 200 + random() * 300);

  const speak = (lines, ext) => {
    let turns = []; // [person, until]
    let sequence = 0;
    let next = Date.now();
    const start = next;
    setInterval(() => {
      for (; next <= Date.now(); next += 20) {
        const now = next;
        for (const turn of turns.filter((t) => t[1] <= now)) show(turn[0].voice, false);
        turns = turns.filter((t) => t[1] > now);
        // Mostly one after the other, sometimes across each other, sometimes nobody.
        if (random() < (turns.length === 0 ? 0.04 : turns.length === 1 ? 0.002 : 0)) {
          const who = people.filter((p) => !turns.some((t) => t[0] === p))[Math.floor(random() * (people.length - turns.length))];
          const until = now + 600 + random() ** 2 * 6000;
          turns.push([who, until]);
          truth.push([who.voice, now, until]);
          show(who.voice, true);
          show(1, false, now - start < 20_000);
        } else if (turns.length === 0 && random() < 0.05) {
          show(1, true, now - start < 20_000); // the user answers
        }
        turns.forEach(([who], i) => {
          // Whichever line is free: they are shared.
          const line = lines[(i + Math.floor(now / 10_000)) % 3];
          const header = new RtpHeader({
            version: 2, extension: true, extensionProfile: 0xbede, payloadType: 111, ssrc: 1, marker: false,
            sequenceNumber: sequence++ & 0xffff, timestamp: ((now - start) * 48) >>> 0, csrc: [who.voice], csrcLength: 1,
            extensions: [{ id: ext, payload: Buffer.from([0x80 | 25]) }],
          });
          line.writeRtp(new RtpPacket(header, SILENCE));
        });
      }
    }, 10);
  };

  const answer = async (offer) => {
    const pc = new RTCPeerConnection({
      headerExtensions: { audio: [useAudioLevelIndication()] },
      iceServers: [],
      iceAdditionalHostAddresses: ["127.0.0.1"],
    });
    const lines = [0, 1, 2].map(() => new MediaStreamTrack({ kind: "audio" }));
    await pc.setRemoteDescription(offer);
    pc.getTransceivers().forEach((t, i) => {
      t.setDirection("sendonly");
      t.sender.replaceTrack(lines[i]);
    });
    await pc.setLocalDescription(await pc.createAnswer());
    const ext = +/a=extmap:(\d+)\S* urn:ietf:params:rtp-hdrext:ssrc-audio-level/.exec(pc.localDescription.sdp)[1];
    pc.connectionStateChange.subscribe((state) => state === "connected" && speak(lines, ext));
    return pc.localDescription;
  };

  return https
    .createServer({ key, cert }, async (req, res) => {
      if (req.url === "/tiles") {
        res.writeHead(200, { "content-type": "text/event-stream" }).flushHeaders();
        tiles = res;
      } else if (req.url === "/offer") {
        const body = await new Response(req).text();
        res.end(JSON.stringify(await answer(JSON.parse(body))));
      } else {
        res.writeHead(200, { "content-type": "text/html", "content-security-policy": CSP }).end(page);
      }
    })
    .listen(port, "127.0.0.1");
}
