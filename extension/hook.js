// In the page itself: the only place where its calls can be seen. Answers one question of content.js, which voices are
// to be heard right now, and does nothing by itself. Meet sends everyone over a few shared lines; the contributing
// source (CSRC) of a packet says whose voice it is, as a number that stays the same through the call. Reads that
// number and the loudness, never the sound.
(() => {
  const Native = window.RTCPeerConnection;
  if (!Native) return;
  const LOUD = 0.01; // of 1; background noise is below
  const calls = new Set();
  const last = new Map();
  let wanted = true;
  // Meety's switch is off: puts things back as they were. Until the page is loaded again, there is nothing to hear.
  document.addEventListener("meety-stop", () => {
    wanted = false;
    calls.clear();
    if (window.RTCPeerConnection === Wrapped) window.RTCPeerConnection = Native;
  });
  const Wrapped = (window.RTCPeerConnection = new Proxy(Native, {
    construct(target, args, self) {
      const call = Reflect.construct(target, args, self);
      if (wanted) calls.add(call);
      return call;
    },
  }));
  document.addEventListener("meety-ask", () => {
    const now = new Map();
    let lines = 0;
    let sounding = 0;
    for (const call of calls) {
      if (call.connectionState === "closed") {
        calls.delete(call);
        continue;
      }
      for (const line of call.getReceivers()) {
        if (line.track?.kind !== "audio") continue;
        lines++;
        if (line.getSynchronizationSources().some((s) => s.audioLevel > LOUD)) sounding++;
        // The same voice can be on two lines for a while; the newest packet counts.
        for (const s of line.getContributingSources()) {
          if (s.timestamp > (now.get(s.source)?.at ?? 0)) now.set(s.source, { at: s.timestamp, level: s.audioLevel ?? 0 });
        }
      }
    }
    const heard = [];
    for (const [voice, { at, level }] of now) {
      // A source is listed for ten seconds after its last packet.
      if (at > (last.get(voice) ?? 0) && level > LOUD) heard.push(voice);
      last.set(voice, at);
    }
    document.dispatchEvent(new CustomEvent("meety-answer", { detail: JSON.stringify({ heard, lines, sounding, stopped: !wanted }) }));
  });
})();
