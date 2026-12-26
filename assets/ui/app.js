/* VCA Modern WebView2 Frontend Controller — Zero external deps, strict XSS safety */
(function () {
  "use strict";

  // -------- Safe IPC Bridge --------
  function postIpc(msg) {
    try {
      if (window.ipc && typeof window.ipc.postMessage === "function") {
        window.ipc.postMessage(JSON.stringify(msg));
        return true;
      }
    } catch (_err) {
      // Ignore transient IPC errors when WebView host is shutting down.
    }
    return false;
  }

  // -------- Pure DOM Helpers (zero innerHTML / outerHTML / insertAdjacentHTML) --------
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

  // -------- Client State --------
  const state = {
    payload: null,
    activeTab: "activity",
    settingsDirty: false,
    settingsInitialized: false,
    lastDraftSnapshot: null,
    awaitingSaveAck: false,
    lastToastFingerprint: null,
    commandHistory: [],
    historyIndex: -1,
    historyDraft: "",
    commandSearch: "",
    commandCategory: "All",
    lastModelsSig: "",
    lastCatalogSig: "",
    lastDevicesSig: "",
    lastActivitySig: "",
    lastPrivacySig: "",
    lastTelemetrySig: "",
  };

  // -------- Phase Metadata --------
  const PHASE_LABELS = {
    idle: "Idle",
    listening: "Listening",
    recognizing: "Recognizing",
    interpreting: "Interpreting",
    waiting_for_application: "Waiting for App",
    executing: "Executing",
    waiting_for_clarification: "Needs Clarification",
    confirmation_required: "Confirmation Required",
    blocked: "Blocked",
    completed: "Completed",
    cancelled: "Cancelled",
    failed: "Failed",
    dictation: "Dictation",
    loading_model: "Loading Model",
  };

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

  function phaseBadgeClass(phase) {
    const p = typeof phase === "string" ? phase.toLowerCase() : "";
    if (p === "completed") return "badge-emerald";
    if (p === "waiting_for_clarification" || p === "confirmation_required") return "badge-amber";
    if (p === "failed" || p === "blocked") return "badge-rose";
    if (p === "listening" || p === "executing" || p === "interpreting" || p === "waiting_for_application") return "badge-blue";
    if (p === "recognizing" || p === "loading_model") return "badge-cyan";
    if (p === "dictation") return "badge-violet";
    return "badge-neutral";
  }

  // -------- Clipboard Helper --------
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

    const duration = lvl === "error" ? 5600 : 3400;
    window.setTimeout(() => {
      toast.classList.add("leaving");
      window.setTimeout(() => {
        if (toast.parentNode) toast.parentNode.removeChild(toast);
      }, 200);
    }, duration);
  }

  // -------- Command Submission & History --------
  function submitCommand(rawText) {
    const text = String(rawText || "").trim();
    if (!text) return;
    if (state.commandHistory[0] !== text) {
      state.commandHistory.unshift(text);
      if (state.commandHistory.length > 50) state.commandHistory.pop();
    }
    state.historyIndex = -1;
    state.historyDraft = "";
    postIpc({ type: "submit_utterance", text });
  }

  function insertCommandText(phrase) {
    const input = byId("command-input");
    if (!input) return;
    input.value = String(phrase || "");
    input.focus();
    const len = input.value.length;
    try {
      input.setSelectionRange(len, len);
    } catch (_err) {
      // Ignore selection range errors on unsupported inputs.
    }
  }

  // -------- Tabs & Compact Mode --------
  function setActiveTab(tabName) {
    const valid = ["activity", "models", "commands", "settings"];
    const next = valid.includes(tabName) ? tabName : "activity";
    state.activeTab = next;

    document.querySelectorAll(".tab-btn").forEach((btn) => {
      const active = btn.getAttribute("data-tab") === next;
      btn.classList.toggle("active", active);
      btn.setAttribute("aria-selected", active ? "true" : "false");
    });

    valid.forEach((name) => {
      const panel = byId("panel-" + name);
      if (panel) panel.classList.toggle("active", name === next);
    });
  }

  function applyCompactMode(compact) {
    const isCompact = Boolean(compact);
    document.body.classList.toggle("compact", isCompact);
    const btn = byId("btn-compact");
    const label = byId("btn-compact-label");
    if (btn) btn.setAttribute("aria-pressed", isCompact ? "true" : "false");
    if (label) label.textContent = isCompact ? "Expand" : "Compact";
  }

  // -------- Rendering Helpers --------
  function setHealthChip(id, chipState, valueText, tooltip) {
    const chip = byId(id);
    if (!chip) return;
    chip.setAttribute("data-state", chipState);
    const valEl = chip.querySelector(".chip-val");
    if (valEl) valEl.textContent = valueText;
    if (tooltip) chip.title = tooltip;
  }

  function renderHeaderAndHealth(payload) {
    const snap = payload.snapshot || {};
    const diag = snap.diagnostics || {};
    const privacy = snap.privacy || {};
    const tts = snap.tts_status || {};
    const uiPhase = resolveUiPhase(snap);

    document.body.setAttribute("data-phase", uiPhase);

    const statusLabel = byId("status-label");
    if (statusLabel) {
      statusLabel.textContent = snap.loading_model_label
        ? "Loading Model"
        : (PHASE_LABELS[uiPhase] || "Idle");
    }

    const listenBtn = byId("btn-listen");
    const listenLabel = byId("btn-listen-label");
    const isListening = Boolean(snap.listening);
    if (listenBtn) listenBtn.classList.toggle("listening-active", isListening);
    if (listenLabel) listenLabel.textContent = isListening ? "Stop" : "Start Listening";

    const cancelBtn = byId("btn-cancel");
    if (cancelBtn) {
      const canCancel = Boolean(
        isListening ||
        snap.dictating ||
        snap.pending_confirmation ||
        ["recognizing", "interpreting", "waiting_for_application", "executing", "loading_model"].includes(uiPhase)
      );
      cancelBtn.disabled = false;
      cancelBtn.title = canCancel ? "Cancel active operation" : "Cancel active task";
    }

    // Health chips
    setHealthChip(
      "chip-mic",
      diag.mic_ready ? "ok" : "err",
      diag.mic_ready ? "Ready" : "Unavailable",
      diag.mic_status || (diag.mic_ready ? "Microphone ready" : "Microphone not ready")
    );

    setHealthChip(
      "chip-stt",
      diag.stt_ready ? "ok" : "warn",
      diag.stt_ready ? "Ready" : "Missing",
      diag.stt_status || "Local ONNX speech recognition"
    );

    const reasoningChip = byId("chip-reasoning");
    if (reasoningChip) {
      const nameEl = reasoningChip.querySelector(".chip-name");
      const backendLabel = diag.reasoning_backend === "llama_server" ? "GGUF" : "Ollama";
      if (nameEl) nameEl.textContent = backendLabel;
    }
    if (snap.loading_model_label) {
      setHealthChip("chip-reasoning", "loading", "Loading…", snap.loading_model_label);
    } else if (!diag.reasoning_enabled) {
      setHealthChip("chip-reasoning", "neutral", "Disabled", diag.reasoning_status || "Reasoning disabled");
    } else if (diag.reasoning_ready) {
      setHealthChip(
        "chip-reasoning",
        "ok",
        diag.reasoning_model || "Ready",
        diag.reasoning_status || (diag.reasoning_backend + " ready")
      );
    } else if (diag.ollama_daemon_running) {
      setHealthChip("chip-reasoning", "warn", "Model idle", diag.reasoning_status || "Ollama running");
    } else {
      setHealthChip("chip-reasoning", "warn", "Offline", diag.reasoning_status || "Reasoning unavailable");
    }

    if (diag.chrome_bridge_connected) {
      setHealthChip("chip-chrome", "ok", "Connected", diag.chrome_bridge_status || "Chrome native bridge connected");
    } else if (diag.chrome_manifest_present) {
      setHealthChip("chip-chrome", "warn", "Standby", diag.chrome_bridge_status || "Manifest installed, awaiting tab");
    } else {
      setHealthChip("chip-chrome", "neutral", "Not linked", diag.chrome_bridge_status || "Native messaging manifest absent");
    }

    const appsCount = Number.isFinite(diag.registered_apps_count) ? diag.registered_apps_count : 0;
    const foldersCount = Number.isFinite(diag.registered_folders_count) ? diag.registered_folders_count : 0;
    const sample = Array.isArray(diag.app_names_sample) && diag.app_names_sample.length
      ? " • Sample: " + diag.app_names_sample.slice(0, 6).join(", ")
      : "";
    setHealthChip(
      "chip-apps",
      appsCount > 0 ? "ok" : "neutral",
      String(appsCount),
      appsCount + " apps, " + foldersCount + " folders" + sample
    );

    const ttsChip = byId("chip-tts");
    if (ttsChip) {
      const ttsState = tts.state || "Idle";
      const showTts = ttsState === "Speaking" || ttsState === "Paused" || Boolean(tts.muted);
      ttsChip.classList.toggle("hidden", !showTts);
      if (showTts) {
        const label = tts.muted ? "Muted" : ttsState;
        const st = tts.muted ? "warn" : (ttsState === "Speaking" ? "loading" : "neutral");
        setHealthChip("chip-tts", st, label, "Local offline TTS (" + ttsState + ", rate " + (tts.rate ?? 0) + ", vol " + (tts.volume ?? 100) + "%)");
      }
    }

    const privChip = byId("chip-privacy");
    if (privChip) {
      const incognito = Boolean(privacy.browser_incognito);
      privChip.setAttribute("data-incognito", incognito ? "true" : "false");
      const val = privChip.querySelector(".chip-val");
      if (val) {
        const base = privacy.local_only_inference === false ? "Hybrid" : "Local-Only";
        val.textContent = incognito ? base + " · Incognito" : base;
      }
      const parts = [
        privacy.local_only_inference !== false ? "All inference stays local" : "Non-local inference reported",
        privacy.screen_capture_on_demand_only !== false ? "Screen capture on-demand only" : "Screen capture active",
        privacy.clipboard_on_demand_only !== false ? "Clipboard on-demand only" : "Clipboard access active",
      ];
      if (privacy.active_app) parts.push("Active app: " + privacy.active_app);
      privChip.title = parts.join(" • ");
    }
  }

  function renderCommandCenter(payload) {
    const snap = payload.snapshot || {};
    const stageEl = byId("pipeline-stage");
    if (stageEl) {
      stageEl.textContent = snap.loading_model_label
        ? "Loading " + snap.loading_model_label + "…"
        : (snap.pipeline_stage || PHASE_LABELS[resolveUiPhase(snap)] || "Idle");
    }

    const loadingBadge = byId("loading-model-badge");
    if (loadingBadge) {
      const hasLoad = Boolean(snap.loading_model_label);
      loadingBadge.classList.toggle("hidden", !hasLoad);
      if (hasLoad) loadingBadge.textContent = "Loading: " + snap.loading_model_label;
    }

    const targetEl = byId("selected-target");
    if (targetEl) {
      const t = snap.selected_target || "None";
      targetEl.textContent = t;
      targetEl.title = t;
    }

    const heardEl = byId("tel-heard");
    if (heardEl) {
      const heard = (snap.live_transcript || "").trim();
      heardEl.textContent = heard || "—";
      heardEl.title = heard;
      heardEl.classList.toggle("muted", !heard);
    }

    const intentEl = byId("tel-intent");
    if (intentEl) {
      const intent = (snap.interpreted_command || "").trim();
      intentEl.textContent = intent || "—";
      intentEl.title = intent;
      intentEl.classList.toggle("muted", !intent);
    }

    const resultEl = byId("tel-result");
    if (resultEl) {
      resultEl.classList.remove("muted", "error-text", "ok-text");
      if (snap.last_error) {
        resultEl.textContent = snap.last_error;
        resultEl.title = snap.last_error;
        resultEl.classList.add("error-text");
      } else if (snap.current_step && snap.current_step !== "Idle") {
        resultEl.textContent = snap.current_step;
        resultEl.title = snap.current_step;
        if (snap.phase === "completed") resultEl.classList.add("ok-text");
      } else {
        resultEl.textContent = "Ready";
        resultEl.title = "Ready";
        resultEl.classList.add("muted");
      }
    }

    // Inline confirmation banner
    const banner = byId("confirmation-banner");
    const pending = snap.pending_confirmation || null;
    if (banner) {
      banner.classList.toggle("hidden", !pending);
      if (pending) {
        byId("confirm-summary").textContent = pending.summary || pending.reason || "Please confirm this action.";
        byId("confirm-action").textContent = pending.proposed_action || "—";
        byId("confirm-app").textContent = pending.target_app || "—";
        byId("confirm-window").textContent = pending.target_window || "—";
      }
    }
  }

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
    const errBadge = byId("activity-error-badge");
    if (errBadge) {
      errBadge.textContent = String(errList.length);
      errBadge.classList.toggle("hidden", errList.length === 0);
    }

    const entries = Array.isArray(snap.recent_activity) ? snap.recent_activity : [];
    const feed = byId("activity-feed");
    const empty = byId("activity-empty");
    if (!feed || !empty) return;

    const sig = entries.length + "|" + (entries[entries.length - 1]?.seq ?? "") + "|" + (payload.error_category || "");
    if (sig === state.lastActivitySig) return;
    state.lastActivitySig = sig;

    if (entries.length === 0) {
      feed.classList.add("empty");
      empty.classList.remove("hidden");
      clearNode(feed);
      return;
    }

    // Preserve user reading position when scrolled down reading history.
    const prevScrollTop = feed.scrollTop;
    const pinnedToTop = prevScrollTop <= 24;

    feed.classList.remove("empty");
    empty.classList.add("hidden");

    const frag = document.createDocumentFragment();
    const reversed = entries.slice().reverse();
    const errCategory = payload.error_category || null;

    reversed.forEach((entry, idx) => {
      const kind = phaseToKind(entry.phase);
      const card = el("article", "activity-card");
      card.setAttribute("data-kind", kind);

      const head = el("div", "activity-head");
      const headLeft = el("div", "activity-head-left");

      const phaseStr = typeof entry.phase === "string" ? entry.phase.toLowerCase() : "idle";
      const phaseBadge = el("span", "inline-badge " + phaseBadgeClass(phaseStr), PHASE_LABELS[phaseStr] || phaseStr);
      headLeft.appendChild(phaseBadge);

      if (kind === "failed" && errCategory && idx === 0) {
        headLeft.appendChild(el("span", "inline-badge badge-rose", errCategory));
      }

      if (entry.seq !== undefined && entry.seq !== null) {
        headLeft.appendChild(el("span", "activity-seq", "#" + entry.seq));
      }

      head.appendChild(headLeft);

      if (kind === "completed" && entry.text) {
        const copyBtn = el("button", "activity-copy-btn", "Copy");
        copyBtn.type = "button";
        copyBtn.addEventListener("click", () => copyText(entry.text, "Summary copied"));
        head.appendChild(copyBtn);
      }

      card.appendChild(head);
      card.appendChild(el("p", "activity-text", entry.text || ""));

      if (kind === "clarification") {
        const options = parseClarificationOptions(entry.text || "");
        if (options.length > 0) {
          const choicesWrap = el("div", "clarification-choices");
          options.forEach((opt) => {
            const chip = el("button", "choice-chip");
            chip.type = "button";
            chip.appendChild(el("span", "choice-num", opt.num + "."));
            chip.appendChild(document.createTextNode(opt.label));
            chip.title = "Select option " + opt.num;
            chip.addEventListener("click", () => submitCommand("Select " + opt.num));
            choicesWrap.appendChild(chip);
          });
          card.appendChild(choicesWrap);
        }
      }

      frag.appendChild(card);
    });

    clearNode(feed);
    feed.appendChild(frag);
    feed.scrollTop = pinnedToTop ? 0 : prevScrollTop;
  }

  function renderModels(payload) {
    const snap = payload.snapshot || {};
    const diag = snap.diagnostics || {};
    const models = Array.isArray(diag.models) ? diag.models : [];

    const countBadge = byId("models-count-badge");
    if (countBadge) countBadge.textContent = String(models.length);

    const summaryEl = byId("models-summary");
    if (summaryEl) {
      const activeCount = models.filter((m) => m.is_loaded).length;
      summaryEl.textContent = models.length === 0
        ? "No local models discovered"
        : models.length + " discovered · " + activeCount + " loaded";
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
      { kind: "speech", title: "SPEECH ONNX", badgeClass: "badge-cyan" },
      { kind: "ollama", title: "OLLAMA", badgeClass: "badge-blue" },
      { kind: "gguf", title: "GGUF LOCAL", badgeClass: "badge-violet" },
    ];

    groups.forEach((group) => {
      const items = models.filter((m) => m.kind === group.kind);
      if (items.length === 0) return;

      const section = el("div", "model-group");
      const header = el("div", "model-group-header");
      header.appendChild(el("span", "inline-badge " + group.badgeClass, group.title));
      header.appendChild(el("span", "model-group-title", items.length + (items.length === 1 ? " model" : " models")));
      section.appendChild(header);

      const grid = el("div", "model-grid");
      items.forEach((m) => {
        const card = el("div", "model-card");
        if (m.is_loaded) card.classList.add("is-loaded");
        if (m.is_loading) card.classList.add("is-loading");

        const top = el("div", "model-card-top");
        const titleWrap = el("div");
        titleWrap.style.minWidth = "0";
        titleWrap.appendChild(el("div", "model-name", m.display_name || m.id));
        if (m.id && m.id !== m.display_name) {
          titleWrap.appendChild(el("div", "model-id", m.id));
        }
        top.appendChild(titleWrap);

        let statusText = m.kind === "gguf" ? "On disk" : "Installed";
        let statusCls = "badge-neutral";
        if (m.is_loading) {
          statusText = "Loading…";
          statusCls = "badge-cyan";
        } else if (m.is_loaded) {
          statusText = "Active";
          statusCls = "badge-emerald";
        } else if (m.is_configured) {
          statusText = "Configured";
          statusCls = "badge-blue";
        }
        top.appendChild(el("span", "inline-badge " + statusCls, statusText));
        card.appendChild(top);

        if (m.detail) {
          card.appendChild(el("div", "model-detail", m.detail));
        }

        const foot = el("div", "model-card-foot");
        foot.appendChild(el("span", "model-size", m.size_label || "—"));

        const actions = el("div", "model-actions");
        if (m.is_loaded) {
          const offloadBtn = el("button", "btn btn-sm btn-ghost", "Offload");
          offloadBtn.type = "button";
          offloadBtn.disabled = Boolean(m.is_loading);
          offloadBtn.addEventListener("click", () => {
            postIpc({ type: "offload_model", kind: m.kind, id: m.id, persist: false });
          });
          actions.appendChild(offloadBtn);
        }

        const useBtn = el(
          "button",
          "btn btn-sm " + (m.is_configured && m.is_loaded ? "btn-ghost" : "btn-primary"),
          m.is_loading ? "Loading…" : (m.is_configured && m.is_loaded ? "In Use" : "Use")
        );
        useBtn.type = "button";
        useBtn.disabled = Boolean(m.is_loading || (m.is_configured && m.is_loaded));
        useBtn.addEventListener("click", () => {
          postIpc({ type: "activate_model", kind: m.kind, id: m.id, persist: true });
        });
        actions.appendChild(useBtn);

        foot.appendChild(actions);
        card.appendChild(foot);
        grid.appendChild(card);
      });

      section.appendChild(grid);
      groupsEl.appendChild(section);
    });
  }

  function renderCommands(payload, force) {
    const catalog = Array.isArray(payload.command_catalog) ? payload.command_catalog : [];
    const sig = catalog.length + "|" + (catalog[0]?.phrase || "") + "|" + (catalog[catalog.length - 1]?.phrase || "");
    if (!force && sig === state.lastCatalogSig) return;
    state.lastCatalogSig = sig;

    const countBadge = byId("commands-count-badge");
    if (countBadge) {
      countBadge.textContent = String(catalog.length);
      countBadge.classList.toggle("hidden", catalog.length === 0);
    }

    // Build category filter pills
    const catsWrap = byId("commands-categories");
    if (catsWrap) {
      const categories = ["All"];
      catalog.forEach((item) => {
        const c = (item.category || "General").trim();
        if (c && !categories.includes(c)) categories.push(c);
      });
      if (!categories.includes(state.commandCategory)) state.commandCategory = "All";

      clearNode(catsWrap);
      categories.forEach((cat) => {
        const pill = el("button", "filter-pill" + (cat === state.commandCategory ? " active" : ""), cat);
        pill.type = "button";
        pill.addEventListener("click", () => {
          state.commandCategory = cat;
          renderCommands(state.payload || { command_catalog: [] }, true);
        });
        catsWrap.appendChild(pill);
      });
    }

    const q = state.commandSearch.trim().toLowerCase();
    const filtered = catalog.filter((item) => {
      const cat = (item.category || "General").trim();
      if (state.commandCategory !== "All" && cat !== state.commandCategory) return false;
      if (!q) return true;
      return (
        (item.phrase || "").toLowerCase().includes(q) ||
        (item.description || "").toLowerCase().includes(q) ||
        cat.toLowerCase().includes(q)
      );
    });

    const listEl = byId("commands-list");
    const emptyEl = byId("commands-empty");
    if (!listEl || !emptyEl) return;

    clearNode(listEl);
    if (filtered.length === 0) {
      emptyEl.classList.remove("hidden");
      return;
    }
    emptyEl.classList.add("hidden");

    const frag = document.createDocumentFragment();
    filtered.forEach((item) => {
      const row = el("div", "command-row");
      row.title = "Click to insert into command bar";
      row.addEventListener("click", () => insertCommandText(item.phrase || ""));

      const main = el("div", "command-row-main");
      const top = el("div", "command-row-top");
      top.appendChild(el("span", "inline-badge badge-neutral", item.category || "General"));
      top.appendChild(el("span", "command-phrase", item.phrase || ""));
      main.appendChild(top);
      if (item.description) {
        main.appendChild(el("div", "command-desc", item.description));
      }
      row.appendChild(main);

      const runBtn = el("button", "btn btn-sm btn-run", "Run");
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

  // -------- Settings Binding --------
  const TEXT_FIELDS = [
    "push_to_talk", "cancel_hotkey", "finish_dictation",
    "preferred_audio_device", "audio_sample_rate", "vad_threshold",
    "reasoning_backend", "ollama_model", "gguf_model_path",
    "ctx_size", "max_tokens", "request_timeout_ms", "ollama_keep_alive",
    "default_browser", "log_level", "response_style",
    "new_folder_name", "new_folder_path",
  ];
  const BOOL_FIELDS = [
    "reasoning_enabled", "auto_start_ollama",
    "start_minimized", "launch_on_windows_startup", "clipboard_history_enabled",
  ];
  const NUM_FIELDS = ["tts_rate", "tts_volume"];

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

  function updateSettingsDirtyUi() {
    const dot = byId("settings-dirty-dot");
    const pill = byId("settings-status-pill");
    const discardBtn = byId("btn-discard-settings");
    if (dot) dot.classList.toggle("hidden", !state.settingsDirty);
    if (discardBtn) discardBtn.classList.toggle("hidden", !state.settingsDirty);
    if (pill) {
      pill.textContent = state.settingsDirty ? "Unsaved changes" : "Synced";
      pill.className = "inline-badge " + (state.settingsDirty ? "badge-amber" : "badge-emerald");
    }
  }

  function populateSettingsForm(draft) {
    if (!draft) return;
    TEXT_FIELDS.forEach((key) => {
      const node = byId("s-" + key);
      if (node) node.value = draft[key] !== undefined && draft[key] !== null ? String(draft[key]) : "";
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

  function renderAudioDeviceDatalist(diag) {
    const devices = Array.isArray(diag?.audio_devices) ? diag.audio_devices : [];
    const sig = devices.join("|");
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

  function renderDiagnosticsAndPrivacy(payload) {
    const snap = payload.snapshot || {};
    const privacy = snap.privacy || {};
    const tel = snap.voice_telemetry || {};

    const pre = byId("diagnostics-pre");
    if (pre) {
      const text = payload.redacted_diagnostics || "No diagnostics available yet.";
      if (pre.textContent !== text) pre.textContent = text;
    }

    const privSig = JSON.stringify(privacy);
    if (privSig !== state.lastPrivacySig) {
      state.lastPrivacySig = privSig;
      const wrap = byId("privacy-tiles");
      if (wrap) {
        clearNode(wrap);
        const addTile = (k, v, cls) => {
          const tile = el("div", "info-tile" + (cls ? " " + cls : ""));
          tile.appendChild(el("span", "k", k));
          tile.appendChild(el("span", "v", v));
          wrap.appendChild(tile);
        };
        addTile("Inference", privacy.local_only_inference !== false ? "Local-only" : "External", privacy.local_only_inference !== false ? "ok" : "");
        addTile("Screen", privacy.screen_capture_on_demand_only !== false ? "On-demand only" : "Active", "ok");
        addTile("Clipboard", privacy.clipboard_on_demand_only !== false ? "On-demand only" : "Active", "ok");
        if (privacy.browser_incognito) addTile("Browser", "Incognito", "violet");
        if (privacy.active_app) addTile("Active App", privacy.active_app);
        if (privacy.active_browser) addTile("Active Browser", privacy.active_browser);
        addTile("Retained Turns", String(privacy.retained_turns ?? 0));
        if (privacy.has_extracted_content) {
          const src = privacy.extracted_source_label ? privacy.extracted_source_label + " · " : "";
          addTile("Context Buffer", src + (privacy.extracted_chars ?? 0) + " chars");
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
          const tile = el("div", "info-tile");
          tile.appendChild(el("span", "k", k));
          tile.appendChild(el("span", "v", v));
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
          addTile("Last Resp", tel.last_turn.speech_end_to_first_response_ms.toFixed(0) + " ms");
        }
      }
    }
  }

  function renderFooter(payload) {
    const snap = payload.snapshot || {};
    const buildEl = byId("footer-build");
    if (buildEl) {
      const fallback = snap.diagnostics?.version ? "v" + snap.diagnostics.version : "VCA";
      buildEl.textContent = payload.build_id || fallback;
    }
    const hkEl = byId("footer-hotkeys");
    if (hkEl && snap.hotkeys_summary) {
      hkEl.textContent = snap.hotkeys_summary;
    }
  }

  // -------- Outbound State Entrypoint --------
  window.__vcaReceiveState = function (payload) {
    if (!payload || typeof payload !== "object") return;
    state.payload = payload;

    if (payload.compact_mode !== undefined) {
      applyCompactMode(payload.compact_mode);
    }

    // Handle incoming toast with dedup across repeated snapshots
    if (payload.toast && payload.toast.message) {
      const fp = (payload.toast.level || "info") + "|" + payload.toast.message;
      if (fp !== state.lastToastFingerprint) {
        state.lastToastFingerprint = fp;
        showToast(payload.toast.level || "info", payload.toast.message);
        if (
          payload.toast.level === "success" &&
          (state.awaitingSaveAck || /settings/i.test(payload.toast.message))
        ) {
          state.awaitingSaveAck = false;
          state.settingsDirty = false;
          if (payload.settings_draft) {
            state.lastDraftSnapshot = payload.settings_draft;
            populateSettingsForm(payload.settings_draft);
          }
          updateSettingsDirtyUi();
        }
      }
    } else {
      state.lastToastFingerprint = null;
    }

    if (payload.settings_draft) {
      state.lastDraftSnapshot = payload.settings_draft;
      if (!state.settingsInitialized || !state.settingsDirty) {
        populateSettingsForm(payload.settings_draft);
        state.settingsInitialized = true;
        updateSettingsDirtyUi();
      }
    }

    renderAudioDeviceDatalist(payload.snapshot?.diagnostics);
    renderHeaderAndHealth(payload);
    renderCommandCenter(payload);
    renderActivity(payload);
    renderModels(payload);
    renderCommands(payload, false);
    renderDiagnosticsAndPrivacy(payload);
    renderFooter(payload);
  };

  // -------- Event Wiring --------
  function bindEvents() {
    // Header buttons
    byId("btn-listen")?.addEventListener("click", () => postIpc({ type: "toggle_listening" }));
    byId("btn-cancel")?.addEventListener("click", () => postIpc({ type: "cancel_active" }));
    byId("btn-tray")?.addEventListener("click", () => postIpc({ type: "minimize_to_tray" }));
    byId("btn-exit")?.addEventListener("click", () => postIpc({ type: "exit_app" }));

    byId("btn-compact")?.addEventListener("click", () => {
      const next = !document.body.classList.contains("compact");
      applyCompactMode(next);
      postIpc({ type: "set_compact_mode", compact: next });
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
      submitCommand(text);
    });

    cmdInput?.addEventListener("keydown", (evt) => {
      if (evt.key === "Escape") {
        evt.preventDefault();
        cmdInput.value = "";
        state.historyIndex = -1;
        state.historyDraft = "";
        return;
      }
      if (evt.key === "ArrowUp") {
        if (state.commandHistory.length === 0) return;
        evt.preventDefault();
        if (state.historyIndex === -1) state.historyDraft = cmdInput.value;
        if (state.historyIndex < state.commandHistory.length - 1) {
          state.historyIndex += 1;
          cmdInput.value = state.commandHistory[state.historyIndex];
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
      }
    });

    // Confirmation actions
    byId("btn-confirm-approve")?.addEventListener("click", () => {
      const pending = state.payload?.snapshot?.pending_confirmation;
      if (!pending) return;
      postIpc({
        type: "respond_confirmation",
        workflow_id: pending.workflow_id,
        generation: pending.generation,
        approved: true,
      });
    });
    byId("btn-confirm-deny")?.addEventListener("click", () => {
      const pending = state.payload?.snapshot?.pending_confirmation;
      if (!pending) return;
      postIpc({
        type: "respond_confirmation",
        workflow_id: pending.workflow_id,
        generation: pending.generation,
        approved: false,
      });
    });

    // Tab switching
    document.querySelectorAll(".tab-btn").forEach((btn) => {
      btn.addEventListener("click", () => setActiveTab(btn.getAttribute("data-tab")));
    });

    // Activity toolbar & quick chips
    byId("btn-clear-task")?.addEventListener("click", () => postIpc({ type: "clear_task_context" }));
    byId("btn-clear-chat")?.addEventListener("click", () => {
      state.lastActivitySig = "";
      postIpc({ type: "clear_conversation" });
    });

    document.querySelectorAll(".quick-chip").forEach((chip) => {
      chip.addEventListener("click", () => {
        const cmd = chip.getAttribute("data-command");
        if (cmd) submitCommand(cmd);
      });
    });

    // Models refresh
    byId("btn-refresh-models")?.addEventListener("click", () => postIpc({ type: "refresh_diagnostics" }));

    // Commands search
    const searchInput = byId("commands-search");
    const clearSearchBtn = byId("btn-clear-search");
    searchInput?.addEventListener("input", () => {
      state.commandSearch = searchInput.value;
      clearSearchBtn?.classList.toggle("hidden", !state.commandSearch);
      renderCommands(state.payload || { command_catalog: [] }, true);
    });
    clearSearchBtn?.addEventListener("click", () => {
      if (!searchInput) return;
      searchInput.value = "";
      state.commandSearch = "";
      clearSearchBtn.classList.add("hidden");
      renderCommands(state.payload || { command_catalog: [] }, true);
      searchInput.focus();
    });

    // Settings form dirty tracking & actions
    const settingsForm = byId("settings-form");
    const onSettingsChange = () => {
      state.settingsDirty = true;
      updateRangeReadouts();
      updateSettingsDirtyUi();
    };
    settingsForm?.addEventListener("input", onSettingsChange);
    settingsForm?.addEventListener("change", onSettingsChange);

    byId("btn-save-settings")?.addEventListener("click", () => {
      const draft = collectSettingsDraft();
      state.awaitingSaveAck = true;
      postIpc({ type: "save_settings", draft });
    });

    byId("btn-discard-settings")?.addEventListener("click", () => {
      state.settingsDirty = false;
      state.awaitingSaveAck = false;
      if (state.lastDraftSnapshot) populateSettingsForm(state.lastDraftSnapshot);
      updateSettingsDirtyUi();
    });

    // Diagnostics actions
    byId("btn-refresh-diag")?.addEventListener("click", () => postIpc({ type: "refresh_diagnostics" }));
    byId("btn-copy-diag")?.addEventListener("click", () => {
      postIpc({ type: "copy_diagnostics" });
      const text = state.payload?.redacted_diagnostics || byId("diagnostics-pre")?.textContent || "";
      if (text) copyText(text, "Redacted diagnostics copied");
    });
  }

  document.addEventListener("DOMContentLoaded", () => {
    bindEvents();
    updateRangeReadouts();
    updateSettingsDirtyUi();
    postIpc({ type: "ready" });
  });
})();
