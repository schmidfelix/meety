// Between the pages and Meety: starts Meety's receiver, passes messages on and sets the pace for the pages.
const HOST = "de.felix_schmid.meety";
const pages = new Map(); // tab -> { port, timer, on }
let host = null;

function tell(tab, on) {
  const page = pages.get(tab);
  if (!page || page.on === on) return;
  page.on = on;
  clearInterval(page.timer);
  page.timer = on ? setInterval(() => page.port.postMessage({}), 100) : null;
  page.port.postMessage({ on });
}

function connect() {
  host = chrome.runtime.connectNative(HOST);
  let off = false;
  host.onMessage.addListener((m) => {
    if (m.off) off = true;
    else tell(m.tab, m.on);
  });
  host.onDisconnect.addListener(() => {
    // Meety takes the file for the browser away with its switch. Anything else can pass, such as a busy database.
    off ||= /not found/i.test(chrome.runtime.lastError?.message ?? "");
    host = null;
    // The pages ask again later, see content.js.
    for (const { port, timer } of pages.values()) {
      clearInterval(timer);
      if (off) port.postMessage({ off });
      port.disconnect();
    }
    pages.clear();
  });
  return host;
}

chrome.runtime.onConnect.addListener((port) => {
  const { origin, tab } = port.sender;
  if (origin !== "https://meet.google.com" || !tab) return port.disconnect();
  clearInterval(pages.get(tab.id)?.timer);
  pages.set(tab.id, { port, timer: null });
  port.onMessage.addListener((message) => (host ?? connect())?.postMessage({ ...message, tab: tab.id }));
  port.onDisconnect.addListener(() => {
    if (pages.get(tab.id)?.port !== port) return;
    clearInterval(pages.get(tab.id).timer);
    pages.delete(tab.id);
    if (!pages.size) host?.disconnect();
    if (!pages.size) host = null;
  });
});
