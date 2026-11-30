/**
 * VCA Browser Bridge — Popup UI Controller
 */

"use strict";

const statusDot = document.getElementById("statusDot");
const statusText = document.getElementById("statusText");
const hostName = document.getElementById("hostName");
const extensionId = document.getElementById("extensionId");
const attachedCount = document.getElementById("attachedCount");
const errorBox = document.getElementById("errorBox");
const reconnectBtn = document.getElementById("reconnectBtn");
const detachAllBtn = document.getElementById("detachAllBtn");

/**
 * Updates the popup DOM from a background status snapshot using safe `textContent` assignment.
 * @param {any} snapshot
 */
function renderStatus(snapshot) {
  if (!snapshot) {
    return;
  }

  const connected = Boolean(snapshot.connected);
  statusDot.classList.toggle("connected", connected);
  statusText.textContent = connected ? "Connected" : "Disconnected";

  hostName.textContent = snapshot.native_host_name || "com.vca.bridge";
  extensionId.textContent = snapshot.extension_id || chrome.runtime.id;
  const count = Number.isInteger(snapshot.attached_tab_count) ? snapshot.attached_tab_count : 0;
  attachedCount.textContent = String(count);
  detachAllBtn.disabled = count === 0;

  if (!connected && snapshot.last_error) {
    errorBox.textContent = String(snapshot.last_error);
    errorBox.classList.add("visible");
  } else {
    errorBox.textContent = "";
    errorBox.classList.remove("visible");
  }
}

/**
 * Sends a typed control message to the MV3 service worker and refreshes UI state.
 * @param {string} type
 */
async function sendControlMessage(type) {
  try {
    const snapshot = await chrome.runtime.sendMessage({ type });
    renderStatus(snapshot);
  } catch (err) {
    renderStatus({
      connected: false,
      extension_id: chrome.runtime.id,
      attached_tab_count: 0,
      last_error: err instanceof Error ? err.message : "Failed to reach extension service worker",
    });
  }
}

reconnectBtn.addEventListener("click", async () => {
  reconnectBtn.disabled = true;
  try {
    await sendControlMessage("vca_popup_reconnect");
  } finally {
    reconnectBtn.disabled = false;
  }
});

detachAllBtn.addEventListener("click", async () => {
  detachAllBtn.disabled = true;
  try {
    await sendControlMessage("vca_popup_detach_all");
  } finally {
    await sendControlMessage("vca_popup_get_status");
  }
});

document.addEventListener("DOMContentLoaded", () => {
  extensionId.textContent = chrome.runtime.id;
  void sendControlMessage("vca_popup_get_status");
});
