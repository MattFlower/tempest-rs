// Tempest's element and region picker. Evaluated in the browser pane's own
// content world ("tempest.client"), never the page's: page scripts cannot
// see these functions or the `tempestPicker` handler, which exists only in
// that world. Everything drawn is in a closed shadow root that takes no
// pointer events, so the page's own elements are what is under the mouse.
//
// A click (moving less than DRAG px) picks the element under it; a drag
// picks the region it covers. Up and Down walk to the parent and the first
// child of the element shown. Escape gives up. Clicks on the page do
// nothing while picking. One pick, then the picker is gone.
(() => {
  const world = window;
  if (world.__tempestPick) {
    world.__tempestPick.stop();
  }
  const handler = world.webkit && world.webkit.messageHandlers && world.webkit.messageHandlers.tempestPicker;
  if (!handler) {
    return;
  }
  const DRAG = 6;
  const HTML_LIMIT = 20000;
  const TEXT_LIMIT = 300;
  const ELEMENT_LIMIT = 40;
  const STYLES = [
    "display", "position", "flex-direction", "justify-content", "align-items", "gap",
    "grid-template-columns", "width", "height", "margin", "padding", "color",
    "background-color", "font-family", "font-size", "font-weight", "line-height",
    "border", "border-radius", "opacity", "overflow", "z-index",
  ];
  const ACCENT = "#c4a7e7";

  const host = document.createElement("tempest-picker");
  host.style.cssText =
    "all: initial; position: fixed; inset: 0; z-index: 2147483647; pointer-events: none;";
  const root = host.attachShadow({ mode: "closed" });
  root.innerHTML = `
    <style>
      * { pointer-events: none; box-sizing: border-box; }
      .box { position: fixed; display: none; border: 2px solid ${ACCENT};
             background: rgba(196, 167, 231, 0.15); border-radius: 2px; }
      .label { position: fixed; display: none; padding: 2px 6px; border-radius: 4px;
               background: #232136; color: #e0def4; font: 11px/1.4 -apple-system, sans-serif;
               white-space: nowrap; max-width: 60vw; overflow: hidden; text-overflow: ellipsis; }
      .region { position: fixed; display: none; border: 1px dashed ${ACCENT};
                background: rgba(196, 167, 231, 0.12); }
    </style>
    <div class="box"></div><div class="region"></div><div class="label"></div>`;
  const box = root.querySelector(".box");
  const label = root.querySelector(".label");
  const regionBox = root.querySelector(".region");
  (document.documentElement || document).appendChild(host);

  let hovered = null;
  let start = null;
  let dragging = false;
  let done = false;

  const describe = (element) => {
    let text = element.tagName.toLowerCase();
    if (element.id) {
      text += "#" + element.id;
    } else if (typeof element.className === "string" && element.className.trim()) {
      text += "." + element.className.trim().split(/\s+/).slice(0, 2).join(".");
    }
    return text;
  };

  const show = (element) => {
    hovered = element;
    if (!element) {
      box.style.display = label.style.display = "none";
      return;
    }
    const rect = element.getBoundingClientRect();
    Object.assign(box.style, {
      display: "block", left: rect.left + "px", top: rect.top + "px",
      width: rect.width + "px", height: rect.height + "px",
    });
    label.textContent = `${describe(element)} · ${Math.round(rect.width)}×${Math.round(rect.height)}`;
    const above = rect.top > 24;
    Object.assign(label.style, {
      display: "block", left: Math.max(0, rect.left) + "px",
      top: (above ? rect.top - 22 : Math.min(innerHeight - 22, rect.bottom + 4)) + "px",
    });
  };

  const isOurs = (element) => element === host;
  const at = (x, y) => {
    const element = document.elementFromPoint(x, y);
    return element && !isOurs(element) ? element : null;
  };

  // A selector that finds this element and no other, as short as can be.
  const quote = (value) => (window.CSS && CSS.escape ? CSS.escape(value) : value.replace(/[^\w-]/g, "\\$&"));
  const unique = (selector) => {
    try {
      return document.querySelectorAll(selector).length === 1;
    } catch (_) {
      return false;
    }
  };
  const selectorOf = (element) => {
    if (!(element instanceof Element)) {
      return "";
    }
    if (element.id && unique("#" + quote(element.id))) {
      return "#" + quote(element.id);
    }
    for (const attribute of ["data-testid", "data-test", "data-cy", "name", "aria-label"]) {
      const value = element.getAttribute(attribute);
      if (value) {
        const selector = `${element.tagName.toLowerCase()}[${attribute}="${value.replace(/"/g, '\\"')}"]`;
        if (unique(selector)) {
          return selector;
        }
      }
    }
    const parts = [];
    let node = element;
    while (node && node.nodeType === 1 && node !== document.documentElement && parts.length < 6) {
      let part = node.tagName.toLowerCase();
      if (node.id && unique("#" + quote(node.id))) {
        parts.unshift("#" + quote(node.id));
        break;
      }
      const classes = typeof node.className === "string"
        ? node.className.trim().split(/\s+/).filter((name) => name && !name.includes(":")).slice(0, 2)
        : [];
      if (classes.length) {
        part += "." + classes.map(quote).join(".");
      }
      const parent = node.parentElement;
      if (parent) {
        const same = Array.from(parent.children).filter((child) => child.tagName === node.tagName);
        if (same.length > 1) {
          part += `:nth-of-type(${same.indexOf(node) + 1})`;
        }
      }
      parts.unshift(part);
      if (unique(parts.join(" > "))) {
        break;
      }
      node = parent;
    }
    return parts.join(" > ");
  };

  // Values that must not leave the page: passwords, card details, codes.
  const sensitive = (element) => {
    const type = (element.getAttribute("type") || "").toLowerCase();
    const autocomplete = (element.getAttribute("autocomplete") || "").toLowerCase().split(/\s+/);
    return type === "password" || autocomplete.some((token) => token.startsWith("cc-") || token === "one-time-code");
  };
  const markupOf = (element) => {
    const copy = element.cloneNode(true);
    const fields = [copy, ...copy.querySelectorAll("input, textarea")];
    for (const field of fields) {
      if (!(field instanceof Element) || !/^(INPUT|TEXTAREA)$/.test(field.tagName) || !sensitive(field)) {
        continue;
      }
      if (field.hasAttribute("value")) {
        field.setAttribute("value", "[redacted]");
      }
      if (field.tagName === "TEXTAREA" && field.textContent) {
        field.textContent = "[redacted]";
      }
    }
    const html = copy.outerHTML || "";
    return html.length > HTML_LIMIT ? html.slice(0, HTML_LIMIT) : html;
  };

  const textOf = (element) => {
    if (/^(INPUT|TEXTAREA|SELECT)$/.test(element.tagName)) {
      return element.getAttribute("aria-label") || element.getAttribute("placeholder") || element.getAttribute("name") || "";
    }
    const text = element.getAttribute("aria-label") || element.innerText || element.getAttribute("alt") || element.getAttribute("title") || "";
    return text.replace(/\s+/g, " ").trim().slice(0, TEXT_LIMIT);
  };

  const rectOf = (rect) => ({ x: rect.left, y: rect.top, width: rect.width, height: rect.height });
  const page = () => ({
    url: location.href,
    title: document.title,
    viewport: { width: innerWidth, height: innerHeight },
  });

  const element = (target) => {
    const computed = getComputedStyle(target);
    const styles = {};
    for (const name of STYLES) {
      styles[name] = computed.getPropertyValue(name);
    }
    return {
      kind: "element",
      ...page(),
      rect: rectOf(target.getBoundingClientRect()),
      element: {
        selector: selectorOf(target),
        tag: target.tagName.toLowerCase(),
        html: markupOf(target),
        text: textOf(target),
        styles,
      },
    };
  };

  const visible = (element, rect) => {
    if (rect.width === 0 || rect.height === 0 || element.closest("[aria-hidden='true']")) {
      return false;
    }
    const style = getComputedStyle(element);
    return style.visibility !== "hidden" && style.display !== "none" && style.opacity !== "0";
  };
  const notable = (element) =>
    /^(A|BUTTON|INPUT|SELECT|TEXTAREA|LABEL|IMG|SVG|VIDEO|H1|H2|H3|H4|H5|H6|LI|TD|TH)$/i.test(element.tagName) ||
    element.hasAttribute("role") ||
    Array.from(element.childNodes).some((node) => node.nodeType === 3 && node.textContent.trim());

  const region = (area) => {
    const found = [];
    let total = 0;
    for (const candidate of document.body ? document.body.querySelectorAll("*") : []) {
      if (isOurs(candidate) || !notable(candidate)) {
        continue;
      }
      const rect = candidate.getBoundingClientRect();
      const inside = rect.left < area.x + area.width && rect.right > area.x && rect.top < area.y + area.height && rect.bottom > area.y;
      if (!inside || !visible(candidate, rect)) {
        continue;
      }
      // An element inside one already listed adds nothing.
      if (found.some((entry) => entry.node.contains(candidate))) {
        continue;
      }
      total += 1;
      if (found.length < ELEMENT_LIMIT) {
        found.push({ node: candidate, rect });
      }
    }
    let ancestor = found.length ? found[0].node : at(area.x + area.width / 2, area.y + area.height / 2);
    for (const entry of found) {
      while (ancestor && !ancestor.contains(entry.node)) {
        ancestor = ancestor.parentElement;
      }
    }
    return {
      kind: "region",
      ...page(),
      rect: area,
      region: {
        ancestor: ancestor ? selectorOf(ancestor) : "",
        total,
        elements: found.map((entry) => ({
          selector: selectorOf(entry.node),
          tag: entry.node.tagName.toLowerCase(),
          text: textOf(entry.node).slice(0, 120),
          rect: rectOf(entry.rect),
        })),
      },
    };
  };

  const post = (message) => {
    try {
      handler.postMessage(JSON.stringify(message));
    } catch (_) {}
  };

  // The overlay goes first, and a frame is drawn without it, so that the
  // screenshot taken next shows only the page.
  const finish = (message) => {
    if (done) {
      return;
    }
    stop();
    requestAnimationFrame(() => requestAnimationFrame(() => post(message)));
  };

  const block = (event) => {
    event.preventDefault();
    event.stopImmediatePropagation();
  };

  const listeners = {
    pointermove(event) {
      if (start && !dragging && Math.hypot(event.clientX - start.x, event.clientY - start.y) >= DRAG) {
        dragging = true;
        show(null);
      }
      if (dragging) {
        const x = Math.min(start.x, event.clientX);
        const y = Math.min(start.y, event.clientY);
        Object.assign(regionBox.style, {
          display: "block", left: x + "px", top: y + "px",
          width: Math.abs(event.clientX - start.x) + "px", height: Math.abs(event.clientY - start.y) + "px",
        });
        label.textContent = `Region · ${Math.round(Math.abs(event.clientX - start.x))}×${Math.round(Math.abs(event.clientY - start.y))}`;
        Object.assign(label.style, { display: "block", left: x + "px", top: Math.max(0, y - 22) + "px" });
        block(event);
        return;
      }
      const element = at(event.clientX, event.clientY);
      if (element !== hovered) {
        show(element);
      }
    },
    pointerdown(event) {
      block(event);
      if (event.button === 0) {
        start = { x: event.clientX, y: event.clientY };
        dragging = false;
      }
    },
    pointerup(event) {
      block(event);
      if (!start || event.button !== 0) {
        return;
      }
      const from = start;
      start = null;
      if (dragging) {
        const area = {
          x: Math.min(from.x, event.clientX), y: Math.min(from.y, event.clientY),
          width: Math.abs(event.clientX - from.x), height: Math.abs(event.clientY - from.y),
        };
        finish(region(area));
      } else {
        const target = hovered || at(event.clientX, event.clientY);
        if (target) {
          finish(element(target));
        }
      }
    },
    keydown(event) {
      if (event.key === "Escape") {
        block(event);
        stop();
        post({ kind: "cancel" });
      } else if (event.key === "ArrowUp" && hovered && hovered.parentElement && hovered.parentElement !== document.documentElement) {
        block(event);
        show(hovered.parentElement);
      } else if (event.key === "ArrowDown" && hovered && hovered.firstElementChild) {
        block(event);
        show(hovered.firstElementChild);
      }
    },
  };
  for (const name of ["mousedown", "mouseup", "click", "dblclick", "auxclick", "contextmenu", "submit", "dragstart"]) {
    listeners[name] = block;
  }
  for (const name of ["keyup", "keypress"]) {
    listeners[name] = (event) => {
      if (event.key === "Escape" || event.key === "ArrowUp" || event.key === "ArrowDown") {
        block(event);
      }
    };
  }

  function stop() {
    done = true;
    for (const [name, listener] of Object.entries(listeners)) {
      window.removeEventListener(name, listener, true);
    }
    host.remove();
    if (world.__tempestPick && world.__tempestPick.stop === stop) {
      delete world.__tempestPick;
    }
  }

  for (const [name, listener] of Object.entries(listeners)) {
    window.addEventListener(name, listener, true);
  }
  world.__tempestPick = { stop };
})();
