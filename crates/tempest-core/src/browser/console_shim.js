(() => {
  try {
    if (window.__tempestConsoleShimInstalled) {
      return;
    }
    window.__tempestConsoleShimInstalled = true;

    const MAX_TEXT = 4096;
    const MAX_URL = 1024;
    const MAX_DEPTH = 4;

    const post = (payload) => {
      try {
        const handler =
          window.webkit &&
          window.webkit.messageHandlers &&
          window.webkit.messageHandlers.tempestConsole;
        if (handler && typeof handler.postMessage === "function") {
          handler.postMessage(JSON.stringify(payload));
        }
      } catch (_) {}
    };

    const serializeValue = (val, depth, seen) => {
      if (val === null) return "null";
      if (val === undefined) return "undefined";
      const t = typeof val;
      if (t === "string") return val;
      if (t === "number" || t === "boolean" || t === "bigint") return String(val);
      if (t === "symbol") return val.toString();
      if (t === "function") return `[Function ${val.name || "anonymous"}]`;
      if (val instanceof Error) {
        return val.stack ? String(val.stack) : `${val.name || "Error"}: ${val.message || ""}`;
      }
      if (depth >= MAX_DEPTH) return "[Object]";
      if (seen.has(val)) return "[Circular]";
      seen.add(val);
      try {
        if (Array.isArray(val)) {
          const items = val.slice(0, 20).map((item) => serializeValue(item, depth + 1, seen));
          if (val.length > 20) items.push(`…+${val.length - 20}`);
          return `[${items.join(", ")}]`;
        }
        const keys = Object.keys(val).slice(0, 20);
        const pairs = keys.map((k) => {
          try {
            return `${k}: ${serializeValue(val[k], depth + 1, seen)}`;
          } catch (_) {
            return `${k}: [Unreadable]`;
          }
        });
        return `{${pairs.join(", ")}}`;
      } catch (_) {
        return String(val);
      } finally {
        seen.delete(val);
      }
    };

    const formatArgs = (args) => {
      const parts = [];
      let total = 0;
      for (let i = 0; i < args.length; i++) {
        const piece = serializeValue(args[i], 0, new Set());
        parts.push(piece);
        total += piece.length + 1;
        if (total >= MAX_TEXT) break;
      }
      return parts.join(" ").slice(0, MAX_TEXT);
    };

    const origConsole = window.console;
    if (origConsole && !Object.isFrozen(origConsole)) {
      for (const level of ["debug", "log", "info", "warn", "error"]) {
        const orig = origConsole[level];
        if (typeof orig !== "function") continue;
        try {
          origConsole[level] = function (...args) {
            try {
              post({ kind: "console", level, text: formatArgs(args) });
            } catch (_) {}
            return orig.apply(this, args);
          };
        } catch (_) {}
      }
    }

    window.addEventListener("error", (event) => {
      try {
        const text = event.error
          ? serializeValue(event.error, 0, new Set())
          : String(event.message || "Script error");
        post({
          kind: "console",
          level: "error",
          text: text.slice(0, MAX_TEXT),
          source: event.filename ? String(event.filename).slice(0, 512) : undefined,
          line: typeof event.lineno === "number" ? event.lineno : undefined,
          column: typeof event.colno === "number" ? event.colno : undefined,
        });
      } catch (_) {}
    });

    window.addEventListener("unhandledrejection", (event) => {
      try {
        const reason = serializeValue(event.reason, 0, new Set());
        post({
          kind: "console",
          level: "error",
          text: `Unhandled promise rejection: ${reason}`.slice(0, MAX_TEXT),
        });
      } catch (_) {}
    });

    // Lightweight failed-request observer (fetch + XHR). Never inspects bodies or headers.
    const resolveUrl = (input) => {
      try {
        if (typeof input === "string") return new URL(input, document.baseURI).href.slice(0, MAX_URL);
        if (input && typeof input.url === "string") return String(input.url).slice(0, MAX_URL);
      } catch (_) {}
      return String(input || "").slice(0, MAX_URL);
    };

    if (typeof window.fetch === "function") {
      const origFetch = window.fetch.bind(window);
      try {
        window.fetch = function (input, init) {
          const started = performance.now();
          const method = String(
            (init && init.method) || (input && input.method) || "GET"
          ).toUpperCase();
          const url = resolveUrl(input);
          return origFetch(input, init).then(
            (resp) => {
              try {
                if (resp && typeof resp.status === "number" && resp.status >= 400) {
                  post({
                    kind: "failedRequest",
                    method,
                    url,
                    status: resp.status,
                    durationMs: Math.round(performance.now() - started),
                  });
                }
              } catch (_) {}
              return resp;
            },
            (err) => {
              try {
                post({
                  kind: "failedRequest",
                  method,
                  url,
                  error: serializeValue(err, 0, new Set()).slice(0, 512),
                  durationMs: Math.round(performance.now() - started),
                });
              } catch (_) {}
              throw err;
            }
          );
        };
      } catch (_) {}
    }

    if (typeof XMLHttpRequest === "function" && XMLHttpRequest.prototype) {
      const origOpen = XMLHttpRequest.prototype.open;
      const origSend = XMLHttpRequest.prototype.send;
      try {
        XMLHttpRequest.prototype.open = function (method, url, ...rest) {
          try {
            this.__tempestReq = {
              method: String(method || "GET").toUpperCase(),
              url: resolveUrl(url),
            };
          } catch (_) {}
          return origOpen.call(this, method, url, ...rest);
        };
        XMLHttpRequest.prototype.send = function (...args) {
          const meta = this.__tempestReq || { method: "GET", url: "" };
          const started = performance.now();
          let reported = false;
          const report = (status, error) => {
            if (reported) return;
            reported = true;
            try {
              post({
                kind: "failedRequest",
                method: meta.method,
                url: meta.url,
                status: typeof status === "number" && status > 0 ? status : undefined,
                error: error ? String(error).slice(0, 512) : undefined,
                durationMs: Math.round(performance.now() - started),
              });
            } catch (_) {}
          };
          this.addEventListener("load", () => {
            if (this.status >= 400) report(this.status, undefined);
          });
          this.addEventListener("error", () => report(undefined, "Network error"));
          this.addEventListener("timeout", () => report(undefined, "Request timed out"));
          return origSend.apply(this, args);
        };
      } catch (_) {}
    }
  } catch (_) {}
})();
