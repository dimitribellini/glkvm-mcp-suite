(() => {
  const qs = new URLSearchParams(window.location.search);
  const isEmbed = qs.get("embed") === "1";
  if (isEmbed) {
    document.getElementById("popoutLink").classList.remove("hidden");
    document.getElementById("closeEmbedBtn").classList.remove("hidden");
    document.getElementById("backKvmLink").classList.add("hidden");
    document.getElementById("closeEmbedBtn").addEventListener("click", () => {
      window.parent.postMessage({ type: "glkvm-mcp-close" }, window.location.origin);
    });
  }

  const state = {
    activeTab: "timelapse",
    days: [],
    selectedDate: null,
    allFrames: [],
    daySessions: [],
    selectedSessionId: null,
    frames: [],
    frameIdx: 0,
    playTimer: null,
    imgAbort: null,
    ftsScope: "day",
    ftsPinnedAll: false,
    ocrData: null,
    selectedOcrIdx: -1,
    auditTimer: null,
    auditView: "sessions",
    auditExpanded: new Map(),
    lastAuditKey: "",
    status: null,
    revealedToken: null,
    alertsData: { webhooksEnabled: false, rules: [], history: [] },
    alertIntegration: "discord",
    alertClearAuth: false,
    alertClearHmac: false,
  };

  function showError(msg) {
    const el = document.getElementById("globalError");
    if (!msg) {
      el.classList.add("hidden");
      el.textContent = "";
      return;
    }
    el.textContent = msg;
    el.classList.remove("hidden");
  }

  async function apiGet(url) {
    const res = await fetch(url, { credentials: "same-origin" });
    if (res.status === 401 || res.status === 403) {
      throw new Error("Session expired — please log in again.");
    }
    const data = await res.json().catch(() => ({}));
    if (!res.ok) {
      throw new Error(data.error || `HTTP ${res.status}`);
    }
    return data;
  }

  async function apiPost(url, body) {
    const res = await fetch(url, {
      method: "POST",
      credentials: "same-origin",
      headers: {
        "Content-Type": "application/json",
        "X-GLKVM-MCP-UI": "1",
      },
      body: JSON.stringify(body || {}),
    });
    const data = await res.json().catch(() => ({}));
    if (!res.ok) {
      throw new Error(data.error || `HTTP ${res.status}`);
    }
    return data;
  }

  function fmtBytes(b) {
    if (!b) return "0 B";
    if (b < 1024) return `${b} B`;
    if (b < 1024 * 1024) return `${(b / 1024).toFixed(1)} KB`;
    if (b < 1024 * 1024 * 1024) return `${(b / (1024 * 1024)).toFixed(1)} MB`;
    return `${(b / (1024 * 1024 * 1024)).toFixed(2)} GB`;
  }

  function pad2(n) {
    return String(n).padStart(2, "0");
  }

  function fmtTime(ts) {
    if (!ts) return "--";
    const d = new Date(ts * 1000);
    return `${d.getFullYear()}-${pad2(d.getMonth() + 1)}-${pad2(d.getDate())} ${pad2(d.getHours())}:${pad2(d.getMinutes())}:${pad2(d.getSeconds())}`;
  }

  function fmtTimeShort(ts) {
    if (!ts) return "--";
    const d = new Date(ts * 1000);
    return `${pad2(d.getHours())}:${pad2(d.getMinutes())}:${pad2(d.getSeconds())}`;
  }

  function localTzLabel() {
    const offsetMin = -new Date().getTimezoneOffset();
    if (offsetMin === 0) return "UTC";
    const sign = offsetMin > 0 ? "+" : "-";
    const abs = Math.abs(offsetMin);
    const h = Math.floor(abs / 60);
    const m = abs % 60;
    return m ? `UTC${sign}${h}:${pad2(m)}` : `UTC${sign}${h}`;
  }

  function fmtClockDuration(sec) {
    const s = Math.max(0, Math.round(sec || 0));
    const h = Math.floor(s / 3600);
    const m = Math.floor((s % 3600) / 60);
    const rem = s % 60;
    if (h > 0) return `${h}:${pad2(m)}:${pad2(rem)}`;
    return `${pad2(m)}:${pad2(rem)}`;
  }

  function fmtDur(sec) {
    const s = Math.max(0, Math.round(sec || 0));
    if (s < 60) return `${s}s`;
    const m = Math.floor(s / 60);
    const rem = s % 60;
    if (m < 60) return `${m}m ${rem}s`;
    const h = Math.floor(m / 60);
    return `${h}h ${m % 60}m`;
  }

  function shortSid(sid) {
    const raw = String(sid || "");
    if (!raw) return "default";
    return raw.length > 10 ? `#${raw.slice(0, 8)}` : `#${raw}`;
  }

  function esc(s) {
    return String(s || "").replace(/[&<>"']/g, (c) => ({
      "&": "&amp;",
      "<": "&lt;",
      ">": "&gt;",
      '"': "&quot;",
      "'": "&#39;",
    }[c]));
  }

  function switchTab(name) {
    state.activeTab = name;
    document.querySelectorAll(".tab-panel").forEach((el) => el.classList.remove("active"));
    document.getElementById(`tab-${name}`).classList.add("active");
    document.querySelectorAll(".tab-btn").forEach((btn) => {
      btn.classList.toggle("active", btn.dataset.tab === name);
    });
    if (name === "audit") {
      loadAudit(true);
      startAuditPoll();
    } else {
      stopAuditPoll();
    }
    if (name === "alerts") {
      loadAlerts();
    }
    if (name === "settings") {
      loadStatus();
    }
  }

  document.querySelectorAll(".tab-btn").forEach((btn) => {
    btn.addEventListener("click", () => switchTab(btn.dataset.tab));
  });

  function renderMcpSnippet() {
    const tokenVal = state.revealedToken || "glk_mcp_<generate-or-existing-key>";
    document.getElementById("mcpJsonSnippet").textContent = JSON.stringify(
      {
        mcpServers: {
          "gl-rm10": {
            url: `${window.location.origin}/api/mcp`,
            headers: {
              Authorization: `Bearer ${tokenVal}`,
            },
          },
        },
      },
      null,
      2
    );
  }

  // ---- STATUS & SETTINGS ----
  async function loadStatus() {
    try {
      const s = await apiGet("/extras/mcp/api/status");
      state.status = s;
      showError(null);

      document.getElementById("suiteVersionSub").textContent =
        `v${s.version} · ${s.config.mcpEnabled ? "MCP active" : "MCP disabled"}`;

      const msdPaused = Boolean(s.memfab && s.memfab.msdPaused);
      document.getElementById("msdBanner").classList.toggle("hidden", !msdPaused);

      if (s.memfab) {
        document.getElementById("tlStorageMeta").textContent =
          `Index ${fmtBytes(s.memfab.dbBytes)} · Frames ${fmtBytes(s.memfab.timelapseBytes)}`;
      }

      const rssMiB = Math.round((s.rssKb || 0) / 1024);
      document.getElementById("statRss").textContent = `${rssMiB} / 200 MB`;
      document.getElementById("statRssBar").style.width = `${Math.min(100, Math.round((rssMiB / 200) * 100))}%`;

      const diskMiB = Math.round((s.diskKb || 0) / 1024);
      document.getElementById("statDisk").textContent = `${diskMiB} / 350 MB`;
      document.getElementById("statDiskBar").style.width = `${Math.min(100, Math.round((diskMiB / 350) * 100))}%`;

      if (s.hid) {
        document.getElementById("statHid").textContent =
          s.hid.keyboardOnline && s.hid.mouseOnline ? "Online" : "Partial";
        document.getElementById("statHidSub").textContent =
          `KB ${s.hid.keyboardOnline ? "on" : "off"} · Mouse ${s.hid.mouseOnline ? "on" : "off"}`;
      } else {
        document.getElementById("statHid").textContent = "Unavailable";
      }

      if (s.memfab) {
        document.getElementById("statMemfab").textContent = `${s.memfab.captures} captures`;
        document.getElementById("statMemfabSub").textContent = `${s.memfab.episodes} sessions`;
      } else {
        document.getElementById("statMemfab").textContent = s.config.memfabEnabled ? "Starting" : "Off";
        document.getElementById("statMemfabSub").textContent = "";
      }

      document.getElementById("cfgMcp").checked = Boolean(s.config.mcpEnabled);
      document.getElementById("cfgMemfab").checked = Boolean(s.config.memfabEnabled);
      document.getElementById("cfgTimelapse").checked = Boolean(s.config.timelapseEnabled);
      document.getElementById("cfgDock").checked = Boolean(s.config.webUiDockEnabled);
      document.getElementById("cfgAuditTyped").checked = Boolean(s.config.auditLogTypedText);
      document.getElementById("cfgDestructiveState").textContent = s.config.destructiveOpsEnabled
        ? "CLI: On"
        : "CLI only";

      const badge = document.getElementById("tokenStatusBadge");
      const rotBtn = document.getElementById("rotateTokenBtn");
      if (s.config.apiKeyConfigured) {
        badge.textContent = "Configured";
        badge.className = "pill pill-ok";
        rotBtn.textContent = "Rotate Token";
      } else {
        badge.textContent = "Not configured";
        badge.className = "pill pill-warn";
        rotBtn.textContent = "Generate Token";
      }

      renderMcpSnippet();
    } catch (err) {
      showError(err.message);
    }
  }

  function showToast(msg) {
    const el = document.getElementById("cfgToast");
    el.textContent = msg;
    el.classList.remove("hidden");
    setTimeout(() => el.classList.add("hidden"), 2500);
  }

  async function saveConfigSwitches() {
    try {
      await apiPost("/extras/mcp/api/config", {
        mcpEnabled: document.getElementById("cfgMcp").checked,
        memfabEnabled: document.getElementById("cfgMemfab").checked,
        timelapseEnabled: document.getElementById("cfgTimelapse").checked,
        webUiDockEnabled: document.getElementById("cfgDock").checked,
        auditLogTypedText: document.getElementById("cfgAuditTyped").checked,
      });
      showToast("Settings saved");
      loadStatus();
    } catch (err) {
      showError(err.message);
    }
  }

  ["cfgMcp", "cfgMemfab", "cfgTimelapse", "cfgDock", "cfgAuditTyped"].forEach((id) => {
    document.getElementById(id).addEventListener("change", saveConfigSwitches);
  });

  document.getElementById("rotateTokenBtn").addEventListener("click", async () => {
    const configured = Boolean(state.status && state.status.config && state.status.config.apiKeyConfigured);
    const msg = configured
      ? "Generate a new MCP Bearer token? The previous token will stop working immediately."
      : "Generate a new MCP Bearer token?";
    if (!window.confirm(msg)) return;
    try {
      const res = await apiPost("/extras/mcp/api/key-rotate", { confirm: true });
      state.revealedToken = res.apiKey;
      document.getElementById("newTokenValue").textContent = res.apiKey;
      document.getElementById("newTokenBox").classList.remove("hidden");
      renderMcpSnippet();
      loadStatus();
    } catch (err) {
      showError(err.message);
    }
  });

  document.getElementById("copyTokenBtn").addEventListener("click", () => {
    if (!state.revealedToken) return;
    navigator.clipboard?.writeText(state.revealedToken).catch(() => {});
    const btn = document.getElementById("copyTokenBtn");
    btn.textContent = "Copied";
    setTimeout(() => { btn.textContent = "Copy Token"; }, 1200);
  });

  document.getElementById("resetHidBtn").addEventListener("click", async () => {
    try {
      await apiPost("/extras/mcp/api/hid/reset", {});
      showToast("HID reset sent");
    } catch (err) {
      showError(err.message);
    }
  });

  document.getElementById("copyMcpJsonBtn").addEventListener("click", () => {
    const txt = document.getElementById("mcpJsonSnippet").textContent;
    navigator.clipboard?.writeText(txt).catch(() => {});
    const btn = document.getElementById("copyMcpJsonBtn");
    btn.textContent = "Copied";
    setTimeout(() => { btn.textContent = "Copy JSON"; }, 1200);
  });

  document.getElementById("purgeBtn").addEventListener("click", async () => {
    if (!window.confirm("Delete all saved Timelapse frames and search history?")) {
      return;
    }
    try {
      const r = await apiPost("/extras/mcp/api/memory/purge", { confirm: true });
      showToast(`Cleared ${r.removedCaptures || 0} captures, ${r.removedFrames || 0} frames`);
      await Promise.all([loadStatus(), loadTimelapseDays()]);
    } catch (err) {
      showError(err.message);
    }
  });

  // ---- TAB 1: TIMELAPSE & SEARCH ----
  function mapSessionsToFrames(allFrames, rawSessions) {
    const ordered = (rawSessions || [])
      .slice()
      .sort((a, b) => a.startTs - b.startTs || a.endTs - b.endTs);

    return ordered.map((s, idx) => {
      let winStart = s.startTs - 20;
      let winEnd = s.endTs + 25;
      if (idx > 0) {
        const prev = ordered[idx - 1];
        if (prev.endTs + 25 > winStart) {
          const mid = Math.floor((prev.endTs + s.startTs) / 2);
          winStart = Math.max(winStart, mid + 1);
        }
      }
      if (idx + 1 < ordered.length) {
        const next = ordered[idx + 1];
        if (winEnd >= next.startTs - 20) {
          const mid = Math.floor((s.endTs + next.startTs) / 2);
          winEnd = Math.min(winEnd, mid);
        }
      }

      const frameIndices = [];
      allFrames.forEach((f, fIdx) => {
        if (f.ts >= winStart && f.ts <= winEnd) {
          frameIndices.push(fIdx);
        }
      });

      let isAnchorOnly = false;
      if (!frameIndices.length && allFrames.length) {
        let bestIdx = -1;
        for (let i = allFrames.length - 1; i >= 0; i -= 1) {
          if (allFrames[i].ts <= s.endTs) {
            bestIdx = i;
            break;
          }
        }
        if (bestIdx < 0) {
          let bestDiff = Infinity;
          allFrames.forEach((f, i) => {
            const diff = Math.abs(f.ts - s.startTs);
            if (diff < bestDiff) {
              bestDiff = diff;
              bestIdx = i;
            }
          });
        }
        if (bestIdx >= 0) {
          frameIndices.push(bestIdx);
          isAnchorOnly = true;
        }
      }

      const startIdx = frameIndices.length ? frameIndices[0] : -1;
      const endIdx = frameIndices.length ? frameIndices[frameIndices.length - 1] : -1;
      let anchorIdx = startIdx;
      for (const fi of frameIndices) {
        if (allFrames[fi].ts >= s.startTs) {
          anchorIdx = fi;
          break;
        }
      }

      return {
        ...s,
        frameIndices,
        frames: frameIndices.map((fi) => allFrames[fi]),
        startIdx,
        endIdx,
        anchorIdx,
        isAnchorOnly,
      };
    });
  }

  function renderSessionSelector() {
    const allBtn = document.getElementById("tlAllDayBtn");
    const select = document.getElementById("tlSessionSelect");
    const prevBtn = document.getElementById("tlPrevSessionBtn");
    const nextBtn = document.getElementById("tlNextSessionBtn");
    const countEl = document.getElementById("tlSessionCount");

    allBtn.textContent = `All Day (${state.allFrames.length})`;
    allBtn.classList.toggle("btn-primary", state.selectedSessionId === null);

    const options = [`<option value="">All Day (${state.allFrames.length} frames)</option>`];
    state.daySessions.forEach((s, idx) => {
      const range =
        s.startTs === s.endTs
          ? fmtTimeShort(s.startTs)
          : `${fmtTimeShort(s.startTs)}–${fmtTimeShort(s.endTs)}`;
      const statusTxt =
        s.errorCount > 0
          ? `${s.errorCount} ERR`
          : s.destructiveCount > 0
            ? "DESTR"
            : "OK";
      options.push(
        `<option value="${esc(s.groupId)}">#${idx + 1} · ${esc(range)} · ${esc(s.clientName)} · ${s.actionCount}a · ${s.frames.length}f · ${statusTxt}</option>`
      );
    });
    select.innerHTML = options.join("");
    select.value = state.selectedSessionId || "";
    select.disabled = !state.daySessions.length;

    const totalSessions = state.daySessions.length;
    countEl.textContent = `${totalSessions} session${totalSessions === 1 ? "" : "s"}`;

    if (!totalSessions) {
      prevBtn.disabled = true;
      nextBtn.disabled = true;
    } else if (state.selectedSessionId === null) {
      prevBtn.disabled = false;
      nextBtn.disabled = false;
    } else {
      const curIdx = state.daySessions.findIndex((s) => s.groupId === state.selectedSessionId);
      prevBtn.disabled = curIdx <= 0;
      nextBtn.disabled = curIdx < 0 || curIdx >= totalSessions - 1;
    }
  }

  function pctForIndex(idx, total) {
    if (total <= 1) return 50;
    return (idx / (total - 1)) * 100;
  }

  function renderTimelineMarkers() {
    const rail = document.getElementById("tlMarkerRail");
    const trackMarks = document.getElementById("tlTrackMarks");
    rail.innerHTML = "";
    trackMarks.innerHTML = "";

    const total = state.frames.length;
    if (!total) return;

    const activeSession = state.selectedSessionId
      ? state.daySessions.find((s) => s.groupId === state.selectedSessionId) || null
      : null;

    if (!activeSession) {
      if (!state.daySessions.length) return;
      const railParts = [];
      const trackParts = [];
      state.daySessions.forEach((s) => {
        if (s.startIdx < 0 || s.endIdx < 0) return;
        const leftPct = total <= 1 ? 0 : (s.startIdx / (total - 1)) * 100;
        const rightPct = total <= 1 ? 100 : (s.endIdx / (total - 1)) * 100;
        const widthPct = Math.max(1.5, rightPct - leftPct);
        const cls = s.errorCount > 0 || s.destructiveCount > 0 ? "mark-err" : "mark-mcp";
        const tip = `${s.clientName} · ${fmtTimeShort(s.startTs)}–${fmtTimeShort(s.endTs)} · ${s.actionCount} action(s)`;
        railParts.push(
          `<button type="button" class="scrubber-marker ${cls}" data-marker-sid="${esc(s.groupId)}" style="left:${leftPct.toFixed(2)}%;width:${widthPct.toFixed(2)}%;" title="${esc(tip)}"></button>`
        );
        trackParts.push(
          `<span class="scrubber-track-mark ${cls}" style="left:${leftPct.toFixed(2)}%;width:${widthPct.toFixed(2)}%;"></span>`
        );
      });
      rail.innerHTML = railParts.join("");
      trackMarks.innerHTML = trackParts.join("");
      rail.querySelectorAll("[data-marker-sid]").forEach((btn) => {
        btn.addEventListener("click", () => {
          selectTimelapseScope(btn.dataset.markerSid || null);
        });
      });
    } else {
      const entries = activeSession.entries || [];
      if (!entries.length) return;
      const railParts = [];
      const trackParts = [];
      entries.forEach((e) => {
        let bestIdx = 0;
        let bestDiff = Infinity;
        state.frames.forEach((f, fIdx) => {
          const diff = Math.abs(f.ts - e.tsUnix);
          if (diff < bestDiff) {
            bestDiff = diff;
            bestIdx = fIdx;
          }
        });
        const leftPct = pctForIndex(bestIdx, total);
        const cls = !e.ok || e.destructive ? "mark-err" : e.tool === "kvm_input" ? "mark-warn" : "mark-mcp";
        const tip = `${fmtTimeShort(e.tsUnix)} · ${e.tool} · ${e.summary}`;
        railParts.push(
          `<button type="button" class="scrubber-marker tick ${cls}" data-marker-fidx="${bestIdx}" style="left:${leftPct.toFixed(2)}%;" title="${esc(tip)}"></button>`
        );
        trackParts.push(
          `<span class="scrubber-track-mark tick ${cls}" style="left:${leftPct.toFixed(2)}%;"></span>`
        );
      });
      rail.innerHTML = railParts.join("");
      trackMarks.innerHTML = trackParts.join("");
      rail.querySelectorAll("[data-marker-fidx]").forEach((btn) => {
        btn.addEventListener("click", () => {
          stopPlayback();
          renderFrameAt(Number(btn.dataset.markerFidx));
        });
      });
    }
  }

  function renderTimelineScale() {
    const scaleEl = document.getElementById("tlTimeScale");
    const total = state.frames.length;
    if (!total) {
      scaleEl.innerHTML = "";
      return;
    }

    const tz = localTzLabel();
    if (total === 1) {
      scaleEl.innerHTML = `<span class="scale-tick" style="left:50%;">${esc(fmtTimeShort(state.frames[0].ts))} (${esc(tz)})</span>`;
      return;
    }

    let indices;
    if (total <= 6) {
      indices = [];
      let lastPct = -100;
      for (let i = 0; i < total; i += 1) {
        const pct = (i / (total - 1)) * 100;
        if (i === 0 || i === total - 1 || (pct - lastPct >= 14 && 100 - pct >= 14)) {
          indices.push(i);
          lastPct = pct;
        }
      }
    } else {
      indices = [
        0,
        Math.round((total - 1) * 0.25),
        Math.round((total - 1) * 0.5),
        Math.round((total - 1) * 0.75),
        total - 1,
      ];
    }

    const seen = new Set();
    const ticks = [];
    indices.forEach((idx, pos) => {
      if (seen.has(idx)) return;
      seen.add(idx);
      const isStart = pos === 0;
      const isEnd = pos === indices.length - 1;
      const pct = (idx / (total - 1)) * 100;
      const cls = isStart ? "start" : isEnd ? "end" : "";
      const label = isEnd
        ? `${fmtTimeShort(state.frames[idx].ts)} (${tz})`
        : fmtTimeShort(state.frames[idx].ts);
      ticks.push(
        `<span class="scale-tick ${cls}" style="left:${pct.toFixed(2)}%;">${esc(label)}</span>`
      );
    });
    scaleEl.innerHTML = ticks.join("");
  }

  function updateFrameTimelineUi() {
    const fill = document.getElementById("tlTrackFill");
    const badge = document.getElementById("tlClipBadge");
    const auditBtn = document.getElementById("tlOpenAuditBtn");
    const elapsedEl = document.getElementById("tlElapsed");
    const total = state.frames.length;

    if (!total) {
      fill.style.width = "0%";
      badge.classList.add("hidden");
      auditBtn.classList.add("hidden");
      elapsedEl.classList.add("hidden");
      return;
    }

    const pct = total <= 1 ? 100 : (state.frameIdx / (total - 1)) * 100;
    fill.style.width = `${pct.toFixed(2)}%`;

    const currentFrame = state.frames[state.frameIdx];
    if (total > 1) {
      const startTs = state.frames[0].ts;
      const endTs = state.frames[total - 1].ts;
      elapsedEl.textContent = `${fmtClockDuration(currentFrame.ts - startTs)} / ${fmtClockDuration(endTs - startTs)}`;
      elapsedEl.classList.remove("hidden");
    } else {
      elapsedEl.classList.add("hidden");
    }

    const activeSession = state.selectedSessionId
      ? state.daySessions.find((s) => s.groupId === state.selectedSessionId) || null
      : null;

    if (activeSession) {
      auditBtn.classList.remove("hidden");
      const matchingAction = (activeSession.entries || []).find(
        (e) => Math.abs(e.tsUnix - currentFrame.ts) <= 10
      );
      badge.textContent = matchingAction
        ? `MCP · ${activeSession.clientName} · ${matchingAction.tool}`
        : `MCP · ${activeSession.clientName} · ${activeSession.actionCount} action(s)`;
      badge.className =
        activeSession.errorCount > 0 || activeSession.destructiveCount > 0
          ? "pill pill-err"
          : "pill pill-info";
      badge.classList.remove("hidden");
      document.querySelectorAll("#tlMarkerRail .scrubber-marker.tick").forEach((el) => {
        el.classList.toggle("current", Number(el.dataset.markerFidx) === state.frameIdx);
      });
    } else {
      auditBtn.classList.add("hidden");
      const matchingSession = state.daySessions.find(
        (s) => !s.isAnchorOnly && s.frames.some((f) => f.frameId === currentFrame.frameId)
      );
      if (matchingSession) {
        badge.textContent = `MCP · ${matchingSession.clientName} (${matchingSession.actionCount}a)`;
        badge.className =
          matchingSession.errorCount > 0 || matchingSession.destructiveCount > 0
            ? "pill pill-err"
            : "pill pill-info";
        badge.classList.remove("hidden");
      } else {
        badge.classList.add("hidden");
      }
      document.querySelectorAll("#tlMarkerRail [data-marker-sid]").forEach((el) => {
        const isCur = Boolean(matchingSession && el.dataset.markerSid === matchingSession.groupId);
        el.classList.toggle("current", isCur);
      });
    }
  }

  function highlightActiveSearchCard() {
    const cards = document.querySelectorAll("#ftsResults .result-card");
    if (!state.frames.length) {
      cards.forEach((c) => c.classList.remove("active"));
      return;
    }
    const f = state.frames[state.frameIdx];
    cards.forEach((c) => {
      const fpMatch = Boolean(c.dataset.fp && c.dataset.fp === f.frameId);
      const tsMatch = Math.abs(Number(c.dataset.ts || 0) - f.ts) <= 5;
      c.classList.toggle("active", fpMatch || tsMatch);
    });
  }

  function syncFtsScopeUi() {
    const clipBtn = document.getElementById("ftsScopeClip");
    const dayBtn = document.getElementById("ftsScopeDay");
    const allBtn = document.getElementById("ftsScopeAll");
    clipBtn.disabled = !state.selectedSessionId;
    if (state.ftsScope === "clip" && !state.selectedSessionId) {
      state.ftsScope = "day";
    }
    clipBtn.classList.toggle("active", state.ftsScope === "clip");
    dayBtn.classList.toggle("active", state.ftsScope === "day");
    allBtn.classList.toggle("active", state.ftsScope === "all");
  }

  function selectTimelapseScope(sessionId, targetFrameId = null, targetTs = null) {
    stopPlayback();
    const session = sessionId
      ? state.daySessions.find((s) => s.groupId === sessionId) || null
      : null;

    if (session) {
      state.selectedSessionId = session.groupId;
      state.frames = session.frames;
      if (!state.ftsPinnedAll) {
        state.ftsScope = "clip";
      }
    } else {
      state.selectedSessionId = null;
      state.frames = state.allFrames;
      if (state.ftsScope === "clip") {
        state.ftsScope = "day";
      }
    }

    renderSessionSelector();
    syncFtsScopeUi();

    const scrubber = document.getElementById("tlScrubber");
    scrubber.max = String(Math.max(0, state.frames.length - 1));

    let nextIdx = session ? 0 : Math.max(0, state.frames.length - 1);
    if (targetFrameId) {
      const found = state.frames.findIndex((f) => f.frameId === targetFrameId);
      if (found >= 0) nextIdx = found;
    } else if (targetTs !== null && state.frames.length) {
      let best = 0;
      let bestDiff = Infinity;
      state.frames.forEach((f, idx) => {
        const diff = Math.abs(f.ts - targetTs);
        if (diff < bestDiff) {
          bestDiff = diff;
          best = idx;
        }
      });
      nextIdx = best;
    }

    renderTimelineMarkers();
    renderTimelineScale();
    renderFrameAt(nextIdx);
    runFtsSearch();
  }

  async function loadTimelapseDays() {
    try {
      const data = await apiGet("/extras/mcp/api/timelapse/days");
      document.getElementById("msdBanner").classList.toggle("hidden", !data.msdPaused);
      state.days = data.days || [];
      const chipsEl = document.getElementById("tlDateChips");
      if (!state.days.length) {
        chipsEl.innerHTML = "";
        state.allFrames = [];
        state.daySessions = [];
        state.selectedSessionId = null;
        state.frames = [];
        renderSessionSelector();
        syncFtsScopeUi();
        renderTimelineMarkers();
        renderTimelineScale();
        renderFrameAt(0);
        runFtsSearch();
        return;
      }
      if (!state.selectedDate || !state.days.some((d) => d.date === state.selectedDate)) {
        state.selectedDate = state.days[0].date;
      }
      chipsEl.innerHTML = state.days
        .map(
          (d) => `<button type="button" class="date-chip ${d.date === state.selectedDate ? "active" : ""}" data-date="${esc(d.date)}">${esc(d.date)} (${d.count})</button>`
        )
        .join("");
      chipsEl.querySelectorAll("[data-date]").forEach((btn) => {
        btn.addEventListener("click", () => {
          stopPlayback();
          loadFramesForDate(btn.dataset.date);
        });
      });
      await loadFramesForDate(state.selectedDate);
    } catch (err) {
      showError(err.message);
    }
  }

  async function loadFramesForDate(
    date,
    targetFrameId = null,
    targetTs = null,
    targetSessionId = null
  ) {
    state.selectedDate = date;
    document.querySelectorAll(".date-chip").forEach((b) => b.classList.toggle("active", b.dataset.date === date));

    const [framesRes, auditRes] = await Promise.allSettled([
      apiGet(`/extras/mcp/api/timelapse/frames?date=${encodeURIComponent(date)}&limit=2000`),
      apiGet(`/extras/mcp/api/audit?date=${encodeURIComponent(date)}`),
    ]);

    if (framesRes.status === "rejected") {
      throw framesRes.reason;
    }

    const data = framesRes.value;
    document.getElementById("msdBanner").classList.toggle("hidden", !data.msdPaused);
    state.allFrames = (data.frames || []).slice().reverse();

    const rawSessions =
      auditRes.status === "fulfilled" && Array.isArray(auditRes.value.sessions)
        ? auditRes.value.sessions
        : [];
    state.daySessions = mapSessionsToFrames(state.allFrames, rawSessions);

    const effectiveSessionId =
      targetSessionId && state.daySessions.some((s) => s.groupId === targetSessionId)
        ? targetSessionId
        : null;

    selectTimelapseScope(effectiveSessionId, targetFrameId, targetTs);
  }

  let debounceTimer = null;
  function renderFrameAt(idx) {
    const img = document.getElementById("tlImage");
    const empty = document.getElementById("tlEmptyState");
    if (!state.frames.length) {
      img.classList.add("hidden");
      empty.classList.remove("hidden");
      document.getElementById("tlTimestamp").textContent = "--";
      document.getElementById("tlCounter").textContent = "0 / 0";
      document.getElementById("tlScrubber").value = "0";
      updateFrameTimelineUi();
      highlightActiveSearchCard();
      return;
    }
    state.frameIdx = Math.max(0, Math.min(state.frames.length - 1, idx));
    const f = state.frames[state.frameIdx];
    document.getElementById("tlTimestamp").textContent = fmtTime(f.ts);
    document.getElementById("tlCounter").textContent = `${state.frameIdx + 1} / ${state.frames.length}`;
    document.getElementById("tlScrubber").value = String(state.frameIdx);
    updateFrameTimelineUi();
    highlightActiveSearchCard();

    clearTimeout(debounceTimer);
    debounceTimer = setTimeout(() => fetchFrameImage(f.frameId), 80);
  }

  async function fetchFrameImage(frameId) {
    if (state.imgAbort) state.imgAbort.abort();
    state.imgAbort = new AbortController();
    const img = document.getElementById("tlImage");
    const empty = document.getElementById("tlEmptyState");
    try {
      const url = `/extras/mcp/api/timelapse/frame?frameId=${encodeURIComponent(frameId)}`;
      const res = await fetch(url, { credentials: "same-origin", signal: state.imgAbort.signal });
      if (!res.ok) throw new Error(`HTTP ${res.status}`);
      const blob = await res.blob();
      const objUrl = URL.createObjectURL(blob);
      const prevUrl = img.dataset.objUrl;
      img.src = objUrl;
      img.dataset.objUrl = objUrl;
      if (prevUrl) URL.revokeObjectURL(prevUrl);
      img.classList.remove("hidden");
      empty.classList.add("hidden");
    } catch (err) {
      if (err.name !== "AbortError") {
        img.classList.add("hidden");
        empty.classList.remove("hidden");
      }
    }
  }

  function stopPlayback() {
    if (state.playTimer) {
      clearInterval(state.playTimer);
      state.playTimer = null;
    }
    document.getElementById("tlPlayBtn").innerHTML = "&#9654; Play";
  }

  function startPlaybackInterval() {
    const speed = Number(document.getElementById("tlSpeed").value) || 1600;
    state.playTimer = setInterval(() => {
      if (state.frameIdx >= state.frames.length - 1) {
        stopPlayback();
        return;
      }
      renderFrameAt(state.frameIdx + 1);
    }, speed);
  }

  document.getElementById("tlPlayBtn").addEventListener("click", () => {
    if (state.playTimer) {
      stopPlayback();
      return;
    }
    if (!state.frames.length) return;
    if (state.frames.length === 1) {
      renderFrameAt(0);
      return;
    }
    if (state.frameIdx >= state.frames.length - 1) {
      renderFrameAt(0);
    }
    document.getElementById("tlPlayBtn").innerHTML = "&#10074;&#10074; Pause";
    startPlaybackInterval();
  });

  document.getElementById("tlSpeed").addEventListener("change", () => {
    if (state.playTimer) {
      clearInterval(state.playTimer);
      startPlaybackInterval();
    }
  });

  document.getElementById("tlPrevBtn").addEventListener("click", () => { stopPlayback(); renderFrameAt(state.frameIdx - 1); });
  document.getElementById("tlNextBtn").addEventListener("click", () => { stopPlayback(); renderFrameAt(state.frameIdx + 1); });
  document.getElementById("tlScrubber").addEventListener("input", (e) => { stopPlayback(); renderFrameAt(Number(e.target.value)); });
  document.getElementById("tlRefreshBtn").addEventListener("click", () => { stopPlayback(); loadTimelapseDays(); });
  document.getElementById("tlOpenAuditBtn").addEventListener("click", () => {
    if (state.selectedSessionId) {
      state.auditView = "sessions";
      state.auditExpanded.set(state.selectedSessionId, true);
      state.lastAuditKey = "";
    }
    switchTab("audit");
  });

  document.getElementById("tlAllDayBtn").addEventListener("click", () => {
    state.ftsPinnedAll = false;
    selectTimelapseScope(null);
  });
  document.getElementById("tlSessionSelect").addEventListener("change", (e) => {
    state.ftsPinnedAll = false;
    selectTimelapseScope(e.target.value || null);
  });
  document.getElementById("tlPrevSessionBtn").addEventListener("click", () => {
    if (!state.daySessions.length) return;
    state.ftsPinnedAll = false;
    if (state.selectedSessionId === null) {
      selectTimelapseScope(state.daySessions[state.daySessions.length - 1].groupId);
      return;
    }
    const idx = state.daySessions.findIndex((s) => s.groupId === state.selectedSessionId);
    if (idx > 0) {
      selectTimelapseScope(state.daySessions[idx - 1].groupId);
    }
  });
  document.getElementById("tlNextSessionBtn").addEventListener("click", () => {
    if (!state.daySessions.length) return;
    state.ftsPinnedAll = false;
    if (state.selectedSessionId === null) {
      selectTimelapseScope(state.daySessions[0].groupId);
      return;
    }
    const idx = state.daySessions.findIndex((s) => s.groupId === state.selectedSessionId);
    if (idx >= 0 && idx < state.daySessions.length - 1) {
      selectTimelapseScope(state.daySessions[idx + 1].groupId);
    }
  });

  const scrubberWrap = document.getElementById("tlScrubberWrap");
  const hoverTip = document.getElementById("tlHoverTip");
  scrubberWrap.addEventListener("mousemove", (ev) => {
    if (!state.frames.length) {
      hoverTip.classList.add("hidden");
      return;
    }
    const rect = scrubberWrap.getBoundingClientRect();
    if (rect.width <= 0) return;
    const ratio = Math.max(0, Math.min(1, (ev.clientX - rect.left) / rect.width));
    const idx = Math.round(ratio * (state.frames.length - 1));
    const f = state.frames[idx];
    let hint = "";
    const activeSession = state.selectedSessionId
      ? state.daySessions.find((s) => s.groupId === state.selectedSessionId) || null
      : null;
    if (activeSession) {
      const act = (activeSession.entries || []).find((e) => Math.abs(e.tsUnix - f.ts) <= 10);
      if (act) hint = ` · ${act.tool}`;
    } else {
      const sess = state.daySessions.find(
        (s) => !s.isAnchorOnly && s.frames.some((sf) => sf.frameId === f.frameId)
      );
      if (sess) hint = ` · MCP ${sess.clientName}`;
    }
    hoverTip.textContent = `${fmtTimeShort(f.ts)} · #${idx + 1}/${state.frames.length}${hint}`;
    hoverTip.style.left = `${Math.max(10, Math.min(90, ratio * 100)).toFixed(1)}%`;
    hoverTip.classList.remove("hidden");
  });
  scrubberWrap.addEventListener("mouseleave", () => {
    hoverTip.classList.add("hidden");
  });

  async function jumpToFrameOrTs(framePath, ts, sessionId = null) {
    switchTab("timelapse");
    stopPlayback();
    if (sessionId) {
      state.ftsPinnedAll = false;
    }
    let date = null;
    if (framePath && framePath.includes("/")) {
      date = framePath.split("/")[0];
    } else if (ts) {
      const d = new Date(ts * 1000).toISOString().slice(0, 10);
      if (state.days.some((x) => x.date === d)) {
        date = d;
      } else if (state.days.length) {
        date = state.days[0].date;
      }
    } else if (state.days.length) {
      date = state.days[0].date;
    }
    if (date) {
      await loadFramesForDate(date, framePath, ts, sessionId);
    }
  }

  let ftsTimer = null;
  function currentSearchBounds() {
    if (state.ftsScope === "clip" && state.selectedSessionId) {
      const sess = state.daySessions.find((s) => s.groupId === state.selectedSessionId);
      if (sess) {
        return { sinceTs: sess.startTs - 20, untilTs: sess.endTs + 25 };
      }
    }
    if (state.ftsScope === "day" && state.selectedDate) {
      const parts = state.selectedDate.split("-").map(Number);
      if (parts.length === 3 && parts.every(Number.isFinite)) {
        const sinceTs = Math.floor(Date.UTC(parts[0], parts[1] - 1, parts[2], 0, 0, 0) / 1000);
        return { sinceTs, untilTs: sinceTs + 86399 };
      }
    }
    return { sinceTs: null, untilTs: null };
  }

  async function runFtsSearch() {
    const q = document.getElementById("ftsQuery").value.trim();
    const list = document.getElementById("ftsResults");
    const meta = document.getElementById("ftsMeta");
    const { sinceTs, untilTs } = currentSearchBounds();
    const scopeLabel =
      state.ftsScope === "clip"
        ? "in clip"
        : state.ftsScope === "day" && state.selectedDate
          ? `on ${state.selectedDate}`
          : "across all history";

    try {
      const params = new URLSearchParams();
      if (sinceTs !== null) params.set("sinceTs", String(sinceTs));
      if (untilTs !== null) params.set("untilTs", String(untilTs));
      if (!q) {
        params.set("limit", "25");
        const data = await apiGet(`/extras/mcp/api/memory/recent?${params.toString()}`);
        const caps = data.captures || [];
        meta.textContent = `${caps.length} recent capture(s) ${scopeLabel}`;
        renderSearchCards(list, caps.map((c) => ({
          ts: c.ts,
          titleHint: c.titleHint,
          snippet: c.text,
          framePath: c.framePath,
          mcpSession: c.mcpSession || null,
        })), false);
      } else {
        params.set("q", q);
        params.set("limit", "30");
        const data = await apiGet(`/extras/mcp/api/memory/search?${params.toString()}`);
        const hits = data.matches || [];
        meta.textContent = `${hits.length} match(es) ${scopeLabel}`;
        renderSearchCards(list, hits, true);
      }
      highlightActiveSearchCard();
    } catch (err) {
      meta.textContent = err.message;
      list.innerHTML = "";
    }
  }

  function renderSearchCards(container, items, allowHighlight) {
    if (!items.length) {
      container.innerHTML = `<div class="empty-box">No matches found.</div>`;
      return;
    }
    container.innerHTML = items
      .map((item) => {
        let snipHtml = esc(item.snippet || "");
        if (allowHighlight) {
          snipHtml = snipHtml
            .replace(/&lt;mark&gt;/g, "<mark>")
            .replace(/&lt;\/mark&gt;/g, "</mark>")
            .replace(/\[([^\]]+)\]/g, "<mark>$1</mark>");
        }
        const ms = item.mcpSession;
        let sessionTag;
        if (ms) {
          const cls = ms.errorCount > 0 || ms.destructiveCount > 0 ? "pill-err" : "pill-info";
          const range =
            ms.startTs === ms.endTs
              ? fmtTimeShort(ms.startTs)
              : `${fmtTimeShort(ms.startTs).slice(0, 5)}–${fmtTimeShort(ms.endTs).slice(0, 5)}`;
          const suffix =
            ms.errorCount > 0
              ? ` (${ms.errorCount} err)`
              : ms.destructiveCount > 0
                ? " (destr)"
                : "";
          sessionTag = `<span class="pill pill-xs ${cls}">MCP · ${esc(ms.clientName)} · ${esc(range)}${esc(suffix)}</span>`;
        } else {
          sessionTag = `<span class="pill pill-xs pill-muted">Manual / Idle</span>`;
        }
        const timeStr = state.ftsScope === "all" ? fmtTime(item.ts) : fmtTimeShort(item.ts);
        return `
          <button type="button" class="result-card" data-fp="${esc(item.framePath || "")}" data-ts="${item.ts || 0}" data-session-id="${esc(ms ? ms.groupId : "")}">
            <div class="result-top mono">
              <span>${esc(timeStr)}</span>
              ${sessionTag}
            </div>
            <div class="result-title">${esc(item.titleHint || "Capture")}</div>
            <div class="result-snip mono">${snipHtml}</div>
          </button>`;
      })
      .join("");
    container.querySelectorAll(".result-card").forEach((card) => {
      card.addEventListener("click", () => {
        jumpToFrameOrTs(
          card.dataset.fp || null,
          Number(card.dataset.ts) || null,
          card.dataset.sessionId || null
        );
      });
    });
  }

  document.getElementById("ftsScopeClip").addEventListener("click", () => {
    if (!state.selectedSessionId) return;
    state.ftsPinnedAll = false;
    state.ftsScope = "clip";
    syncFtsScopeUi();
    runFtsSearch();
  });
  document.getElementById("ftsScopeDay").addEventListener("click", () => {
    state.ftsPinnedAll = false;
    state.ftsScope = "day";
    syncFtsScopeUi();
    runFtsSearch();
  });
  document.getElementById("ftsScopeAll").addEventListener("click", () => {
    state.ftsPinnedAll = true;
    state.ftsScope = "all";
    syncFtsScopeUi();
    runFtsSearch();
  });

  document.getElementById("ftsQuery").addEventListener("input", () => {
    clearTimeout(ftsTimer);
    ftsTimer = setTimeout(runFtsSearch, 220);
  });
  document.getElementById("ftsClearBtn").addEventListener("click", () => {
    document.getElementById("ftsQuery").value = "";
    runFtsSearch();
  });

  // ---- TAB 2: OCR ----
  document.getElementById("runOcrBtn").addEventListener("click", async () => {
    const btn = document.getElementById("runOcrBtn");
    btn.disabled = true;
    btn.textContent = "Reading...";
    try {
      const data = await apiPost("/extras/mcp/api/ocr/snapshot", {});
      state.ocrData = data;
      state.selectedOcrIdx = -1;
      document.getElementById("ocrTiming").textContent =
        `${data.elapsedMs} ms · ${data.lines.length} lines (${data.width}x${data.height})`;
      const img = document.getElementById("ocrImage");
      img.src = data.imageDataUrl;
      document.getElementById("ocrStageInner").classList.remove("hidden");
      document.getElementById("ocrEmpty").classList.add("hidden");
      renderOcrBoxes();
    } catch (err) {
      showError(err.message);
    } finally {
      btn.disabled = false;
      btn.textContent = "Capture & Read Screen";
    }
  });

  function renderOcrBoxes() {
    const minConf = Number(document.getElementById("ocrConfSlider").value) / 100;
    document.getElementById("ocrConfVal").textContent = minConf.toFixed(2);
    const svg = document.getElementById("ocrSvg");
    const list = document.getElementById("ocrLines");
    if (!state.ocrData) return;

    const lines = state.ocrData.lines || [];
    const filtered = lines.map((l, idx) => ({ l, idx })).filter(({ l }) => l.confidence >= minConf);

    svg.setAttribute("viewBox", "0 0 1000 1000");
    svg.innerHTML = filtered
      .map(({ l, idx }) => {
        const sel = idx === state.selectedOcrIdx;
        const stroke = sel ? "#f59e0b" : "#3b6ef5";
        const fill = sel ? "rgba(245, 158, 11, 0.20)" : "rgba(59, 110, 245, 0.10)";
        return `<rect x="${l.x * 1000}" y="${l.y * 1000}" width="${l.w * 1000}" height="${l.h * 1000}" fill="${fill}" stroke="${stroke}" stroke-width="${sel ? 3.5 : 1.6}" vector-effect="non-scaling-stroke" />`;
      })
      .join("");

    list.innerHTML = filtered
      .map(({ l, idx }) => `
        <button type="button" class="result-card ${idx === state.selectedOcrIdx ? "active" : ""}" data-oidx="${idx}">
          <div class="result-top mono">
            <span>(${l.cx.toFixed(3)}, ${l.cy.toFixed(3)})</span>
            <span>${Math.round(l.confidence * 100)}%</span>
          </div>
          <div class="result-snip mono">${esc(l.text)}</div>
        </button>`)
      .join("");

    list.querySelectorAll("[data-oidx]").forEach((btn) => {
      btn.addEventListener("click", () => {
        state.selectedOcrIdx = Number(btn.dataset.oidx);
        renderOcrBoxes();
      });
    });
  }

  document.getElementById("ocrConfSlider").addEventListener("input", renderOcrBoxes);
  document.getElementById("copyOcrBtn").addEventListener("click", () => {
    if (!state.ocrData) return;
    navigator.clipboard?.writeText(state.ocrData.text || "").catch(() => {});
    const btn = document.getElementById("copyOcrBtn");
    btn.textContent = "Copied";
    setTimeout(() => { btn.textContent = "Copy Text"; }, 1200);
  });

  // ---- TAB 3: AUDIT ----
  function syncAuditViewUi() {
    const isSessions = state.auditView === "sessions";
    document.getElementById("auditModeSessions").classList.toggle("active", isSessions);
    document.getElementById("auditModeFlat").classList.toggle("active", !isSessions);
    document.getElementById("auditGrouped").classList.toggle("hidden", !isSessions);
    document.getElementById("auditFlatWrap").classList.toggle("hidden", isSessions);
    document.getElementById("auditExpandAllBtn").classList.toggle("hidden", !isSessions);
    document.getElementById("auditCollapseAllBtn").classList.toggle("hidden", !isSessions);
  }

  function renderAuditSessions(sessions) {
    const container = document.getElementById("auditGrouped");
    if (!sessions.length) {
      container.innerHTML = `<div class="panel-card empty-box">No MCP sessions recorded yet.</div>`;
      return;
    }

    container.innerHTML = sessions
      .map((s, idx) => {
        const expanded = state.auditExpanded.has(s.groupId)
          ? state.auditExpanded.get(s.groupId)
          : idx < 5;
        const timeRange =
          s.startTs === s.endTs
            ? fmtTime(s.startTs)
            : `${fmtTime(s.startTs)} – ${fmtTimeShort(s.endTs)}`;
        const statusBadge =
          s.errorCount > 0
            ? `<span class="pill pill-err">${s.errorCount} error(s)</span>`
            : `<span class="pill pill-ok">All OK</span>`;
        const destructiveBadge =
          s.destructiveCount > 0
            ? `<span class="pill pill-err">Destructive</span>`
            : "";

        const rowsHtml = (s.entries || [])
          .map((e, eIdx) => {
            const toolClass = e.destructive
              ? "pill-err"
              : e.tool === "kvm_input"
                ? "pill-warn"
                : "pill-neutral";
            const statusClass = e.ok ? "pill-ok" : "pill-err";
            const statusLabel = e.ok ? "OK" : "Error";
            return `
              <tr>
                <td class="mono muted">#${eIdx + 1}</td>
                <td class="mono">${esc(fmtTimeShort(e.tsUnix))}</td>
                <td><span class="pill mono ${toolClass}">${esc(e.tool)}</span></td>
                <td class="mono">${esc(e.summary)}${e.error ? ` <span class="muted">· ${esc(e.error)}</span>` : ""}</td>
                <td class="mono">${e.durationMs} ms</td>
                <td><span class="pill ${statusClass}">${statusLabel}</span></td>
                <td><button type="button" class="btn btn-xs" data-jump-ts="${e.tsUnix}" data-jump-session="${esc(s.groupId)}">View</button></td>
              </tr>`;
          })
          .join("");

        return `
          <div class="session-card ${expanded ? "" : "collapsed"}" data-group-id="${esc(s.groupId)}">
            <div class="session-card-head" data-toggle-session="${esc(s.groupId)}">
              <div class="session-head-left">
                <span class="session-chevron">${expanded ? "&#9660;" : "&#9654;"}</span>
                <span class="pill pill-info">${esc(s.clientName || "mcp-client")}</span>
                <span class="mono muted" title="${esc(s.sessionId)}">${esc(shortSid(s.sessionId))}</span>
                <span class="mono strong">${esc(timeRange)}</span>
                <span class="mono muted">(${fmtDur(s.durationSec)})</span>
              </div>
              <div class="session-head-right">
                <span class="pill pill-neutral">${s.actionCount} action(s)</span>
                ${statusBadge}
                ${destructiveBadge}
                <button type="button" class="btn btn-xs btn-primary" data-play-session="${esc(s.groupId)}" data-session-date="${esc(s.date)}" data-session-ts="${s.startTs}">Timelapse</button>
              </div>
            </div>
            <div class="session-card-body">
              <table class="audit-table">
                <thead>
                  <tr>
                    <th>#</th>
                    <th>Time</th>
                    <th>Tool</th>
                    <th>Action</th>
                    <th>Duration</th>
                    <th>Status</th>
                    <th>Frame</th>
                  </tr>
                </thead>
                <tbody>${rowsHtml}</tbody>
              </table>
            </div>
          </div>`;
      })
      .join("");

    container.querySelectorAll("[data-toggle-session]").forEach((head) => {
      head.addEventListener("click", (ev) => {
        if (ev.target.closest("[data-play-session]")) return;
        const gid = head.dataset.toggleSession;
        const card = head.closest(".session-card");
        const nextOpen = card.classList.contains("collapsed");
        card.classList.toggle("collapsed", !nextOpen);
        head.querySelector(".session-chevron").innerHTML = nextOpen ? "&#9660;" : "&#9654;";
        state.auditExpanded.set(gid, nextOpen);
      });
    });

    container.querySelectorAll("[data-play-session]").forEach((btn) => {
      btn.addEventListener("click", (ev) => {
        ev.stopPropagation();
        const gid = btn.dataset.playSession;
        const date = btn.dataset.sessionDate;
        const ts = Number(btn.dataset.sessionTs) || null;
        state.ftsPinnedAll = false;
        switchTab("timelapse");
        stopPlayback();
        if (date && state.days.some((d) => d.date === date)) {
          loadFramesForDate(date, null, null, gid);
        } else {
          jumpToFrameOrTs(null, ts, gid);
        }
      });
    });

    container.querySelectorAll("[data-jump-ts]").forEach((btn) => {
      btn.addEventListener("click", () => {
        jumpToFrameOrTs(null, Number(btn.dataset.jumpTs), btn.dataset.jumpSession || null);
      });
    });
  }

  function renderAuditFlat(rows) {
    const tbody = document.getElementById("auditBody");
    if (!rows.length) {
      tbody.innerHTML = `<tr><td colspan="7" class="muted" style="text-align:center;padding:24px;">No activity recorded yet.</td></tr>`;
      return;
    }
    tbody.innerHTML = rows
      .map((e) => {
        const toolClass = e.destructive ? "pill-err" : e.tool === "kvm_input" ? "pill-warn" : "pill-neutral";
        const statusClass = e.ok ? "pill-ok" : "pill-err";
        const statusLabel = e.ok ? "OK" : "Error";
        return `
          <tr>
            <td class="mono">${esc(fmtTime(e.tsUnix))}</td>
            <td class="mono">${esc(e.clientName || "mcp")}</td>
            <td><span class="pill mono ${toolClass}">${esc(e.tool)}</span></td>
            <td class="mono">${esc(e.summary)}${e.error ? ` <span class="muted">· ${esc(e.error)}</span>` : ""}</td>
            <td class="mono">${e.durationMs} ms</td>
            <td><span class="pill ${statusClass}">${statusLabel}</span></td>
            <td><button type="button" class="btn btn-xs" data-jump-ts="${e.tsUnix}">View</button></td>
          </tr>`;
      })
      .join("");
    tbody.querySelectorAll("[data-jump-ts]").forEach((btn) => {
      btn.addEventListener("click", () => jumpToFrameOrTs(null, Number(btn.dataset.jumpTs)));
    });
  }

  async function loadAudit(force = false) {
    const q = document.getElementById("auditFilter").value.trim();
    const tool = document.getElementById("auditTool").value;
    const params = new URLSearchParams({ limit: "200" });
    if (q) params.set("q", q);
    if (tool !== "all") params.set("tool", tool);
    try {
      const data = await apiGet(`/extras/mcp/api/audit?${params.toString()}`);
      const rows = data.entries || [];
      const sessions = data.sessions || [];
      const topId = rows.length ? rows[0].id : 0;
      const sig = `${state.auditView}|${q}|${tool}|${rows.length}|${sessions.length}|${topId}`;
      if (!force && sig === state.lastAuditKey) {
        return;
      }
      state.lastAuditKey = sig;
      syncAuditViewUi();
      renderAuditSessions(sessions);
      renderAuditFlat(rows);
    } catch (err) {
      showError(err.message);
    }
  }

  function startAuditPoll() {
    stopAuditPoll();
    state.auditTimer = setInterval(() => {
      if (state.activeTab === "audit" && document.visibilityState === "visible") {
        loadAudit(false);
      }
    }, 3000);
  }
  function stopAuditPoll() {
    if (state.auditTimer) {
      clearInterval(state.auditTimer);
      state.auditTimer = null;
    }
  }

  document.getElementById("auditModeSessions").addEventListener("click", () => {
    state.auditView = "sessions";
    syncAuditViewUi();
    loadAudit(true);
  });
  document.getElementById("auditModeFlat").addEventListener("click", () => {
    state.auditView = "flat";
    syncAuditViewUi();
    loadAudit(true);
  });
  document.getElementById("auditExpandAllBtn").addEventListener("click", () => {
    document.querySelectorAll("#auditGrouped .session-card").forEach((card) => {
      const gid = card.dataset.groupId;
      card.classList.remove("collapsed");
      const chev = card.querySelector(".session-chevron");
      if (chev) chev.innerHTML = "&#9660;";
      if (gid) state.auditExpanded.set(gid, true);
    });
  });
  document.getElementById("auditCollapseAllBtn").addEventListener("click", () => {
    document.querySelectorAll("#auditGrouped .session-card").forEach((card) => {
      const gid = card.dataset.groupId;
      card.classList.add("collapsed");
      const chev = card.querySelector(".session-chevron");
      if (chev) chev.innerHTML = "&#9654;";
      if (gid) state.auditExpanded.set(gid, false);
    });
  });

  document.getElementById("auditFilter").addEventListener("input", () => loadAudit(true));
  document.getElementById("auditTool").addEventListener("change", () => loadAudit(true));
  document.getElementById("auditRefreshBtn").addEventListener("click", () => loadAudit(true));

  // ---- Screen Alerts Tab ----
  const INTEGRATION_META = {
    discord: {
      label: "Discord",
      showUrl: true,
      urlLabel: "Webhook URL",
      urlPlaceholder: "https://discord.com/api/webhooks/...",
      urlHint: "Discord: Server Settings -> Integrations -> Webhooks",
      showTarget: false,
      showAuthPrimary: false,
      supportsThumb: true,
      thumbHint: "(sends JPEG image)",
      thumbNote: "",
    },
    telegram: {
      label: "Telegram",
      showUrl: false,
      showTarget: true,
      showAuthPrimary: true,
      authLabel: "Bot Token",
      authPlaceholder: "123456789:ABC...",
      authHint: "Create a bot with @BotFather on Telegram",
      supportsThumb: true,
      thumbHint: "(sends JPEG photo)",
      thumbNote: "",
    },
    slack: {
      label: "Slack",
      showUrl: true,
      urlLabel: "Webhook URL",
      urlPlaceholder: "https://hooks.slack.com/services/...",
      urlHint: "Slack Incoming Webhooks URL",
      showTarget: false,
      showAuthPrimary: false,
      supportsThumb: false,
      thumbHint: "",
      thumbNote: "Slack incoming webhooks support text only.",
    },
    ntfy: {
      label: "ntfy",
      showUrl: true,
      urlLabel: "Topic URL",
      urlPlaceholder: "https://ntfy.sh/my-kvm-alerts",
      urlHint: "Public ntfy.sh topic or your LAN ntfy server URL",
      showTarget: false,
      showAuthPrimary: true,
      authLabel: "Access Token (optional)",
      authPlaceholder: "tk_...",
      authHint: "Leave empty unless your ntfy topic requires authentication",
      supportsThumb: true,
      thumbHint: "(sends JPEG image)",
      thumbNote: "",
    },
    gotify: {
      label: "Gotify",
      showUrl: true,
      urlLabel: "Server URL",
      urlPlaceholder: "http://192.168.8.50:8080",
      urlHint: "Your Gotify server address",
      showTarget: false,
      showAuthPrimary: true,
      authLabel: "App Token",
      authPlaceholder: "Gotify application token",
      authHint: "Token from your Gotify Apps page",
      supportsThumb: false,
      thumbHint: "",
      thumbNote: "Gotify notifications support text only.",
    },
    custom: {
      label: "Custom",
      showUrl: true,
      urlLabel: "Webhook URL",
      urlPlaceholder: "https://... or http://192.168.x.x:5678/webhook",
      urlHint: "Sends JSON to n8n, Home Assistant, Node-RED, or any endpoint",
      showTarget: false,
      showAuthPrimary: false,
      supportsThumb: true,
      thumbHint: "(base64 JPEG in JSON)",
      thumbNote: "",
    },
  };

  function showAlertFormStatus(msg, isError = false) {
    const el = document.getElementById("alertFormStatus");
    if (!msg) {
      el.classList.add("hidden");
      el.classList.remove("toast-err");
      el.textContent = "";
      return;
    }
    el.textContent = msg;
    el.classList.toggle("toast-err", Boolean(isError));
    el.classList.remove("hidden");
  }

  function showAlertsGlobalToast(msg, isError = false) {
    const el = document.getElementById("alertsGlobalToast");
    if (!msg) {
      el.classList.add("hidden");
      el.classList.remove("toast-err");
      el.textContent = "";
      return;
    }
    el.textContent = msg;
    el.classList.toggle("toast-err", Boolean(isError));
    el.classList.remove("hidden");
  }

  function setAlertEditorOpen(open) {
    document.getElementById("alertEditorCard").classList.toggle("hidden", !open);
    document.getElementById("alertsGrid").classList.toggle("editor-open", Boolean(open));
  }

  function updateKeywordsUi() {
    const isRegex = document.getElementById("ruleMatchModeInput").value === "regex";
    document.getElementById("ruleKeywordsLabel").textContent = isRegex
      ? "Regex patterns (one per line)"
      : "Keywords (comma or newline separated)";
    document.getElementById("ruleKeywordsInput").placeholder = isRegex
      ? "disk\\s+(9\\d|100)%\n(panic|oops)"
      : "Kernel panic, Out of memory, ERROR";
    document.getElementById("ruleKeywordsHint").classList.toggle("hidden", !isRegex);
  }

  function updateIntegrationUi(hasSavedAuth = false, authPreview = "") {
    const key = INTEGRATION_META[state.alertIntegration] ? state.alertIntegration : "custom";
    state.alertIntegration = key;
    const meta = INTEGRATION_META[key];

    document.querySelectorAll("#integrationPicker [data-integration]").forEach((btn) => {
      btn.classList.toggle("active", btn.dataset.integration === key);
    });

    const urlField = document.getElementById("ruleUrlField");
    const urlInput = document.getElementById("ruleUrlInput");
    urlField.classList.toggle("hidden", !meta.showUrl);
    urlInput.required = meta.showUrl;
    if (meta.showUrl) {
      document.getElementById("ruleUrlLabel").textContent = meta.urlLabel;
      urlInput.placeholder = meta.urlPlaceholder;
      document.getElementById("ruleUrlHint").textContent = meta.urlHint;
    }

    const targetField = document.getElementById("ruleTargetField");
    const targetInput = document.getElementById("ruleTargetInput");
    targetField.classList.toggle("hidden", !meta.showTarget);
    targetInput.required = meta.showTarget;

    const authPrimaryField = document.getElementById("ruleAuthPrimaryField");
    const authPrimaryInput = document.getElementById("ruleAuthPrimaryInput");
    authPrimaryField.classList.toggle("hidden", !meta.showAuthPrimary);
    if (meta.showAuthPrimary) {
      document.getElementById("ruleAuthPrimaryLabel").textContent = meta.authLabel;
      authPrimaryInput.placeholder = hasSavedAuth
        ? (authPreview ? `Saved: ${authPreview}` : "Saved")
        : meta.authPlaceholder;
      document.getElementById("ruleAuthPrimaryHint").textContent = meta.authHint;
      document.getElementById("clearAuthPrimaryBtn").classList.toggle("hidden", !hasSavedAuth);
    }

    document.getElementById("ruleThumbField").classList.toggle("hidden", !meta.supportsThumb);
    document.getElementById("ruleThumbHint").textContent = meta.thumbHint || "";
    const noteEl = document.getElementById("ruleThumbNote");
    noteEl.textContent = meta.thumbNote || "";
    noteEl.classList.toggle("hidden", !meta.thumbNote);

    document.getElementById("customExtrasWrap").classList.toggle("hidden", key !== "custom");
  }

  function setInputSecretVisibility(inputId, btnId, visible) {
    const input = document.getElementById(inputId);
    const btn = document.getElementById(btnId);
    if (!input || !btn) return;
    input.type = visible ? "text" : "password";
    btn.textContent = visible ? "Hide" : "Show";
  }

  function resetAlertForm() {
    document.getElementById("alertFormTitle").textContent = "New Rule";
    document.getElementById("ruleIdInput").value = "";
    state.alertIntegration = "discord";
    document.getElementById("ruleNameInput").value = "";
    document.getElementById("ruleMatchModeInput").value = "any_of";
    document.getElementById("ruleKeywordsInput").value = "";
    document.getElementById("ruleUrlInput").value = "";
    document.getElementById("ruleTargetInput").value = "";
    document.getElementById("ruleAuthPrimaryInput").value = "";
    document.getElementById("ruleCooldownInput").value = "300";
    document.getElementById("ruleMinConsecutiveInput").value = "1";
    document.getElementById("ruleAuthHeaderInput").value = "";
    document.getElementById("ruleAuthHeaderInput").placeholder = "Authorization: Bearer <token>";
    document.getElementById("ruleHmacSecretInput").value = "";
    document.getElementById("ruleHmacSecretInput").placeholder = "Signs X-GLKVM-Signature-256";
    setInputSecretVisibility("ruleAuthHeaderInput", "toggleAuthHeaderBtn", true);
    setInputSecretVisibility("ruleAuthPrimaryInput", "toggleAuthPrimaryBtn", false);
    setInputSecretVisibility("ruleHmacSecretInput", "toggleHmacBtn", false);
    document.getElementById("ruleEnabledInput").checked = true;
    document.getElementById("ruleIgnoreCaseInput").checked = true;
    document.getElementById("ruleNotifyResolvedInput").checked = false;
    document.getElementById("ruleIgnoreMcpInput").checked = true;
    document.getElementById("ruleIncludeThumbInput").checked = false;
    document.getElementById("ruleTemplateInput").value = "";
    document.getElementById("clearAuthBtn").classList.add("hidden");
    document.getElementById("clearAuthPrimaryBtn").classList.add("hidden");
    document.getElementById("clearHmacBtn").classList.add("hidden");
    document.getElementById("alertMoreOptions").open = false;
    state.alertClearAuth = false;
    state.alertClearHmac = false;
    updateKeywordsUi();
    updateIntegrationUi(false, "");
    showAlertFormStatus("");
  }

  function populateAlertForm(rule) {
    document.getElementById("alertFormTitle").textContent = `Edit Rule: ${rule.name}`;
    document.getElementById("ruleIdInput").value = rule.id || "";
    state.alertIntegration = rule.integration || "custom";
    document.getElementById("ruleNameInput").value = rule.name || "";
    const mode = rule.matchMode || "any_of";
    document.getElementById("ruleMatchModeInput").value = mode;
    document.getElementById("ruleKeywordsInput").value =
      mode === "regex" ? (rule.keywords || []).join("\n") : (rule.keywords || []).join(", ");
    document.getElementById("ruleUrlInput").value = rule.url || "";
    document.getElementById("ruleTargetInput").value = rule.target || "";
    document.getElementById("ruleAuthPrimaryInput").value = "";
    document.getElementById("ruleCooldownInput").value = String(rule.cooldownSec ?? 300);
    document.getElementById("ruleMinConsecutiveInput").value = String(rule.minConsecutive ?? 1);
    document.getElementById("ruleAuthHeaderInput").value = "";
    document.getElementById("ruleAuthHeaderInput").placeholder = rule.hasAuthHeader
      ? (rule.authHeaderPreview ? `Saved: ${rule.authHeaderPreview}` : "Saved")
      : "Authorization: Bearer <token>";
    document.getElementById("ruleHmacSecretInput").value = "";
    document.getElementById("ruleHmacSecretInput").placeholder = rule.hasHmacSecret
      ? "Saved"
      : "Signs X-GLKVM-Signature-256";
    setInputSecretVisibility("ruleAuthHeaderInput", "toggleAuthHeaderBtn", true);
    setInputSecretVisibility("ruleAuthPrimaryInput", "toggleAuthPrimaryBtn", false);
    setInputSecretVisibility("ruleHmacSecretInput", "toggleHmacBtn", false);
    document.getElementById("clearAuthBtn").classList.toggle("hidden", !rule.hasAuthHeader);
    document.getElementById("clearHmacBtn").classList.toggle("hidden", !rule.hasHmacSecret);
    document.getElementById("ruleEnabledInput").checked = rule.enabled !== false;
    document.getElementById("ruleIgnoreCaseInput").checked = rule.ignoreCase !== false;
    document.getElementById("ruleNotifyResolvedInput").checked = Boolean(rule.notifyResolved);
    document.getElementById("ruleIgnoreMcpInput").checked = rule.ignoreDuringMcp !== false;
    document.getElementById("ruleIncludeThumbInput").checked = Boolean(rule.includeThumbnail);
    document.getElementById("ruleTemplateInput").value = rule.bodyTemplate || "";
    state.alertClearAuth = false;
    state.alertClearHmac = false;
    updateKeywordsUi();
    updateIntegrationUi(Boolean(rule.hasAuthHeader), rule.authHeaderPreview || "");
    showAlertFormStatus("");
  }

  function parseKeywordsInput(raw, matchMode) {
    const splitter = matchMode === "regex" ? /\r?\n/ : /[\n,]/;
    return String(raw || "")
      .split(splitter)
      .map((s) => s.trim())
      .filter(Boolean);
  }

  function matchModeLabel(mode) {
    return (
      {
        any_of: "any keyword",
        all_of: "all keywords",
        fuzzy: "fuzzy typos",
        regex: "regex",
      }[mode] || mode
    );
  }

  function renderAlertsRules() {
    const data = state.alertsData || { webhooksEnabled: false, rules: [] };
    document.getElementById("webhooksEnabledToggle").checked = Boolean(data.webhooksEnabled);
    const memfabOff = state.status && state.status.config && !state.status.config.memfabEnabled;
    document.getElementById("alertsMemfabWarn").classList.toggle("hidden", !memfabOff);

    const rules = data.rules || [];
    document.getElementById("alertsRuleCount").textContent = `${rules.length} rule${rules.length === 1 ? "" : "s"}`;
    const listEl = document.getElementById("alertRulesList");
    if (!rules.length) {
      listEl.innerHTML = `<div class="muted">No rules yet.</div>`;
      return;
    }

    listEl.innerHTML = rules
      .map((r) => {
        const integKey = r.integration || "custom";
        const integLabel = (INTEGRATION_META[integKey] && INTEGRATION_META[integKey].label) || integKey;
        const kwPreview = (r.keywords || []).map((k) => `<span class="pill pill-xs pill-neutral mono">${esc(k)}</span>`).join("");
        const statusBadge = r.enabled
          ? `<span class="pill pill-xs pill-ok">ON</span>`
          : `<span class="pill pill-xs pill-muted">PAUSED</span>`;
        const thumbBadge = r.includeThumbnail ? `<span class="pill pill-xs pill-info">screenshot</span>` : "";
        const targetText =
          integKey === "telegram" ? `Chat ${r.target || "--"}` : r.url;
        return `
          <div class="alert-rule-card">
            <div class="alert-rule-head">
              <div class="alert-rule-name">
                <span class="pill pill-xs pill-neutral">${esc(integLabel)}</span>
                <span>${esc(r.name)}</span>
                ${statusBadge}
              </div>
              <div class="alert-rule-actions">
                <button class="btn btn-xs" type="button" data-test-rule="${esc(r.id)}">Test</button>
                <button class="btn btn-xs" type="button" data-edit-rule="${esc(r.id)}">Edit</button>
                <button class="btn btn-xs btn-danger" type="button" data-del-rule="${esc(r.id)}">Delete</button>
              </div>
            </div>
            <div class="alert-rule-meta">
              ${kwPreview}
              <span class="pill pill-xs pill-muted">${esc(matchModeLabel(r.matchMode))}</span>
              <span class="pill pill-xs pill-muted">${Number(r.cooldownSec || 300)}s wait</span>
              ${thumbBadge}
            </div>
            <div class="alert-rule-url mono">${esc(targetText)}</div>
          </div>`;
      })
      .join("");

    listEl.querySelectorAll("[data-edit-rule]").forEach((btn) => {
      btn.addEventListener("click", () => {
        const rule = rules.find((x) => x.id === btn.dataset.editRule);
        if (rule) {
          populateAlertForm(rule);
          setAlertEditorOpen(true);
        }
      });
    });

    listEl.querySelectorAll("[data-del-rule]").forEach((btn) => {
      btn.addEventListener("click", async () => {
        const id = btn.dataset.delRule;
        try {
          await apiPost("/extras/mcp/api/webhooks/rules/delete", { id });
          if (document.getElementById("ruleIdInput").value === id) {
            resetAlertForm();
            setAlertEditorOpen(false);
          }
          await loadAlerts();
          showAlertsGlobalToast("Rule deleted");
        } catch (err) {
          showError(err.message);
        }
      });
    });

    listEl.querySelectorAll("[data-test-rule]").forEach((btn) => {
      btn.addEventListener("click", async () => {
        const id = btn.dataset.testRule;
        btn.disabled = true;
        btn.textContent = "Sending...";
        try {
          const resp = await apiPost("/extras/mcp/api/webhooks/test", { id });
          await loadAlerts();
          if (resp.ok) {
            showAlertsGlobalToast(`Test sent (HTTP ${resp.entry?.statusCode || 200})`);
          } else {
            showAlertsGlobalToast(`Test failed: ${resp.entry?.error || "error"}`, true);
          }
        } catch (err) {
          showAlertsGlobalToast(err.message, true);
        } finally {
          btn.disabled = false;
          btn.textContent = "Test";
        }
      });
    });
  }

  function renderAlertsHistory() {
    const history = (state.alertsData && state.alertsData.history) || [];
    document.getElementById("alertsHistoryCount").textContent = `${history.length} event${history.length === 1 ? "" : "s"}`;
    const tbody = document.getElementById("alertHistoryBody");
    if (!history.length) {
      tbody.innerHTML = `<tr><td colspan="6" class="muted">No alerts sent yet.</td></tr>`;
      return;
    }
    tbody.innerHTML = history
      .map((entry) => {
        const stateLabel =
          entry.state === "triggered" ? "Alert" : entry.state === "resolved" ? "Cleared" : "Test";
        const stateBadgeClass =
          entry.state === "triggered" ? "pill-err" : entry.state === "resolved" ? "pill-ok" : "pill-info";
        const delivClass = entry.ok ? "pill-ok" : "pill-err";
        const delivLabel = entry.ok
          ? `HTTP ${entry.statusCode || 200} (${entry.durationMs || 0}ms)`
          : `${entry.error || "failed"} (${entry.durationMs || 0}ms)`;
        const terms = (entry.matchedTerms || []).join(", ");
        const excerptHtml = `${terms ? `<strong>[${esc(terms)}]</strong> ` : ""}${esc((entry.excerpt || "").slice(0, 140))}`;
        const jumpBtn = entry.frameId
          ? `<button type="button" class="btn btn-xs" data-alert-frame="${esc(entry.frameId)}" data-alert-ts="${Number(entry.ts || 0)}">View Frame</button>`
          : `<span class="muted">--</span>`;
        return `
          <tr>
            <td class="mono">${esc(fmtTime(entry.ts))}</td>
            <td>${esc(entry.ruleName || entry.ruleId)}</td>
            <td><span class="pill pill-xs ${stateBadgeClass}">${esc(stateLabel)}</span></td>
            <td class="mono">${excerptHtml}</td>
            <td><span class="pill pill-xs ${delivClass}">${esc(delivLabel)}</span></td>
            <td>${jumpBtn}</td>
          </tr>`;
      })
      .join("");

    tbody.querySelectorAll("[data-alert-frame]").forEach((btn) => {
      btn.addEventListener("click", () => {
        jumpToFrameOrTs(btn.dataset.alertFrame || null, Number(btn.dataset.alertTs) || null);
      });
    });
  }

  async function loadAlerts() {
    try {
      const data = await apiGet("/extras/mcp/api/webhooks");
      state.alertsData = data;
      renderAlertsRules();
      renderAlertsHistory();
    } catch (err) {
      showError(err.message);
    }
  }

  document.getElementById("webhooksEnabledToggle").addEventListener("change", async (ev) => {
    try {
      await apiPost("/extras/mcp/api/webhooks/config", {
        webhooksEnabled: ev.target.checked,
      });
      await loadAlerts();
    } catch (err) {
      showError(err.message);
      ev.target.checked = !ev.target.checked;
    }
  });

  document.querySelectorAll("#integrationPicker [data-integration]").forEach((btn) => {
    btn.addEventListener("click", () => {
      state.alertIntegration = btn.dataset.integration;
      const rules = (state.alertsData && state.alertsData.rules) || [];
      const editing = rules.find((r) => r.id === document.getElementById("ruleIdInput").value);
      updateIntegrationUi(
        Boolean(editing && editing.hasAuthHeader && !state.alertClearAuth),
        (editing && !state.alertClearAuth && editing.authHeaderPreview) || ""
      );
    });
  });

  function wireSecretToggle(inputId, btnId) {
    document.getElementById(btnId).addEventListener("click", () => {
      const input = document.getElementById(inputId);
      setInputSecretVisibility(inputId, btnId, input.type === "password");
    });
  }
  wireSecretToggle("ruleAuthHeaderInput", "toggleAuthHeaderBtn");
  wireSecretToggle("ruleAuthPrimaryInput", "toggleAuthPrimaryBtn");
  wireSecretToggle("ruleHmacSecretInput", "toggleHmacBtn");

  document.getElementById("ruleMatchModeInput").addEventListener("change", updateKeywordsUi);
  document.getElementById("alertsGoSettingsBtn").addEventListener("click", () => switchTab("settings"));
  document.getElementById("alertsNewRuleBtn").addEventListener("click", () => {
    showAlertsGlobalToast("");
    resetAlertForm();
    setAlertEditorOpen(true);
  });
  function cancelAlertEditor() {
    resetAlertForm();
    setAlertEditorOpen(false);
  }
  document.getElementById("alertFormResetBtn").addEventListener("click", cancelAlertEditor);
  document.getElementById("alertFormCancelBtn").addEventListener("click", cancelAlertEditor);
  document.getElementById("alertsRefreshBtn").addEventListener("click", loadAlerts);

  function clearSavedAuth() {
    state.alertClearAuth = true;
    document.getElementById("ruleAuthHeaderInput").value = "";
    document.getElementById("ruleAuthPrimaryInput").value = "";
    document.getElementById("ruleAuthHeaderInput").placeholder = "Will clear on Save";
    document.getElementById("ruleAuthPrimaryInput").placeholder = "Will clear on Save";
    document.getElementById("clearAuthBtn").classList.add("hidden");
    document.getElementById("clearAuthPrimaryBtn").classList.add("hidden");
  }

  document.getElementById("clearAuthBtn").addEventListener("click", clearSavedAuth);
  document.getElementById("clearAuthPrimaryBtn").addEventListener("click", clearSavedAuth);

  document.getElementById("clearHmacBtn").addEventListener("click", () => {
    state.alertClearHmac = true;
    document.getElementById("ruleHmacSecretInput").value = "";
    document.getElementById("ruleHmacSecretInput").placeholder = "Will clear on Save";
    document.getElementById("clearHmacBtn").classList.add("hidden");
  });

  document.getElementById("alertRuleForm").addEventListener("submit", async (ev) => {
    ev.preventDefault();
    const saveBtn = document.getElementById("ruleSaveBtn");
    const matchMode = document.getElementById("ruleMatchModeInput").value;
    const keywords = parseKeywordsInput(
      document.getElementById("ruleKeywordsInput").value,
      matchMode
    );
    const integration = state.alertIntegration || "custom";
    const meta = INTEGRATION_META[integration] || INTEGRATION_META.custom;
    const idVal = document.getElementById("ruleIdInput").value.trim();
    const authVal = (
      meta.showAuthPrimary
        ? document.getElementById("ruleAuthPrimaryInput").value
        : document.getElementById("ruleAuthHeaderInput").value
    ).trim();
    const hmacVal = document.getElementById("ruleHmacSecretInput").value.trim();
    const tplVal = document.getElementById("ruleTemplateInput").value.trim();

    const payload = {
      id: idVal || null,
      name: document.getElementById("ruleNameInput").value.trim(),
      integration,
      enabled: document.getElementById("ruleEnabledInput").checked,
      keywords,
      matchMode,
      ignoreCase: document.getElementById("ruleIgnoreCaseInput").checked,
      cooldownSec: Number(document.getElementById("ruleCooldownInput").value) || 300,
      minConsecutive: Number(document.getElementById("ruleMinConsecutiveInput").value) || 1,
      notifyResolved: document.getElementById("ruleNotifyResolvedInput").checked,
      ignoreDuringMcp: document.getElementById("ruleIgnoreMcpInput").checked,
      url: meta.showUrl ? document.getElementById("ruleUrlInput").value.trim() : null,
      target: meta.showTarget ? document.getElementById("ruleTargetInput").value.trim() : null,
      includeThumbnail: meta.supportsThumb
        ? document.getElementById("ruleIncludeThumbInput").checked
        : false,
      bodyTemplate: integration === "custom" ? (tplVal || null) : null,
    };
    if (authVal) {
      payload.authHeader = authVal;
    } else if (state.alertClearAuth) {
      payload.clearAuthHeader = true;
    }
    if (integration === "custom") {
      if (hmacVal) {
        payload.hmacSecret = hmacVal;
      } else if (state.alertClearHmac) {
        payload.clearHmacSecret = true;
      }
    }

    saveBtn.disabled = true;
    showAlertFormStatus("");
    try {
      await apiPost("/extras/mcp/api/webhooks/rules", payload);
      await loadAlerts();
      resetAlertForm();
      setAlertEditorOpen(false);
      showAlertsGlobalToast("Rule saved");
    } catch (err) {
      showAlertFormStatus(err.message, true);
    } finally {
      saveBtn.disabled = false;
    }
  });

  // Initial UI state for Alerts form + initial load
  resetAlertForm();
  setAlertEditorOpen(false);

  // Initial load
  syncAuditViewUi();
  syncFtsScopeUi();
  loadStatus();
  loadTimelapseDays();
})();
