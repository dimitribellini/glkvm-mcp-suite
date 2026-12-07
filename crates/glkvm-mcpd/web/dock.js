(() => {
  if (document.getElementById("glkvm-mcp-dock-root")) {
    return;
  }

  function isAuthRoute() {
    const path = window.location.pathname || "/";
    const hash = window.location.hash || "";
    return path.startsWith("/login") || path.startsWith("/init") || hash.startsWith("#/login");
  }

  // Mount inside isolated Shadow DOM on document.body (never mutate inside Vue #app)
  const host = document.createElement("div");
  host.id = "glkvm-mcp-dock-root";
  const shadow = host.attachShadow({ mode: "open" });

  const style = document.createElement("style");
  style.textContent = `
    .dock-pill {
      position: fixed;
      top: 10px;
      left: 520px;
      z-index: 2147483000;
      display: inline-flex;
      align-items: center;
      gap: 6px;
      height: 30px;
      padding: 0 11px;
      border-radius: 6px;
      border: 1px solid #3b6ef5;
      background: #3b6ef5;
      color: #ffffff;
      font-family: Inter, -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, Arial, sans-serif;
      font-size: 12px;
      font-weight: 500;
      cursor: pointer;
      box-shadow: 0 2px 8px rgba(0, 0, 0, 0.35);
      transition: background 0.15s, border-color 0.15s;
    }
    .dock-pill svg {
      stroke: #ffffff;
      flex-shrink: 0;
    }
    .dock-pill:hover {
      background: #2f5fe0;
      border-color: #2f5fe0;
    }
    .dock-pill.hidden {
      display: none;
    }
    .modal-backdrop {
      position: fixed;
      inset: 0;
      z-index: 2147483600;
      background: rgba(10, 11, 13, 0.78);
      backdrop-filter: blur(4px);
      display: flex;
      align-items: center;
      justify-content: center;
      padding: 16px;
    }
    .modal-backdrop.hidden {
      display: none;
    }
    .modal-frame-wrap {
      width: min(1400px, 96vw);
      height: min(860px, 92vh);
      border-radius: 10px;
      overflow: hidden;
      border: 1px solid #383a40;
      background: #1a1b1e;
      box-shadow: 0 24px 60px rgba(0, 0, 0, 0.65);
    }
    .modal-iframe {
      width: 100%;
      height: 100%;
      border: 0;
      display: block;
      background: #1a1b1e;
    }
  `;

  const btn = document.createElement("button");
  btn.type = "button";
  btn.className = "dock-pill hidden";
  btn.title = "Open Timelapse & MCP";
  btn.innerHTML = `
    <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" aria-hidden="true">
      <circle cx="12" cy="12" r="9"></circle>
      <path d="M12 7v5l3 2"></path>
    </svg>
    <span>Timelapse &amp; MCP</span>
  `;

  const backdrop = document.createElement("div");
  backdrop.className = "modal-backdrop hidden";
  backdrop.innerHTML = `<div class="modal-frame-wrap"></div>`;
  const frameWrap = backdrop.querySelector(".modal-frame-wrap");

  shadow.appendChild(style);
  shadow.appendChild(btn);
  shadow.appendChild(backdrop);

  function findHeaderElement() {
    const candidates = document.querySelectorAll("header, .header-wrapper, [class*='header']");
    for (const el of candidates) {
      const r = el.getBoundingClientRect();
      if (r.width >= 300 && r.height >= 32 && r.height <= 90 && r.top >= -4 && r.top <= 24) {
        return el;
      }
    }
    return null;
  }

  function findHeaderBounds() {
    const header = findHeaderElement();
    if (!header) return null;
    const hRect = header.getBoundingClientRect();

    const vw = window.innerWidth || document.documentElement.clientWidth || 1280;
    let helpRight = 0;
    let maxLeftRight = 0;
    let minRightLeft = vw - 360;

    const nodes = header.querySelectorAll("a, button, [role='menuitem'], [role='button'], li, span, div");
    for (const el of nodes) {
      const r = el.getBoundingClientRect();
      if (r.width < 18 || r.width > 240 || r.height < 16 || r.height > 64) continue;
      const text = (el.textContent || "").trim();
      const lower = text.toLowerCase();
      if (
        (lower === "help" || text === "帮助" || text === "ヘルプ") &&
        r.left < vw * 0.65
      ) {
        let anchorRect = r;
        const parentItem = el.closest("a, button, [role='menuitem'], [role='button'], li");
        if (parentItem && header.contains(parentItem)) {
          const pr = parentItem.getBoundingClientRect();
          if (pr.width >= r.width && pr.width <= 240) anchorRect = pr;
        }
        helpRight = Math.max(helpRight, anchorRect.right);
      } else if (r.left >= 0 && r.right < vw * 0.55) {
        maxLeftRight = Math.max(maxLeftRight, r.right);
      } else if (r.left > vw * 0.55 && r.right <= vw + 2) {
        minRightLeft = Math.min(minRightLeft, r.left);
      }
    }

    const leftNavRight = helpRight > 0 ? helpRight : maxLeftRight;
    if (leftNavRight <= 0) {
      return null;
    }

    return {
      headerRect: hRect,
      leftNavRight,
      minRightLeft,
    };
  }

  let lastPosKey = "";
  function positionPill() {
    if (document.fullscreenElement || isAuthRoute()) {
      btn.classList.add("hidden");
      lastPosKey = "hidden";
      return;
    }

    const info = findHeaderBounds();
    if (!info) {
      btn.classList.add("hidden");
      lastPosKey = "hidden";
      return;
    }

    btn.classList.remove("hidden");
    const { headerRect, leftNavRight, minRightLeft } = info;
    const pillW = btn.offsetWidth || 138;
    const centeredTop = Math.max(6, Math.round(headerRect.top + (headerRect.height - 30) / 2));

    let nextTop;
    let nextLeft;
    let nextRight;
    if (leftNavRight > 0 && leftNavRight + 16 + pillW + 12 <= minRightLeft) {
      nextTop = `${centeredTop}px`;
      nextLeft = `${Math.round(leftNavRight + 16)}px`;
      nextRight = "auto";
    } else {
      nextTop = `${Math.round(headerRect.bottom + 8)}px`;
      nextLeft = "auto";
      nextRight = "14px";
    }

    const key = `${nextTop}|${nextLeft}|${nextRight}`;
    if (key !== lastPosKey) {
      btn.style.top = nextTop;
      btn.style.left = nextLeft;
      btn.style.right = nextRight;
      lastPosKey = key;
    }
  }

  let headerObserver = null;
  let observedHeader = null;
  function observeHeader() {
    if (typeof ResizeObserver === "undefined") return;
    const header = findHeaderElement();
    if (!header || header === observedHeader) return;
    if (headerObserver) {
      headerObserver.disconnect();
    }
    observedHeader = header;
    headerObserver = new ResizeObserver(() => syncDock());
    headerObserver.observe(header);
  }

  let bodyObserver = null;
  let syncTimer = null;
  function scheduleSync() {
    if (syncTimer !== null) return;
    syncTimer = setTimeout(() => {
      syncTimer = null;
      syncDock();
    }, 120);
  }

  function observeBody() {
    if (bodyObserver || typeof MutationObserver === "undefined" || !document.body) return;
    bodyObserver = new MutationObserver((mutations) => {
      for (const m of mutations) {
        if (m.target === host || host.contains(m.target)) continue;
        scheduleSync();
        break;
      }
    });
    bodyObserver.observe(document.body, { childList: true, subtree: true });
  }

  function syncDock() {
    observeHeader();
    positionPill();
  }

  function mount() {
    if (document.body && !host.isConnected) {
      document.body.appendChild(host);
    }
    observeBody();
    syncDock();
  }

  let modalOpen = false;
  function keyGuard(ev) {
    if (!modalOpen) return;
    if (ev.key === "Escape") {
      ev.preventDefault();
      ev.stopImmediatePropagation();
      closeModal();
      return;
    }
    ev.stopImmediatePropagation();
  }

  function openModal() {
    if (modalOpen) return;
    modalOpen = true;
    if (document.activeElement && typeof document.activeElement.blur === "function") {
      document.activeElement.blur();
    }
    const iframe = document.createElement("iframe");
    iframe.className = "modal-iframe";
    iframe.src = "/extras/mcp/?embed=1";
    iframe.title = "GLKVM Timelapse and MCP";
    frameWrap.replaceChildren(iframe);
    backdrop.classList.remove("hidden");
    window.addEventListener("keydown", keyGuard, true);
    window.addEventListener("keyup", keyGuard, true);
    window.addEventListener("keypress", keyGuard, true);
  }

  function closeModal() {
    if (!modalOpen) return;
    modalOpen = false;
    backdrop.classList.add("hidden");
    frameWrap.replaceChildren();
    window.removeEventListener("keydown", keyGuard, true);
    window.removeEventListener("keyup", keyGuard, true);
    window.removeEventListener("keypress", keyGuard, true);
  }

  btn.addEventListener("click", openModal);
  backdrop.addEventListener("click", (ev) => {
    if (ev.target === backdrop) closeModal();
  });
  window.addEventListener("message", (ev) => {
    if (ev.origin === window.location.origin && ev.data && ev.data.type === "glkvm-mcp-close") {
      closeModal();
    }
  });
  document.addEventListener("fullscreenchange", syncDock);
  document.addEventListener("visibilitychange", syncDock);
  window.addEventListener("resize", syncDock);
  window.addEventListener("hashchange", syncDock);
  window.addEventListener("popstate", syncDock);
  window.addEventListener("load", syncDock);
  if (document.fonts && document.fonts.ready) {
    document.fonts.ready.then(syncDock).catch(() => {});
  }

  if (document.readyState === "loading") {
    document.addEventListener("DOMContentLoaded", mount, { once: true });
  } else {
    mount();
  }
  setTimeout(syncDock, 350);
  setTimeout(syncDock, 1200);
  setTimeout(syncDock, 3000);
})();
