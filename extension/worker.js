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
  host.onMessage.addListener(({ tab, on }) => tell(tab, on));
  host.onDisconnect.addListener(() => {
    void chrome.runtime.lastError;
    host = null;
    // Without the switch in Meety there is nobody to talk to. The pages ask again later, see content.js.
    for (const { port, timer } of pages.values()) {
      clearInterval(timer);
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
