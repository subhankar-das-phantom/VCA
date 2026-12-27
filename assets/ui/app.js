/* VCA WebView2 Controller — Zero external deps, strict safe DOM APIs only */
(function () {
  "use strict";

  const HISTORY_STORAGE_KEY = "vca_command_history_v1";
  const MAX_HISTORY_ITEMS = 50;
  const MAX_ALIASES = 64;

  // -------- Safe IPC Bridge --------
  function postIpc(msg) {
    try {
      if (window.ipc && typeof window.ipc.postMessage === "function") {
        window.ipc.postMessage(JSON.stringify(msg));
        return true;
      }
    } catch (_err) {
      // Ignore transient host shutdown errors.
    }
    return false;
  }

  // -------- Safe Local Storage Wrappers --------
  function loadCommandHistory() {
    try {
      const raw = window.localStorage.getItem(HISTORY_STORAGE_KEY);
      if (!raw) return [];
      const parsed = JSON.parse(raw);
      if (!Array.isArray(parsed)) return [];
      return parsed
        .filter((item) => typeof item === "string" && item.trim().length > 0)
        .slice(0, MAX_HISTORY_ITEMS);
    } catch (_err) {
      return [];
    }
  }

  function saveCommandHistory(items) {
    try {
      window.localStorage.setItem(
        HISTORY_STORAGE_KEY,
        JSON.stringify(items.slice(0, MAX_HISTORY_ITEMS))
      );
    } catch (_err) {
      // WebView2 about:blank or restricted storage may reject writes.
    }
  }

  // -------- Pure DOM Helpers --------
  function el(tag, className, text) {
    const node = document.createElement(tag);
    if (className) node.className = className;
    if (text !== undefined && text !== null) node.textContent = String(text);
    return node;
  }

  function clearNode(node) {
    while (node.firstChild) {
      node.removeChild(node.firstChild);
    }
  }

  function byId(id) {
    return document.getElementById(id);
  }

  function makeSvgCopyIcon() {
    const NS = "http://www.w3.org/2000/svg";
    const svg = document.createElementNS(NS, "svg");
    svg.setAttribute("width", "11");
    svg.setAttribute("height", "11");
    svg.setAttribute("viewBox", "0 0 24 24");
    svg.setAttribute("fill", "none");
    svg.setAttribute("aria-hidden", "true");
    const rect = document.createElementNS(NS, "rect");
    rect.setAttribute("x", "9");
    rect.setAttribute("y", "9");
    rect.setAttribute("width", "11");
    rect.setAttribute("height", "11");
    rect.setAttribute("rx", "2");
    rect.setAttribute("stroke", "currentColor");
    rect.setAttribute("stroke-width", "2");
    const path = document.createElementNS(NS, "path");
    path.setAttribute("d", "M5 15H4A2 2 0 0 1 2 13V4A2 2 0 0 1 4 2H13A2 2 0 0 1 15 4V5");
    path.setAttribute("stroke", "currentColor");
    path.setAttribute("stroke-width", "2");
    path.setAttribute("stroke-linecap", "round");
    svg.appendChild(rect);
    svg.appendChild(path);
    return svg;
  }

  // -------- Client State --------
  const state = {
    payload: null,
    activeTab: "activity",
    activeSettingsSection: "voice",
    previousFocusBeforeCompact: null,
    healthPopoverOpen: false,

    // Cached optional delta fields (preserved across lightweight runtime events)
    redactedDiagnostics: "",
    settingsDraft: null,
    commandCatalog: [],
    availableTtsVoices: [],
    commandAliases: {},

    // Settings state
    settingsInitialized: false,
    settingsDirty: false,
    awaitingSaveAck: false,
    lastSavedDraft: null,

    // Aliases state
    aliasesInitialized: false,
    aliasesDraft: {},
    aliasesDirty: false,
    awaitingAliasesAck: false,

    // Hotkey recording
    recordingTargetId: null,

    // Command bar history
    commandHistory: loadCommandHistory(),
    historyIndex: -1,
    historyDraft: "",

    // Commands filtering & pill reuse
    commandSearch: "",
    commandCategory: "All",
    commandPillMap: new Map(),
    commandPillKeysSig: "",

    // Render signatures
    lastCatalogSig: "",
    lastModelsSig: "",
    lastDevicesSig: "",
    lastVoicesSig: "",
    lastActivitySig: "",
    lastPrivacySig: "",
    lastTelemetrySig: "",
    lastAliasesSig: "",
    lastToastFp: null,

    // Mic RMS equalizer fast path
    micLevel: 0,
    micDisplayLevel: 0,
    micRafId: 0,
    micPhaseActive: false,
    micIndeterminate: false,
    eqBars: [],
  };

  // -------- Phase Metadata --------
  const TAB_TITLES = {
    activity: "Activity",
    models: "Models",
    commands: "Commands",
    settings: "Settings",
  };

  const PHASE_LABELS = {
    idle: "Idle",
    listening: "Listening",
    recognizing: "Recognizing",
    interpreting: "Interpreting",
    waiting_for_application: "Waiting for app",
    executing: "Executing",
    waiting_for_clarification: "Needs clarification",
    confirmation_required: "Confirmation required",
    blocked: "Blocked",
    completed: "Completed",
    cancelled: "Cancelled",
    failed: "Failed",
    dictation: "Dictating",
    loading_model: "Loading model",
  };

  const EQ_WEIGHTS = [0.42, 0.72, 0.94, 1.0, 0.92, 0.68, 0.4];
  const EQ_PHASE_OFFSETS = [0.0, 1.1, 2.0, 0.6, 1.7, 2.6, 0.9];

  function resolveUiPhase(snap) {
    if (!snap) return "idle";
    if (snap.loading_model_label) return "loading_model";
    if (snap.dictating && (snap.listening || snap.phase === "listening" || snap.phase === "idle")) {
      return "dictation";
    }
    const raw = typeof snap.phase === "string" ? snap.phase.toLowerCase() : "idle";
    return PHASE_LABELS[raw] ? raw : "idle";
  }

  function phaseToKind(phase) {
    const p = typeof phase === "string" ? phase.toLowerCase() : "";
    if (p === "completed") return "completed";
    if (p === "waiting_for_clarification" || p === "confirmation_required") return "clarification";
    if (p === "failed" || p === "blocked") return "failed";
    if (p === "cancelled") return "cancelled";
    return "progress";
  }

  function isCancellablePhase(snap, uiPhase) {
    return Boolean(
      snap?.listening ||
      snap?.dictating ||
      snap?.pending_confirmation ||
      [
        "recognizing",
        "interpreting",
        "waiting_for_application",
        "executing",
        "loading_model",
      ].includes(uiPhase)
    );
  }

  // -------- Live RMS Equalizer Fast Path --------
  function setBarScale(bar, ratio) {
    const clamped = Math.max(0.14, Math.min(1.0, ratio));
    bar.style.transform = "scaleY(" + clamped.toFixed(3) + ")";
  }

  function resetEqBarsQuiet() {
    for (let i = 0; i < state.eqBars.length; i += 1) {
      state.eqBars[i].style.transform = state.micIndeterminate ? "" : "scaleY(0.14)";
    }
  }

  function tickMicMeter(now) {
    state.micRafId = 0;
    const eqWrap = byId("rms-eq");
    if (state.micIndeterminate) {
      if (eqWrap) {
        eqWrap.classList.remove("live");
        eqWrap.classList.add("indeterminate");
      }
      resetEqBarsQuiet();
      return;
    }

    const target = state.micLevel;
    const speed = target > state.micDisplayLevel ? 0.45 : 0.16;
    state.micDisplayLevel += (target - state.micDisplayLevel) * speed;

    if (state.micDisplayLevel < 0.004 && target < 0.004) {
      state.micDisplayLevel = 0;
      if (eqWrap) {
        eqWrap.classList.remove("live");
        eqWrap.classList.remove("indeterminate");
      }
      resetEqBarsQuiet();
      return;
    }

    if (eqWrap) {
      eqWrap.classList.remove("indeterminate");
      eqWrap.classList.add("live");
    }

    const t = now * 0.011;
    const boosted = Math.min(1.0, Math.pow(state.micDisplayLevel, 0.72) * 1.15);
    for (let i = 0; i < state.eqBars.length; i += 1) {
      const ripple = 0.72 + 0.28 * Math.sin(t + EQ_PHASE_OFFSETS[i]);
      const height = 0.14 + boosted * 0.86 * EQ_WEIGHTS[i] * ripple;
      setBarScale(state.eqBars[i], height);
    }

    state.micRafId = window.requestAnimationFrame(tickMicMeter);
  }

  function scheduleMicMeter() {
    if (!state.micRafId) {
      state.micRafId = window.requestAnimationFrame(tickMicMeter);
    }
  }

  function updateMicMode(snap, uiPhase) {
    const eqWrap = byId("rms-eq");
    const isMicActive = Boolean(snap?.listening || snap?.dictating || uiPhase === "listening" || uiPhase === "dictation");
    const isProcessing = !isMicActive && [
      "recognizing",
      "interpreting",
      "waiting_for_application",
      "executing",
      "loading_model",
    ].includes(uiPhase);

    state.micPhaseActive = isMicActive;
    state.micIndeterminate = isProcessing;

    if (isProcessing) {
      if (eqWrap) {
        eqWrap.classList.remove("live");
        eqWrap.classList.add("indeterminate");
      }
      resetEqBarsQuiet();
      return;
    }

    if (eqWrap) {
      eqWrap.classList.remove("indeterminate");
    }
    if (!isMicActive && state.micLevel > 0) {
      state.micLevel = 0;
    }
    if (state.micLevel > 0.004 || state.micDisplayLevel > 0.004) {
      scheduleMicMeter();
    } else {
      if (eqWrap) eqWrap.classList.remove("live");
      resetEqBarsQuiet();
    }
  }

  window.__vcaReceiveMicLevel = function (level) {
    const num = Number(level);
    const clamped = Number.isFinite(num) ? Math.max(0, Math.min(1, num)) : 0;
    state.micLevel = clamped;
    if (!state.micIndeterminate) {
      scheduleMicMeter();
    }
  };

  // -------- Clipboard Helper (used for activity rows only; diagnostics uses native IPC) --------
  function copyText(text, label) {
    const str = String(text || "");
    if (!str) return;
    if (navigator.clipboard && typeof navigator.clipboard.writeText === "function") {
      navigator.clipboard.writeText(str).then(
        () => showToast("success", (label || "Copied") + " to clipboard."),
        () => fallbackCopy(str, label)
      );
      return;
    }
    fallbackCopy(str, label);
  }

  function fallbackCopy(str, label) {
    try {
      const ta = document.createElement("textarea");
      ta.value = str;
      ta.setAttribute("readonly", "");
      ta.style.position = "fixed";
      ta.style.top = "-9999px";
      ta.style.opacity = "0";
      document.body.appendChild(ta);
      ta.select();
      const ok = document.execCommand("copy");
      document.body.removeChild(ta);
      if (ok) {
        showToast("success", (label || "Copied") + " to clipboard.");
      } else {
        showToast("warning", "Unable to access clipboard automatically.");
      }
    } catch (_err) {
      showToast("warning", "Unable to access clipboard automatically.");
    }
  }

  // -------- Toasts --------
  function showToast(level, message) {
    const container = byId("toast-container");
    if (!container || !message) return;

    const lvl = ["info", "success", "error", "warning"].includes(level) ? level : "info";
    const toast = el("div", "toast");
    toast.setAttribute("data-level", lvl);
    toast.appendChild(el("span", "toast-dot"));
    toast.appendChild(el("span", "toast-msg", message));
    container.appendChild(toast);

    while (container.children.length > 4) {
      container.removeChild(container.firstChild);
    }

    const duration = lvl === "error" ? 5600 : 3200;
    window.setTimeout(() => {
      toast.classList.add("leaving");
      window.setTimeout(() => {
        if (toast.parentNode) toast.parentNode.removeChild(toast);
      }, 180);
    }, duration);
  }

  // -------- Command Submission & Focus --------
  function submitCommand(rawText) {
    const text = String(rawText || "").trim();
    if (!text) return;
    if (state.commandHistory[0] !== text) {
      state.commandHistory.unshift(text);
      if (state.commandHistory.length > MAX_HISTORY_ITEMS) {
        state.commandHistory.length = MAX_HISTORY_ITEMS;
      }
      saveCommandHistory(state.commandHistory);
    }
    state.historyIndex = -1;
    state.historyDraft = "";
    updateKbdHint();
    postIpc({ type: "submit_utterance", text });
  }

  function focusCommandInput() {
    const input = byId("command-input");
    if (!input) return;
    input.focus();
    const len = input.value.length;
    try {
      input.setSelectionRange(len, len);
    } catch (_err) {
      // Ignore unsupported range selection.
    }
  }

  function insertCommandText(phrase) {
    const input = byId("command-input");
    if (!input) return;
    input.value = String(phrase || "");
    updateKbdHint();
    focusCommandInput();
  }

  function updateKbdHint() {
    const hint = byId("command-kbd-hint");
    const input = byId("command-input");
    if (!hint || !input) return;
    hint.classList.toggle("command-kbd-hidden", input.value.length > 0);
  }

  // -------- Navigation & Modes --------
  function setActiveTab(tabName) {
    const valid = ["activity", "models", "commands", "settings"];
    const next = valid.includes(tabName) ? tabName : "activity";
    state.activeTab = next;

    document.querySelectorAll(".nav-item").forEach((btn) => {
      const active = btn.getAttribute("data-tab") === next;
      btn.classList.toggle("active", active);
      btn.setAttribute("aria-selected", active ? "true" : "false");
    });

    valid.forEach((name) => {
      const panel = byId("panel-" + name);
      if (panel) panel.classList.toggle("active", name === next);
    });

    const titleEl = byId("view-title");
    if (titleEl) titleEl.textContent = TAB_TITLES[next] || "Activity";
  }

  function setSettingsSection(sectionName) {
    const valid = ["voice", "hotkeys", "audio", "reasoning", "folders", "general", "diagnostics"];
    const next = valid.includes(sectionName) ? sectionName : "voice";
    state.activeSettingsSection = next;

    document.querySelectorAll(".subnav-item").forEach((btn) => {
      btn.classList.toggle("active", btn.getAttribute("data-section") === next);
    });
    document.querySelectorAll(".settings-section").forEach((panel) => {
      panel.classList.toggle("active", panel.getAttribute("data-section-panel") === next);
    });
  }

  function setHealthPopoverOpen(open) {
    const next = Boolean(open);
    state.healthPopoverOpen = next;
    const pop = byId("health-popover");
    const btn = byId("btn-health-toggle");
    if (pop) pop.classList.toggle("hidden", !next);
    if (btn) btn.setAttribute("aria-expanded", next ? "true" : "false");
  }

  function applyCompactMode(compact) {
    const wasCompact = document.body.classList.contains("compact");
    const isCompact = Boolean(compact);
    if (wasCompact === isCompact) return;

    if (isCompact) {
      state.previousFocusBeforeCompact = document.activeElement instanceof HTMLElement
        ? document.activeElement
        : null;
      setHealthPopoverOpen(false);
      stopHotkeyRecording(false);
    }

    document.body.classList.toggle("compact", isCompact);

    const btn = byId("btn-compact");
    const label = byId("btn-compact-label");
    if (btn) btn.setAttribute("aria-pressed", isCompact ? "true" : "false");
    if (label) label.textContent = isCompact ? "Expand" : "Compact";

    if (isCompact) {
      window.setTimeout(() => focusCommandInput(), 0);
    } else if (state.previousFocusBeforeCompact && state.previousFocusBeforeCompact.isConnected) {
      const target = state.previousFocusBeforeCompact;
      state.previousFocusBeforeCompact = null;
      window.setTimeout(() => {
        try {
          target.focus();
        } catch (_err) {
          focusCommandInput();
        }
      }, 0);
    }
  }

  // -------- Hotkey Recorder --------
  function formatKeyEventToHotkey(evt) {
    const key = evt.key;
    if (!key || ["Control", "Shift", "Alt", "Meta"].includes(key)) {
      return null;
    }

    const parts = [];
    if (evt.ctrlKey) parts.push("Ctrl");
    if (evt.shiftKey) parts.push("Shift");
    if (evt.altKey) parts.push("Alt");
    if (evt.metaKey) parts.push("Win");

    let keyName = key;
    if (key === " " || evt.code === "Space") {
      keyName = "Space";
    } else if (key === "Escape") {
      keyName = "Escape";
    } else if (key.length === 1) {
      keyName = key.toUpperCase();
    } else if (/^F\d{1,2}$/i.test(key)) {
      keyName = key.toUpperCase();
    } else if (key === "ArrowUp") {
      keyName = "Up";
    } else if (key === "ArrowDown") {
      keyName = "Down";
    } else if (key === "ArrowLeft") {
      keyName = "Left";
    } else if (key === "ArrowRight") {
      keyName = "Right";
    }

    parts.push(keyName);
    return parts.join("+");
  }

  function stopHotkeyRecording(restoreValue) {
    const id = state.recordingTargetId;
    if (!id) return;
    state.recordingTargetId = null;
    const input = byId(id);
    if (input) {
      input.classList.remove("recording");
      input.readOnly = false;
      if (restoreValue && input.dataset.prevValue !== undefined) {
        input.value = input.dataset.prevValue;
      }
      delete input.dataset.prevValue;
    }
    document.querySelectorAll(".hotkey-record-btn").forEach((btn) => {
      if (btn.getAttribute("data-hk-target") === id) {
        btn.classList.remove("is-recording");
        btn.textContent = "Record";
      }
    });
  }

  function startHotkeyRecording(targetId) {
    if (state.recordingTargetId === targetId) {
      stopHotkeyRecording(true);
      return;
    }
    stopHotkeyRecording(true);
    const input = byId(targetId);
    if (!input) return;
    state.recordingTargetId = targetId;
    input.dataset.prevValue = input.value;
    input.value = "Press shortcut…";
    input.classList.add("recording");
    input.readOnly = true;
    input.focus();
    document.querySelectorAll(".hotkey-record-btn").forEach((btn) => {
      if (btn.getAttribute("data-hk-target") === targetId) {
        btn.classList.add("is-recording");
        btn.textContent = "Listening…";
      }
    });
  }

  // -------- Rendering: Header, Rail & Health Popover --------
  function setPopoverRow(id, rowState, valueText, tooltip) {
    const row = byId(id);
    if (!row) return;
    row.setAttribute("data-state", rowState);
    const valEl = row.querySelector(".hp-val");
    if (valEl) valEl.textContent = valueText;
    if (tooltip) row.title = tooltip;
  }

  function renderHeaderAndHealth(payload) {
    const snap = payload.snapshot || {};
    const diag = snap.diagnostics || {};
    const privacy = snap.privacy || {};
    const tts = snap.tts_status || {};
    const uiPhase = resolveUiPhase(snap);
    const isListening = Boolean(snap.listening);
    const canCancel = isCancellablePhase(snap, uiPhase);

    document.body.setAttribute("data-phase", uiPhase);
    updateMicMode(snap, uiPhase);

    const statusLabel = byId("status-label");
    if (statusLabel) {
      statusLabel.textContent = snap.loading_model_label
        ? "Loading model"
        : (PHASE_LABELS[uiPhase] || "Idle");
    }

    const loadingChip = byId("loading-model-chip");
    if (loadingChip) {
      const hasLoad = Boolean(snap.loading_model_label);
      loadingChip.classList.toggle("hidden", !hasLoad);
      if (hasLoad) loadingChip.textContent = snap.loading_model_label;
    }

    const listenBtn = byId("btn-listen");
    const listenLabel = byId("btn-listen-label");
    const compactListenBtn = byId("btn-compact-listen");
    if (listenBtn) listenBtn.classList.toggle("listening-active", isListening);
    if (listenLabel) listenLabel.textContent = isListening ? "Stop" : "Start";
    if (compactListenBtn) compactListenBtn.classList.toggle("listening-active", isListening);

    const cancelBtn = byId("btn-cancel");
    const compactCancelBtn = byId("btn-compact-cancel");
    if (cancelBtn) {
      cancelBtn.disabled = !canCancel;
      cancelBtn.title = canCancel ? "Cancel active operation" : "Nothing active to cancel";
    }
    if (compactCancelBtn) {
      compactCancelBtn.disabled = !canCancel;
      compactCancelBtn.title = canCancel ? "Cancel active operation" : "Nothing active to cancel";
    }

    // Privacy indicators
    const incognito = Boolean(privacy.browser_incognito);
    const localOnly = privacy.local_only_inference !== false;
    const mode = incognito ? "incognito" : (localOnly ? "local" : "hybrid");
    const railPriv = byId("rail-privacy-label");
    const railPrivText = byId("rail-privacy-text");
    if (railPriv) railPriv.setAttribute("data-mode", mode);
    if (railPrivText) {
      railPrivText.textContent = incognito ? "Incognito" : (localOnly ? "Local" : "Hybrid");
    }

    // Health rows inside popover
    const micOk = Boolean(diag.mic_ready);
    setPopoverRow(
      "hp-mic",
      micOk ? "ok" : "err",
      micOk ? "Ready" : "Unavailable",
      diag.mic_status || (micOk ? "Microphone ready" : "Microphone unavailable")
    );

    const sttOk = Boolean(diag.stt_ready);
    setPopoverRow(
      "hp-stt",
      sttOk ? "ok" : "warn",
      sttOk ? "Ready" : "Missing",
      diag.stt_status || "Local ONNX speech recognition"
    );

    const reasoningRow = byId("hp-reasoning");
    if (reasoningRow) {
      const nameEl = reasoningRow.querySelector(".hp-name");
      if (nameEl) nameEl.textContent = diag.reasoning_backend === "llama_server" ? "GGUF Server" : "Ollama";
    }
    let reasoningIssue = "";
    if (snap.loading_model_label) {
      setPopoverRow("hp-reasoning", "loading", "Loading…", snap.loading_model_label);
    } else if (!diag.reasoning_enabled) {
      setPopoverRow("hp-reasoning", "neutral", "Disabled", diag.reasoning_status || "Reasoning disabled");
    } else if (diag.reasoning_ready) {
      setPopoverRow("hp-reasoning", "ok", diag.reasoning_model || "Ready", diag.reasoning_status || "Reasoning ready");
    } else if (diag.ollama_daemon_running) {
      setPopoverRow("hp-reasoning", "warn", "Model idle", diag.reasoning_status || "Ollama running");
      reasoningIssue = "Model idle";
    } else {
      const bLabel = diag.reasoning_backend === "llama_server" ? "GGUF offline" : "Ollama offline";
      setPopoverRow("hp-reasoning", "warn", "Offline", diag.reasoning_status || bLabel);
      reasoningIssue = bLabel;
    }

    if (diag.chrome_bridge_connected) {
      setPopoverRow("hp-chrome", "ok", "Connected", diag.chrome_bridge_status || "Chrome bridge connected");
    } else if (diag.chrome_manifest_present) {
      setPopoverRow("hp-chrome", "warn", "Standby", diag.chrome_bridge_status || "Manifest present, waiting for browser");
    } else {
      setPopoverRow("hp-chrome", "neutral", "Not linked", diag.chrome_bridge_status || "Native messaging manifest absent");
    }

    const appsCount = Number.isFinite(diag.registered_apps_count) ? diag.registered_apps_count : 0;
    const foldersCount = Number.isFinite(diag.registered_folders_count) ? diag.registered_folders_count : 0;
    setPopoverRow(
      "hp-apps",
      appsCount > 0 ? "ok" : "neutral",
      appsCount + " apps · " + foldersCount + " dirs",
      Array.isArray(diag.app_names_sample) && diag.app_names_sample.length
        ? "Sample: " + diag.app_names_sample.slice(0, 6).join(", ")
        : "Registered desktop apps and folders"
    );

    const ttsState = tts.state || "Idle";
    const ttsLabel = tts.muted ? "Muted" : ttsState;
    const ttsRowState = tts.muted ? "warn" : (ttsState === "Speaking" ? "loading" : "ok");
    setPopoverRow(
      "hp-tts",
      ttsRowState,
      ttsLabel,
      "Offline TTS · rate " + (tts.rate ?? 0) + " · vol " + (tts.volume ?? 100) + "%"
    );

    // Summary trigger on rail footer
    const trigger = byId("btn-health-toggle");
    const triggerLabel = byId("health-trigger-label");
    let healthState = "ok";
    let healthSummary = "All systems ready";
    if (snap.loading_model_label) {
      healthState = "loading";
      healthSummary = "Loading model…";
    } else if (!micOk) {
      healthState = "err";
      healthSummary = "Mic unavailable";
    } else if (!sttOk) {
      healthState = "warn";
      healthSummary = "Speech missing";
    } else if (reasoningIssue) {
      healthState = "warn";
      healthSummary = reasoningIssue;
    }
    if (trigger) {
      trigger.setAttribute("data-state", healthState);
      trigger.title = "System health: " + healthSummary;
    }
    if (triggerLabel) triggerLabel.textContent = healthSummary;

    const privBanner = byId("hp-privacy-text");
    const privBox = privBanner?.parentElement;
    if (privBox) privBox.setAttribute("data-mode", mode);
    if (privBanner) {
      const parts = [
        localOnly ? "Local-only inference" : "Hybrid inference reported",
        privacy.screen_capture_on_demand_only !== false ? "On-demand capture" : "Capture active",
      ];
      if (incognito) parts.push("Incognito");
      privBanner.textContent = parts.join(" · ");
    }

    const buildEl = byId("popover-build");
    if (buildEl) {
      buildEl.textContent = payload.build_id || (diag.version ? "v" + diag.version : "VCA");
    }
    const hpHotkeys = byId("hp-hotkeys");
    if (hpHotkeys && snap.hotkeys_summary) {
      hpHotkeys.textContent = snap.hotkeys_summary;
    }
    const emptyHint = byId("empty-hint");
    if (emptyHint && state.settingsDraft?.push_to_talk) {
      emptyHint.textContent = "Press " + state.settingsDraft.push_to_talk + " to speak, hit Ctrl+K to type a command, or start with a quick action.";
    }
  }

  // -------- Rendering: Command Telemetry & Confirmation --------
  function renderCommandCenter(payload) {
    const snap = payload.snapshot || {};
    const uiPhase = resolveUiPhase(snap);

    const heard = (snap.live_transcript || "").trim();
    const intent = (snap.interpreted_command || "").trim();
    const targetRaw = (snap.selected_target || "").trim();
    const target = targetRaw && targetRaw !== "None" ? targetRaw : "";

    let resultText = "";
    let resultCls = "";
    if (snap.last_error) {
      resultText = snap.last_error;
      resultCls = "error-text";
    } else if (snap.current_step && snap.current_step !== "Idle") {
      resultText = snap.current_step;
      if (uiPhase === "completed") resultCls = "ok-text";
    }

    const telRow = byId("telemetry-row");
    const showAny = Boolean(heard || intent || resultText || target || uiPhase !== "idle");
    if (telRow) telRow.classList.toggle("hidden", !showAny);

    const setCell = (cellId, valId, text, cls) => {
      const cell = byId(cellId);
      const val = byId(valId);
      if (!cell || !val) return;
      const visible = Boolean(text);
      cell.classList.toggle("hidden", !visible);
      if (visible) {
        val.textContent = text;
        val.title = text;
        val.className = "tel-val" + (cls ? " " + cls : "");
      }
    };

    setCell("tel-cell-heard", "tel-heard", heard, "");
    setCell("tel-cell-intent", "tel-intent", intent, "");
    setCell("tel-cell-result", "tel-result", resultText, resultCls);
    setCell("tel-cell-target", "selected-target", target, "");

    const banner = byId("confirmation-banner");
    const pending = snap.pending_confirmation || null;
    if (banner) {
      const wasHidden = banner.classList.contains("hidden");
      banner.classList.toggle("hidden", !pending);
      if (pending) {
        byId("confirm-summary").textContent = pending.summary || pending.reason || "Please confirm this action.";
        byId("confirm-action").textContent = pending.proposed_action || "—";
        byId("confirm-app").textContent = pending.target_app || "—";
        byId("confirm-window").textContent = pending.target_window || "—";
        if (wasHidden) {
          banner.focus();
        }
      }
    }
  }

  // -------- Rendering: Activity Timeline --------
  function parseClarificationOptions(text) {
    if (!text) return [];
    const results = [];
    const seen = new Set();
    const regex = /(?:^|[\s(])([1-8])\.\s+['"]?([^'",;\n]+?)['"]?(?=\s+[1-8]\.|[,;\n]|$)/g;
    let match;
    while ((match = regex.exec(text)) !== null) {
      const num = match[1];
      const label = match[2].trim().replace(/\.$/, "");
      if (!seen.has(num) && label.length > 0 && label.length <= 64) {
        seen.add(num);
        results.push({ num, label });
      }
      if (results.length >= 8) break;
    }
    return results;
  }

  function renderActivity(payload) {
    const snap = payload.snapshot || {};
    const workflowEl = byId("workflow-summary");
    const stepEl = byId("workflow-step");
    if (workflowEl) workflowEl.textContent = snap.current_workflow || "None";
    if (stepEl) stepEl.textContent = snap.current_step || "Idle";

    const errList = Array.isArray(snap.recent_errors) ? snap.recent_errors : [];
    const errDot = byId("nav-error-dot");
    if (errDot) {
      errDot.classList.toggle("hidden", errList.length === 0);
      errDot.title = errList.length + (errList.length === 1 ? " recent error" : " recent errors");
    }

    const entries = Array.isArray(snap.recent_activity) ? snap.recent_activity : [];
    const feed = byId("activity-feed");
    const empty = byId("activity-empty");
    const scroll = byId("activity-scroll");
    if (!feed || !empty) return;

    const lastEntry = entries[entries.length - 1];
    const sig = entries.length + "|" + (lastEntry?.seq ?? "") + "|" + (lastEntry?.text ?? "") + "|" + (payload.error_category || "");
    if (sig === state.lastActivitySig) return;
    state.lastActivitySig = sig;

    if (entries.length === 0) {
      empty.classList.remove("hidden");
      clearNode(feed);
      return;
    }

    const prevScrollTop = scroll ? scroll.scrollTop : 0;
    const pinnedToTop = prevScrollTop <= 24;

    empty.classList.add("hidden");

    const frag = document.createDocumentFragment();
    const reversed = entries.slice().reverse();
    const errCategory = payload.error_category || null;

    reversed.forEach((entry, idx) => {
      const kind = phaseToKind(entry.phase);
      const row = el("article", "activity-row");
      row.setAttribute("data-kind", kind);

      const head = el("div", "activity-head");
      const headLeft = el("div", "activity-head-left");

      const phaseStr = typeof entry.phase === "string" ? entry.phase.toLowerCase() : "idle";
      const tag = el("span", "phase-tag");
      tag.appendChild(el("span", "phase-tag-dot"));
      tag.appendChild(el("span", "", PHASE_LABELS[phaseStr] || phaseStr));
      headLeft.appendChild(tag);

      if (kind === "failed" && errCategory && idx === 0) {
        headLeft.appendChild(el("span", "activity-err-cat", errCategory));
      }

      if (entry.seq !== undefined && entry.seq !== null) {
        headLeft.appendChild(el("span", "activity-seq", "#" + entry.seq));
      }
      head.appendChild(headLeft);

      // Copy button on EVERY activity row (completed, failed, clarification, progress, cancelled)
      const rowText = entry.text || "";
      if (rowText) {
        const copyBtn = el("button", "copy-row-btn");
        copyBtn.type = "button";
        copyBtn.title = "Copy message";
        copyBtn.appendChild(makeSvgCopyIcon());
        copyBtn.appendChild(el("span", "", "Copy"));
        copyBtn.addEventListener("click", () => {
          copyText(rowText, kind === "failed" ? "Error copied" : "Entry copied");
        });
        head.appendChild(copyBtn);
      }

      row.appendChild(head);
      row.appendChild(el("p", "activity-text", rowText));

      if (kind === "clarification") {
        const options = parseClarificationOptions(rowText);
        if (options.length > 0) {
          const choicesWrap = el("div", "clarification-choices");
          options.forEach((opt) => {
            const btn = el("button", "choice-btn");
            btn.type = "button";
            btn.appendChild(el("span", "choice-num", opt.num + "."));
            btn.appendChild(document.createTextNode(opt.label));
            btn.title = "Select option " + opt.num;
            btn.addEventListener("click", () => submitCommand("Select " + opt.num));
            choicesWrap.appendChild(btn);
          });
          row.appendChild(choicesWrap);
        }
      }

      frag.appendChild(row);
    });

    clearNode(feed);
    feed.appendChild(frag);
    if (scroll) {
      scroll.scrollTop = pinnedToTop ? 0 : prevScrollTop;
    }
  }

  // -------- Rendering: Models --------
  function renderModels(payload) {
    const snap = payload.snapshot || {};
    const diag = snap.diagnostics || {};
    const models = Array.isArray(diag.models) ? diag.models : [];

    const navCount = byId("nav-models-count");
    if (navCount) navCount.textContent = String(models.length);

    const summaryEl = byId("models-summary");
    if (summaryEl) {
      const loaded = models.filter((m) => m.is_loaded).length;
      summaryEl.textContent = models.length === 0
        ? "No models discovered"
        : models.length + " discovered · " + loaded + " loaded";
    }

    const loadBanner = byId("models-loading-banner");
    const loadText = byId("models-loading-text");
    if (loadBanner && loadText) {
      const loadingLabel = snap.loading_model_label || "";
      loadBanner.classList.toggle("hidden", !loadingLabel);
      if (loadingLabel) loadText.textContent = "Loading " + loadingLabel + "…";
    }

    const sig = JSON.stringify(models);
    if (sig === state.lastModelsSig) return;
    state.lastModelsSig = sig;

    const groupsEl = byId("models-groups");
    const emptyEl = byId("models-empty");
    if (!groupsEl || !emptyEl) return;

    clearNode(groupsEl);
    if (models.length === 0) {
      emptyEl.classList.remove("hidden");
      return;
    }
    emptyEl.classList.add("hidden");

    const groups = [
      { kind: "speech", title: "Speech ONNX" },
      { kind: "ollama", title: "Ollama" },
      { kind: "gguf", title: "GGUF Local" },
    ];

    groups.forEach((group) => {
      const items = models.filter((m) => m.kind === group.kind);
      if (items.length === 0) return;

      const section = el("div", "model-group");
      const head = el("div", "model-group-head");
      head.appendChild(el("span", "model-group-title", group.title));
      head.appendChild(el("span", "model-group-count", items.length + (items.length === 1 ? " model" : " models")));
      section.appendChild(head);

      const table = el("div", "model-table");
      items.forEach((m) => {
        const row = el("div", "model-row");

        const info = el("div", "model-info");
        info.appendChild(el("div", "model-name", m.display_name || m.id));
        if (m.id && m.id !== m.display_name) {
          info.appendChild(el("div", "model-sub", m.id));
        }
        if (m.detail) {
          info.appendChild(el("div", "model-detail", m.detail));
        }
        row.appendChild(info);

        let stKey = "idle";
        let stLabel = m.kind === "gguf" ? "On disk" : "Installed";
        if (m.is_loading) {
          stKey = "loading";
          stLabel = "Loading…";
        } else if (m.is_loaded) {
          stKey = "active";
          stLabel = "Active";
        } else if (m.is_configured) {
          stKey = "configured";
          stLabel = "Configured";
        }
        const status = el("div", "model-status");
        status.setAttribute("data-st", stKey);
        status.appendChild(el("span", "model-status-dot"));
        status.appendChild(el("span", "", stLabel));
        row.appendChild(status);

        row.appendChild(el("div", "model-size", m.size_label || "—"));

        const actions = el("div", "model-actions");
        if (m.is_loaded) {
          const offloadBtn = el("button", "btn btn-xs btn-ghost", "Offload");
          offloadBtn.type = "button";
          offloadBtn.disabled = Boolean(m.is_loading);
          offloadBtn.addEventListener("click", () => {
            postIpc({ type: "offload_model", kind: m.kind, id: m.id, persist: false });
          });
          actions.appendChild(offloadBtn);
        }

        const inUse = Boolean(m.is_configured && m.is_loaded);
        const useBtn = el(
          "button",
          "btn btn-xs " + (inUse ? "btn-ghost" : "btn-primary"),
          m.is_loading ? "Loading…" : (inUse ? "In Use" : "Use")
        );
        useBtn.type = "button";
        useBtn.disabled = Boolean(m.is_loading || inUse);
        useBtn.addEventListener("click", () => {
          postIpc({ type: "activate_model", kind: m.kind, id: m.id, persist: true });
        });
        actions.appendChild(useBtn);

        row.appendChild(actions);
        table.appendChild(row);
      });

      section.appendChild(table);
      groupsEl.appendChild(section);
    });
  }

  // -------- Rendering: Commands (Fuzzy Search + Reused Pills + Full Cache Signature) --------
  function computeCatalogSig(catalog) {
    let sig = String(catalog.length);
    for (let i = 0; i < catalog.length; i += 1) {
      const item = catalog[i];
      sig += "\x1f" + (item.category || "") + "\x1e" + (item.phrase || "") + "\x1e" + (item.description || "");
    }
    return sig;
  }

  function fuzzyScore(haystack, needle) {
    if (!needle) return 1;
    const h = haystack.toLowerCase();
    const n = needle.toLowerCase();
    const exactIdx = h.indexOf(n);
    if (exactIdx !== -1) {
      return exactIdx === 0 ? 120 : (80 - Math.min(exactIdx, 40));
    }
    let hi = 0;
    let ni = 0;
    let score = 0;
    let consecutive = 0;
    while (hi < h.length && ni < n.length) {
      if (h[hi] === n[ni]) {
        consecutive += 1;
        score += 2 + Math.min(consecutive, 5);
        ni += 1;
      } else {
        consecutive = 0;
      }
      hi += 1;
    }
    return ni === n.length ? score : 0;
  }

  function syncCommandCategoryPills(categories) {
    const catsWrap = byId("commands-categories");
    if (!catsWrap) return;

    const keysSig = categories.join("\x1f");
    if (keysSig !== state.commandPillKeysSig) {
      state.commandPillKeysSig = keysSig;
      const keep = new Set(categories);

      state.commandPillMap.forEach((btn, key) => {
        if (!keep.has(key)) {
          if (btn.parentNode) btn.parentNode.removeChild(btn);
          state.commandPillMap.delete(key);
        }
      });

      categories.forEach((cat) => {
        let btn = state.commandPillMap.get(cat);
        if (!btn) {
          btn = el("button", "filter-pill", cat);
          btn.type = "button";
          btn.setAttribute("data-category", cat);
          btn.addEventListener("click", () => {
            if (state.commandCategory === cat) return;
            state.commandCategory = cat;
            renderCommands(true);
          });
          state.commandPillMap.set(cat, btn);
        }
        catsWrap.appendChild(btn);
      });
    }

    state.commandPillMap.forEach((btn, key) => {
      const isActive = key === state.commandCategory;
      btn.classList.toggle("active", isActive);
      btn.setAttribute("aria-pressed", isActive ? "true" : "false");
    });
  }

  function renderCommands(force) {
    const catalog = state.commandCatalog;
    const sig = computeCatalogSig(catalog);
    if (!force && sig === state.lastCatalogSig) return;
    state.lastCatalogSig = sig;

    const navCount = byId("nav-commands-count");
    if (navCount) {
      navCount.textContent = String(catalog.length);
      navCount.classList.toggle("hidden", catalog.length === 0);
    }

    const categories = ["All"];
    for (let i = 0; i < catalog.length; i += 1) {
      const c = (catalog[i].category || "General").trim();
      if (c && !categories.includes(c)) categories.push(c);
    }
    if (!categories.includes(state.commandCategory)) {
      state.commandCategory = "All";
    }
    syncCommandCategoryPills(categories);

    const q = state.commandSearch.trim();
    const scored = [];
    for (let i = 0; i < catalog.length; i += 1) {
      const item = catalog[i];
      const cat = (item.category || "General").trim();
      if (state.commandCategory !== "All" && cat !== state.commandCategory) continue;
      if (!q) {
        scored.push({ item, cat, score: 1 });
        continue;
      }
      const pScore = fuzzyScore(item.phrase || "", q) * 1.6;
      const dScore = fuzzyScore(item.description || "", q);
      const cScore = fuzzyScore(cat, q) * 0.8;
      const best = Math.max(pScore, dScore, cScore);
      if (best > 0) scored.push({ item, cat, score: best });
    }
    if (q) {
      scored.sort((a, b) => b.score - a.score);
    }

    const listEl = byId("commands-list");
    const emptyEl = byId("commands-empty");
    if (!listEl || !emptyEl) return;

    clearNode(listEl);
    if (scored.length === 0) {
      emptyEl.classList.remove("hidden");
      return;
    }
    emptyEl.classList.add("hidden");

    const frag = document.createDocumentFragment();
    scored.forEach(({ item, cat }) => {
      const row = el("div", "command-row");
      row.title = "Click to insert into command bar";
      row.addEventListener("click", () => insertCommandText(item.phrase || ""));

      const main = el("div", "command-row-main");
      const top = el("div", "command-row-top");
      top.appendChild(el("span", "command-phrase", item.phrase || ""));
      top.appendChild(el("span", "command-cat", cat));
      main.appendChild(top);
      if (item.description) {
        main.appendChild(el("div", "command-desc", item.description));
      }
      row.appendChild(main);

      const runBtn = el("button", "btn btn-xs btn-run", "Run");
      runBtn.type = "button";
      runBtn.title = "Run command immediately";
      runBtn.addEventListener("click", (evt) => {
        evt.stopPropagation();
        submitCommand(item.phrase || "");
      });
      row.appendChild(runBtn);

      frag.appendChild(row);
    });
    listEl.appendChild(frag);
  }

  // -------- Settings Binding & TTS Voice Filtering --------
  const TEXT_FIELDS = [
    "push_to_talk", "cancel_hotkey", "finish_dictation",
    "preferred_audio_device", "audio_sample_rate", "vad_threshold",
    "reasoning_backend", "ollama_model", "gguf_model_path",
    "ctx_size", "max_tokens", "request_timeout_ms", "ollama_keep_alive",
    "default_browser", "log_level", "response_style",
    "tts_engine", "tts_voice",
    "new_folder_name", "new_folder_path",
  ];
  const BOOL_FIELDS = [
    "reasoning_enabled", "auto_start_ollama",
    "start_minimized", "launch_on_windows_startup", "clipboard_history_enabled",
  ];
  const NUM_FIELDS = ["tts_rate", "tts_volume"];

  function normalizeEngine(raw) {
    const e = String(raw || "").trim().toLowerCase();
    if (e === "kokoro") return "kokoro";
    if (e === "sapi") return "sapi";
    return "onecore";
  }

  function renderTtsVoiceControl(forceResetIfInvalid) {
    const engineEl = byId("s-tts_engine");
    const selectEl = byId("s-tts_voice-select");
    const inputEl = byId("s-tts_voice");
    const labelEl = byId("lbl-tts-voice");
    if (!engineEl || !selectEl || !inputEl) return;

    const engine = normalizeEngine(engineEl.value);
    const matching = state.availableTtsVoices.filter((v) => {
      if (!v || typeof v !== "object") return false;
      const ve = String(v.engine || "").trim().toLowerCase();
      if (engine === "onecore") return ve === "onecore" || ve === "auto" || ve === "";
      return ve === engine;
    });

    const currentVoice = inputEl.value || "";

    if (matching.length === 0) {
      selectEl.classList.add("hidden");
      inputEl.classList.remove("hidden");
      if (labelEl) labelEl.setAttribute("for", "s-tts_voice");
      return;
    }

    selectEl.classList.remove("hidden");
    inputEl.classList.add("hidden");
    if (labelEl) labelEl.setAttribute("for", "s-tts_voice-select");

    const sig = engine + "|" + currentVoice + "|" + matching.map((v) => v.id + ":" + v.label + ":" + (v.language || "")).join("\x1f");
    if (sig !== state.lastVoicesSig) {
      state.lastVoicesSig = sig;
      clearNode(selectEl);

      const defaultOpt = document.createElement("option");
      defaultOpt.value = "";
      defaultOpt.textContent = "System default";
      selectEl.appendChild(defaultOpt);

      let found = currentVoice === "";
      matching.forEach((v) => {
        const opt = document.createElement("option");
        opt.value = String(v.id || "");
        opt.textContent = v.language ? (v.label + " (" + v.language + ")") : String(v.label || v.id);
        if (opt.value === currentVoice) found = true;
        selectEl.appendChild(opt);
      });

      if (!found && currentVoice && !forceResetIfInvalid) {
        const customOpt = document.createElement("option");
        customOpt.value = currentVoice;
        customOpt.textContent = currentVoice + " (custom)";
        selectEl.appendChild(customOpt);
        found = true;
      }

      if (found) {
        selectEl.value = currentVoice;
      } else {
        selectEl.value = "";
        inputEl.value = "";
      }
    }
  }

  function updateRangeReadouts() {
    const rateEl = byId("s-tts_rate");
    const rateVal = byId("val-tts_rate");
    if (rateEl && rateVal) {
      const n = Number(rateEl.value);
      rateVal.textContent = (n > 0 ? "+" : "") + n;
    }
    const volEl = byId("s-tts_volume");
    const volVal = byId("val-tts_volume");
    if (volEl && volVal) {
      volVal.textContent = String(volEl.value) + "%";
    }
  }

  function setInlineSettingsMsg(level, text) {
    const msg = byId("settings-inline-msg");
    if (!msg) return;
    if (!text) {
      msg.textContent = "";
      msg.classList.add("hidden");
      msg.removeAttribute("data-level");
      return;
    }
    msg.textContent = text;
    msg.title = text;
    msg.setAttribute("data-level", level || "error");
    msg.classList.remove("hidden");
  }

  function updateSettingsDirtyUi() {
    const dirtyDot = byId("nav-dirty-dot");
    const statusLabel = byId("settings-status-label");
    const discardBtn = byId("btn-discard-settings");
    const saveBtn = byId("btn-save-settings");
    const anyDirty = state.settingsDirty || state.aliasesDirty;

    if (dirtyDot) dirtyDot.classList.toggle("hidden", !anyDirty);
    if (discardBtn) discardBtn.classList.toggle("hidden", !state.settingsDirty);
    if (saveBtn) saveBtn.disabled = state.awaitingSaveAck;

    if (statusLabel) {
      if (state.awaitingSaveAck) {
        statusLabel.textContent = "Saving…";
        statusLabel.setAttribute("data-state", "saving");
      } else if (state.settingsDirty) {
        statusLabel.textContent = "Unsaved changes";
        statusLabel.setAttribute("data-state", "dirty");
      } else {
        statusLabel.textContent = "Synced";
        statusLabel.setAttribute("data-state", "synced");
      }
    }
  }

  function populateSettingsForm(draft) {
    if (!draft) return;
    TEXT_FIELDS.forEach((key) => {
      const node = byId("s-" + key);
      if (!node) return;
      if (key === "tts_engine") {
        node.value = normalizeEngine(draft[key]);
      } else {
        node.value = draft[key] !== undefined && draft[key] !== null ? String(draft[key]) : "";
      }
    });
    BOOL_FIELDS.forEach((key) => {
      const node = byId("s-" + key);
      if (node) node.checked = Boolean(draft[key]);
    });
    NUM_FIELDS.forEach((key) => {
      const node = byId("s-" + key);
      if (node && draft[key] !== undefined && draft[key] !== null) {
        node.value = String(draft[key]);
      }
    });
    state.lastVoicesSig = "";
    renderTtsVoiceControl(false);
    updateRangeReadouts();
  }

  function collectSettingsDraft() {
    const draft = {};
    TEXT_FIELDS.forEach((key) => {
      const node = byId("s-" + key);
      draft[key] = node ? String(node.value) : "";
    });
    BOOL_FIELDS.forEach((key) => {
      const node = byId("s-" + key);
      draft[key] = node ? Boolean(node.checked) : false;
    });
    draft.tts_rate = Math.round(Number(byId("s-tts_rate")?.value ?? 0));
    draft.tts_volume = Math.round(Number(byId("s-tts_volume")?.value ?? 100));
    return draft;
  }

  function saveSettingsNow() {
    if (state.awaitingSaveAck) return;
    const draft = collectSettingsDraft();
    state.awaitingSaveAck = true;
    setInlineSettingsMsg(null, "");
    updateSettingsDirtyUi();
    const sent = postIpc({ type: "save_settings", draft });
    if (!sent) {
      state.awaitingSaveAck = false;
      setInlineSettingsMsg("error", "Unable to reach VCA host.");
      updateSettingsDirtyUi();
    }
  }

  function renderAudioDeviceDatalist(diag) {
    const devices = Array.isArray(diag?.audio_devices) ? diag.audio_devices : [];
    const sig = devices.join("\x1f");
    if (sig === state.lastDevicesSig) return;
    state.lastDevicesSig = sig;
    const dl = byId("audio-devices-list");
    if (!dl) return;
    clearNode(dl);
    devices.forEach((dev) => {
      const opt = document.createElement("option");
      opt.value = dev;
      dl.appendChild(opt);
    });
  }

  // -------- Command Aliases Editor --------
  function setAliasInlineMsg(level, text) {
    const msg = byId("alias-inline-msg");
    if (!msg) return;
    if (!text) {
      msg.textContent = "";
      msg.classList.add("hidden");
      msg.removeAttribute("data-level");
      return;
    }
    msg.textContent = text;
    msg.setAttribute("data-level", level || "error");
    msg.classList.remove("hidden");
  }

  function renderAliases(force) {
    const entries = Object.entries(state.aliasesDraft || {}).sort((a, b) => a[0].localeCompare(b[0]));
    const countEl = byId("aliases-count");
    const resetBtn = byId("btn-discard-aliases");
    const saveBtn = byId("btn-save-aliases");

    if (countEl) countEl.textContent = entries.length + " / " + MAX_ALIASES;
    if (resetBtn) resetBtn.classList.toggle("hidden", !state.aliasesDirty);
    if (saveBtn) {
      saveBtn.disabled = state.awaitingAliasesAck;
      saveBtn.textContent = state.awaitingAliasesAck ? "Saving…" : "Save Aliases";
    }

    const sig = entries.map(([k, v]) => k + "\x1e" + v).join("\x1f");
    if (!force && sig === state.lastAliasesSig) return;
    state.lastAliasesSig = sig;

    const listEl = byId("aliases-list");
    const emptyEl = byId("aliases-empty");
    if (!listEl || !emptyEl) return;

    clearNode(listEl);
    emptyEl.classList.toggle("hidden", entries.length > 0);

    const frag = document.createDocumentFragment();
    entries.forEach(([trigger, target]) => {
      const row = el("div", "alias-row");
      const trigEl = el("span", "alias-trigger", trigger);
      trigEl.title = trigger;
      const targetEl = el("span", "alias-target", target);
      targetEl.title = target;

      const delBtn = el("button", "btn btn-xs btn-ghost btn-cancel-hover", "Remove");
      delBtn.type = "button";
      delBtn.addEventListener("click", () => {
        delete state.aliasesDraft[trigger];
        state.aliasesDirty = true;
        setAliasInlineMsg(null, "");
        updateSettingsDirtyUi();
        renderAliases(true);
      });

      row.appendChild(trigEl);
      row.appendChild(el("span", "alias-arrow", "→"));
      row.appendChild(targetEl);
      row.appendChild(delBtn);
      frag.appendChild(row);
    });
    listEl.appendChild(frag);
  }

  function addAliasFromInputs() {
    const trigInput = byId("alias-new-trigger");
    const targInput = byId("alias-new-target");
    if (!trigInput || !targInput) return;

    const trigger = trigInput.value.trim().toLowerCase();
    const target = targInput.value.trim();
    if (!trigger || !target) {
      setAliasInlineMsg("error", "Enter both a trigger phrase and a target command.");
      return;
    }
    if (!Object.prototype.hasOwnProperty.call(state.aliasesDraft, trigger) && Object.keys(state.aliasesDraft).length >= MAX_ALIASES) {
      setAliasInlineMsg("error", "Maximum of " + MAX_ALIASES + " command aliases reached.");
      return;
    }
    state.aliasesDraft[trigger] = target;
    state.aliasesDirty = true;
    trigInput.value = "";
    targInput.value = "";
    setAliasInlineMsg(null, "");
    updateSettingsDirtyUi();
    renderAliases(true);
    trigInput.focus();
  }

  // -------- Diagnostics & Privacy --------
  function renderDiagnosticsAndPrivacy(payload) {
    const snap = payload.snapshot || {};
    const privacy = snap.privacy || {};
    const tel = snap.voice_telemetry || {};

    const pre = byId("diagnostics-pre");
    if (pre) {
      const text = state.redactedDiagnostics || "No diagnostics available yet.";
      if (pre.textContent !== text) pre.textContent = text;
    }

    const privSig = JSON.stringify(privacy);
    if (privSig !== state.lastPrivacySig) {
      state.lastPrivacySig = privSig;
      const wrap = byId("privacy-tiles");
      if (wrap) {
        clearNode(wrap);
        const addTile = (k, v, cls) => {
          const tile = el("div", "kv-tile" + (cls ? " " + cls : ""));
          tile.appendChild(el("span", "kv-k", k));
          tile.appendChild(el("span", "kv-v", v));
          wrap.appendChild(tile);
        };
        addTile("Inference", privacy.local_only_inference !== false ? "Local-only" : "Hybrid", privacy.local_only_inference !== false ? "ok" : "warn");
        addTile("Screen", privacy.screen_capture_on_demand_only !== false ? "On-demand" : "Active", "ok");
        addTile("Clipboard", privacy.clipboard_on_demand_only !== false ? "On-demand" : "Active", "ok");
        if (privacy.browser_incognito) addTile("Browser", "Incognito", "violet");
        if (privacy.active_app) addTile("Active app", privacy.active_app);
        if (privacy.active_browser) addTile("Active browser", privacy.active_browser);
        addTile("Retained turns", String(privacy.retained_turns ?? 0));
        if (privacy.has_extracted_content) {
          const src = privacy.extracted_source_label ? privacy.extracted_source_label + " · " : "";
          addTile("Context buffer", src + (privacy.extracted_chars ?? 0) + " chars");
        }
      }
    }

    const telSig = JSON.stringify(tel);
    if (telSig !== state.lastTelemetrySig) {
      state.lastTelemetrySig = telSig;
      const wrap = byId("telemetry-tiles");
      if (wrap) {
        clearNode(wrap);
        const addTile = (k, v) => {
          const tile = el("div", "kv-tile");
          tile.appendChild(el("span", "kv-k", k));
          tile.appendChild(el("span", "kv-v", v));
          wrap.appendChild(tile);
        };
        addTile("Turns", String(tel.turn_seq ?? 0));
        addTile("Executed", String(tel.executed_count ?? 0));
        addTile("Unresolved", String(tel.unresolved_count ?? 0));
        addTile("No-speech", String(tel.no_speech_count ?? 0));
        if (tel.last_turn && Number.isFinite(tel.last_turn.stt_inference_ms)) {
          addTile("Last STT", tel.last_turn.stt_inference_ms.toFixed(0) + " ms");
        }
        if (tel.last_turn && Number.isFinite(tel.last_turn.speech_end_to_first_response_ms)) {
          addTile("Last response", tel.last_turn.speech_end_to_first_response_ms.toFixed(0) + " ms");
        }
      }
    }
  }

  // -------- Outbound State Entrypoint --------
  window.__vcaReceiveState = function (payload) {
    if (!payload || typeof payload !== "object") return;
    state.payload = payload;

    // Cache optional delta fields when present (preserve cached values when absent/null)
    if (typeof payload.redacted_diagnostics === "string") {
      state.redactedDiagnostics = payload.redacted_diagnostics;
    }
    if (Array.isArray(payload.command_catalog)) {
      state.commandCatalog = payload.command_catalog;
    }
    if (Array.isArray(payload.available_tts_voices)) {
      state.availableTtsVoices = payload.available_tts_voices;
      state.lastVoicesSig = "";
    }
    if (payload.command_aliases && typeof payload.command_aliases === "object") {
      state.commandAliases = Object.assign({}, payload.command_aliases);
      if (!state.aliasesInitialized || !state.aliasesDirty) {
        state.aliasesDraft = Object.assign({}, state.commandAliases);
        state.aliasesInitialized = true;
      }
    }
    if (payload.settings_draft && typeof payload.settings_draft === "object") {
      state.settingsDraft = payload.settings_draft;
      state.lastSavedDraft = payload.settings_draft;
      if (!state.settingsInitialized || !state.settingsDirty) {
        populateSettingsForm(payload.settings_draft);
        state.settingsInitialized = true;
      }
    }
    if (payload.browse_result && payload.browse_result.target && typeof payload.browse_result.path === "string") {
      const targetKey = payload.browse_result.target;
      if (targetKey === "gguf_model_path" || targetKey === "new_folder_path") {
        const input = byId("s-" + targetKey);
        if (input && payload.browse_result.path.length > 0) {
          input.value = payload.browse_result.path;
          state.settingsDirty = true;
          updateSettingsDirtyUi();
          input.focus();
        }
      }
    }

    if (payload.compact_mode !== undefined) {
      applyCompactMode(payload.compact_mode);
    }

    // Handle incoming toast & save acknowledgements deterministically
    if (payload.toast && payload.toast.message) {
      const lvl = ["info", "success", "error", "warning"].includes(payload.toast.level)
        ? payload.toast.level
        : "info";
      const fp = lvl + "|" + payload.toast.message;
      const isFreshToast = fp !== state.lastToastFp;
      state.lastToastFp = fp;

      if (state.awaitingSaveAck) {
        state.awaitingSaveAck = false;
        if (lvl === "success") {
          state.settingsDirty = false;
          setInlineSettingsMsg(null, "");
          if (state.settingsDraft) populateSettingsForm(state.settingsDraft);
        } else {
          // Never wipe edits on error or warning save responses
          setInlineSettingsMsg(lvl === "warning" ? "warning" : "error", payload.toast.message);
        }
        updateSettingsDirtyUi();
      } else if (state.awaitingAliasesAck) {
        state.awaitingAliasesAck = false;
        if (lvl === "success") {
          state.aliasesDirty = false;
          setAliasInlineMsg(null, "");
          state.aliasesDraft = Object.assign({}, state.commandAliases);
        } else {
          setAliasInlineMsg(lvl === "warning" ? "warning" : "error", payload.toast.message);
        }
        updateSettingsDirtyUi();
        renderAliases(true);
      }

      if (isFreshToast) {
        showToast(lvl, payload.toast.message);
      }
    } else {
      state.lastToastFp = null;
    }

    renderAudioDeviceDatalist(payload.snapshot?.diagnostics);
    renderTtsVoiceControl(false);
    renderHeaderAndHealth(payload);
    renderCommandCenter(payload);
    renderActivity(payload);
    renderModels(payload);
    renderCommands(false);
    renderAliases(false);
    renderDiagnosticsAndPrivacy(payload);
    updateSettingsDirtyUi();
  };

  // -------- Event Wiring --------
  function bindEvents() {
    state.eqBars = Array.from(document.querySelectorAll("#rms-eq .eq-bar"));

    // Navigation rail
    document.querySelectorAll(".nav-item").forEach((btn) => {
      btn.addEventListener("click", () => setActiveTab(btn.getAttribute("data-tab")));
    });

    // Settings subnav
    document.querySelectorAll(".subnav-item").forEach((btn) => {
      btn.addEventListener("click", () => setSettingsSection(btn.getAttribute("data-section")));
    });

    // Top bar & compact controls
    const toggleListen = () => postIpc({ type: "toggle_listening" });
    const cancelActive = () => postIpc({ type: "cancel_active" });
    const toggleCompact = () => {
      const next = !document.body.classList.contains("compact");
      applyCompactMode(next);
      postIpc({ type: "set_compact_mode", compact: next });
    };

    byId("btn-listen")?.addEventListener("click", toggleListen);
    byId("btn-compact-listen")?.addEventListener("click", toggleListen);
    byId("btn-cancel")?.addEventListener("click", cancelActive);
    byId("btn-compact-cancel")?.addEventListener("click", cancelActive);
    byId("btn-compact")?.addEventListener("click", toggleCompact);
    byId("btn-compact-expand")?.addEventListener("click", toggleCompact);
    byId("btn-tray")?.addEventListener("click", () => postIpc({ type: "minimize_to_tray" }));
    byId("btn-exit")?.addEventListener("click", () => postIpc({ type: "exit_app" }));

    // Health popover
    byId("btn-health-toggle")?.addEventListener("click", (evt) => {
      evt.stopPropagation();
      setHealthPopoverOpen(!state.healthPopoverOpen);
    });
    byId("btn-health-close")?.addEventListener("click", () => setHealthPopoverOpen(false));
    byId("btn-health-refresh")?.addEventListener("click", () => postIpc({ type: "refresh_diagnostics" }));

    document.addEventListener("click", (evt) => {
      if (!state.healthPopoverOpen) return;
      const pop = byId("health-popover");
      const trig = byId("btn-health-toggle");
      if (pop && !pop.contains(evt.target) && trig && !trig.contains(evt.target)) {
        setHealthPopoverOpen(false);
      }
    });

    // Command bar
    const cmdForm = byId("command-form");
    const cmdInput = byId("command-input");
    cmdForm?.addEventListener("submit", (evt) => {
      evt.preventDefault();
      if (!cmdInput) return;
      const text = cmdInput.value.trim();
      if (!text) return;
      cmdInput.value = "";
      updateKbdHint();
      submitCommand(text);
    });
    cmdInput?.addEventListener("input", updateKbdHint);

    cmdInput?.addEventListener("keydown", (evt) => {
      if (evt.key === "ArrowUp") {
        if (state.commandHistory.length === 0) return;
        evt.preventDefault();
        if (state.historyIndex === -1) state.historyDraft = cmdInput.value;
        if (state.historyIndex < state.commandHistory.length - 1) {
          state.historyIndex += 1;
          cmdInput.value = state.commandHistory[state.historyIndex];
          updateKbdHint();
        }
        return;
      }
      if (evt.key === "ArrowDown") {
        if (state.historyIndex === -1) return;
        evt.preventDefault();
        state.historyIndex -= 1;
        cmdInput.value = state.historyIndex === -1
          ? state.historyDraft
          : state.commandHistory[state.historyIndex];
        updateKbdHint();
      }
    });

    // Confirmation actions & keyboard support when focused
    const sendConfirm = (approved) => {
      const pending = state.payload?.snapshot?.pending_confirmation;
      if (!pending) return;
      postIpc({
        type: "respond_confirmation",
        workflow_id: pending.workflow_id,
        generation: pending.generation,
        approved: Boolean(approved),
      });
    };
    byId("btn-confirm-approve")?.addEventListener("click", () => sendConfirm(true));
    byId("btn-confirm-deny")?.addEventListener("click", () => sendConfirm(false));
    byId("confirmation-banner")?.addEventListener("keydown", (evt) => {
      if (evt.key === "Escape") {
        evt.preventDefault();
        evt.stopPropagation();
        sendConfirm(false);
        return;
      }
      if (evt.key === "Enter" && evt.target === byId("confirmation-banner")) {
        evt.preventDefault();
        sendConfirm(true);
      }
    });

    // Activity toolbar & starter prompts
    byId("btn-clear-task")?.addEventListener("click", () => postIpc({ type: "clear_task_context" }));
    byId("btn-clear-chat")?.addEventListener("click", () => {
      state.lastActivitySig = "";
      postIpc({ type: "clear_conversation" });
    });
    document.querySelectorAll(".starter-btn").forEach((chip) => {
      chip.addEventListener("click", () => {
        const cmd = chip.getAttribute("data-command");
        if (cmd) submitCommand(cmd);
      });
    });

    // Models refresh
    byId("btn-refresh-models")?.addEventListener("click", () => postIpc({ type: "refresh_diagnostics" }));

    // Commands fuzzy search
    const searchInput = byId("commands-search");
    const clearSearchBtn = byId("btn-clear-search");
    searchInput?.addEventListener("input", () => {
      state.commandSearch = searchInput.value;
      clearSearchBtn?.classList.toggle("hidden", !state.commandSearch);
      renderCommands(true);
    });
    clearSearchBtn?.addEventListener("click", () => {
      if (!searchInput) return;
      searchInput.value = "";
      state.commandSearch = "";
      clearSearchBtn.classList.add("hidden");
      renderCommands(true);
      searchInput.focus();
    });

    // Settings form dirty tracking & submit
    const settingsForm = byId("settings-form");
    const markSettingsDirty = () => {
      state.settingsDirty = true;
      setInlineSettingsMsg(null, "");
      updateRangeReadouts();
      updateSettingsDirtyUi();
    };
    settingsForm?.addEventListener("input", (evt) => {
      if (evt.target && evt.target.id === "alias-new-trigger") return;
      if (evt.target && evt.target.id === "alias-new-target") return;
      if (evt.target && evt.target.id === "tts-preview-text") return;
      if (evt.target && evt.target.id === "s-tts_voice-select") return;
      markSettingsDirty();
    });
    settingsForm?.addEventListener("change", (evt) => {
      if (evt.target && evt.target.id === "alias-new-trigger") return;
      if (evt.target && evt.target.id === "alias-new-target") return;
      if (evt.target && evt.target.id === "tts-preview-text") return;
      if (evt.target && evt.target.id === "s-tts_engine") {
        state.lastVoicesSig = "";
        renderTtsVoiceControl(true);
      }
      if (evt.target && evt.target.id === "s-tts_voice-select") {
        const hiddenInput = byId("s-tts_voice");
        if (hiddenInput) hiddenInput.value = evt.target.value;
      }
      markSettingsDirty();
    });
    settingsForm?.addEventListener("submit", (evt) => {
      evt.preventDefault();
      if (document.activeElement?.id === "alias-new-trigger" || document.activeElement?.id === "alias-new-target") {
        addAliasFromInputs();
        return;
      }
      saveSettingsNow();
    });

    byId("btn-save-settings")?.addEventListener("click", saveSettingsNow);
    byId("btn-discard-settings")?.addEventListener("click", () => {
      stopHotkeyRecording(false);
      state.settingsDirty = false;
      state.awaitingSaveAck = false;
      setInlineSettingsMsg(null, "");
      if (state.lastSavedDraft) populateSettingsForm(state.lastSavedDraft);
      updateSettingsDirtyUi();
    });

    // TTS preview
    byId("btn-preview-tts")?.addEventListener("click", () => {
      const text = byId("tts-preview-text")?.value?.trim() || "";
      postIpc({ type: "preview_tts", text: text.length > 0 ? text : null });
    });

    // Native Browse buttons
    byId("btn-browse-gguf")?.addEventListener("click", () => {
      postIpc({ type: "browse_path", target: "gguf_model_path", is_folder: false });
    });
    byId("btn-browse-folder")?.addEventListener("click", () => {
      postIpc({ type: "browse_path", target: "new_folder_path", is_folder: true });
    });

    // Hotkey recorder buttons
    document.querySelectorAll(".hotkey-record-btn").forEach((btn) => {
      btn.addEventListener("click", () => {
        const targetId = btn.getAttribute("data-hk-target");
        if (targetId) startHotkeyRecording(targetId);
      });
    });
    document.querySelectorAll(".hotkey-clear-btn").forEach((btn) => {
      btn.addEventListener("click", () => {
        const targetId = btn.getAttribute("data-hk-target");
        if (state.recordingTargetId === targetId) stopHotkeyRecording(false);
        const input = byId(targetId);
        if (input) {
          input.value = "";
          markSettingsDirty();
          input.focus();
        }
      });
    });
    document.querySelectorAll(".hotkey-default-btn").forEach((btn) => {
      btn.addEventListener("click", () => {
        const targetId = btn.getAttribute("data-hk-target");
        const def = btn.getAttribute("data-hk-default") || "";
        if (state.recordingTargetId === targetId) stopHotkeyRecording(false);
        const input = byId(targetId);
        if (input) {
          input.value = def;
          markSettingsDirty();
        }
      });
    });

    // Command aliases actions
    byId("btn-add-alias")?.addEventListener("click", addAliasFromInputs);
    byId("btn-discard-aliases")?.addEventListener("click", () => {
      state.aliasesDraft = Object.assign({}, state.commandAliases);
      state.aliasesDirty = false;
      state.awaitingAliasesAck = false;
      setAliasInlineMsg(null, "");
      updateSettingsDirtyUi();
      renderAliases(true);
    });
    byId("btn-save-aliases")?.addEventListener("click", () => {
      if (state.awaitingAliasesAck) return;
      state.awaitingAliasesAck = true;
      setAliasInlineMsg(null, "");
      renderAliases(true);
      const sent = postIpc({ type: "save_aliases", aliases: Object.assign({}, state.aliasesDraft) });
      if (!sent) {
        state.awaitingAliasesAck = false;
        setAliasInlineMsg("error", "Unable to reach VCA host.");
        renderAliases(true);
      }
    });

    // Diagnostics actions (copy uses native IPC ONLY — avoids double clipboard write & double toast)
    byId("btn-refresh-diag")?.addEventListener("click", () => postIpc({ type: "refresh_diagnostics" }));
    byId("btn-copy-diag")?.addEventListener("click", () => postIpc({ type: "copy_diagnostics" }));

    // Global Keyboard Shortcuts & Hotkey Recorder Capture
    document.addEventListener("keydown", (evt) => {
      // Intercept key presses while recording a hotkey
      if (state.recordingTargetId) {
        evt.preventDefault();
        evt.stopPropagation();
        if (evt.key === "Escape" && !evt.ctrlKey && !evt.shiftKey && !evt.altKey && !evt.metaKey) {
          const targetId = state.recordingTargetId;
          // Allow Escape itself to be assigned to Finish Dictation only if user used Clear/Default;
          // plain Escape cancels recording cleanly per UX priority.
          stopHotkeyRecording(true);
          byId(targetId)?.blur();
          return;
        }
        const formatted = formatKeyEventToHotkey(evt);
        if (formatted) {
          const targetId = state.recordingTargetId;
          const input = byId(targetId);
          stopHotkeyRecording(false);
          if (input) {
            input.value = formatted;
            markSettingsDirty();
          }
        }
        return;
      }

      const tag = evt.target && evt.target.tagName ? evt.target.tagName.toUpperCase() : "";
      const isEditable = tag === "INPUT" || tag === "TEXTAREA" || tag === "SELECT" || Boolean(evt.target?.isContentEditable);

      // Ctrl+Shift+M — Toggle Compact Command Palette
      if ((evt.ctrlKey || evt.metaKey) && evt.shiftKey && (evt.key === "M" || evt.key === "m")) {
        evt.preventDefault();
        toggleCompact();
        return;
      }

      // Ctrl+K or `/` — Focus Command Input
      if ((evt.ctrlKey || evt.metaKey) && !evt.shiftKey && (evt.key === "k" || evt.key === "K")) {
        evt.preventDefault();
        focusCommandInput();
        return;
      }
      if (!isEditable && !evt.ctrlKey && !evt.altKey && !evt.metaKey && evt.key === "/") {
        evt.preventDefault();
        focusCommandInput();
        return;
      }

      // Ctrl+1..4 — Switch Tabs (full mode)
      if ((evt.ctrlKey || evt.metaKey) && !evt.shiftKey && !evt.altKey && !document.body.classList.contains("compact")) {
        const tabMap = { "1": "activity", "2": "models", "3": "commands", "4": "settings" };
        if (tabMap[evt.key]) {
          evt.preventDefault();
          setActiveTab(tabMap[evt.key]);
          return;
        }
      }

      // Ctrl+S — Save Settings when dirty or in Settings tab
      if ((evt.ctrlKey || evt.metaKey) && !evt.shiftKey && (evt.key === "s" || evt.key === "S")) {
        if (state.settingsDirty || state.activeTab === "settings") {
          evt.preventDefault();
          saveSettingsNow();
          return;
        }
      }

      // Escape priority: Health popover -> Hotkey recording -> Search/Command input (never exit)
      if (evt.key === "Escape") {
        if (state.healthPopoverOpen) {
          evt.preventDefault();
          setHealthPopoverOpen(false);
          return;
        }
        if (document.activeElement === searchInput && searchInput.value.length > 0) {
          evt.preventDefault();
          searchInput.value = "";
          state.commandSearch = "";
          clearSearchBtn?.classList.add("hidden");
          renderCommands(true);
          return;
        }
        if (document.activeElement === cmdInput && cmdInput.value.length > 0) {
          evt.preventDefault();
          cmdInput.value = "";
          state.historyIndex = -1;
          state.historyDraft = "";
          updateKbdHint();
        }
      }
    }, true);
  }

  document.addEventListener("DOMContentLoaded", () => {
    bindEvents();
    updateRangeReadouts();
    updateSettingsDirtyUi();
    updateKbdHint();
    renderAliases(true);
    postIpc({ type: "ready" });
  });
})();
