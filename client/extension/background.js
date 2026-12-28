// Hermod Tab Share: the toolbar button shares the current tab with Hermod through hermod-client on this
// machine (src/browser.rs). Only shared tabs get chrome.debugger attached, and only those can be driven, plus
// tabs that Hermod opens itself or by a click.

const BRIDGE_URL = "ws://127.0.0.1:18793/";
const KEEPALIVE_MS = 20000;
const RECONNECT_MS = 3000;
// A tab that opens this soon after Hermod's input was opened by it, not by the user.
const OPENED_BY_INPUT_MS = 3000;
// All that hermod-client listens for.
const EVENTS = new Set(["Page.javascriptDialogOpening", "Page.frameStartedLoading", "Page.frameStoppedLoading"]);

const shared = new Set();
const lastInput = new Map();
let ws = null;
const ready = restore();

async function restore() {
  const { sharedTabs = [] } = await chrome.storage.session.get("sharedTabs");
  for (const tabId of sharedTabs) {
    try {
      await attach(tabId);
    } catch (e) {
      // Tab closed or no longer debuggable while the worker slept.
    }
  }
  await persist();
}

async function persist() {
  await chrome.storage.session.set({ sharedTabs: [...shared] });
}

async function attach(tabId) {
  try {
    await chrome.debugger.attach({ tabId }, "1.3");
  } catch (e) {
    // The worker restarted while our session stayed attached.
    if (!String(e.message || e).includes("already attached")) throw e;
  }
  shared.add(tabId);
  await chrome.action.setBadgeText({ tabId, text: "ON" });
}

async function forget(tabId) {
  if (!shared.delete(tabId)) return;
  await persist();
  chrome.action.setBadgeText({ tabId, text: "" }).catch(() => {});
  await sendTabs();
}

async function tabInfo(tabId) {
  const tab = await chrome.tabs.get(tabId);
  return { tabId, url: tab.url || "", title: tab.title || "" };
}

function send(message) {
  if (ws && ws.readyState === WebSocket.OPEN) ws.send(JSON.stringify(message));
}

async function sendTabs() {
  const tabs = [];
  for (const tabId of shared) {
    try {
      tabs.push(await tabInfo(tabId));
    } catch (e) {
      shared.delete(tabId);
    }
  }
  send({ type: "tabs", tabs });
}

function requireShared(tabId) {
  if (!shared.has(tabId)) throw new Error(`Tab ${tabId} is not shared with Hermod`);
}

const operations = {
  async cdp({ tabId, method, params }) {
    requireShared(tabId);
    if (method.startsWith("Input.")) lastInput.set(tabId, Date.now());
    return await chrome.debugger.sendCommand({ tabId }, method, params || {});
  },
  async open({ url }) {
    const tab = await chrome.tabs.create({ url: url || "about:blank", active: false });
    try {
      await attach(tab.id);
    } catch (e) {
      await chrome.tabs.remove(tab.id).catch(() => {});
      throw e;
    }
    await persist();
    await sendTabs();
    return await tabInfo(tab.id);
  },
  async close({ tabId }) {
    requireShared(tabId);
    await chrome.tabs.remove(tabId);
    return {};
  },
};

async function handleRequest({ id, op, ...params }) {
  try {
    const run = operations[op];
    if (!run) throw new Error(`Unknown operation: ${op}`);
    send({ type: "result", id, result: (await run(params)) ?? {} });
  } catch (e) {
    send({ type: "result", id, error: String(e.message || e) });
  }
}

function updateTitle() {
  const connected = ws && ws.readyState === WebSocket.OPEN;
  chrome.action.setTitle({
    title: connected ? "Hermod: share this tab" : "Hermod: hermod-client is not reachable",
  });
}

function connect() {
  if (ws && ws.readyState <= WebSocket.OPEN) return;
  const socket = new WebSocket(BRIDGE_URL);
  ws = socket;
  socket.onopen = async () => {
    await ready;
    updateTitle();
    await sendTabs();
  };
  socket.onmessage = (event) => {
    const message = JSON.parse(event.data);
    if (message.type === "request") handleRequest(message);
  };
  socket.onclose = () => {
    if (ws !== socket) return;
    ws = null;
    updateTitle();
    setTimeout(connect, RECONNECT_MS);
  };
}

async function toggle(tabId) {
  await ready;
  if (shared.has(tabId)) {
    await chrome.debugger.detach({ tabId }).catch(() => {});
    await forget(tabId);
    return false;
  }
  await attach(tabId);
  await persist();
  await sendTabs();
  return true;
}

chrome.action.onClicked.addListener((tab) => {
  toggle(tab.id).catch((e) => console.warn("Hermod share failed:", e));
});

chrome.debugger.onEvent.addListener((source, method, params) => {
  // Child sessions (OOPIF auto-attach) are not relayed.
  if (source.sessionId || !shared.has(source.tabId) || !EVENTS.has(method)) return;
  send({ type: "event", tabId: source.tabId, method, params });
});

chrome.debugger.onDetach.addListener((source) => {
  // The user dismissed the debugging infobar, or the tab closed.
  forget(source.tabId);
});

chrome.tabs.onUpdated.addListener((tabId, changeInfo) => {
  if (!shared.has(tabId)) return;
  if (changeInfo.status === "complete") chrome.action.setBadgeText({ tabId, text: "ON" }).catch(() => {});
  if (changeInfo.url || changeInfo.title) sendTabs();
});

// Not tabs.onCreated: its openerTabId is the tab in front, whichever tab was clicked.
chrome.webNavigation.onCreatedNavigationTarget.addListener(async ({ sourceTabId, tabId }) => {
  if (Date.now() - (lastInput.get(sourceTabId) ?? 0) > OPENED_BY_INPUT_MS || !shared.has(sourceTabId)) return;
  try {
    await attach(tabId);
  } catch (e) {
    return; // A page that cannot be debugged.
  }
  await persist();
  await sendTabs();
});

chrome.tabs.onRemoved.addListener((tabId) => {
  lastInput.delete(tabId);
  forget(tabId);
});

// The MV3 worker sleeps when idle: WebSocket traffic keeps it alive, the alarm wakes it to reconnect.
setInterval(() => send({ type: "ping" }), KEEPALIVE_MS);
chrome.alarms.create("reconnect", { periodInMinutes: 0.5 });
chrome.alarms.onAlarm.addListener(connect);
connect();
