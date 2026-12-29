(() => {
  if (window.__tempestAgent) {
    return;
  }

  let driving = false;
  let driveEpoch = 0;
  let accentColor = "#c4a7e7";
  let agentLabel = "Agent";
  let animationsEnabled = true;
  let cursorX = 24;
  let cursorY = 24;
  let cursorVisible = false;

  let hostEl = null;
  let shadow = null;
  let frameEl = null;
  let highlightEl = null;
  let cursorEl = null;
  let cursorTagEl = null;
  let rippleEl = null;

  const refMap = new Map();
  let nextRefId = 1;
  const activeWaitCancels = new Set();

  const prefersReducedMotion = () => {
    try {
      return !animationsEnabled || (window.matchMedia && window.matchMedia("(prefers-reduced-motion: reduce)").matches);
    } catch (_) {
      return !animationsEnabled;
    }
  };

  const ensureOverlay = () => {
    if (hostEl && hostEl.isConnected) {
      return true;
    }
    const root = document.documentElement;
    if (!root) {
      return false;
    }
    hostEl = document.createElement("div");
    hostEl.setAttribute("data-tempest-agent-overlay", "1");
    hostEl.style.cssText =
      "position:fixed;inset:0;z-index:2147483647;pointer-events:none !important;contain:layout style;";
    shadow = hostEl.attachShadow({ mode: "closed" });

    const style = document.createElement("style");
    style.textContent = `
      :host { pointer-events: none !important; }
      * { box-sizing: border-box; pointer-events: none !important; }
      .frame {
        position: fixed;
        inset: 0;
        border: 2px solid var(--accent, #c4a7e7);
        box-shadow: inset 0 0 0 1px rgba(255,255,255,0.12);
        transition: box-shadow 150ms ease;
      }
      .frame.busy {
        box-shadow: inset 0 0 14px color-mix(in srgb, var(--accent, #c4a7e7) 35%, transparent);
      }
      .highlight {
        position: fixed;
        left: 0;
        top: 0;
        width: 0;
        height: 0;
        opacity: 0;
        border: 2px solid var(--accent, #c4a7e7);
        background: color-mix(in srgb, var(--accent, #c4a7e7) 14%, transparent);
        border-radius: 4px;
        transition: opacity 120ms ease;
      }
      .highlight.visible { opacity: 1; }
      .highlight.pulse {
        animation: tempest-pulse 120ms ease-out;
      }
      @keyframes tempest-pulse {
        0% { transform: scale(1); }
        50% { transform: scale(1.02); }
        100% { transform: scale(1); }
      }
      .cursor {
        position: fixed;
        left: 0;
        top: 0;
        opacity: 0;
        will-change: transform, opacity;
        display: flex;
        align-items: flex-start;
        gap: 4px;
      }
      .cursor.visible { opacity: 1; }
      .cursor svg {
        width: 20px;
        height: 20px;
        filter: drop-shadow(0 1px 2px rgba(0,0,0,0.45));
      }
      .cursor-tag {
        margin-top: 12px;
        padding: 1px 6px;
        border-radius: 999px;
        background: var(--accent, #c4a7e7);
        color: #16161e;
        font: 600 10px/14px -apple-system, BlinkMacSystemFont, sans-serif;
        letter-spacing: 0.01em;
        white-space: nowrap;
        box-shadow: 0 1px 4px rgba(0,0,0,0.3);
      }
      .ripple {
        position: fixed;
        left: 0;
        top: 0;
        width: 24px;
        height: 24px;
        margin-left: -12px;
        margin-top: -12px;
        border-radius: 999px;
        border: 2px solid var(--accent, #c4a7e7);
        opacity: 0;
        transform: scale(0.3);
      }
      .ripple.active {
        animation: tempest-ripple 140ms ease-out forwards;
      }
      @keyframes tempest-ripple {
        0% { opacity: 0.9; transform: scale(0.3); }
        100% { opacity: 0; transform: scale(1.8); }
      }
    `;

    frameEl = document.createElement("div");
    frameEl.className = "frame";
    highlightEl = document.createElement("div");
    highlightEl.className = "highlight";
    rippleEl = document.createElement("div");
    rippleEl.className = "ripple";

    cursorEl = document.createElement("div");
    cursorEl.className = "cursor";
    cursorEl.innerHTML =
      '<svg viewBox="0 0 24 24" fill="none"><path d="M4 3L19 11.5L12.2 13.4L9.2 20L4 3Z" fill="var(--accent, #c4a7e7)" stroke="#ffffff" stroke-width="1.8" stroke-linejoin="round"/></svg>';
    cursorTagEl = document.createElement("span");
    cursorTagEl.className = "cursor-tag";
    cursorTagEl.textContent = agentLabel;
    cursorEl.appendChild(cursorTagEl);

    shadow.append(style, frameEl, highlightEl, rippleEl, cursorEl);
    root.appendChild(hostEl);
    applyStyleState();
    return true;
  };

  const removeOverlay = () => {
    if (hostEl && hostEl.parentNode) {
      hostEl.parentNode.removeChild(hostEl);
    }
    hostEl = null;
    shadow = null;
    frameEl = null;
    highlightEl = null;
    cursorEl = null;
    cursorTagEl = null;
    rippleEl = null;
  };

  const applyStyleState = () => {
    if (!hostEl) return;
    hostEl.style.setProperty("--accent", accentColor);
    if (cursorTagEl) cursorTagEl.textContent = agentLabel;
    if (cursorEl) {
      cursorEl.style.transform = `translate3d(${cursorX}px, ${cursorY}px, 0)`;
      cursorEl.classList.toggle("visible", cursorVisible);
    }
  };

  // Capture-phase isTrusted input blocker: blocks real human clicks/typing while
  // allowing agent synthetic events (isTrusted === false) and wheel scrolling.
  const BLOCKED_EVENTS = [
    "pointerdown",
    "pointerup",
    "mousedown",
    "mouseup",
    "click",
    "dblclick",
    "auxclick",
    "contextmenu",
    "keydown",
    "keyup",
    "keypress",
    "beforeinput",
    "paste",
    "drop",
    "dragstart",
  ];
  // `submit` is not in the list: the browser itself fires it, trusted, for an
  // agent's click too, and a person cannot cause one without a blocked event.

  // The agent's own click on its way through WebKit (see `click`), whose
  // events are trusted. A person's never get this far meanwhile: the native
  // gate keeps them out of the page.
  let nativeClick = null;
  const CLICK_EVENTS = new Set(["pointerdown", "pointerup", "mousedown", "mouseup", "click"]);
  const shieldHandler = (event) => {
    if (!driving) return;
    if (nativeClick && event.isTrusted && CLICK_EVENTS.has(event.type)) {
      nativeClick.arrived = true;
      if (event.type === "click") nativeClick.landed();
      return;
    }
    if (event.isTrusted) {
      event.preventDefault();
      event.stopImmediatePropagation();
    }
  };
  for (const name of BLOCKED_EVENTS) {
    window.addEventListener(name, shieldHandler, true);
  }

  // An agent's page is kept from the keyboard, so WebKit counts it as not
  // focused: it moves the focus and fires `focusin` and `focusout`, but not
  // `focus` and `blur`. Fire those here when the browser did not.
  const firedByBrowser = { focus: null, blur: null };
  for (const [name, bubbling] of [["focus", "focusin"], ["blur", "focusout"]]) {
    window.addEventListener(name, (event) => {
      if (event.isTrusted) firedByBrowser[name] = event.composedPath()[0];
    }, true);
    window.addEventListener(bubbling, (event) => {
      const target = event.composedPath()[0];
      const fired = firedByBrowser[name] === target;
      firedByBrowser[name] = null;
      if (!driving || !event.isTrusted || fired) return;
      target.dispatchEvent(new FocusEvent(name, { composed: true, relatedTarget: event.relatedTarget }));
    }, true);
  }

  // Re-attach overlay if DOM wasn't ready when setDriving(true) ran.
  document.addEventListener("DOMContentLoaded", () => {
    if (driving) ensureOverlay();
  });

  const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

  const glideTo = async (targetX, targetY, rect) => {
    if (!driving || !ensureOverlay()) return;
    const dx = targetX - cursorX;
    const dy = targetY - cursorY;
    const dist = Math.hypot(dx, dy);
    const ms = prefersReducedMotion() ? 0 : dist < 24 ? 60 : 180;

    if (highlightEl && rect && rect.width > 0 && rect.height > 0) {
      highlightEl.style.left = `${rect.left}px`;
      highlightEl.style.top = `${rect.top}px`;
      highlightEl.style.width = `${rect.width}px`;
      highlightEl.style.height = `${rect.height}px`;
      highlightEl.classList.add("visible");
    }

    cursorVisible = true;
    cursorEl.classList.add("visible");
    if (ms > 0) {
      cursorEl.style.transition = `transform ${ms}ms cubic-bezier(0.22, 1, 0.36, 1)`;
    } else {
      cursorEl.style.transition = "none";
    }
    cursorX = targetX;
    cursorY = targetY;
    cursorEl.style.transform = `translate3d(${cursorX}px, ${cursorY}px, 0)`;

    if (ms > 0) {
      await sleep(ms);
    }
  };

  const triggerRipple = (x, y) => {
    if (!rippleEl || prefersReducedMotion()) return;
    rippleEl.classList.remove("active");
    rippleEl.style.left = `${x}px`;
    rippleEl.style.top = `${y}px`;
    void rippleEl.offsetWidth;
    rippleEl.classList.add("active");
  };

  const pulseHighlight = () => {
    if (!highlightEl || prefersReducedMotion()) return;
    highlightEl.classList.remove("pulse");
    void highlightEl.offsetWidth;
    highlightEl.classList.add("pulse");
  };

  const clearHighlightLater = () => {
    setTimeout(() => {
      if (highlightEl) highlightEl.classList.remove("visible", "pulse");
    }, 260);
  };

  const SENSITIVE_AUTOCOMPLETE_TOKENS = new Set([
    "one-time-code",
    "current-password",
    "new-password",
  ]);

  const isRedactedControl = (el) => {
    if (!(el instanceof Element)) return false;
    if (el instanceof HTMLInputElement) {
      const type = (el.getAttribute("type") || "").toLowerCase();
      if (type === "password") return true;
    }
    const rawAc = (el.getAttribute("autocomplete") || "").toLowerCase().trim();
    if (rawAc) {
      const tokens = rawAc.split(/\s+/);
      for (const tok of tokens) {
        if (SENSITIVE_AUTOCOMPLETE_TOKENS.has(tok) || tok.startsWith("cc-")) {
          return true;
        }
      }
    }
    return false;
  };

  const hasRedactedAncestor = (el) => {
    let cur = el;
    while (cur && cur instanceof Element) {
      if (isRedactedControl(cur)) return true;
      if (cur.parentElement) {
        cur = cur.parentElement;
      } else {
        const root = cur.getRootNode && cur.getRootNode();
        cur = root && root.host ? root.host : null;
      }
    }
    return false;
  };

  // Collect text from `node` while skipping any sensitive/redacted control or
  // any node nested inside a sensitive ancestor (e.g. an aria-labelledby target
  // pointing to a <span> inside a sensitive contenteditable).
  const safeTextContent = (node) => {
    if (!node) return "";
    if (node.nodeType === Node.TEXT_NODE) {
      if (node.parentElement && hasRedactedAncestor(node.parentElement)) return "";
      return node.textContent || "";
    }
    if (!(node instanceof Element)) return "";
    if (hasRedactedAncestor(node)) return "";
    let acc = "";
    for (const child of node.childNodes) {
      if (child.nodeType === Node.TEXT_NODE) {
        acc += " " + child.textContent;
      } else if (child instanceof Element && !isRedactedControl(child)) {
        acc += " " + safeTextContent(child);
      }
    }
    return collapse(acc);
  };

  const isVisible = (el) => {
    if (!(el instanceof Element)) return false;
    if (el === hostEl || el.getAttribute("data-tempest-agent-overlay") === "1") return false;
    if (el.getAttribute("aria-hidden") === "true") return false;
    const tag = el.tagName;
    if (tag === "SCRIPT" || tag === "STYLE" || tag === "NOSCRIPT" || tag === "TEMPLATE" || tag === "META" || tag === "LINK" || tag === "HEAD") {
      return false;
    }
    const style = window.getComputedStyle(el);
    if (!style || style.display === "none" || style.visibility === "hidden" || style.opacity === "0") {
      return false;
    }
    return true;
  };

  const implicitRole = (el) => {
    const explicit = el.getAttribute("role");
    if (explicit) return explicit.trim().toLowerCase();
    const tag = el.tagName.toLowerCase();
    switch (tag) {
      case "a": return el.hasAttribute("href") ? "link" : null;
      case "button": return "button";
      case "input": {
        const t = (el.getAttribute("type") || "text").toLowerCase();
        if (t === "checkbox") return "checkbox";
        if (t === "radio") return "radio";
        if (t === "button" || t === "submit" || t === "reset") return "button";
        if (t === "range") return "slider";
        if (t === "search") return "searchbox";
        return "textbox";
      }
      case "textarea": return "textbox";
      case "select": return "combobox";
      case "option": return "option";
      case "h1": case "h2": case "h3": case "h4": case "h5": case "h6": return "heading";
      case "img": return "img";
      case "nav": return "navigation";
      case "main": return "main";
      case "header": return "banner";
      case "footer": return "contentinfo";
      case "form": return "form";
      case "dialog": return "dialog";
      case "ul": case "ol": return "list";
      case "li": return "listitem";
      case "table": return "table";
      case "tr": return "row";
      case "td": return "cell";
      case "th": return "columnheader";
      default:
        if (el.isContentEditable) return "textbox";
        return null;
    }
  };

  const INTERACTIVE_ROLES = new Set([
    "button",
    "link",
    "textbox",
    "searchbox",
    "checkbox",
    "radio",
    "combobox",
    "listbox",
    "option",
    "slider",
    "switch",
    "tab",
    "menuitem",
  ]);

  const collapse = (text) => String(text || "").replace(/\s+/g, " ").trim();

  const accessibleName = (el) => {
    const aria = el.getAttribute("aria-label");
    if (aria) return collapse(aria);
    const labelledBy = el.getAttribute("aria-labelledby");
    if (labelledBy) {
      const joined = labelledBy
        .split(/\s+/)
        .map((id) => {
          const ref = document.getElementById(id);
          return ref ? safeTextContent(ref) : "";
        })
        .filter(Boolean)
        .join(" ");
      if (joined) return joined;
    }
    if (el.id) {
      try {
        const label = document.querySelector(`label[for="${CSS.escape(el.id)}"]`);
        if (label) {
          const t = safeTextContent(label);
          if (t) return t;
        }
      } catch (_) {}
    }
    if (el.closest && (el.tagName === "INPUT" || el.tagName === "SELECT" || el.tagName === "TEXTAREA")) {
      const wrapping = el.closest("label");
      if (wrapping) {
        const t = safeTextContent(wrapping);
        if (t) return t;
      }
    }
    for (const attr of ["alt", "title", "placeholder"]) {
      const v = el.getAttribute(attr);
      if (v) return collapse(v);
    }
    if (isRedactedControl(el) || hasRedactedAncestor(el)) {
      return "";
    }
    if (el.tagName === "INPUT" && ["button", "submit", "reset"].includes((el.getAttribute("type") || "").toLowerCase())) {
      const v = el.getAttribute("value");
      if (v) return collapse(v);
    }
    // Direct text only for container-like elements; full (redaction-filtered) text for leaf/interactive elements.
    const role = implicitRole(el);
    if (role === "button" || role === "link" || role === "heading" || role === "option" || role === "tab") {
      return safeTextContent(el).slice(0, 160);
    }
    let direct = "";
    for (const child of el.childNodes) {
      if (child.nodeType === Node.TEXT_NODE) {
        direct += " " + child.textContent;
      }
    }
    return collapse(direct).slice(0, 160);
  };

  const assignRef = (el) => {
    const ref = `e${nextRefId++}`;
    refMap.set(ref, new WeakRef(el));
    return ref;
  };

  const resolveTarget = ({ ref, selector, x, y }) => {
    if (ref) {
      const weak = refMap.get(ref);
      const el = weak ? weak.deref() : null;
      if (!el || !el.isConnected) {
        return {
          ok: false,
          code: "stale_ref",
          message: `Element ref ${ref} is no longer in the DOM; run browser_snapshot again.`,
        };
      }
      return { ok: true, element: el };
    }
    if (selector) {
      let el = null;
      try {
        el = document.querySelector(selector);
      } catch (err) {
        return { ok: false, code: "invalid_request", message: `Invalid selector: ${err}` };
      }
      if (!el) {
        return { ok: false, code: "element_not_found", message: `No element matched selector ${selector}` };
      }
      return { ok: true, element: el };
    }
    if (typeof x === "number" && typeof y === "number") {
      const el = document.elementFromPoint(x, y);
      if (!el) {
        return { ok: false, code: "element_not_found", message: `No element at (${x}, ${y})` };
      }
      return { ok: true, element: el, point: { x, y } };
    }
    return { ok: false, code: "invalid_request", message: "Specify ref, selector, or x/y coordinates." };
  };

  // Controls that answer a real click with a native menu, picker or panel,
  // which nobody may be there to close, and frames, whose content is not
  // the element the agent named.
  const NATIVE_UI =
    "select,option,iframe,frame,object,embed," +
    ["file", "color", "date", "datetime-local", "month", "week", "time"]
      .map((type) => `input[type=${type}]`)
      .join(",");

  // Whether a real click at the point would reach `el`, and is safe to make.
  const takesNativeClick = (el, x, y) => {
    if (x < 0 || y < 0 || x >= window.innerWidth || y >= window.innerHeight) return false;
    if (window.visualViewport && window.visualViewport.scale !== 1) return false;
    const label = el.closest("label");
    if (el.closest(NATIVE_UI) || (label && label.control && label.control.matches(NATIVE_UI))) return false;
    const hit = el.getRootNode().elementFromPoint(x, y);
    return !!hit && el.contains(hit) && !hit.closest(NATIVE_UI);
  };

  const syntheticClick = (el, cx, cy) => {
    const common = { bubbles: true, cancelable: true, clientX: cx, clientY: cy, button: 0, buttons: 1 };
    el.dispatchEvent(new PointerEvent("pointerdown", { ...common, pointerId: 1, pointerType: "mouse" }));
    el.dispatchEvent(new MouseEvent("mousedown", common));
    if (typeof el.focus === "function") {
      try { el.focus({ preventScroll: true }); } catch (_) {}
    }
    el.dispatchEvent(new PointerEvent("pointerup", { ...common, buttons: 0, pointerId: 1, pointerType: "mouse" }));
    el.dispatchEvent(new MouseEvent("mouseup", { ...common, buttons: 0 }));
    el.dispatchEvent(new MouseEvent("click", { ...common, buttons: 0 }));
  };

  const setNativeValue = (el, value) => {
    const proto =
      el instanceof HTMLTextAreaElement
        ? HTMLTextAreaElement.prototype
        : el instanceof HTMLInputElement
          ? HTMLInputElement.prototype
          : null;
    const desc = proto ? Object.getOwnPropertyDescriptor(proto, "value") : null;
    if (desc && typeof desc.set === "function") {
      desc.set.call(el, value);
    } else {
      el.value = value;
    }
  };

  window.__tempestAgent = {
    setDriving(active, opts) {
      driving = !!active;
      driveEpoch += 1;
      if (opts) {
        if (typeof opts.color === "string" && opts.color) accentColor = opts.color;
        if (typeof opts.label === "string" && opts.label) agentLabel = opts.label;
        if (typeof opts.animations === "boolean") animationsEnabled = opts.animations;
      }
      if (driving) {
        ensureOverlay();
        applyStyleState();
      } else {
        this.cancelWaits();
        removeOverlay();
      }
      return { ok: true, driving, epoch: driveEpoch };
    },

    setBusy(busy) {
      if (frameEl) frameEl.classList.toggle("busy", !!busy);
      return { ok: true };
    },

    hideForSnapshot(hidden) {
      if (hostEl) {
        hostEl.style.display = hidden ? "none" : "";
      }
      return { ok: true };
    },

    cancelWaits() {
      for (const cancel of Array.from(activeWaitCancels)) {
        try { cancel(); } catch (_) {}
      }
      activeWaitCancels.clear();
      return { ok: true };
    },

    viewportMetrics() {
      const text = collapse(document.body ? document.body.innerText : "");
      const hasElements = document.body ? document.body.querySelectorAll("img,canvas,svg,video,input,button").length > 0 : false;
      const docEl = document.documentElement;
      return {
        ok: true,
        visibilityState: document.visibilityState || "visible",
        hasVisibleContent: text.length > 0 || hasElements,
        scrollX: Math.max(0, Number(window.scrollX || 0)),
        scrollY: Math.max(0, Number(window.scrollY || 0)),
        innerWidth: Math.max(1, Number(window.innerWidth || 1)),
        innerHeight: Math.max(1, Number(window.innerHeight || 1)),
        docWidth: Math.max(1, Number((docEl && docEl.scrollWidth) || window.innerWidth || 1)),
        docHeight: Math.max(1, Number((docEl && docEl.scrollHeight) || window.innerHeight || 1)),
      };
    },

    async awaitPaintReady() {
      await new Promise((r) => requestAnimationFrame(() => requestAnimationFrame(r)));
      return this.viewportMetrics();
    },

    snapshot({ selector, maxDepth, interactiveOnly, refStart } = {}) {
      refMap.clear();
      const start = Number(refStart);
      if (Number.isFinite(start) && start >= 1) {
        nextRefId = Math.max(nextRefId, Math.floor(start));
      }
      let snapshotRefCount = 0;
      const limitDepth = typeof maxDepth === "number" && maxDepth > 0 ? Math.min(maxDepth, 40) : 20;
      const root = selector ? document.querySelector(selector) : document.body || document.documentElement;
      if (!root) {
        return {
          ok: false,
          code: "element_not_found",
          message: selector ? `No element matched selector ${selector}` : "Document has no body.",
        };
      }
      // If a selector targets inside a redacted control (e.g. a span inside a
      // sensitive contenteditable), redact immediately without emitting descendants.
      if (hasRedactedAncestor(root)) {
        return {
          ok: true,
          tree: "- textbox [value=[redacted]]",
          refCount: 0,
          nextRefId,
          truncated: false,
          viewportWidth: Math.round(window.innerWidth || 0),
          viewportHeight: Math.round(window.innerHeight || 0),
          hasVisibleContent: true,
        };
      }

      const lines = [];
      let truncated = false;
      const MAX_LINES = 600;

      const walk = (el, depth) => {
        if (lines.length >= MAX_LINES) {
          truncated = true;
          return;
        }
        if (depth > limitDepth || !isVisible(el)) return;

        const role = implicitRole(el);
        const interactive =
          (role && INTERACTIVE_ROLES.has(role)) ||
          el.hasAttribute("onclick") ||
          el.tabIndex >= 0;
        const name = accessibleName(el);
        const shouldEmit = interactiveOnly
          ? interactive
          : Boolean(role || name || interactive);

        let nextDepth = depth;
        if (shouldEmit) {
          const indent = "  ".repeat(depth);
          const tagLabel = role || el.tagName.toLowerCase();
          const parts = [`${indent}- ${tagLabel}`];
          if (name) {
            parts.push(JSON.stringify(name));
          }
          const attrs = [];
          if (interactive || role === "heading" || role === "dialog" || role === "img") {
            snapshotRefCount += 1;
            attrs.push(`ref=${assignRef(el)}`);
          }
          if (el.tagName.match(/^H[1-6]$/)) {
            attrs.push(`level=${el.tagName[1]}`);
          }
          const redacted = isRedactedControl(el);
          if (el instanceof HTMLInputElement || el instanceof HTMLTextAreaElement) {
            const type = (el.getAttribute("type") || "text").toLowerCase();
            if (type === "checkbox" || type === "radio") {
              attrs.push(el.checked ? "checked" : "unchecked");
            } else if (redacted) {
              attrs.push("value=[redacted]");
            } else if (el.value) {
              attrs.push(`value=${JSON.stringify(el.value.slice(0, 120))}`);
            }
          } else if (el instanceof HTMLSelectElement) {
            if (redacted) {
              attrs.push("value=[redacted]");
            } else {
              const opt = el.options[el.selectedIndex];
              if (opt) attrs.push(`value=${JSON.stringify(collapse(opt.textContent).slice(0, 80))}`);
            }
          } else if (el.isContentEditable) {
            if (redacted) {
              attrs.push("value=[redacted]");
            } else {
              const val = collapse(el.textContent).slice(0, 120);
              if (val) attrs.push(`value=${JSON.stringify(val)}`);
            }
          }
          if (el.disabled || el.getAttribute("aria-disabled") === "true") {
            attrs.push("disabled");
          }
          if (el.getAttribute("aria-expanded") === "true") attrs.push("expanded");
          if (el.getAttribute("aria-selected") === "true") attrs.push("selected");
          if (el.tagName === "A" && el.getAttribute("href")) {
            attrs.push(`href=${JSON.stringify(el.getAttribute("href").slice(0, 160))}`);
          }
          if (attrs.length > 0) {
            parts.push(`[${attrs.join(" ")}]`);
          }
          lines.push(parts.join(" "));
          nextDepth = depth + 1;
        }

        // Never descend into children of a redacted control (e.g. <option> under
        // a sensitive <select>, or text nodes inside a sensitive contenteditable).
        if (isRedactedControl(el)) {
          return;
        }

        // Traverse light DOM and open shadow roots.
        const children = el.shadowRoot ? Array.from(el.shadowRoot.children) : Array.from(el.children);
        for (const child of children) {
          walk(child, nextDepth);
          if (truncated) break;
        }
      };

      walk(root, 0);
      const hasVisibleContent = lines.length > 0 || collapse(root.textContent).length > 0;
      return {
        ok: true,
        tree: lines.join("\n"),
        refCount: snapshotRefCount,
        nextRefId,
        truncated,
        viewportWidth: Math.round(window.innerWidth || 0),
        viewportHeight: Math.round(window.innerHeight || 0),
        hasVisibleContent,
      };
    },

    rectFor({ ref, selector } = {}) {
      const resolved = resolveTarget({ ref, selector });
      if (!resolved.ok) return resolved;
      const el = resolved.element;
      el.scrollIntoView({ block: "center", inline: "center", behavior: "instant" });
      const r = el.getBoundingClientRect();
      const sx = Number(window.scrollX || 0);
      const sy = Number(window.scrollY || 0);
      return {
        ok: true,
        x: r.left,
        y: r.top,
        docX: r.left + sx,
        docY: r.top + sy,
        width: r.width,
        height: r.height,
      };
    },

    async click({ ref, selector, x, y } = {}) {
      if (!driving) {
        return { ok: false, code: "user_driving", message: "The user is currently driving this tab." };
      }
      const epoch = driveEpoch;
      const resolved = resolveTarget({ ref, selector, x, y });
      if (!resolved.ok) return resolved;
      const el = resolved.element;
      if (!resolved.point) {
        el.scrollIntoView({ block: "center", inline: "center", behavior: "instant" });
      }
      const rect = el.getBoundingClientRect();
      const cx = resolved.point ? resolved.point.x : rect.left + rect.width / 2;
      const cy = resolved.point ? resolved.point.y : rect.top + rect.height / 2;

      this.setBusy(true);
      await glideTo(cx, cy, rect);
      if (!driving || epoch !== driveEpoch) {
        this.setBusy(false);
        return { ok: false, code: "user_driving", message: "The user took control before the click completed." };
      }
      triggerRipple(cx, cy);
      if (!prefersReducedMotion()) {
        await sleep(40);
      }
      if (!driving || epoch !== driveEpoch || !el.isConnected) {
        this.setBusy(false);
        return !driving || epoch !== driveEpoch
          ? { ok: false, code: "user_driving", message: "The user took control before the click completed." }
          : { ok: false, code: "stale_ref", message: "Target element disconnected before click completed." };
      }

      const detail = `Clicked ${el.tagName.toLowerCase()}`;
      if (takesNativeClick(el, cx, cy)) {
        // The caller clicks at `native` through WebKit, then calls
        // `finishClick`.
        const click = { el, cx, cy, arrived: false };
        click.done = new Promise((resolve) => { click.landed = resolve; });
        nativeClick = click;
        this.setBusy(false);
        return { ok: true, detail, native: { x: cx, y: cy } };
      }
      syntheticClick(el, cx, cy);

      this.setBusy(false);
      clearHighlightLater();
      return { ok: true, detail };
    },

    // Second half of a native click. `sent` is false when it could not be made.
    async finishClick({ sent } = {}) {
      const click = nativeClick;
      // A click that loaded another document leaves nothing to finish here.
      if (!click) return { ok: true };
      if (sent) await Promise.race([click.done, sleep(500)]);
      // Lets the page's own handlers for the click finish.
      await sleep(0);
      if (nativeClick === click) nativeClick = null;
      clearHighlightLater();
      if (!driving) {
        return click.arrived
          ? { ok: true }
          : { ok: false, code: "user_driving", message: "The user took control before the click completed." };
      }
      // Never both: a page that saw any of the real click is not clicked again.
      if (!click.arrived) {
        if (!click.el.isConnected) {
          return { ok: false, code: "stale_ref", message: "Target element disconnected before click completed." };
        }
        syntheticClick(click.el, click.cx, click.cy);
      }
      return { ok: true };
    },

    async type({ ref, selector, text, clear, submit } = {}) {
      if (!driving) {
        return { ok: false, code: "user_driving", message: "The user is currently driving this tab." };
      }
      const epoch = driveEpoch;
      const resolved = resolveTarget({ ref, selector });
      if (!resolved.ok) return resolved;
      const el = resolved.element;
      el.scrollIntoView({ block: "center", inline: "center", behavior: "instant" });
      const rect = el.getBoundingClientRect();
      const cx = rect.left + rect.width / 2;
      const cy = rect.top + rect.height / 2;

      this.setBusy(true);
      await glideTo(cx, cy, rect);
      if (!driving || epoch !== driveEpoch || !el.isConnected) {
        this.setBusy(false);
        return !driving || epoch !== driveEpoch
          ? { ok: false, code: "user_driving", message: "The user took control before typing completed." }
          : { ok: false, code: "stale_ref", message: "Target element disconnected before typing completed." };
      }
      pulseHighlight();

      if (typeof el.focus === "function") {
        try { el.focus({ preventScroll: true }); } catch (_) {}
      }

      const valueStr = String(text ?? "");
      if (el instanceof HTMLSelectElement) {
        let matched = false;
        for (const opt of Array.from(el.options)) {
          if (opt.value === valueStr || collapse(opt.textContent) === valueStr) {
            el.value = opt.value;
            matched = true;
            break;
          }
        }
        if (!matched) {
          this.setBusy(false);
          clearHighlightLater();
          return { ok: false, code: "invalid_request", message: `No option matching ${JSON.stringify(valueStr)}` };
        }
        el.dispatchEvent(new Event("input", { bubbles: true }));
        el.dispatchEvent(new Event("change", { bubbles: true }));
      } else if (el instanceof HTMLInputElement || el instanceof HTMLTextAreaElement) {
        const nextVal = clear ? valueStr : `${el.value || ""}${valueStr}`;
        setNativeValue(el, nextVal);
        el.dispatchEvent(new InputEvent("input", { bubbles: true, data: valueStr, inputType: "insertText" }));
        el.dispatchEvent(new Event("change", { bubbles: true }));
      } else if (el.isContentEditable) {
        el.textContent = clear ? valueStr : `${el.textContent || ""}${valueStr}`;
        el.dispatchEvent(new InputEvent("input", { bubbles: true, data: valueStr, inputType: "insertText" }));
      } else {
        this.setBusy(false);
        clearHighlightLater();
        return { ok: false, code: "invalid_request", message: `Element ${el.tagName.toLowerCase()} is not editable.` };
      }

      if (submit) {
        const opts = { key: "Enter", code: "Enter", keyCode: 13, which: 13, bubbles: true, cancelable: true };
        el.dispatchEvent(new KeyboardEvent("keydown", opts));
        el.dispatchEvent(new KeyboardEvent("keypress", opts));
        el.dispatchEvent(new KeyboardEvent("keyup", opts));
        const form = el.form || (el.closest && el.closest("form"));
        if (form) {
          if (typeof form.requestSubmit === "function") {
            form.requestSubmit();
          } else {
            form.dispatchEvent(new Event("submit", { bubbles: true, cancelable: true }));
          }
        }
      }

      this.setBusy(false);
      clearHighlightLater();
      return { ok: true, detail: `Typed into ${el.tagName.toLowerCase()}` };
    },

    async press({ key, ref } = {}) {
      if (!driving) {
        return { ok: false, code: "user_driving", message: "The user is currently driving this tab." };
      }
      const epoch = driveEpoch;
      let target = document.activeElement || document.body || document.documentElement;
      if (ref) {
        const resolved = resolveTarget({ ref });
        if (!resolved.ok) return resolved;
        target = resolved.element;
        target.scrollIntoView({ block: "center", inline: "center", behavior: "instant" });
        const rect = target.getBoundingClientRect();
        this.setBusy(true);
        await glideTo(rect.left + rect.width / 2, rect.top + rect.height / 2, rect);
        if (!driving || epoch !== driveEpoch || !target.isConnected) {
          this.setBusy(false);
          return !driving || epoch !== driveEpoch
            ? { ok: false, code: "user_driving", message: "The user took control before key press completed." }
            : { ok: false, code: "stale_ref", message: "Target element disconnected before key press completed." };
        }
        if (typeof target.focus === "function") {
          try { target.focus({ preventScroll: true }); } catch (_) {}
        }
      }
      const k = String(key || "");
      const keyCode = k === "Enter" ? 13 : k === "Escape" ? 27 : k === "Tab" ? 9 : k === "Space" || k === " " ? 32 : 0;
      const evKey = k === "Space" ? " " : k;
      const opts = { key: evKey, code: k, keyCode, which: keyCode, bubbles: true, cancelable: true };
      const downNotCancelled = target.dispatchEvent(new KeyboardEvent("keydown", opts));
      target.dispatchEvent(new KeyboardEvent("keypress", opts));
      target.dispatchEvent(new KeyboardEvent("keyup", opts));

      // Scroll helpers for navigation keys when not handled by the page.
      if (downNotCancelled && (target === document.body || target === document.documentElement)) {
        const pageStep = Math.round((window.innerHeight || 600) * 0.85);
        if (k === "PageDown" || k === "Space" || k === " ") window.scrollBy(0, pageStep);
        else if (k === "PageUp") window.scrollBy(0, -pageStep);
        else if (k === "Home") window.scrollTo(0, 0);
        else if (k === "End") window.scrollTo(0, document.documentElement.scrollHeight);
      }
      this.setBusy(false);
      clearHighlightLater();
      return { ok: true, detail: `Pressed ${k}` };
    },

    wait({ selector, text, networkIdle, timeoutMs } = {}) {
      const limit = Math.max(1, Math.min(Number(timeoutMs) || 10000, 60000));
      const started = performance.now();

      return new Promise((resolve) => {
        let settled = false;
        let observer = null;
        let timer = null;
        let pollTimer = null;
        let lastResourceCount = performance.getEntriesByType("resource").length;
        let quietSince = performance.now();

        const finish = (result) => {
          if (settled) return;
          settled = true;
          activeWaitCancels.delete(cancel);
          if (observer) observer.disconnect();
          if (timer) clearTimeout(timer);
          if (pollTimer) clearInterval(pollTimer);
          resolve(result);
        };

        const cancel = () => finish({ ok: false, code: "user_driving", message: "Wait cancelled." });
        activeWaitCancels.add(cancel);

        const check = () => {
          if (selector) {
            try {
              const el = document.querySelector(selector);
              if (el && isVisible(el)) {
                finish({ ok: true, matched: `selector:${selector}`, elapsedMs: Math.round(performance.now() - started) });
                return true;
              }
            } catch (err) {
              finish({ ok: false, code: "invalid_request", message: `Invalid selector: ${err}` });
              return true;
            }
          }
          if (text) {
            const bodyText = document.body ? document.body.innerText : "";
            if (bodyText && bodyText.includes(text)) {
              finish({ ok: true, matched: `text:${text}`, elapsedMs: Math.round(performance.now() - started) });
              return true;
            }
          }
          if (networkIdle) {
            const now = performance.now();
            const count = performance.getEntriesByType("resource").length;
            if (count !== lastResourceCount) {
              lastResourceCount = count;
              quietSince = now;
            }
            if (document.readyState === "complete" && now - quietSince >= 500) {
              finish({ ok: true, matched: "network_idle", elapsedMs: Math.round(now - started) });
              return true;
            }
          }
          return false;
        };

        if (check()) return;

        if (selector || text) {
          observer = new MutationObserver(() => { check(); });
          observer.observe(document.documentElement || document, {
            childList: true,
            subtree: true,
            characterData: true,
            attributes: true,
          });
        }
        pollTimer = setInterval(() => { check(); }, 100);
        timer = setTimeout(() => {
          finish({ ok: false, code: "timeout", message: `Timed out after ${limit} ms waiting for condition.` });
        }, limit);
      });
    },
  };
})();
