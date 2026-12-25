/**
 * VCA Browser Bridge — MV3 Service Worker
 *
 * Bridges local Native Messaging (`com.vca.bridge`) to `chrome.debugger` for
 * bounded, typed browser automation inside the user's normal Chrome profile.
 */

"use strict";

const VCA_NATIVE_HOST_NAME = "com.vca.bridge";
const VCA_EXPECTED_EXTENSION_ID = "appenmknalkpliajihhbmolknikffipc";
const NM_PROTOCOL_VERSION = 1;
const MAX_TIMEOUT_MS = 60_000;
const DEBUGGER_PROTOCOL_VERSION = "1.3";

const RECONNECT_BASE_DELAY_MS = 1_000;
const RECONNECT_MAX_DELAY_MS = 30_000;
const STABILITY_RESET_MS = 2_000;

const INTERNAL_URL_PREFIXES = [
  "chrome://",
  "chrome-extension://",
  "devtools://",
  "edge://",
  "about:",
  "view-source:",
];

const BLOCKED_CDP_METHODS = new Set([
  "runtime.evaluate",
  "runtime.callfunctionon",
  "runtime.compilescript",
  "runtime.runscript",
  "page.addscripttoevaluateonnewdocument",
]);

const ALLOWED_COMMANDS = new Set([
  "ping",
  "get_status",
  "list_tabs",
  "attach_tab",
  "detach_tab",
  "send_cdp_command",
  "cancel_request",
]);

const NM_ERROR = Object.freeze({
  INVALID_PROTOCOL: "invalid_protocol",
  UNKNOWN_COMMAND: "unknown_command",
  EXTENSION_DISCONNECTED: "extension_disconnected",
  DEBUGGER_ATTACH_FAILED: "debugger_attach_failed",
  INTERNAL_PAGE_BLOCKED: "internal_page_blocked",
  ARBITRARY_JS_BLOCKED: "arbitrary_js_blocked",
  TAB_NOT_FOUND: "tab_not_found",
  STALE_TARGET: "stale_target",
  TIMEOUT: "timeout",
  CANCELLED: "cancelled",
  PROTOCOL_ERROR: "protocol_error",
  BRIDGE_UNAVAILABLE: "bridge_unavailable",
});

/** @type {chrome.runtime.Port | null} */
let nativePort = null;
/** @type {"disconnected" | "connected"} */
let connectionState = "disconnected";
/** @type {string | null} */
let lastError = null;
/** @type {number | null} */
let lastConnectedAt = null;
let reconnectAttempt = 0;
/** @type {ReturnType<typeof setTimeout> | null} */
let reconnectTimer = null;
/** @type {ReturnType<typeof setTimeout> | null} */
let stabilityTimer = null;

/**
 * Attached tab metadata keyed by numeric Chrome tab ID.
 * @type {Map<number, { tabId: number, attachedAt: number, url: string, title: string, incognito: boolean }>}
 */
const attachedTabs = new Map();

/**
 * In-flight Native Messaging requests keyed by request ID for bounded timeout & cancellation.
 * @type {Map<string, { id: string, settled: boolean, cancelled: boolean, timerId: ReturnType<typeof setTimeout> | null, settleError: (code: string, message: string) => void }>}
 */
const inFlightRequests = new Map();

/**
 * Returns true when `value` is a plain JSON object (non-null, non-array).
 * @param {unknown} value
 * @returns {value is Record<string, unknown>}
 */
function isPlainObject(value) {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

/**
 * Checks whether `keys` contains any key outside `allowedKeys`.
 * @param {Record<string, unknown>} obj
 * @param {string[]} allowedKeys
 * @returns {boolean}
 */
function hasUnknownKeys(obj, allowedKeys) {
  return Object.keys(obj).some((k) => !allowedKeys.includes(k));
}

/**
 * Returns true if `url` points to a restricted browser-internal page.
 * @param {string} url
 * @returns {boolean}
 */
function isInternalUrl(url) {
  if (typeof url !== "string") {
    return false;
  }
  const normalized = url.trim().toLowerCase();
  if (normalized === "about:blank") {
    return false;
  }
  return INTERNAL_URL_PREFIXES.some((prefix) => normalized.startsWith(prefix));
}

/**
 * Returns true if `method` is an arbitrary JavaScript execution CDP method.
 * @param {string} method
 * @returns {boolean}
 */
function isBlockedCdpMethod(method) {
  if (typeof method !== "string") {
    return false;
  }
  return BLOCKED_CDP_METHODS.has(method.trim().toLowerCase());
}

/**
 * Builds a typed `NmResponse` error object.
 * @param {string} id
 * @param {string} code
 * @param {string} message
 */
function makeErrorResponse(id, code, message) {
  return {
    version: NM_PROTOCOL_VERSION,
    id: typeof id === "string" ? id : "",
    ok: false,
    error: { code, message },
  };
}

/**
 * Builds a typed `NmResponse` success object.
 * @param {string} id
 * @param {unknown} result
 */
function makeOkResponse(id, result) {
  return {
    version: NM_PROTOCOL_VERSION,
    id,
    ok: true,
    result: result === undefined ? {} : result,
  };
}

/**
 * Sends a typed `NmResponse` over the active Native Messaging port if connected.
 * @param {object} response
 */
function sendNativeResponse(response) {
  if (!nativePort) {
    return;
  }
  try {
    nativePort.postMessage(response);
  } catch (err) {
    lastError = err instanceof Error ? err.message : "Failed to post Native Messaging response";
  }
}

/**
 * Logs only a redacted summary of an incoming Native Messaging request (never secrets or params).
 * @param {string} id
 * @param {string} op
 */
function logRedactedRequest(id, op) {
  console.info(`nm_req[v${NM_PROTOCOL_VERSION} id=${id} op=${op}]`);
}

/**
 * Validates an incoming `NmRequest` envelope and closed `NmCommand` set.
 * @param {unknown} raw
 * @returns {{ ok: true, req: any } | { ok: false, id: string, code: string, message: string }}
 */
function validateRequest(raw) {
  const fallbackId = isPlainObject(raw) && typeof raw.id === "string" ? raw.id : "";

  if (!isPlainObject(raw)) {
    return {
      ok: false,
      id: fallbackId,
      code: NM_ERROR.INVALID_PROTOCOL,
      message: "request must be a JSON object",
    };
  }
  if (hasUnknownKeys(raw, ["version", "id", "timeout_ms", "command"])) {
    return {
      ok: false,
      id: fallbackId,
      code: NM_ERROR.INVALID_PROTOCOL,
      message: "request contains unknown fields",
    };
  }
  if (raw.version !== NM_PROTOCOL_VERSION) {
    return {
      ok: false,
      id: fallbackId,
      code: NM_ERROR.INVALID_PROTOCOL,
      message: `unsupported protocol version ${String(raw.version)}; expected ${NM_PROTOCOL_VERSION}`,
    };
  }
  if (typeof raw.id !== "string" || raw.id.trim().length === 0) {
    return {
      ok: false,
      id: "",
      code: NM_ERROR.INVALID_PROTOCOL,
      message: "request id must be a non-empty string",
    };
  }
  if (
    typeof raw.timeout_ms !== "number" ||
    !Number.isInteger(raw.timeout_ms) ||
    raw.timeout_ms <= 0 ||
    raw.timeout_ms > MAX_TIMEOUT_MS
  ) {
    return {
      ok: false,
      id: raw.id,
      code: NM_ERROR.INVALID_PROTOCOL,
      message: `invalid timeout_ms ${String(raw.timeout_ms)}`,
    };
  }
  if (!isPlainObject(raw.command) || typeof raw.command.type !== "string") {
    return {
      ok: false,
      id: raw.id,
      code: NM_ERROR.INVALID_PROTOCOL,
      message: "command must be an object with a string type",
    };
  }

  const cmd = raw.command;
  if (!ALLOWED_COMMANDS.has(cmd.type)) {
    return {
      ok: false,
      id: raw.id,
      code: NM_ERROR.UNKNOWN_COMMAND,
      message: `unknown command '${cmd.type}'`,
    };
  }

  switch (cmd.type) {
    case "ping":
    case "get_status":
    case "list_tabs":
      if (hasUnknownKeys(cmd, ["type"])) {
        return {
          ok: false,
          id: raw.id,
          code: NM_ERROR.INVALID_PROTOCOL,
          message: `command '${cmd.type}' does not accept extra fields`,
        };
      }
      break;

    case "attach_tab":
    case "detach_tab":
      if (hasUnknownKeys(cmd, ["type", "tab_id"])) {
        return {
          ok: false,
          id: raw.id,
          code: NM_ERROR.INVALID_PROTOCOL,
          message: `command '${cmd.type}' contains unknown fields`,
        };
      }
      if (typeof cmd.tab_id !== "string" || cmd.tab_id.trim().length === 0) {
        return {
          ok: false,
          id: raw.id,
          code: NM_ERROR.INVALID_PROTOCOL,
          message: "tab_id must be a non-empty string",
        };
      }
      break;

    case "send_cdp_command":
      if (hasUnknownKeys(cmd, ["type", "tab_id", "method", "params"])) {
        return {
          ok: false,
          id: raw.id,
          code: NM_ERROR.INVALID_PROTOCOL,
          message: "send_cdp_command contains unknown fields",
        };
      }
      if (typeof cmd.tab_id !== "string" || cmd.tab_id.trim().length === 0) {
        return {
          ok: false,
          id: raw.id,
          code: NM_ERROR.INVALID_PROTOCOL,
          message: "tab_id must be a non-empty string",
        };
      }
      if (typeof cmd.method !== "string" || cmd.method.trim().length === 0) {
        return {
          ok: false,
          id: raw.id,
          code: NM_ERROR.INVALID_PROTOCOL,
          message: "method must be a non-empty string",
        };
      }
      if (
        cmd.params !== undefined &&
        cmd.params !== null &&
        !isPlainObject(cmd.params)
      ) {
        return {
          ok: false,
          id: raw.id,
          code: NM_ERROR.INVALID_PROTOCOL,
          message: "params must be a JSON object when provided",
        };
      }
      break;

    case "cancel_request":
      if (hasUnknownKeys(cmd, ["type", "target_request_id"])) {
        return {
          ok: false,
          id: raw.id,
          code: NM_ERROR.INVALID_PROTOCOL,
          message: "cancel_request contains unknown fields",
        };
      }
      if (
        typeof cmd.target_request_id !== "string" ||
        cmd.target_request_id.trim().length === 0
      ) {
        return {
          ok: false,
          id: raw.id,
          code: NM_ERROR.INVALID_PROTOCOL,
          message: "target_request_id must be a non-empty string",
        };
      }
      break;
  }

  return { ok: true, req: raw };
}

/**
 * Parses a strictly non-negative integer Chrome tab ID from string input.
 * @param {string} rawTabId
 * @returns {number | null}
 */
function parseNumericTabId(rawTabId) {
  const trimmed = rawTabId.trim();
  if (!/^\d+$/.test(trimmed)) {
    return null;
  }
  const num = Number.parseInt(trimmed, 10);
  if (!Number.isSafeInteger(num) || num < 0) {
    return null;
  }
  return num;
}

/**
 * Extracts a safe URL string from a Chrome `Tab` object.
 * @param {chrome.tabs.Tab} tab
 * @returns {string}
 */
function getTabUrl(tab) {
  if (typeof tab.url === "string" && tab.url.length > 0) {
    return tab.url;
  }
  if (typeof tab.pendingUrl === "string" && tab.pendingUrl.length > 0) {
    return tab.pendingUrl;
  }
  return "";
}

/**
 * Detaches `chrome.debugger` from `tabId` safely, ignoring already-detached errors.
 * @param {number} tabId
 */
async function safeDetachTab(tabId) {
  attachedTabs.delete(tabId);
  try {
    await chrome.debugger.detach({ tabId });
  } catch {
    // Tab may already be closed or detached; state map is already cleaned up.
  }
}

/**
 * Detaches all currently attached tabs cleanly.
 * @returns {Promise<number>} Count of tabs detached.
 */
async function detachAllTabs() {
  const tabIds = Array.from(attachedTabs.keys());
  await Promise.allSettled(tabIds.map((id) => safeDetachTab(id)));
  return tabIds.length;
}

/**
 * Builds the status payload shared by `get_status` and the extension popup.
 */
function buildStatusSnapshot() {
  return {
    connected: connectionState === "connected" && nativePort !== null,
    connection_state: connectionState,
    last_error: lastError,
    last_connected_at: lastConnectedAt,
    extension_id: chrome.runtime.id,
    expected_extension_id: VCA_EXPECTED_EXTENSION_ID,
    native_host_name: VCA_NATIVE_HOST_NAME,
    attached_tab_count: attachedTabs.size,
    attached_tabs: Array.from(attachedTabs.values()).map((entry) => ({
      tab_id: String(entry.tabId),
      attached_at: entry.attachedAt,
      title: entry.incognito ? "" : entry.title,
      url: entry.incognito ? "" : entry.url,
      incognito: Boolean(entry.incognito),
    })),
  };
}

/**
 * Handles `list_tabs`, returning `NmTabInfo`-compliant entries with internal pages filtered out.
 */
async function handleListTabs() {
  const rawTabs = await chrome.tabs.query({});
  const tabs = [];
  let filteredInternalCount = 0;

  for (const tab of rawTabs) {
    if (typeof tab.id !== "number" || tab.id < 0) {
      continue;
    }
    const url = getTabUrl(tab);
    if (isInternalUrl(url)) {
      filteredInternalCount += 1;
      continue;
    }
    tabs.push({
      tab_id: String(tab.id),
      window_id: typeof tab.windowId === "number" ? tab.windowId : null,
      title: typeof tab.title === "string" ? tab.title : "",
      url,
      active: Boolean(tab.active),
      attached: attachedTabs.has(tab.id),
      incognito: Boolean(tab.incognito),
    });
  }

  return {
    ok: true,
    result: {
      tabs,
      filtered_internal_count: filteredInternalCount,
    },
  };
}

/**
 * Handles `attach_tab`, blocking internal pages and verifying tab existence.
 * @param {string} rawTabId
 * @param {{ cancelled: boolean }} entry
 */
async function handleAttachTab(rawTabId, entry) {
  const tabId = parseNumericTabId(rawTabId);
  if (tabId === null) {
    return {
      ok: false,
      code: NM_ERROR.TAB_NOT_FOUND,
      message: `invalid tab_id '${rawTabId}'`,
    };
  }

  let tab;
  try {
    tab = await chrome.tabs.get(tabId);
  } catch {
    attachedTabs.delete(tabId);
    return {
      ok: false,
      code: NM_ERROR.TAB_NOT_FOUND,
      message: `tab '${tabId}' not found`,
    };
  }

  const url = getTabUrl(tab);
  if (isInternalUrl(url)) {
    return {
      ok: false,
      code: NM_ERROR.INTERNAL_PAGE_BLOCKED,
      message: `internal browser page blocked for tab '${tabId}'`,
    };
  }

  if (attachedTabs.has(tabId)) {
    attachedTabs.set(tabId, {
      tabId,
      attachedAt: attachedTabs.get(tabId).attachedAt,
      url,
      title: typeof tab.title === "string" ? tab.title : "",
      incognito: Boolean(tab.incognito),
    });
    return {
      ok: true,
      result: { tab_id: String(tabId), attached: true, already_attached: true },
    };
  }

  try {
    await chrome.debugger.attach({ tabId }, DEBUGGER_PROTOCOL_VERSION);
  } catch (err) {
    const msg = err instanceof Error ? err.message : "chrome.debugger.attach failed";
    if (msg.toLowerCase().includes("cannot access a chrome://") || isInternalUrl(url)) {
      return {
        ok: false,
        code: NM_ERROR.INTERNAL_PAGE_BLOCKED,
        message: msg,
      };
    }
    return {
      ok: false,
      code: NM_ERROR.DEBUGGER_ATTACH_FAILED,
      message: msg,
    };
  }

  // If the request timed out or was cancelled while attaching, avoid leaving a dangling session.
  if (entry.cancelled) {
    await safeDetachTab(tabId);
    return {
      ok: false,
      code: NM_ERROR.CANCELLED,
      message: "attach_tab cancelled before completion",
    };
  }

  attachedTabs.set(tabId, {
    tabId,
    attachedAt: Date.now(),
    url,
    title: typeof tab.title === "string" ? tab.title : "",
    incognito: Boolean(tab.incognito),
  });

  return {
    ok: true,
    result: { tab_id: String(tabId), attached: true, already_attached: false },
  };
}

/**
 * Handles `detach_tab`, cleanly detaching `chrome.debugger` and updating state.
 * @param {string} rawTabId
 */
async function handleDetachTab(rawTabId) {
  const tabId = parseNumericTabId(rawTabId);
  if (tabId === null) {
    return {
      ok: false,
      code: NM_ERROR.TAB_NOT_FOUND,
      message: `invalid tab_id '${rawTabId}'`,
    };
  }

  const wasAttached = attachedTabs.has(tabId);
  await safeDetachTab(tabId);

  return {
    ok: true,
    result: { tab_id: String(tabId), detached: true, was_attached: wasAttached },
  };
}

/**
 * Classifies `chrome.debugger.sendCommand` errors into typed `NmErrorCode`s.
 * @param {string} message
 * @param {number} tabId
 * @returns {{ code: string, message: string }}
 */
async function classifyDebuggerError(message, tabId) {
  const lower = message.toLowerCase();
  if (
    lower.includes("no tab with given id") ||
    lower.includes("tab not found") ||
    lower.includes("cannot find")
  ) {
    attachedTabs.delete(tabId);
    return { code: NM_ERROR.TAB_NOT_FOUND, message };
  }

  if (
    lower.includes("debugger is not attached") ||
    lower.includes("detached") ||
    lower.includes("target closed") ||
    lower.includes("inspected target")
  ) {
    attachedTabs.delete(tabId);
    try {
      await chrome.tabs.get(tabId);
      return { code: NM_ERROR.STALE_TARGET, message };
    } catch {
      return { code: NM_ERROR.TAB_NOT_FOUND, message };
    }
  }

  if (lower.includes("cannot access a chrome://")) {
    await safeDetachTab(tabId);
    return { code: NM_ERROR.INTERNAL_PAGE_BLOCKED, message };
  }

  return { code: NM_ERROR.PROTOCOL_ERROR, message };
}

/**
 * Handles `send_cdp_command`, enforcing JS blocks, internal page blocks, and attachment state.
 * @param {{ tab_id: string, method: string, params?: Record<string, unknown> }} cmd
 */
async function handleSendCdpCommand(cmd) {
  const method = cmd.method.trim();
  if (isBlockedCdpMethod(method)) {
    return {
      ok: false,
      code: NM_ERROR.ARBITRARY_JS_BLOCKED,
      message: `CDP method '${method}' is blocked by VCA security policy`,
    };
  }

  if (method === "Target.createTarget") {
    const cdpParams = isPlainObject(cmd.params) ? cmd.params : {};
    const targetUrl = typeof cdpParams.url === "string" ? cdpParams.url.trim() : "";
    if (
      targetUrl.length > 0 &&
      !targetUrl.startsWith("http://") &&
      !targetUrl.startsWith("https://") &&
      targetUrl !== "about:blank"
    ) {
      return {
        ok: false,
        code: NM_ERROR.INTERNAL_PAGE_BLOCKED,
        message: "Target.createTarget only allows http://, https://, or about:blank URLs",
      };
    }
    if (cdpParams.incognito === true) {
      try {
        const win = await chrome.windows.create({
          incognito: true,
          ...(targetUrl.length > 0 ? { url: targetUrl } : {}),
        });
        const firstTab = Array.isArray(win?.tabs) ? win.tabs[0] : null;
        if (!firstTab || typeof firstTab.id !== "number") {
          return {
            ok: false,
            code: NM_ERROR.PROTOCOL_ERROR,
            message: "Chrome opened an incognito window without exposing a tab (enable 'Allow in Incognito' on VCA Browser Bridge in chrome://extensions)",
          };
        }
        return { ok: true, result: { targetId: String(firstTab.id) } };
      } catch (err) {
        return {
          ok: false,
          code: NM_ERROR.PROTOCOL_ERROR,
          message: err instanceof Error ? err.message : "Failed to create incognito window",
        };
      }
    }
    const created = await chrome.tabs.create({
      ...(targetUrl.length > 0 ? { url: targetUrl } : {}),
      active: true,
    });
    if (created && typeof created.windowId === "number") {
      await chrome.windows.update(created.windowId, { focused: true }).catch(() => {});
    }
    return { ok: true, result: { targetId: String(created.id) } };
  }

  const tabId = parseNumericTabId(cmd.tab_id);
  if (tabId === null) {
    return {
      ok: false,
      code: NM_ERROR.TAB_NOT_FOUND,
      message: `invalid tab_id '${cmd.tab_id}'`,
    };
  }

  if (method === "Target.activateTarget") {
    try {
      const updated = await chrome.tabs.update(tabId, { active: true });
      if (updated && typeof updated.windowId === "number") {
        await chrome.windows.update(updated.windowId, { focused: true }).catch(() => {});
      }
      return { ok: true, result: {} };
    } catch {
      return {
        ok: false,
        code: NM_ERROR.TAB_NOT_FOUND,
        message: `tab '${tabId}' not found`,
      };
    }
  }

  if (method === "Target.closeTarget") {
    try {
      await safeDetachTab(tabId);
      await chrome.tabs.remove(tabId);
      return { ok: true, result: { success: true } };
    } catch {
      return {
        ok: false,
        code: NM_ERROR.TAB_NOT_FOUND,
        message: `tab '${tabId}' not found`,
      };
    }
  }

  let tab;
  try {
    tab = await chrome.tabs.get(tabId);
  } catch {
    attachedTabs.delete(tabId);
    return {
      ok: false,
      code: NM_ERROR.TAB_NOT_FOUND,
      message: `tab '${tabId}' not found`,
    };
  }

  const url = getTabUrl(tab);
  if (isInternalUrl(url)) {
    if (attachedTabs.has(tabId)) {
      await safeDetachTab(tabId);
    }
    return {
      ok: false,
      code: NM_ERROR.INTERNAL_PAGE_BLOCKED,
      message: `internal browser page blocked for tab '${tabId}'`,
    };
  }

  const existing = attachedTabs.get(tabId);
  if (!existing) {
    return {
      ok: false,
      code: NM_ERROR.STALE_TARGET,
      message: `tab '${tabId}' is not attached to VCA debugger`,
    };
  }

  existing.url = url;
  existing.title = typeof tab.title === "string" ? tab.title : "";
  existing.incognito = Boolean(tab.incognito);

  try {
    const cdpParams = isPlainObject(cmd.params) ? cmd.params : {};
    const result = await chrome.debugger.sendCommand({ tabId }, method, cdpParams);
    return {
      ok: true,
      result: result === undefined ? {} : result,
    };
  } catch (err) {
    const rawMsg = err instanceof Error ? err.message : "chrome.debugger.sendCommand failed";
    const classified = await classifyDebuggerError(rawMsg, tabId);
    return {
      ok: false,
      code: classified.code,
      message: classified.message,
    };
  }
}

/**
 * Dispatches a validated `NmRequest` with bounded timeout and cancellation tracking.
 * @param {{ version: number, id: string, timeout_ms: number, command: any }} req
 */
async function dispatchValidatedRequest(req) {
  const { id, timeout_ms, command } = req;

  if (command.type === "cancel_request") {
    logRedactedRequest(id, `cancel(target_id=${command.target_request_id})`);
    const target = inFlightRequests.get(command.target_request_id);
    let cancelled = false;
    if (target && !target.settled) {
      cancelled = true;
      target.settleError(
        NM_ERROR.CANCELLED,
        `request '${command.target_request_id}' cancelled by host`
      );
    }
    sendNativeResponse(
      makeOkResponse(id, {
        cancelled,
        target_request_id: command.target_request_id,
      })
    );
    return;
  }

  if (inFlightRequests.has(id)) {
    sendNativeResponse(
      makeErrorResponse(id, NM_ERROR.INVALID_PROTOCOL, `duplicate in-flight request id '${id}'`)
    );
    return;
  }

  if (command.type === "send_cdp_command") {
    logRedactedRequest(id, `send_cdp(tab_id=${command.tab_id}, method=${command.method})`);
  } else if (command.type === "attach_tab" || command.type === "detach_tab") {
    logRedactedRequest(id, `${command.type}(tab_id=${command.tab_id})`);
  } else {
    logRedactedRequest(id, command.type);
  }

  const entry = {
    id,
    settled: false,
    cancelled: false,
    timerId: null,
    settleOk(result) {
      if (this.settled) {
        return;
      }
      this.settled = true;
      if (this.timerId !== null) {
        clearTimeout(this.timerId);
        this.timerId = null;
      }
      inFlightRequests.delete(id);
      sendNativeResponse(makeOkResponse(id, result));
    },
    settleError(code, message) {
      if (this.settled) {
        return;
      }
      this.settled = true;
      this.cancelled = code === NM_ERROR.CANCELLED || code === NM_ERROR.TIMEOUT;
      if (this.timerId !== null) {
        clearTimeout(this.timerId);
        this.timerId = null;
      }
      inFlightRequests.delete(id);
      sendNativeResponse(makeErrorResponse(id, code, message));
    },
  };

  entry.timerId = setTimeout(() => {
    entry.settleError(NM_ERROR.TIMEOUT, `request '${id}' timed out after ${timeout_ms}ms`);
  }, timeout_ms);

  inFlightRequests.set(id, entry);

  try {
    let outcome;
    switch (command.type) {
      case "ping":
        outcome = {
          ok: true,
          result: {
            pong: true,
            extension_id: chrome.runtime.id,
            protocol_version: NM_PROTOCOL_VERSION,
            timestamp_ms: Date.now(),
          },
        };
        break;
      case "get_status":
        outcome = { ok: true, result: buildStatusSnapshot() };
        break;
      case "list_tabs":
        outcome = await handleListTabs();
        break;
      case "attach_tab":
        outcome = await handleAttachTab(command.tab_id, entry);
        break;
      case "detach_tab":
        outcome = await handleDetachTab(command.tab_id);
        break;
      case "send_cdp_command":
        outcome = await handleSendCdpCommand(command);
        break;
      default:
        outcome = {
          ok: false,
          code: NM_ERROR.UNKNOWN_COMMAND,
          message: `unsupported command '${command.type}'`,
        };
        break;
    }

    if (entry.settled) {
      return;
    }
    if (outcome.ok) {
      entry.settleOk(outcome.result);
    } else {
      entry.settleError(outcome.code, outcome.message);
    }
  } catch (err) {
    const msg = err instanceof Error ? err.message : "unexpected extension error";
    entry.settleError(NM_ERROR.PROTOCOL_ERROR, msg);
  }
}

/**
 * Handles incoming messages from the Native Messaging host.
 * @param {unknown} rawMessage
 */
function handleNativeMessage(rawMessage) {
  const validation = validateRequest(rawMessage);
  if (!validation.ok) {
    sendNativeResponse(makeErrorResponse(validation.id, validation.code, validation.message));
    return;
  }
  void dispatchValidatedRequest(validation.req);
}

/**
 * Schedules a bounded exponential reconnect attempt to the Native Messaging host.
 */
function scheduleReconnect() {
  if (reconnectTimer !== null) {
    return;
  }
  const delay = Math.min(
    RECONNECT_BASE_DELAY_MS * Math.pow(2, reconnectAttempt),
    RECONNECT_MAX_DELAY_MS
  );
  reconnectAttempt = Math.min(reconnectAttempt + 1, 10);
  reconnectTimer = setTimeout(() => {
    reconnectTimer = null;
    connectNativeHost(false);
  }, delay);
}

/**
 * Handles Native Messaging port disconnection by resetting state cleanly.
 */
function handlePortDisconnect() {
  const runtimeErr = chrome.runtime.lastError?.message;
  if (stabilityTimer !== null) {
    clearTimeout(stabilityTimer);
    stabilityTimer = null;
  }
  nativePort = null;
  connectionState = "disconnected";
  lastError = runtimeErr || "Native Messaging host disconnected";

  for (const entry of Array.from(inFlightRequests.values())) {
    entry.settleError(NM_ERROR.EXTENSION_DISCONNECTED, lastError);
  }

  scheduleReconnect();
}

/**
 * Connects (or reconnects) to `com.vca.bridge` via `chrome.runtime.connectNative`.
 * @param {boolean} manual
 */
function connectNativeHost(manual = false) {
  if (reconnectTimer !== null) {
    clearTimeout(reconnectTimer);
    reconnectTimer = null;
  }
  if (manual) {
    reconnectAttempt = 0;
  }
  if (nativePort !== null) {
    return;
  }

  try {
    const port = chrome.runtime.connectNative(VCA_NATIVE_HOST_NAME);
    port.onMessage.addListener(handleNativeMessage);
    port.onDisconnect.addListener(handlePortDisconnect);

    nativePort = port;
    connectionState = "connected";
    lastError = null;
    lastConnectedAt = Date.now();

    if (stabilityTimer !== null) {
      clearTimeout(stabilityTimer);
    }
    stabilityTimer = setTimeout(() => {
      stabilityTimer = null;
      if (nativePort !== null) {
        reconnectAttempt = 0;
      }
    }, STABILITY_RESET_MS);
  } catch (err) {
    nativePort = null;
    connectionState = "disconnected";
    lastError = err instanceof Error ? err.message : "Failed to connect to Native Messaging host";
    scheduleReconnect();
  }
}

// Keep attachedTabs synchronized with real Chrome tab and debugger lifecycle.
chrome.debugger.onDetach.addListener((source) => {
  if (typeof source?.tabId === "number") {
    attachedTabs.delete(source.tabId);
  }
});

chrome.tabs.onRemoved.addListener((tabId) => {
  attachedTabs.delete(tabId);
});

chrome.tabs.onUpdated.addListener((tabId, _changeInfo, tab) => {
  const entry = attachedTabs.get(tabId);
  if (!entry) {
    return;
  }
  const url = getTabUrl(tab);
  if (isInternalUrl(url)) {
    void safeDetachTab(tabId);
    return;
  }
  entry.url = url;
  entry.title = typeof tab.title === "string" ? tab.title : entry.title;
  entry.incognito = Boolean(tab.incognito);
});

// Popup control messages (restricted strictly to this extension's own ID).
chrome.runtime.onMessage.addListener((message, sender, sendResponse) => {
  if (sender.id !== chrome.runtime.id || !isPlainObject(message)) {
    return false;
  }

  if (message.type === "vca_popup_get_status") {
    sendResponse(buildStatusSnapshot());
    return false;
  }

  if (message.type === "vca_popup_reconnect") {
    if (nativePort !== null) {
      try {
        nativePort.disconnect();
      } catch {
        // Ignore disconnect errors when forcing manual reconnect.
      }
      nativePort = null;
    }
    connectionState = "disconnected";
    connectNativeHost(true);
    sendResponse(buildStatusSnapshot());
    return false;
  }

  if (message.type === "vca_popup_detach_all") {
    void detachAllTabs().then(() => {
      sendResponse(buildStatusSnapshot());
    });
    return true;
  }

  return false;
});

chrome.runtime.onStartup.addListener(() => {
  connectNativeHost(false);
});

chrome.runtime.onInstalled.addListener(() => {
  connectNativeHost(false);
});

connectNativeHost(false);
