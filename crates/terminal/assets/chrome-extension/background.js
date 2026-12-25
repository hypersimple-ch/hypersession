const NATIVE_HOST_NAME = "ch.hypersimple.hypersession";
const MAX_LIST_TABS = 25;
const MIN_RECONNECT_DELAY_MS = 500;
const MAX_RECONNECT_DELAY_MS = 10000;

let nativePort = null;
let reconnectTimer = null;
let reconnectDelayMs = MIN_RECONNECT_DELAY_MS;

function isWebUrl(url) {
  if (typeof url !== "string") {
    return false;
  }
  return url.startsWith("http://") || url.startsWith("https://");
}

function sendResponse(message) {
  if (!nativePort) {
    return;
  }
  try {
    nativePort.postMessage(message);
  } catch {
    // Port closed while responding; onDisconnect handles reconnection.
  }
}

function scheduleReconnect() {
  if (reconnectTimer !== null) {
    return;
  }
  const delay = reconnectDelayMs;
  reconnectDelayMs = Math.min(reconnectDelayMs * 2, MAX_RECONNECT_DELAY_MS);
  reconnectTimer = setTimeout(() => {
    reconnectTimer = null;
    connectNativeHost();
  }, delay);
}

function clearReconnectTimer() {
  if (reconnectTimer !== null) {
    clearTimeout(reconnectTimer);
    reconnectTimer = null;
  }
}

function connectNativeHost() {
  if (nativePort) {
    return;
  }
  clearReconnectTimer();
  try {
    const port = chrome.runtime.connectNative(NATIVE_HOST_NAME);
    nativePort = port;
    reconnectDelayMs = MIN_RECONNECT_DELAY_MS;

    port.onMessage.addListener((request) => {
      void handleRequest(request);
    });

    port.onDisconnect.addListener(() => {
      if (nativePort === port) {
        nativePort = null;
      }
      // Access lastError to suppress unchecked runtime.lastError warnings.
      void chrome.runtime.lastError;
      scheduleReconnect();
    });
  } catch {
    nativePort = null;
    scheduleReconnect();
  }
}

function ensureConnected() {
  if (!nativePort) {
    connectNativeHost();
  }
}

async function focusTabAndWindow(tabId, windowId) {
  const updatedTab = await chrome.tabs.update(tabId, { active: true });
  const targetWindowId =
    typeof windowId === "number" ? windowId : updatedTab?.windowId;
  if (typeof targetWindowId === "number") {
    try {
      await chrome.windows.update(targetWindowId, { focused: true });
    } catch {
      // Window focus may fail on restricted window states; tab is already active.
    }
  }
  return updatedTab;
}

async function handleOpen(request) {
  const url = typeof request.url === "string" ? request.url.trim() : "";
  if (!isWebUrl(url)) {
    throw new Error("Only http:// and https:// URLs are allowed");
  }

  const newTab = Boolean(request.newTab);
  const reload = Boolean(request.reload);

  if (!newTab) {
    const allTabs = await chrome.tabs.query({});
    const existing = allTabs.find((tab) => tab.url === url && typeof tab.id === "number");
    if (existing) {
      await focusTabAndWindow(existing.id, existing.windowId);
      if (reload) {
        await chrome.tabs.reload(existing.id);
      }
      return {
        tabId: existing.id,
        windowId: existing.windowId ?? null,
        reused: true,
        reloaded: reload,
      };
    }
  }

  const created = await chrome.tabs.create({ url, active: true });
  if (typeof created.windowId === "number") {
    try {
      await chrome.windows.update(created.windowId, { focused: true });
    } catch {
      // Ignore window focus failure if Chrome rejects it.
    }
  }
  return {
    tabId: created.id ?? null,
    windowId: created.windowId ?? null,
    reused: false,
    reloaded: false,
  };
}

async function handleList() {
  const [allTabs, focusedWindow] = await Promise.all([
    chrome.tabs.query({}),
    chrome.windows.getLastFocused().catch(() => null),
  ]);
  const focusedWindowId = focusedWindow?.id ?? null;

  const webTabs = allTabs
    .filter((tab) => typeof tab.id === "number" && isWebUrl(tab.url))
    .map((tab) => ({
      tabId: tab.id,
      windowId: tab.windowId ?? 0,
      title: typeof tab.title === "string" ? tab.title : "",
      url: tab.url,
      active: Boolean(tab.active),
      _inFocusedWindow: focusedWindowId !== null && tab.windowId === focusedWindowId,
    }));

  webTabs.sort((a, b) => {
    if (a.active !== b.active) {
      return a.active ? -1 : 1;
    }
    if (a._inFocusedWindow !== b._inFocusedWindow) {
      return a._inFocusedWindow ? -1 : 1;
    }
    return 0;
  });

  const totalCount = webTabs.length;
  const truncated = totalCount > MAX_LIST_TABS;
  const tabs = webTabs.slice(0, MAX_LIST_TABS).map((tab) => ({
    tabId: tab.tabId,
    windowId: tab.windowId,
    title: tab.title,
    url: tab.url,
    active: tab.active,
  }));

  return { tabs, totalCount, truncated };
}

async function handleFocus(request) {
  if (typeof request.tabId !== "number") {
    throw new Error("Missing or invalid tabId");
  }
  const updated = await focusTabAndWindow(request.tabId, undefined);
  return {
    tabId: updated?.id ?? request.tabId,
    windowId: updated?.windowId ?? null,
  };
}

async function handleClose(request) {
  if (typeof request.tabId !== "number") {
    throw new Error("Missing or invalid tabId");
  }
  await chrome.tabs.remove(request.tabId);
  return { tabId: request.tabId };
}

async function handleRequest(request) {
  const id = request && typeof request.id === "string" ? request.id : "";
  try {
    let result;
    switch (request?.action) {
      case "open":
        result = await handleOpen(request);
        break;
      case "list":
        result = await handleList();
        break;
      case "focus":
        result = await handleFocus(request);
        break;
      case "close":
        result = await handleClose(request);
        break;
      default:
        throw new Error(`Unsupported browser action: ${String(request?.action)}`);
    }
    sendResponse({ id, ok: true, result });
  } catch (error) {
    const message = error instanceof Error ? error.message : String(error);
    sendResponse({ id, ok: false, error: message });
  }
}

chrome.runtime.onStartup.addListener(ensureConnected);
chrome.runtime.onInstalled.addListener(ensureConnected);
chrome.tabs.onActivated.addListener(ensureConnected);
chrome.tabs.onCreated.addListener(ensureConnected);
chrome.tabs.onUpdated.addListener(ensureConnected);

connectNativeHost();
