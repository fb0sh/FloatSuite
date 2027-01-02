//! Built-in JS bootstrap layer for Plugin SDK v2 installed once per QuickJS `Context`.
//!
//! Provides zero-dependency, low-allocation JS prototypes and ergonomic helpers on top of
//! Rust-native `floatsuite.*` primitives:
//! - Enriched `HttpResponse` prototype (`header`, `headersAll`, `text`, `json`, `cookies`,
//!   `setCookies`, `contentType`, `title`, `raw`, `bytes`)
//! - `floatsuite.http.{client, parseRaw, buildRaw, toCurl, replay}`
//! - Hook `req` / `res` / `ctx` prototypes (`header`, `json`, `params`, `cookies`, `replay`,
//!   `openInRepeater`, `toCurl`, `notify`, `copy`, `setBadge`)
//! - `floatsuite.data.{readJson, writeJson, appendJsonl, readJsonl, sqlite}`
//! - `floatsuite.ui.*` declarative Winc UI DSL builders
//! - `floatsuite.ui.*` declarative Winc UI builders

use rquickjs::{Ctx, Result};

const SDK_V2_BOOTSTRAP_JS: &str = r#"
(function () {
  const fs = globalThis.floatsuite;
  if (!fs) return;

  // ---------------------------------------------------------------------------
  // 1. Shared header / cookie / URL helpers
  // ---------------------------------------------------------------------------
  function getHeaderList(obj) {
    if (Array.isArray(obj.headersList)) return obj.headersList;
    const out = [];
    const h = obj.headers;
    if (h && typeof h === "object") {
      for (const k of Object.keys(h)) {
        const v = h[k];
        if (Array.isArray(v)) {
          for (const item of v) out.push([k, String(item)]);
        } else if (v !== undefined && v !== null) {
          out.push([k, String(v)]);
        }
      }
    }
    return out;
  }

  function findHeadersAll(obj, name) {
    const wanted = String(name).toLowerCase();
    const list = getHeaderList(obj);
    const out = [];
    for (let i = 0; i < list.length; i++) {
      const pair = list[i];
      if (pair && String(pair[0]).toLowerCase() === wanted) {
        out.push(String(pair[1]));
      }
    }
    return out;
  }

  function findHeader(obj, name) {
    const all = findHeadersAll(obj, name);
    return all.length ? all.join(", ") : null;
  }

  function parseSetCookieList(obj) {
    const raw = findHeadersAll(obj, "set-cookie");
    const out = [];
    for (let i = 0; i < raw.length; i++) {
      try {
        out.push(fs.httpUtil.parseSetCookie(raw[i]));
      } catch (_) {}
    }
    return out;
  }

  function parseSetCookiesMap(obj) {
    const list = parseSetCookieList(obj);
    const map = {};
    for (let i = 0; i < list.length; i++) {
      if (list[i] && list[i].name) {
        map[list[i].name] = list[i].value;
      }
    }
    return map;
  }

  function extractHtmlTitle(body) {
    if (!body || typeof body !== "string") return "";
    const m = body.match(/<title[^>]*>([\s\S]*?)<\/title>/i);
    if (!m) return "";
    const raw = m[1].replace(/\s+/g, " ").trim();
    try {
      return fs.encoding.htmlDecode(raw);
    } catch (_) {
      return raw;
    }
  }

  function mergeHeadersCI(base, overrides) {
    const map = new Map();
    function apply(src) {
      if (!src) return;
      if (Array.isArray(src)) {
        for (const pair of src) {
          if (!Array.isArray(pair) || pair.length < 2) continue;
          const k = String(pair[0]);
          const low = k.toLowerCase();
          const v = pair[1];
          if (v === null || v === undefined) {
            map.delete(low);
          } else {
            map.set(low, [k, v]);
          }
        }
        return;
      }
      if (typeof src === "object") {
        for (const k of Object.keys(src)) {
          const low = k.toLowerCase();
          const v = src[k];
          if (v === null || v === undefined) {
            map.delete(low);
          } else {
            map.set(low, [k, v]);
          }
        }
      }
    }
    apply(base);
    apply(overrides);
    const out = {};
    for (const [, entry] of map) {
      out[entry[0]] = entry[1];
    }
    return out;
  }

  function joinBaseUrl(baseUrl, pathOrUrl) {
    if (!pathOrUrl) return baseUrl || "";
    const s = String(pathOrUrl);
    if (/^https?:\/\//i.test(s) || !baseUrl) return s;
    const b = String(baseUrl).replace(/\/+$/, "");
    if (s.startsWith("?")) return b + "/" + s;
    if (s.startsWith("/")) return b + s;
    return b + "/" + s;
  }

  function resolveRedirectTarget(currentUrl, location) {
    const loc = String(location || "").trim();
    if (/^https?:\/\//i.test(loc)) return loc;
    const parsed = fs.httpUtil.parseUrl(currentUrl);
    if (loc.startsWith("//")) return parsed.scheme + ":" + loc;
    if (loc.startsWith("/")) return parsed.origin + loc;
    if (loc.startsWith("?")) return parsed.origin + parsed.path + loc;
    const slash = parsed.path.lastIndexOf("/");
    const dir = slash >= 0 ? parsed.path.slice(0, slash + 1) : "/";
    return parsed.origin + dir + loc;
  }

  function shellSingleQuote(s) {
    return "'" + String(s).replace(/'/g, "'\\''") + "'";
  }

  // ---------------------------------------------------------------------------
  // 2. Enriched HttpResponse prototype
  // ---------------------------------------------------------------------------
  const HttpResponseProto = {
    header(name) {
      return findHeader(this, name);
    },
    headersAll(name) {
      return findHeadersAll(this, name);
    },
    text() {
      return typeof this.body === "string" ? this.body : "";
    },
    json(fallback) {
      try {
        return JSON.parse(this.body || "");
      } catch (e) {
        if (arguments.length > 0) return fallback;
        throw e;
      }
    },
  };

  Object.defineProperties(HttpResponseProto, {
    cookies: {
      configurable: true,
      enumerable: false,
      get() {
        return parseSetCookiesMap(this);
      },
    },
    setCookies: {
      configurable: true,
      enumerable: false,
      get() {
        return parseSetCookieList(this);
      },
    },
    contentType: {
      configurable: true,
      enumerable: false,
      get() {
        const ct = findHeader(this, "content-type");
        if (!ct) return "";
        return ct.split(";")[0].trim().toLowerCase();
      },
    },
    title: {
      configurable: true,
      enumerable: false,
      get() {
        return extractHtmlTitle(this.body);
      },
    },
    raw: {
      configurable: true,
      enumerable: false,
      get() {
        if (this.rawBytes && this.rawBytes.length) {
          return fs.encoding.utf8Decode(this.rawBytes);
        }
        if (this.rawHead) {
          return this.rawHead + "\r\n\r\n" + (this.body || "");
        }
        return "";
      },
    },
    bytes: {
      configurable: true,
      enumerable: false,
      get() {
        return this.bodyBytes;
      },
    },
  });

  Object.defineProperty(globalThis, "__floatsuite_http_resp_proto", {
    value: HttpResponseProto,
    writable: false,
    enumerable: false,
    configurable: false,
  });

  // ---------------------------------------------------------------------------
  // 3. Hook req / res / ctx prototypes (non-enumerable, preserving lazy body)
  // ---------------------------------------------------------------------------
  const HookRequestProto = {
    header(name) {
      return findHeader(this, name);
    },
    headersAll(name) {
      return findHeadersAll(this, name);
    },
    json(fallback) {
      try {
        return JSON.parse(this.body || "");
      } catch (e) {
        if (arguments.length > 0) return fallback;
        throw e;
      }
    },
    replay(overrides) {
      return fs.http.replay(this, overrides);
    },
    forwardToDownstream(nameOrOpts) {
      return fs.downstream.forward(this, nameOrOpts);
    },
    openInRepeater(overrides) {
      const base = {
        scheme: this.scheme,
        host: this.host,
        port: this.port,
        method: this.method,
        path: this.path,
        query: this.query,
        headers: this.headers ? Object.assign({}, this.headers) : {},
        body: this.body,
      };
      if (overrides && typeof overrides === "object") {
        if (overrides.headers) {
          base.headers = mergeHeadersCI(base.headers, overrides.headers);
        }
        for (const k of Object.keys(overrides)) {
          if (k !== "headers") base[k] = overrides[k];
        }
      }
      return fs.repeater.open(base);
    },
    toCurl() {
      return fs.http.toCurl(this);
    },
  };

  Object.defineProperties(HookRequestProto, {
    params: {
      configurable: true,
      enumerable: false,
      get() {
        return fs.httpUtil.parseQuery(this.query || "");
      },
    },
    cookies: {
      configurable: true,
      enumerable: false,
      get() {
        const hdr = findHeader(this, "cookie");
        return hdr ? fs.httpUtil.parseCookies(hdr) : {};
      },
    },
  });

  const HookResponseProto = {
    header(name) {
      return findHeader(this, name);
    },
    headersAll(name) {
      return findHeadersAll(this, name);
    },
    json(fallback) {
      try {
        return JSON.parse(this.body || "");
      } catch (e) {
        if (arguments.length > 0) return fallback;
        throw e;
      }
    },
  };

  Object.defineProperties(HookResponseProto, {
    cookies: {
      configurable: true,
      enumerable: false,
      get() {
        return parseSetCookiesMap(this);
      },
    },
    setCookies: {
      configurable: true,
      enumerable: false,
      get() {
        return parseSetCookieList(this);
      },
    },
  });

  const HookContextProto = {
    notify(msg, tone) {
      return fs.notify(String(msg), tone);
    },
    copy(text) {
      return fs.clipboard.write(String(text));
    },
    setBadge(val, tone) {
      return fs.badge.set(val, tone);
    },
    openRepeater(overrides) {
      if (this.request && typeof this.request.openInRepeater === "function") {
        return this.request.openInRepeater(overrides);
      }
      return fs.repeater.open(overrides || {});
    },
    sendToTerminal(cmd, opts) {
      return fs.terminal.run(String(cmd), opts);
    },
    replaceSelection(text) {
      this.__fs_replace_selection = String(text);
      return true;
    },
    setNote(note) {
      if (this.historyId == null) return false;
      const text = String(note == null ? "" : note);
      const ok = fs.history.setNote(this.historyId, text);
      if (ok) this.note = text;
      return ok;
    },
    appendNote(text, sep) {
      if (this.historyId == null) return false;
      const ok = fs.history.appendNote(
        this.historyId,
        String(text == null ? "" : text),
        sep === undefined ? undefined : String(sep)
      );
      if (ok) {
        const latest = fs.history.get(this.historyId);
        if (latest) this.note = latest.note || "";
      }
      return ok;
    },
    addTag(tag) {
      if (this.historyId == null) return false;
      const t = String(tag == null ? "" : tag).trim();
      if (!t) return false;
      const ok = fs.history.addTag(this.historyId, t);
      if (ok && Array.isArray(this.tags) && !this.tags.includes(t)) {
        this.tags.push(t);
      }
      return ok;
    },
  };

  Object.defineProperties(globalThis, {
    __floatsuite_hook_req_proto: {
      value: HookRequestProto,
      writable: false,
      enumerable: false,
      configurable: false,
    },
    __floatsuite_hook_res_proto: {
      value: HookResponseProto,
      writable: false,
      enumerable: false,
      configurable: false,
    },
    __floatsuite_hook_ctx_proto: {
      value: HookContextProto,
      writable: false,
      enumerable: false,
      configurable: false,
    },
  });

  // ---------------------------------------------------------------------------
  // 4. floatsuite.http v2 helpers: parseRaw, buildRaw, toCurl, replay, client
  // ---------------------------------------------------------------------------
  fs.http.parseRaw = function parseRaw(raw) {
    return fs.httpUtil.parseRawHttp(raw);
  };

  fs.http.buildRaw = function buildRaw(spec) {
    return fs.httpUtil.buildRawHttp(spec);
  };

  fs.http.toCurl = function toCurl(req) {
    if (!req) return "curl";
    let r = req;
    if (typeof req === "number") {
      r = fs.history.get(req);
      if (!r) return "curl";
    }
    if (r.request && typeof r.request === "object") {
      r = Object.assign(
        { scheme: r.scheme, host: r.host, port: r.port },
        r.request
      );
    }
    const method = String(r.method || "GET").toUpperCase();
    let url = r.url;
    if (!url) {
      const scheme = (r.scheme || "http").toLowerCase();
      const host = r.host || "localhost";
      const defPort = scheme === "https" ? 443 : 80;
      const port = r.port || defPort;
      const hostPart = host.includes(":") && !host.startsWith("[") ? `[${host}]` : host;
      const auth = port === defPort ? hostPart : `${hostPart}:${port}`;
      const path = r.path || "/";
      const q = r.query ? (String(r.query).startsWith("?") ? r.query : "?" + r.query) : "";
      url = `${scheme}://${auth}${path}${q}`;
    }
    const parts = ["curl", "-i", "-s", "-k"];
    if (method !== "GET") {
      parts.push("-X", method);
    }
    const list = getHeaderList(r);
    for (let i = 0; i < list.length; i++) {
      const k = String(list[i][0]);
      const v = String(list[i][1]);
      if (k.toLowerCase() === "content-length") continue;
      parts.push("-H", shellSingleQuote(`${k}: ${v}`));
    }
    const body = typeof r.body === "string" ? r.body : "";
    if (body.length > 0) {
      parts.push("--data-raw", shellSingleQuote(body));
    }
    parts.push(shellSingleQuote(url));
    return parts.join(" ");
  };

  fs.http.replay = function replay(reqOrHistoryItem, overrides) {
    const ov = overrides && typeof overrides === "object" ? overrides : {};
    let src = reqOrHistoryItem;
    if (typeof src === "number") {
      src = fs.history.get(src);
      if (!src) {
        throw new Error(`floatsuite.http.replay: history entry ${reqOrHistoryItem} not found`);
      }
    } else if (typeof src === "string") {
      src = fs.httpUtil.parseRawHttp(src);
    }
    if (!src || typeof src !== "object") {
      throw new Error("floatsuite.http.replay expects a request, history entry, history id, or raw HTTP string");
    }

    let reqPart = src;
    let scheme = src.scheme;
    let host = src.host;
    let port = src.port;
    if (src.request && typeof src.request === "object") {
      reqPart = src.request;
      scheme = scheme || reqPart.scheme;
      host = host || reqPart.host;
      port = port || reqPart.port;
    }

    let origHeaders = {};
    if (Array.isArray(reqPart.headersList)) {
      origHeaders = mergeHeadersCI(reqPart.headersList, null);
    } else if (reqPart.headers && typeof reqPart.headers === "object") {
      origHeaders = mergeHeadersCI(reqPart.headers, null);
    }

    // Infer host/port from Host header if missing (e.g. parsed from raw string)
    if (!host && !ov.url && !ov.host) {
      const hostHdr = findHeader({ headers: origHeaders }, "host");
      if (hostHdr) {
        const m = hostHdr.match(/^(\[[^\]]+\]|[^:]+)(?::(\d+))?$/);
        if (m) {
          host = m[1].replace(/^\[|\]$/g, "");
          if (m[2]) port = Number(m[2]);
        }
      }
    }

    const mergedHeaders = mergeHeadersCI(origHeaders, ov.headers);
    // Strip stale Content-Length whenever body/json/form is overridden or replayed cleanly
    for (const k of Object.keys(mergedHeaders)) {
      const low = k.toLowerCase();
      if (low === "content-length" || low === "transfer-encoding") {
        delete mergedHeaders[k];
      }
    }

    const hostChanged =
      (ov.url && ov.url !== reqPart.url) ||
      (ov.host && ov.host !== host) ||
      (ov.port && ov.port !== port);
    if (hostChanged) {
      const ovHasHost =
        ov.headers &&
        Object.keys(ov.headers).some((k) => k.toLowerCase() === "host");
      if (!ovHasHost) {
        for (const k of Object.keys(mergedHeaders)) {
          if (k.toLowerCase() === "host") delete mergedHeaders[k];
        }
      }
    }

    const spec = {};
    if (ov.url) {
      spec.url = ov.url;
    } else {
      spec.scheme = ov.scheme || scheme || "http";
      spec.host = ov.host || host;
      spec.port = ov.port || port || (spec.scheme === "https" ? 443 : 80);
      spec.path = ov.path !== undefined ? ov.path : (reqPart.path || "/");
      spec.query = ov.query !== undefined ? ov.query : (reqPart.query || "");
    }
    spec.method = ov.method || reqPart.method || "GET";
    spec.headers = mergedHeaders;

    if (ov.json !== undefined) {
      spec.json = ov.json;
    } else if (ov.form !== undefined) {
      spec.form = ov.form;
    } else if (ov.body !== undefined) {
      spec.body = ov.body;
    } else if (reqPart.bodyBytes && reqPart.bodyBytes.length > 0) {
      spec.body = reqPart.bodyBytes;
    } else if (reqPart.body && reqPart.body.length > 0) {
      spec.body = reqPart.body;
    }

    const passthrough = [
      "params",
      "cookies",
      "auth",
      "timeoutMs",
      "readIdleTimeoutMs",
      "followRedirects",
      "maxRedirects",
      "insecure",
      "sni",
      "connectHost",
      "recordToHistory",
      "recordHistory",
      "historyTags",
      "proxy",
      "scheme",
      "fallbackPlainHttp",
      "decompress",
      "maxResponseBytes",
      "retries",
      "retryDelayMs",
      "throwOnError",
      "autoContentLength",
      "bypassHostOverrides",
    ];
    for (const k of passthrough) {
      if (ov[k] !== undefined) spec[k] = ov[k];
    }

    return fs.http.request(spec);
  };

  // Stateful Session Client with automatic Cookie Jar
  function createCookieJar(initial) {
    const store = Object.create(null);
    function seed(obj) {
      if (!obj || typeof obj !== "object") return;
      for (const k of Object.keys(obj)) {
        if (obj[k] === null || obj[k] === undefined) {
          delete store[k];
        } else {
          store[k] = String(obj[k]);
        }
      }
    }
    seed(initial);

    return {
      get(name) {
        if (arguments.length === 0 || name === undefined) {
          return Object.assign({}, store);
        }
        return store[String(name)];
      },
      set(nameOrMap, value) {
        if (nameOrMap && typeof nameOrMap === "object") {
          seed(nameOrMap);
        } else if (nameOrMap !== undefined && nameOrMap !== null) {
          if (value === null || value === undefined) {
            delete store[String(nameOrMap)];
          } else {
            store[String(nameOrMap)] = String(value);
          }
        }
        return this;
      },
      delete(name) {
        return delete store[String(name)];
      },
      clear() {
        for (const k of Object.keys(store)) delete store[k];
      },
      toHeader() {
        const parts = [];
        for (const k of Object.keys(store)) {
          parts.push(`${k}=${store[k]}`);
        }
        return parts.join("; ");
      },
      _captureFromSetCookies(rawList) {
        if (!Array.isArray(rawList)) return;
        for (let i = 0; i < rawList.length; i++) {
          try {
            const parsed = fs.httpUtil.parseSetCookie(rawList[i]);
            if (parsed && parsed.name) {
              const attrs = parsed.attributes || {};
              const maxAge = attrs["max-age"];
              if (maxAge !== undefined && Number(maxAge) <= 0) {
                delete store[parsed.name];
              } else {
                store[parsed.name] = parsed.value;
              }
            }
          } catch (_) {}
        }
      },
    };
  }

  fs.http.client = function createClient(defaults) {
    const cfg = Object.assign(
      {
        baseUrl: "",
        headers: {},
        cookieJar: true,
      },
      defaults || {}
    );
    cfg.headers = mergeHeadersCI(cfg.headers, null);
    const jar = createCookieJar(cfg.cookies);

    function prepareSpec(input, methodOverride, bodyArg, extraOpts, forceNoThrow) {
      let opts;
      if (typeof input === "string") {
        opts = Object.assign({}, extraOpts || {}, { url: input });
      } else if (input && typeof input === "object") {
        opts = Object.assign({}, input, extraOpts || {});
      } else {
        opts = Object.assign({}, extraOpts || {});
      }
      if (methodOverride) opts.method = methodOverride;
      if (bodyArg !== undefined && bodyArg !== null) {
        const isRaw =
          typeof bodyArg === "string" ||
          bodyArg instanceof Uint8Array ||
          bodyArg instanceof ArrayBuffer;
        if (isRaw) {
          opts.body = bodyArg;
        } else {
          opts.json = bodyArg;
        }
      }

      const merged = {};
      const inheritKeys = [
        "timeoutMs",
        "readIdleTimeoutMs",
        "followRedirects",
        "maxRedirects",
        "insecure",
        "sni",
        "connectHost",
        "recordToHistory",
        "recordHistory",
        "historyTags",
        "proxy",
        "scheme",
        "fallbackPlainHttp",
        "decompress",
        "maxResponseBytes",
        "retries",
        "retryDelayMs",
        "throwOnError",
        "autoContentLength",
        "bypassHostOverrides",
        "auth",
      ];
      for (const k of inheritKeys) {
        if (cfg[k] !== undefined) merged[k] = cfg[k];
      }
      for (const k of Object.keys(opts)) {
        if (k !== "headers" && k !== "cookies" && opts[k] !== undefined) {
          merged[k] = opts[k];
        }
      }
      if (merged.url) {
        merged.url = joinBaseUrl(cfg.baseUrl, merged.url);
      }
      merged.headers = mergeHeadersCI(cfg.headers, opts.headers);

      // Merge jar cookies + per-request cookies
      const combinedCookies = {};
      if (cfg.cookieJar) {
        Object.assign(combinedCookies, jar.get());
      }
      if (opts.cookies && typeof opts.cookies === "object") {
        Object.assign(combinedCookies, opts.cookies);
      }
      if (Object.keys(combinedCookies).length > 0) {
        merged.cookies = combinedCookies;
      }

      if (forceNoThrow) {
        merged.throwOnError = false;
      }
      return merged;
    }

    function sendWithJar(spec) {
      const useJarRedirects = cfg.cookieJar && spec.followRedirects && !spec.raw;
      if (!useJarRedirects) {
        const res = fs.http.request(spec);
        if (cfg.cookieJar && res) {
          if (Array.isArray(res.redirects)) {
            for (const hop of res.redirects) {
              if (hop && Array.isArray(hop.setCookies)) {
                jar._captureFromSetCookies(hop.setCookies);
              }
            }
          }
          jar._captureFromSetCookies(findHeadersAll(res, "set-cookie"));
        }
        return res;
      }

      // Step through redirects hop-by-hop so Set-Cookie from a 302 login redirect is
      // immediately attached to the redirected follow-up request!
      const maxHops = Math.min(20, Math.max(0, Number(spec.maxRedirects ?? 5)));
      const hops = [];
      let curSpec = Object.assign({}, spec, { followRedirects: false });
      let currentHost = "";
      let currentScheme = "";
      try {
        const p = fs.httpUtil.parseUrl(curSpec.url);
        currentHost = p.host.toLowerCase();
        currentScheme = p.scheme.toLowerCase();
      } catch (_) {}

      for (let hop = 0; hop <= maxHops; hop++) {
        const res = fs.http.request(curSpec);
        if (!res || res.error) {
          if (res && hops.length > 0) res.redirects = hops;
          return res;
        }
        const sc = findHeadersAll(res, "set-cookie");
        jar._captureFromSetCookies(sc);

        const isRedir =
          res.status === 301 ||
          res.status === 302 ||
          res.status === 303 ||
          res.status === 307 ||
          res.status === 308;
        const loc = isRedir ? findHeader(res, "location") : null;
        if (!loc || hop === maxHops) {
          if (hops.length > 0) res.redirects = hops;
          return res;
        }

        hops.push({ status: res.status, location: loc, setCookies: sc });
        const nextUrl = resolveRedirectTarget(res.url || curSpec.url, loc);
        let nextHost = currentHost;
        let nextScheme = currentScheme;
        try {
          const np = fs.httpUtil.parseUrl(nextUrl);
          nextHost = np.host.toLowerCase();
          nextScheme = np.scheme.toLowerCase();
        } catch (_) {}

        const originChanged = nextHost !== currentHost || nextScheme !== currentScheme;
        const nextHeaders = mergeHeadersCI(curSpec.headers, null);
        if (originChanged) {
          for (const k of Object.keys(nextHeaders)) {
            const low = k.toLowerCase();
            if (low === "host" || low === "authorization" || low === "proxy-authorization") {
              delete nextHeaders[k];
            }
          }
        }
        let nextMethod = (curSpec.method || "GET").toUpperCase();
        let nextBody = curSpec.body;
        let nextJson = curSpec.json;
        let nextForm = curSpec.form;
        if ((res.status === 301 || res.status === 302 || res.status === 303) &&
            nextMethod !== "GET" && nextMethod !== "HEAD") {
          nextMethod = "GET";
          nextBody = undefined;
          nextJson = undefined;
          nextForm = undefined;
          for (const k of Object.keys(nextHeaders)) {
            const low = k.toLowerCase();
            if (low === "content-length" || low === "content-type") {
              delete nextHeaders[k];
            }
          }
        }

        const nextSpec = Object.assign({}, curSpec, {
          url: nextUrl,
          method: nextMethod,
          headers: nextHeaders,
          params: undefined,
          body: nextBody,
          json: nextJson,
          form: nextForm,
          cookies: originChanged ? undefined : jar.get(),
        });
        if (originChanged) {
          nextSpec.connectHost = undefined;
          nextSpec.sni = undefined;
        }
        curSpec = nextSpec;
        currentHost = nextHost;
        currentScheme = nextScheme;
      }
    }

    const client = {
      jar,
      baseUrl: cfg.baseUrl,
      request(opts) {
        return sendWithJar(prepareSpec(opts, null, undefined, null, false));
      },
      tryRequest(opts) {
        return sendWithJar(prepareSpec(opts, null, undefined, null, true));
      },
      raw(opts) {
        const merged = prepareSpec(opts, null, undefined, null, false);
        return fs.http.raw(merged);
      },
      batch(reqs, opts) {
        const bOpts = Object.assign({}, opts || {});
        const mergedDefaults = Object.assign({}, cfg, bOpts.defaults || {});
        mergedDefaults.headers = mergeHeadersCI(
          cfg.headers,
          bOpts.defaults ? bOpts.defaults.headers : null
        );
        if (cfg.cookieJar) {
          mergedDefaults.cookies = Object.assign(
            {},
            jar.get(),
            bOpts.defaults ? bOpts.defaults.cookies : null
          );
        }
        bOpts.defaults = mergedDefaults;
        return fs.http.batch(reqs, bOpts);
      },
      setHeader(k, v) {
        if (v === null || v === undefined) {
          for (const ek of Object.keys(cfg.headers)) {
            if (ek.toLowerCase() === String(k).toLowerCase()) delete cfg.headers[ek];
          }
        } else {
          cfg.headers = mergeHeadersCI(cfg.headers, { [k]: v });
        }
        return client;
      },
      setCookie(k, v) {
        jar.set(k, v);
        return client;
      },
      cookies() {
        return jar.get();
      },
      clearCookies() {
        jar.clear();
        return client;
      },
      extend(overrides) {
        const ov = overrides || {};
        const next = Object.assign({}, cfg, ov);
        next.headers = mergeHeadersCI(cfg.headers, ov.headers);
        next.cookies = Object.assign({}, jar.get(), ov.cookies || {});
        return fs.http.client(next);
      },
    };

    for (const [fnName, tryName, method] of [
      ["get", "tryGet", "GET"],
      ["head", "tryHead", "HEAD"],
      ["delete", "tryDelete", "DELETE"],
      ["options", "tryOptions", "OPTIONS"],
    ]) {
      client[fnName] = function (url, opts) {
        return sendWithJar(prepareSpec(url, method, undefined, opts, false));
      };
      client[tryName] = function (url, opts) {
        return sendWithJar(prepareSpec(url, method, undefined, opts, true));
      };
    }

    for (const [fnName, tryName, method] of [
      ["post", "tryPost", "POST"],
      ["put", "tryPut", "PUT"],
      ["patch", "tryPatch", "PATCH"],
    ]) {
      client[fnName] = function (url, body, opts) {
        return sendWithJar(prepareSpec(url, method, body, opts, false));
      };
      client[tryName] = function (url, body, opts) {
        return sendWithJar(prepareSpec(url, method, body, opts, true));
      };
    }

    return client;
  };

  // ---------------------------------------------------------------------------
  // 5. floatsuite.data & floatsuite.home ergonomics: JSON / JSONL + SQLite
  // ---------------------------------------------------------------------------
  function installStorageSugar(target, apiName, defaultDbName) {
    if (!target) return;
    target.readJson = function readJson(relPath, defaultValue) {
      const raw = target.readText(relPath);
      if (raw === null || raw === undefined || raw.trim() === "") {
        return defaultValue === undefined ? null : defaultValue;
      }
      try {
        return JSON.parse(raw);
      } catch (err) {
        if (defaultValue !== undefined) return defaultValue;
        throw new Error(`${apiName}.readJson(${relPath}): ${err && err.message ? err.message : err}`);
      }
    };

    target.writeJson = function writeJson(relPath, value, opts) {
      const o = opts && typeof opts === "object" ? opts : {};
      const indent =
        o.space !== undefined
          ? o.space
          : o.pretty === false
            ? 0
            : 2;
      const serialized = JSON.stringify(value, null, indent);
      if (serialized === undefined) {
        throw new TypeError(`${apiName}.writeJson: value is not JSON-serializable`);
      }
      return target.writeText(relPath, serialized + "\n");
    };

    target.appendJsonl = function appendJsonl(relPath, value) {
      const line = JSON.stringify(value);
      if (line === undefined) {
        throw new TypeError(`${apiName}.appendJsonl: value is not JSON-serializable`);
      }
      return target.appendText(relPath, line + "\n");
    };

    target.readJsonl = function readJsonl(relPath, opts) {
      const raw = target.readText(relPath);
      if (!raw) return [];
      const o = opts && typeof opts === "object" ? opts : {};
      const lines = raw.split(/\r?\n/);
      const parsed = [];
      for (let i = 0; i < lines.length; i++) {
        const line = lines[i].trim();
        if (!line) continue;
        try {
          parsed.push(JSON.parse(line));
        } catch (_) {
          // Skip malformed/truncated lines gracefully.
        }
      }
      if (o.reverse) parsed.reverse();
      const offset = Math.max(0, Math.floor(Number(o.offset) || 0));
      const limit =
        o.limit !== undefined && o.limit !== null
          ? Math.max(0, Math.floor(Number(o.limit) || 0))
          : parsed.length;
      return parsed.slice(offset, offset + limit);
    };

    target.sqlite = function openSqlite(relPath) {
      const dbRel =
        relPath === undefined || relPath === null || String(relPath).trim() === ""
          ? defaultDbName
          : String(relPath).trim();
      const baseDir = target.dir();
      const handle = {
        path: baseDir ? `${baseDir}/${dbRel}` : dbRel,
        exec(sql, params) {
          return target.__sqliteExec(dbRel, sql, params);
        },
        query(sql, params) {
          return target.__sqliteQuery(dbRel, sql, params);
        },
        queryOne(sql, params) {
          const rows = target.__sqliteQuery(dbRel, sql, params);
          return rows && rows.length > 0 ? rows[0] : null;
        },
        tables() {
          return target.__sqliteTables(dbRel);
        },
        transaction(fn) {
          if (typeof fn !== "function") {
            throw new TypeError(`${apiName}.sqlite().transaction expects a function`);
          }
          target.__sqliteExec(dbRel, "BEGIN");
          try {
            const out = fn(handle);
            target.__sqliteExec(dbRel, "COMMIT");
            return out;
          } catch (err) {
            try {
              target.__sqliteExec(dbRel, "ROLLBACK");
            } catch (_) {}
            throw err;
          }
        },
      };
      return handle;
    };
  }

  installStorageSugar(fs.data, "floatsuite.data", "store.db");
  installStorageSugar(fs.home, "floatsuite.home", "home.db");

  // ---------------------------------------------------------------------------
  // 7. floatsuite.ui.* clean declarative Winc UI DSL builders
  // ---------------------------------------------------------------------------
  const ui = fs.ui || (fs.ui = {});

  function compactNodes(arr) {
    if (!Array.isArray(arr)) return arr ? [arr] : [];
    const out = [];
    for (let i = 0; i < arr.length; i++) {
      const item = arr[i];
      if (item === null || item === undefined || item === false) continue;
      if (Array.isArray(item)) {
        for (const sub of compactNodes(item)) out.push(sub);
      } else {
        out.push(item);
      }
    }
    return out;
  }

  ui.page = function page(opts) {
    const o = opts || {};
    return {
      title: o.title,
      subtitle: o.subtitle,
      layout: o.layout || "centered",
      padding: o.padding,
      body: compactNodes(o.body || []),
    };
  };

  ui.row = function row(children, opts) {
    return Object.assign({ type: "row" }, opts || {}, {
      children: compactNodes(children),
    });
  };

  ui.col = function col(children, opts) {
    return Object.assign({ type: "column" }, opts || {}, {
      children: compactNodes(children),
    });
  };

  ui.flow = function flow(children, opts) {
    return Object.assign({ type: "flow" }, opts || {}, {
      children: compactNodes(children),
    });
  };

  ui.spacer = function spacer() {
    return { type: "spacer" };
  };

  ui.grid = function grid(cols, children, opts) {
    return Object.assign({ type: "grid", cols: cols || 2 }, opts || {}, {
      children: compactNodes(children),
    });
  };

  ui.split = function split(first, second, opts) {
    return Object.assign({ type: "split" }, opts || {}, {
      first: compactNodes(first),
      second: compactNodes(second),
    });
  };

  ui.card = function card(titleOrChildren, children, opts) {
    if (Array.isArray(titleOrChildren)) {
      return Object.assign({ type: "card" }, children || {}, {
        children: compactNodes(titleOrChildren),
      });
    }
    if (titleOrChildren && typeof titleOrChildren === "object" && !titleOrChildren.type) {
      return Object.assign({ type: "card" }, titleOrChildren, {
        children: compactNodes(titleOrChildren.children || children || []),
      });
    }
    return Object.assign({ type: "card", title: titleOrChildren }, opts || {}, {
      children: compactNodes(children || []),
    });
  };

  ui.stat = function stat(label, value, opts) {
    return Object.assign({ type: "stat", label: String(label), value: String(value ?? "") }, opts || {});
  };

  ui.table = function table(columns, rows, opts) {
    return Object.assign(
      { type: "table", columns: columns || [], rows: rows || [] },
      opts || {}
    );
  };

  ui.httpView = function httpView(reqOrRes, opts) {
    const o = Object.assign({ type: "httpView" }, opts || {});
    if (typeof reqOrRes === "string") {
      o.raw = reqOrRes;
    } else if (reqOrRes && typeof reqOrRes === "object") {
      if (typeof reqOrRes.raw === "string" && reqOrRes.raw.length > 0 && !o.raw) {
        o.raw = reqOrRes.raw;
      } else {
        if (reqOrRes.method !== undefined && o.method === undefined) o.method = reqOrRes.method;
        if (reqOrRes.path !== undefined && o.path === undefined) o.path = reqOrRes.path;
        if (reqOrRes.status !== undefined && o.status === undefined) o.status = reqOrRes.status;
        if (reqOrRes.headers !== undefined && o.headers === undefined) o.headers = reqOrRes.headers;
        if (reqOrRes.body !== undefined && o.body === undefined) o.body = reqOrRes.body;
      }
    }
    return o;
  };

  ui.button = function button(id, label, opts) {
    return Object.assign({ type: "button", id: String(id), label: String(label) }, opts || {});
  };

  ui.input = function input(id, opts) {
    return Object.assign({ type: "input", id: String(id) }, opts || {});
  };

  function normalizeOptionItem(opt) {
    if (opt === null || opt === undefined) return { value: "", label: "" };
    if (typeof opt === "object") return opt;
    const s = String(opt);
    return { value: s, label: s };
  }

  ui.select = function select(id, options, opts) {
    const normalized = (options || []).map(normalizeOptionItem);
    return Object.assign(
      { type: "select", id: String(id), options: normalized },
      opts || {}
    );
  };

  ui.segmented = function segmented(id, options, opts) {
    const normalized = (options || []).map(normalizeOptionItem);
    return Object.assign(
      { type: "segmented", id: String(id), options: normalized },
      opts || {}
    );
  };

  ui.switch = function switchNode(id, label, opts) {
    return Object.assign({ type: "switch", id: String(id), label: String(label) }, opts || {});
  };

  ui.checkbox = function checkbox(id, label, opts) {
    return Object.assign({ type: "checkbox", id: String(id), label: String(label) }, opts || {});
  };

  ui.slider = function slider(id, opts) {
    const raw = opts || {};
    const min = Number.isFinite(Number(raw.min)) && raw.min !== null && raw.min !== "" ? Number(raw.min) : 0;
    const max = Number.isFinite(Number(raw.max)) && raw.max !== null && raw.max !== "" ? Number(raw.max) : 100;
    const value = raw.value !== undefined && raw.value !== null && raw.value !== "" && Number.isFinite(Number(raw.value))
      ? Number(raw.value)
      : min;
    return Object.assign({ type: "slider", id: String(id) }, raw, { min, max, value });
  };

  ui.radioGroup = function radioGroup(id, options, opts) {
    const normalized = (options || []).map(normalizeOptionItem);
    return Object.assign(
      { type: "radioGroup", id: String(id), options: normalized },
      opts || {}
    );
  };

  ui.taskList = function taskList(opts) {
    return Object.assign({ type: "taskList" }, opts || {});
  };

  ui.text = function text(value, opts) {
    return Object.assign({ type: "text", text: String(value ?? "") }, opts || {});
  };

  ui.icon = function icon(name, opts) {
    return Object.assign({ type: "icon", name: String(name || "") }, opts || {});
  };

  ui.link = function link(label, opts) {
    if (typeof opts === "string") {
      return { type: "link", label: String(label ?? ""), href: opts };
    }
    return Object.assign({ type: "link", label: String(label ?? "") }, opts || {});
  };

  ui.heading = function heading(value, levelOrOpts) {
    if (levelOrOpts && typeof levelOrOpts === "object") {
      return Object.assign(
        { type: "heading", text: String(value ?? ""), level: 2 },
        levelOrOpts
      );
    }
    return { type: "heading", text: String(value ?? ""), level: levelOrOpts || 2 };
  };

  ui.badge = function badge(text, toneOrOpts) {
    if (toneOrOpts && typeof toneOrOpts === "object") {
      return Object.assign(
        { type: "badge", text: String(text ?? ""), tone: "default" },
        toneOrOpts
      );
    }
    return { type: "badge", text: String(text ?? ""), tone: toneOrOpts || "default" };
  };

  ui.alert = function alert(text, opts) {
    return Object.assign({ type: "alert", text: String(text ?? "") }, opts || {});
  };

  ui.code = function code(content, opts) {
    return Object.assign({ type: "code", code: String(content ?? "") }, opts || {});
  };

  ui.kv = function kv(items) {
    if (Array.isArray(items)) return { type: "kv", items };
    const out = [];
    if (items && typeof items === "object") {
      for (const k of Object.keys(items)) {
        const v = items[k];
        const value =
          v && typeof v === "object"
            ? v
            : v === null || v === undefined
              ? ""
              : String(v);
        out.push({ key: k, value });
      }
    }
    return { type: "kv", items: out };
  };

  ui.dialog = function dialog(id, opts) {
    const o = opts || {};
    return Object.assign({ type: "dialog", id: String(id), title: String(o.title || "") }, o, {
      body: compactNodes(o.body || []),
      footer: compactNodes(o.footer || []),
    });
  };

  ui.diff = function diff(left, right, opts) {
    return Object.assign(
      { type: "diff", left: String(left ?? ""), right: String(right ?? "") },
      opts || {}
    );
  };

  ui.tree = function tree(id, items, opts) {
    return Object.assign({ type: "tree", id: String(id), items: items || [] }, opts || {});
  };

  ui.barChart = function barChart(items, opts) {
    return Object.assign({ type: "barChart", items: items || [] }, opts || {});
  };

  ui.progress = function progress(value, opts) {
    return Object.assign({ type: "progress", value: Number(value) || 0 }, opts || {});
  };

  ui.tags = function tags(items) {
    const normalized = (items || []).map((it) =>
      typeof it === "string" ? { text: it } : it
    );
    return { type: "tags", items: normalized };
  };

  ui.empty = function empty(title, subtitle) {
    return { type: "empty", title: String(title || ""), subtitle };
  };

  ui.divider = function divider() {
    return { type: "divider" };
  };

  ui.tabs = function tabs(id, items, opts) {
    const normalized = (items || [])
      .filter((it) => it && typeof it === "object")
      .map((it, idx) =>
        Object.assign({ id: String(it.id ?? idx), label: String(it.label ?? it.title ?? "") }, it, {
          children: compactNodes(it.children || []),
        })
      );
    return Object.assign({ type: "tabs", id: String(id), items: normalized }, opts || {});
  };

  ui.scroll = function scroll(children, opts) {
    return Object.assign({ type: "scroll" }, opts || {}, {
      children: compactNodes(children),
    });
  };

  ui.box = function box(children, opts) {
    return Object.assign({ type: "box" }, opts || {}, {
      children: compactNodes(children),
    });
  };

  ui.collapse = function collapse(id, title, children, opts) {
    return Object.assign({ type: "collapse", id: String(id), title: String(title) }, opts || {}, {
      children: compactNodes(children),
    });
  };

  ui.drawer = function drawer(id, opts) {
    const o = opts || {};
    return Object.assign({ type: "drawer", id: String(id), title: String(o.title || "") }, o, {
      body: compactNodes(o.body || []),
      footer: compactNodes(o.footer || []),
    });
  };

  ui.sheet = ui.drawer;

  ui.dropdown = function dropdown(id, label, items, opts) {
    return Object.assign(
      { type: "dropdown", id: String(id), label: String(label || ""), items: items || [] },
      opts || {}
    );
  };

  ui.popover = function popover(id, label, children, opts) {
    return Object.assign(
      { type: "popover", id: String(id), label: String(label || "") },
      opts || {},
      { children: compactNodes(children) }
    );
  };

  ui.hoverCard = function hoverCard(trigger, children, opts) {
    return Object.assign({ type: "hoverCard" }, opts || {}, {
      trigger: compactNodes(trigger),
      children: compactNodes(children),
    });
  };

  ui.accordion = function accordion(id, items, opts) {
    const normalized = (items || []).map((it, idx) =>
      Object.assign({ id: String(it?.id ?? idx), title: String(it?.title ?? "") }, it || {}, {
        children: compactNodes(it?.children || []),
      })
    );
    return Object.assign({ type: "accordion", id: String(id), items: normalized }, opts || {});
  };

  ui.breadcrumb = function breadcrumb(items, opts) {
    const normalized = (items || []).map((it) =>
      typeof it === "string" ? { label: it } : it
    );
    return Object.assign({ type: "breadcrumb", items: normalized }, opts || {});
  };

  ui.pagination = function pagination(id, page, pages, opts) {
    return Object.assign(
      { type: "pagination", id: String(id), page: Number(page) || 1, pages: Math.max(1, Number(pages) || 1) },
      opts || {}
    );
  };

  ui.steps = function steps(current, items, opts) {
    const normalized = (items || []).map((it) =>
      typeof it === "string" ? { title: it } : it
    );
    return Object.assign(
      { type: "steps", current: Number(current) || 0, items: normalized },
      opts || {}
    );
  };

  ui.numberInput = function numberInput(id, opts) {
    const raw = opts || {};
    const min = Number.isFinite(Number(raw.min)) && raw.min !== null && raw.min !== "" ? Number(raw.min) : 0;
    const max = Number.isFinite(Number(raw.max)) && raw.max !== null && raw.max !== "" ? Number(raw.max) : 100000;
    const value = raw.value !== undefined && raw.value !== null && raw.value !== "" && Number.isFinite(Number(raw.value))
      ? Number(raw.value)
      : min;
    return Object.assign({ type: "numberInput", id: String(id) }, raw, { min, max, value });
  };

  ui.combobox = function combobox(id, options, opts) {
    const normalized = (options || []).map(normalizeOptionItem);
    return Object.assign(
      { type: "combobox", id: String(id), options: normalized },
      opts || {}
    );
  };

  ui.toggleGroup = function toggleGroup(id, options, opts) {
    const normalized = (options || []).map(normalizeOptionItem);
    return Object.assign(
      { type: "toggleGroup", id: String(id), options: normalized },
      opts || {}
    );
  };

  ui.rangeSlider = function rangeSlider(id, opts) {
    const raw = opts || {};
    const min = Number.isFinite(Number(raw.min)) && raw.min !== null && raw.min !== "" ? Number(raw.min) : 0;
    const max = Number.isFinite(Number(raw.max)) && raw.max !== null && raw.max !== "" ? Number(raw.max) : 100;
    const low = raw.low !== undefined && raw.low !== null && raw.low !== "" && Number.isFinite(Number(raw.low))
      ? Number(raw.low)
      : min;
    const high = raw.high !== undefined && raw.high !== null && raw.high !== "" && Number.isFinite(Number(raw.high))
      ? Number(raw.high)
      : max;
    return Object.assign({ type: "rangeSlider", id: String(id) }, raw, { min, max, low, high });
  };

  ui.datePicker = function datePicker(id, opts) {
    return Object.assign({ type: "datePicker", id: String(id) }, opts || {});
  };

  ui.timeInput = function timeInput(id, opts) {
    return Object.assign({ type: "timeInput", id: String(id) }, opts || {});
  };

  ui.colorPicker = function colorPicker(id, opts) {
    const o = Object.assign({ value: String.fromCharCode(35) + "3b82f6" }, opts || {});
    return Object.assign({ type: "colorPicker", id: String(id) }, o);
  };

  ui.image = function image(src, opts) {
    return Object.assign({ type: "image", src: String(src || "") }, opts || {});
  };

  ui.spinner = function spinner(optsOrLabel) {
    if (typeof optsOrLabel === "string") {
      return { type: "spinner", label: optsOrLabel };
    }
    return Object.assign({ type: "spinner" }, optsOrLabel || {});
  };

  ui.skeleton = function skeleton(opts) {
    return Object.assign({ type: "skeleton" }, opts || {});
  };

  ui.kbd = function kbd(keys) {
    const arr = Array.isArray(keys) ? keys.map(String) : [String(keys ?? "")];
    return { type: "kbd", keys: arr };
  };

  ui.avatar = function avatar(name, opts) {
    return Object.assign({ type: "avatar", name: String(name || "") }, opts || {});
  };

  ui.reorderable = function reorderable(id, items, opts) {
    const normalized = (items || []).map((it, idx) =>
      typeof it === "string"
        ? { id: it, label: it, children: [] }
        : Object.assign({ id: String(it?.id ?? idx) }, it || {}, {
            children: compactNodes(it?.children || []),
          })
    );
    return Object.assign({ type: "reorderable", id: String(id), items: normalized }, opts || {});
  };

  ui.markdown = function markdown(content) {
    return { type: "markdown", content: String(content ?? "") };
  };

  ui.requestContext = function requestContext(req, res, extra) {
    const out = Object.assign({}, extra || {});
    if (req && typeof req === "object") {
      const r = req.request && typeof req.request === "object"
        ? Object.assign({ scheme: req.scheme, host: req.host, port: req.port }, req.request)
        : req;
      let scheme = r.scheme;
      let host = r.host;
      let port = r.port;
      let path = r.path;
      let query = r.query;
      if (!host && r.url) {
        try {
          const p = fs.httpUtil.parseUrl(r.url);
          scheme = scheme || p.scheme;
          host = host || p.host;
          port = port || p.port;
          path = path || p.path;
          query = query || p.query;
        } catch (_) {}
      }
      out.request = {
        scheme: scheme || "http",
        host,
        port,
        method: r.method || "GET",
        path: path || "/",
        query: query || "",
        headers: r.headers || {},
        body: typeof r.body === "string" ? r.body : undefined,
        name: r.name,
      };
      if (host && !out.host) out.host = host;
      if (r.url && !out.url) out.url = r.url;
    }
    if (res && typeof res === "object") {
      out.response = {
        status: res.status,
        reason: res.reason || res.statusText,
        headers: res.headers || {},
        body: typeof res.body === "string" ? res.body : undefined,
      };
    }
    return out;
  };

  // ---------------------------------------------------------------------------
  // 8. Lightweight WinterCG / Web-standard globals for pure-JS third-party libs
  // ---------------------------------------------------------------------------
  if (typeof globalThis.queueMicrotask !== "function") {
    globalThis.queueMicrotask = function queueMicrotask(fn) {
      Promise.resolve().then(fn);
    };
  }

  if (typeof globalThis.atob !== "function") {
    globalThis.atob = function atob(input) {
      const bytes = fs.encoding.base64Decode(String(input).replace(/[\t\n\f\r ]+/g, ""));
      let out = "";
      for (let i = 0; i < bytes.length; i++) out += String.fromCharCode(bytes[i]);
      return out;
    };
  }

  if (typeof globalThis.btoa !== "function") {
    globalThis.btoa = function btoa(input) {
      const s = String(input);
      const bytes = new Uint8Array(s.length);
      for (let i = 0; i < s.length; i++) {
        const code = s.charCodeAt(i);
        if (code > 0xff) {
          throw new RangeError("btoa: string contains characters outside Latin1 range");
        }
        bytes[i] = code;
      }
      return fs.encoding.base64Encode(bytes);
    };
  }

  if (typeof globalThis.TextEncoder !== "function") {
    class TextEncoder {
      constructor() {
        this.encoding = "utf-8";
      }
      encode(input = "") {
        return new Uint8Array(fs.encoding.utf8Encode(String(input)));
      }
      encodeInto(source, destination) {
        const encoded = this.encode(source);
        const written = Math.min(encoded.length, destination.length);
        destination.set(encoded.subarray(0, written));
        return { read: String(source).length, written };
      }
    }
    globalThis.TextEncoder = TextEncoder;
  }

  if (typeof globalThis.TextDecoder !== "function") {
    class TextDecoder {
      constructor(label = "utf-8", options = {}) {
        this.encoding = String(label || "utf-8").toLowerCase();
        this.fatal = Boolean(options && options.fatal);
        this.ignoreBOM = Boolean(options && options.ignoreBOM);
      }
      decode(input) {
        if (input === undefined || input === null) return "";
        let bytes;
        if (input instanceof Uint8Array) {
          bytes = input;
        } else if (ArrayBuffer.isView(input)) {
          bytes = new Uint8Array(input.buffer, input.byteOffset, input.byteLength);
        } else if (input instanceof ArrayBuffer) {
          bytes = new Uint8Array(input);
        } else {
          bytes = new Uint8Array(input);
        }
        let text = fs.encoding.utf8Decode(bytes);
        if (!this.ignoreBOM && text.charCodeAt(0) === 0xfeff) {
          text = text.slice(1);
        }
        return text;
      }
    }
    globalThis.TextDecoder = TextDecoder;
  }

  if (typeof globalThis.URLSearchParams !== "function") {
    class URLSearchParams {
      constructor(init) {
        this._pairs = [];
        if (!init) return;
        if (typeof init === "string") {
          const clean = init.startsWith("?") ? init.slice(1) : init;
          if (!clean) return;
          for (const part of clean.split("&")) {
            if (!part) continue;
            const eq = part.indexOf("=");
            const rawK = eq >= 0 ? part.slice(0, eq) : part;
            const rawV = eq >= 0 ? part.slice(eq + 1) : "";
            const dec = (s) => {
              try {
                return decodeURIComponent(s.replace(/\+/g, " "));
              } catch (_) {
                return s;
              }
            };
            this._pairs.push([dec(rawK), dec(rawV)]);
          }
        } else if (init instanceof URLSearchParams) {
          for (const [k, v] of init._pairs) this._pairs.push([k, v]);
        } else if (Array.isArray(init)) {
          for (const pair of init) {
            if (Array.isArray(pair) && pair.length >= 2) {
              this._pairs.push([String(pair[0]), String(pair[1])]);
            }
          }
        } else if (typeof init === "object") {
          for (const k of Object.keys(init)) {
            this._pairs.push([String(k), String(init[k])]);
          }
        }
      }
      append(name, value) {
        this._pairs.push([String(name), String(value)]);
      }
      delete(name) {
        const key = String(name);
        this._pairs = this._pairs.filter(([k]) => k !== key);
      }
      get(name) {
        const key = String(name);
        const found = this._pairs.find(([k]) => k === key);
        return found ? found[1] : null;
      }
      getAll(name) {
        const key = String(name);
        return this._pairs.filter(([k]) => k === key).map(([, v]) => v);
      }
      has(name) {
        const key = String(name);
        return this._pairs.some(([k]) => k === key);
      }
      set(name, value) {
        const key = String(name);
        const val = String(value);
        let replaced = false;
        const next = [];
        for (const [k, v] of this._pairs) {
          if (k === key) {
            if (!replaced) {
              next.push([key, val]);
              replaced = true;
            }
          } else {
            next.push([k, v]);
          }
        }
        if (!replaced) next.push([key, val]);
        this._pairs = next;
      }
      sort() {
        this._pairs.sort((a, b) => (a[0] < b[0] ? -1 : a[0] > b[0] ? 1 : 0));
      }
      entries() {
        return this._pairs[Symbol.iterator]();
      }
      keys() {
        return this._pairs.map(([k]) => k)[Symbol.iterator]();
      }
      values() {
        return this._pairs.map(([, v]) => v)[Symbol.iterator]();
      }
      forEach(cb, thisArg) {
        for (const [k, v] of this._pairs) cb.call(thisArg, v, k, this);
      }
      [Symbol.iterator]() {
        return this.entries();
      }
      get size() {
        return this._pairs.length;
      }
      toString() {
        return this._pairs
          .map(([k, v]) => `${encodeURIComponent(k)}=${encodeURIComponent(v)}`)
          .join("&");
      }
    }
    globalThis.URLSearchParams = URLSearchParams;
  }

  if (typeof globalThis.URL !== "function") {
    const parseRawUrl = (raw) => {
      const m = /^([a-zA-Z][a-zA-Z0-9+.-]*):\/\/(?:([^:@/?#]*)(?::([^@/?#]*))?@)?(\[[^\]]+\]|[^/?#:]+)(?::(\d+))?([^?#]*)(\?[^#]*)?(#.*)?$/.exec(
        raw
      );
      if (!m) throw new TypeError("Invalid URL: " + raw);
      const protocol = m[1].toLowerCase() + ":";
      const username = m[2] || "";
      const password = m[3] || "";
      const hostname = m[4];
      const defaultPort = protocol === "https:" ? "443" : protocol === "http:" ? "80" : "";
      const port = m[5] && m[5] !== defaultPort ? m[5] : "";
      const pathname = m[6] || "/";
      const search = m[7] || "";
      const hash = m[8] || "";
      return { protocol, username, password, hostname, port, pathname, search, hash };
    };
    const normalizePath = (p) => {
      const segs = [];
      for (const s of p.split("/")) {
        if (!s || s === ".") continue;
        if (s === "..") segs.pop();
        else segs.push(s);
      }
      return "/" + segs.join("/") + (p.endsWith("/") && segs.length > 0 ? "/" : "");
    };
    class URL {
      constructor(input, base) {
        let raw = String(input);
        if (base !== undefined && base !== null && !/^[a-zA-Z][a-zA-Z0-9+.-]*:\/\//.test(raw)) {
          const b = base instanceof URL ? base : new URL(String(base));
          if (raw.startsWith("//")) {
            raw = b.protocol + raw;
          } else if (raw.startsWith("/")) {
            raw = b.origin + raw;
          } else if (raw.startsWith("?")) {
            raw = b.origin + b.pathname + raw;
          } else if (raw.startsWith('#')) {
            raw = b.origin + b.pathname + b.search + raw;
          } else {
            const dir = b.pathname.slice(0, b.pathname.lastIndexOf("/") + 1);
            const qIdx = raw.search(/[?#]/);
            const relPath = qIdx >= 0 ? raw.slice(0, qIdx) : raw;
            const tail = qIdx >= 0 ? raw.slice(qIdx) : "";
            raw = b.origin + normalizePath(dir + relPath) + tail;
          }
        }
        const parts = parseRawUrl(raw);
        this.protocol = parts.protocol;
        this.username = parts.username;
        this.password = parts.password;
        this.hostname = parts.hostname;
        this.port = parts.port;
        this.pathname = parts.pathname;
        this.hash = parts.hash;
        this._searchParams = new globalThis.URLSearchParams(parts.search);
      }
      get host() {
        return this.port ? `${this.hostname}:${this.port}` : this.hostname;
      }
      get origin() {
        return `${this.protocol}//${this.host}`;
      }
      get search() {
        const s = this._searchParams.toString();
        return s ? `?${s}` : "";
      }
      set search(v) {
        this._searchParams = new globalThis.URLSearchParams(String(v || ""));
      }
      get searchParams() {
        return this._searchParams;
      }
      get href() {
        const auth = this.username
          ? `${this.username}${this.password ? ":" + this.password : ""}@`
          : "";
        return `${this.protocol}//${auth}${this.host}${this.pathname}${this.search}${this.hash}`;
      }
      toString() {
        return this.href;
      }
      toJSON() {
        return this.href;
      }
    }
    globalThis.URL = URL;
  }

  if (typeof globalThis.crypto !== "object" || globalThis.crypto === null) {
    globalThis.crypto = {
      getRandomValues(typedArray) {
        if (!ArrayBuffer.isView(typedArray)) {
          throw new TypeError("crypto.getRandomValues expects a TypedArray");
        }
        const raw = fs.crypto.randomBytes(typedArray.byteLength);
        const dst = new Uint8Array(
          typedArray.buffer,
          typedArray.byteOffset,
          typedArray.byteLength
        );
        dst.set(raw);
        return typedArray;
      },
      randomUUID() {
        return fs.crypto.uuid();
      },
    };
  }

  if (typeof globalThis.structuredClone !== "function") {
    globalThis.structuredClone = function structuredClone(value) {
      if (value === null || typeof value !== "object") return value;
      if (value instanceof Date) return new Date(value.getTime());
      if (value instanceof RegExp) return new RegExp(value.source, value.flags);
      if (value instanceof Uint8Array) return new Uint8Array(value);
      if (value instanceof ArrayBuffer) return value.slice(0);
      if (Array.isArray(value)) return value.map((v) => structuredClone(v));
      if (value instanceof Map) {
        const m = new Map();
        for (const [k, v] of value.entries()) m.set(structuredClone(k), structuredClone(v));
        return m;
      }
      if (value instanceof Set) {
        const s = new Set();
        for (const v of value.values()) s.add(structuredClone(v));
        return s;
      }
      const out = {};
      for (const k of Object.keys(value)) out[k] = structuredClone(value[k]);
      return out;
    };
  }

  if (typeof globalThis.console !== "object" || globalThis.console === null) {
    const fmtArgs = (args) =>
      args
        .map((a) => {
          if (typeof a === "string") return a;
          try {
            return JSON.stringify(a);
          } catch (_) {
            return String(a);
          }
        })
        .join(" ");
    globalThis.console = {
      log(...args) {
        fs.log.info(fmtArgs(args));
      },
      info(...args) {
        fs.log.info(fmtArgs(args));
      },
      debug(...args) {
        fs.log.info(fmtArgs(args));
      },
      warn(...args) {
        fs.log.warn(fmtArgs(args));
      },
      error(...args) {
        fs.log.error(fmtArgs(args));
      },
    };
  }

  // ---------------------------------------------------------------------------
  // 8. Ergonomic Host AI SDK (`floatsuite.ai.*`, borrowing user AI settings)
  // ---------------------------------------------------------------------------
  if (fs.ai && typeof fs.ai === "object") {
    function extractJsonFromText(raw) {
      if (typeof raw !== "string") return { ok: false, data: null, error: "empty AI response" };
      const trimmed = raw.trim();
      if (!trimmed) return { ok: false, data: null, error: "empty AI response" };
      try {
        return { ok: true, data: JSON.parse(trimmed), error: null };
      } catch (_) {}

      const fenceRe = /```(?:json)?\s*([\s\S]*?)```/gi;
      let m;
      while ((m = fenceRe.exec(trimmed)) !== null) {
        const inner = (m[1] || "").trim();
        if (!inner) continue;
        try {
          return { ok: true, data: JSON.parse(inner), error: null };
        } catch (_) {}
      }

      // Balanced top-level object/array scanner respecting JSON string literals.
      for (let start = 0; start < trimmed.length; start++) {
        const ch = trimmed[start];
        if (ch !== "{" && ch !== "[") continue;
        const closeCh = ch === "{" ? "}" : "]";
        let depth = 0;
        let inStr = false;
        let esc = false;
        for (let i = start; i < trimmed.length; i++) {
          const c = trimmed[i];
          if (inStr) {
            if (esc) esc = false;
            else if (c === "\\") esc = true;
            else if (c === "\"") inStr = false;
            continue;
          }
          if (c === "\"") {
            inStr = true;
            continue;
          }
          if (c === ch) depth++;
          else if (c === closeCh) {
            depth--;
            if (depth === 0) {
              const candidate = trimmed.slice(start, i + 1);
              try {
                return { ok: true, data: JSON.parse(candidate), error: null };
              } catch (_) {
                break;
              }
            }
          }
        }
      }
      return { ok: false, data: null, error: "AI 输出不包含合法 JSON" };
    }

    function normalizeChatMessages(opts) {
      const out = [];
      const sys = typeof opts.system === "string" ? opts.system.trim() : "";
      const hasInputMsgs = Array.isArray(opts.messages) && opts.messages.length > 0;
      if (sys && (!hasInputMsgs || String(opts.messages[0].role || "") !== "system")) {
        out.push({ role: "system", content: sys });
      }
      if (hasInputMsgs) {
        for (const msg of opts.messages) {
          if (msg && typeof msg === "object") out.push(msg);
        }
      }
      if (typeof opts.prompt === "string" && opts.prompt.length > 0) {
        out.push({ role: "user", content: opts.prompt });
      }
      return out;
    }

    function normalizeChatOptions(input, extra) {
      let opts;
      if (typeof input === "string") {
        opts = Object.assign({ prompt: input }, extra || {});
      } else {
        opts = Object.assign({}, input || {}, extra || {});
      }
      const messages = normalizeChatMessages(opts);
      const req = {
        messages,
      };
      if (typeof opts.model === "string" && opts.model.trim()) req.model = opts.model.trim();
      if (typeof opts.reasoning === "string") req.reasoning = opts.reasoning;
      if (typeof opts.temperature === "number" && Number.isFinite(opts.temperature)) {
        req.temperature = opts.temperature;
      }
      if (typeof opts.maxTokens === "number" && opts.maxTokens > 0) {
        req.maxTokens = Math.floor(opts.maxTokens);
      }
      if (typeof opts.timeoutMs === "number" && opts.timeoutMs > 0) {
        req.timeoutMs = Math.floor(opts.timeoutMs);
      }
      if (opts.responseFormat !== undefined) req.responseFormat = opts.responseFormat;
      if (Array.isArray(opts.tools) && opts.tools.length > 0) req.tools = opts.tools;
      if (opts.toolChoice !== undefined) req.toolChoice = opts.toolChoice;
      if (opts.throwOnError === true) req.throwOnError = true;
      return req;
    }

    function addUsage(acc, u) {
      if (!u || typeof u !== "object") return;
      acc.promptTokens += Number(u.promptTokens || 0);
      acc.completionTokens += Number(u.completionTokens || 0);
      acc.totalTokens += Number(u.totalTokens || 0);
    }

    function truncateToolOutput(val, maxChars) {
      let text;
      if (typeof val === "string") {
        text = val;
      } else if (val === undefined) {
        text = "null";
      } else {
        try {
          text = JSON.stringify(val);
        } catch (_) {
          text = String(val);
        }
      }
      if (text.length <= maxChars) return text;
      return (
        text.slice(0, maxChars) +
        `\n...[truncated ${text.length - maxChars} chars; narrow your query or slice range]`
      );
    }

    fs.ai.extractJson = function (text) {
      return extractJsonFromText(text);
    };

    fs.ai.modelOptions = function (opts) {
      const o = opts && typeof opts === "object" ? opts : {};
      const includeDefault = o.includeDefault !== false;
      const cfg = fs.ai.config();
      const out = [];
      if (includeDefault) {
        const defName = cfg.defaultModel ? ` (${cfg.defaultModel})` : "";
        out.push({
          value: "",
          label: o.defaultLabel || `跟随全局默认${defName}`,
        });
      }
      const models = Array.isArray(cfg.models) ? cfg.models : [];
      for (const m of models) {
        const ctxSuffix =
          m.contextWindow >= 1000000
            ? ` · ${Math.round(m.contextWindow / 100000) / 10}M`
            : m.contextWindow >= 1000
              ? ` · ${Math.round(m.contextWindow / 1000)}K`
              : "";
        const label =
          m.name && m.name !== m.id ? `${m.name} (${m.id})${ctxSuffix}` : `${m.id}${ctxSuffix}`;
        out.push({ value: m.id, label });
      }
      return out;
    };

    fs.ai.reasoningOptions = function (modelId, opts) {
      const o = opts && typeof opts === "object" ? opts : {};
      const cfg = fs.ai.config();
      const targetId =
        typeof modelId === "string" && modelId.trim() ? modelId.trim() : cfg.defaultModel || "";
      const models = Array.isArray(cfg.models) ? cfg.models : [];
      const matched = models.find(
        (m) =>
          String(m.id || "").toLowerCase() === targetId.toLowerCase() ||
          String(m.name || "").toLowerCase() === targetId.toLowerCase()
      );
      const out = [];
      if (o.includeDefault !== false) {
        const defR = cfg.defaultReasoning ? ` (${cfg.defaultReasoning})` : "";
        out.push({ value: "", label: o.defaultLabel || `跟随全局默认${defR}` });
      }
      out.push({ value: "none", label: "关闭思考 (none)" });
      const levels =
        matched && Array.isArray(matched.reasoningLevels) && matched.reasoningLevels.length > 0
          ? matched.reasoningLevels
          : ["low", "high", "max"];
      for (const lvl of levels) {
        const s = String(lvl || "").trim();
        if (!s || s.toLowerCase() === "none") continue;
        out.push({ value: s, label: s });
      }
      return out;
    };

    fs.ai.chat = function (input, extra) {
      const merged =
        typeof input === "string"
          ? Object.assign({ prompt: input }, extra || {})
          : Object.assign({}, input || {}, extra || {});
      const onDelta = typeof merged.onDelta === "function" ? merged.onDelta : undefined;
      const req = normalizeChatOptions(merged);
      return fs.ai._chatRaw(req, onDelta);
    };

    fs.ai.json = function (input, extra) {
      const opts =
        typeof input === "string"
          ? Object.assign({ prompt: input }, extra || {})
          : Object.assign({}, input || {}, extra || {});
      const retries =
        typeof opts.retries === "number" && opts.retries >= 0 ? Math.min(3, Math.floor(opts.retries)) : 1;
      const responseFormat = opts.schema
        ? {
            type: "json_schema",
            json_schema: {
              name: opts.schemaName || "result",
              strict: opts.strict !== false,
              schema: opts.schema,
            },
          }
        : "json";
      const baseSystem = typeof opts.system === "string" ? opts.system.trim() : "";
      const jsonHint = "你必须仅输出合法 JSON，不要包含额外解释文本。";
      const system = baseSystem ? `${baseSystem}\n\n${jsonHint}` : jsonHint;
      const baseReq = normalizeChatOptions(
        Object.assign({}, opts, {
          system,
          responseFormat,
          throwOnError: false,
        })
      );

      const started = Date.now();
      const usage = { promptTokens: 0, completionTokens: 0, totalTokens: 0 };
      let messages = baseReq.messages.slice();
      let lastRes = null;
      let lastParseErr = "AI 输出不包含合法 JSON";

      const onDelta = typeof opts.onDelta === "function" ? opts.onDelta : undefined;
      for (let attempt = 0; attempt <= retries; attempt++) {
        const res = fs.ai._chatRaw(Object.assign({}, baseReq, { messages }), onDelta);
        lastRes = res;
        addUsage(usage, res.usage);
        if (!res.ok) {
          if (opts.throwOnError) throw new Error(res.error || "AI 请求失败");
          return {
            ok: false,
            data: null,
            raw: res.content || "",
            reasoning: res.reasoning || "",
            model: res.model || "",
            usage,
            elapsedMs: Date.now() - started,
            error: res.error || "AI 请求失败",
          };
        }
        const parsed = extractJsonFromText(res.content || "");
        if (parsed.ok) {
          return {
            ok: true,
            data: parsed.data,
            raw: res.content || "",
            reasoning: res.reasoning || "",
            model: res.model || "",
            usage,
            elapsedMs: Date.now() - started,
            error: null,
          };
        }
        lastParseErr = parsed.error || "JSON 解析失败";
        if (attempt < retries) {
          messages = messages.concat([
            { role: "assistant", content: res.content || "" },
            {
              role: "user",
              content: `你刚才的输出不是合法 JSON（错误：${lastParseErr}）。请严格修复并只输出合法 JSON。`,
            },
          ]);
        }
      }

      if (opts.throwOnError) throw new Error(lastParseErr);
      return {
        ok: false,
        data: null,
        raw: (lastRes && lastRes.content) || "",
        reasoning: (lastRes && lastRes.reasoning) || "",
        model: (lastRes && lastRes.model) || "",
        usage,
        elapsedMs: Date.now() - started,
        error: lastParseErr,
      };
    };

    fs.ai.agent = function (input) {
      const opts = input && typeof input === "object" ? input : {};
      const maxSteps = Math.max(1, Math.min(40, Math.floor(Number(opts.maxSteps || 10))));
      const maxTotalTokens =
        typeof opts.maxTotalTokens === "number" && opts.maxTotalTokens > 0
          ? Math.floor(opts.maxTotalTokens)
          : 0;
      const maxToolResultChars = Math.max(
        1000,
        Math.min(120000, Math.floor(Number(opts.maxToolResultChars || 24000)))
      );
      const outputFormat = String(opts.outputFormat || "text").toLowerCase();
      const onStep = typeof opts.onStep === "function" ? opts.onStep : null;
      const onDelta = typeof opts.onDelta === "function" ? opts.onDelta : null;

      const rawTools = Array.isArray(opts.tools) ? opts.tools : [];
      const toolMap = new Map();
      const wireTools = [];
      for (const t of rawTools) {
        if (!t || typeof t !== "object" || !t.name) continue;
        const name = String(t.name).trim();
        const execFn =
          typeof t.execute === "function"
            ? t.execute
            : typeof t.handler === "function"
              ? t.handler
              : typeof t.run === "function"
                ? t.run
                : null;
        if (!name || !execFn) continue;
        toolMap.set(name, execFn);
        wireTools.push({
          type: "function",
          function: {
            name,
            description: String(t.description || ""),
            parameters:
              t.parameters && typeof t.parameters === "object"
                ? t.parameters
                : { type: "object", properties: {} },
          },
        });
      }

      let messages = normalizeChatMessages(opts);
      if (messages.length === 0) {
        throw new Error("floatsuite.ai.agent requires prompt or messages");
      }

      const usage = { promptTokens: 0, completionTokens: 0, totalTokens: 0 };
      const toolHistory = [];
      let allReasoning = [];
      let finalContent = "";
      let lastModel = typeof opts.model === "string" ? opts.model : "";
      let steps = 0;

      function emitStep(info) {
        if (!onStep) return;
        try {
          onStep(info);
        } catch (_) {}
      }

      function buildResult(ok, stoppedReason, error, data) {
        return {
          ok,
          content: finalContent,
          data: data === undefined ? null : data,
          reasoning: allReasoning.join("\n\n"),
          steps,
          toolHistory,
          messages,
          usage,
          model: lastModel,
          stoppedReason,
          error: error || null,
        };
      }

      function callLlm(includeTools, extraRf, currentStep) {
        const req = {
          messages,
          throwOnError: false,
        };
        if (typeof opts.model === "string" && opts.model.trim()) req.model = opts.model.trim();
        if (typeof opts.reasoning === "string") req.reasoning = opts.reasoning;
        if (typeof opts.temperature === "number" && Number.isFinite(opts.temperature)) {
          req.temperature = opts.temperature;
        }
        if (typeof opts.maxTokens === "number" && opts.maxTokens > 0) {
          req.maxTokens = Math.floor(opts.maxTokens);
        }
        if (typeof opts.timeoutMs === "number" && opts.timeoutMs > 0) {
          req.timeoutMs = Math.floor(opts.timeoutMs);
        }
        if (includeTools && wireTools.length > 0) {
          req.tools = wireTools;
          req.toolChoice = opts.toolChoice !== undefined ? opts.toolChoice : "auto";
        }
        if (extraRf !== undefined) req.responseFormat = extraRf;
        const deltaWrapper = onDelta
          ? function (ev) {
              try {
                onDelta(
                  Object.assign({}, ev, {
                    step: currentStep,
                    maxSteps,
                  })
                );
              } catch (_) {}
            }
          : undefined;
        return fs.ai._chatRaw(req, deltaWrapper);
      }

      for (let step = 1; step <= maxSteps; step++) {
        if (fs.ai._isCancelled()) {
          return buildResult(false, "cancelled", "任务已取消", null);
        }
        if (maxTotalTokens > 0 && usage.totalTokens >= maxTotalTokens) {
          return buildResult(false, "token_budget", `超出 token 预算 (${maxTotalTokens})`, null);
        }

        steps = step;
        emitStep({ step, maxSteps, phase: "llm", usage: Object.assign({}, usage) });

        const res = callLlm(true, undefined, step);
        addUsage(usage, res.usage);
        if (res.model) lastModel = res.model;
        if (res.reasoning) allReasoning.push(res.reasoning);

        if (!res.ok) {
          if (opts.throwOnError) throw new Error(res.error || "Agent LLM 调用失败");
          return buildResult(false, "error", res.error || "Agent LLM 调用失败", null);
        }

        const toolCalls = Array.isArray(res.toolCalls) ? res.toolCalls : [];
        emitStep({
          step,
          maxSteps,
          phase: "llm_done",
          content: res.content || "",
          reasoning: res.reasoning || "",
          toolCallCount: toolCalls.length,
          finishReason: res.finishReason || "",
          model: lastModel,
          usage: Object.assign({}, usage),
        });
        if (toolCalls.length === 0) {
          finalContent = res.content || "";
          messages.push({ role: "assistant", content: finalContent });
          let parsedData = null;
          if (outputFormat === "json") {
            let parsed = extractJsonFromText(finalContent);
            if (!parsed.ok && !fs.ai._isCancelled()) {
              messages.push({
                role: "user",
                content: "请将你的最终结论整理为严格合法的 JSON 输出，不要包含多余文本。",
              });
              const fixRes = callLlm(
                false,
                opts.schema
                  ? {
                      type: "json_schema",
                      json_schema: {
                        name: opts.schemaName || "result",
                        strict: opts.strict !== false,
                        schema: opts.schema,
                      },
                    }
                  : "json",
                step
              );
              addUsage(usage, fixRes.usage);
              if (fixRes.ok) {
                finalContent = fixRes.content || finalContent;
                parsed = extractJsonFromText(finalContent);
              }
            }
            if (!parsed.ok) {
              if (opts.throwOnError) throw new Error(parsed.error || "Agent 最终输出不是合法 JSON");
              return buildResult(false, "error", parsed.error || "Agent 最终输出不是合法 JSON", null);
            }
            parsedData = parsed.data;
          }
          emitStep({
            step,
            maxSteps,
            phase: "done",
            content: finalContent,
            contentPreview: finalContent.slice(0, 200),
            reasoning: allReasoning.join("\n\n"),
            usage: Object.assign({}, usage),
          });
          return buildResult(true, "completed", null, parsedData);
        }

        // Record assistant message with tool_calls for the next turn.
        const assistantMsg = {
          role: "assistant",
          content: res.content || "",
          tool_calls: toolCalls.map((tc) => ({
            id: tc.id,
            type: "function",
            function: { name: tc.name, arguments: tc.arguments || "{}" },
          })),
        };
        if (res.reasoning) assistantMsg.reasoning_content = res.reasoning;
        messages.push(assistantMsg);

        for (const tc of toolCalls) {
          if (fs.ai._isCancelled()) {
            return buildResult(false, "cancelled", "任务已取消", null);
          }
          const fn = toolMap.get(tc.name);
          const toolStarted = Date.now();
          let toolOk = true;
          let toolOut;
          emitStep({
            step,
            maxSteps,
            phase: "tool",
            toolCallId: tc.id,
            toolName: tc.name,
            toolArgs: tc.parsedArgs || {},
            usage: Object.assign({}, usage),
          });
          if (!fn) {
            toolOk = false;
            toolOut = { error: `Unknown tool: ${tc.name}` };
          } else {
            try {
              toolOut = fn(tc.parsedArgs || {}, {
                step,
                maxSteps,
                toolCallId: tc.id,
                model: lastModel,
              });
            } catch (err) {
              toolOk = false;
              toolOut = { error: err && err.message ? err.message : String(err) };
            }
          }
          const contentStr = truncateToolOutput(toolOut, maxToolResultChars);
          const toolElapsed = Date.now() - toolStarted;
          toolHistory.push({
            step,
            name: tc.name,
            arguments: tc.parsedArgs || {},
            resultPreview: contentStr.slice(0, 400),
            ok: toolOk,
            elapsedMs: toolElapsed,
          });
          emitStep({
            step,
            maxSteps,
            phase: "tool_result",
            toolCallId: tc.id,
            toolName: tc.name,
            toolArgs: tc.parsedArgs || {},
            toolOk,
            resultPreview: contentStr.slice(0, 400),
            elapsedMs: toolElapsed,
            usage: Object.assign({}, usage),
          });
          messages.push({
            role: "tool",
            tool_call_id: tc.id,
            name: tc.name,
            content: contentStr,
          });
        }
      }

      // Max steps reached while tools were still being called: run one consolidation turn without tools.
      if (!fs.ai._isCancelled()) {
        messages.push({
          role: "user",
          content:
            outputFormat === "json"
              ? "已达到最大工具调用步数，请立即基于目前已收集的证据整理最终结果，仅输出合法 JSON。"
              : "已达到最大工具调用步数，请立即基于目前已收集的证据给出完整的最终总结。",
        });
        const finalRes = callLlm(false, outputFormat === "json" ? "json" : undefined, maxSteps);
        addUsage(usage, finalRes.usage);
        if (finalRes.ok) {
          finalContent = finalRes.content || "";
          if (outputFormat === "json") {
            const parsed = extractJsonFromText(finalContent);
            return buildResult(parsed.ok, "max_steps", parsed.error, parsed.data);
          }
          return buildResult(true, "max_steps", null, null);
        }
      }
      return buildResult(false, "max_steps", "达到最大推理步数上限", null);
    };
  }

  // ---------------------------------------------------------------------------
  // 10. Lightweight Node-compatible `globalThis.Buffer` shim (pure JS + native encoding)
  // ---------------------------------------------------------------------------
  if (typeof globalThis.Buffer === "undefined") {
    function normEnc(enc) {
      const e = String(enc || "utf8").trim().toLowerCase().replace(/[-_]/g, "");
      if (e === "utf8") return "utf8";
      if (e === "hex") return "hex";
      if (e === "base64") return "base64";
      if (e === "base64url") return "base64url";
      if (e === "latin1" || e === "binary") return "latin1";
      if (e === "ascii") return "ascii";
      return "utf8";
    }

    function encodeStr(str, enc) {
      const e = normEnc(enc);
      if (e === "utf8") return fs.encoding.utf8Encode(str);
      if (e === "hex") return fs.encoding.hexDecode(str);
      if (e === "base64") return fs.encoding.base64Decode(str);
      if (e === "base64url") return fs.encoding.base64UrlDecode(str);
      const out = new Uint8Array(str.length);
      for (let i = 0; i < str.length; i++) {
        out[i] = e === "ascii" ? (str.charCodeAt(i) & 0x7f) : (str.charCodeAt(i) & 0xff);
      }
      return out;
    }

    function clampIndex(val, fallback, max) {
      if (val === undefined) return fallback;
      const n = Math.floor(Number(val));
      if (!Number.isFinite(n) || n <= 0) return 0;
      return n >= max ? max : n;
    }

    function utf8SafePrefixLen(bytes, cap) {
      if (cap >= bytes.length) return bytes.length;
      if (cap <= 0) return 0;
      // Back off if `cap` lands on a UTF-8 continuation byte (10xxxxxx).
      let i = cap;
      while (i > 0 && (bytes[i] & 0xc0) === 0x80) i--;
      // Check if the leading byte at `i` starts a multi-byte sequence extending past `cap`.
      const lead = bytes[i];
      let seqLen = 1;
      if ((lead & 0xe0) === 0xc0) seqLen = 2;
      else if ((lead & 0xf0) === 0xe0) seqLen = 3;
      else if ((lead & 0xf8) === 0xf0) seqLen = 4;
      return i + seqLen <= cap ? cap : i;
    }

    function bytesToLatin1(view, mask) {
      const len = view.length;
      if (len === 0) return "";
      const CHUNK = 8192;
      let out = "";
      for (let off = 0; off < len; off += CHUNK) {
        const end = Math.min(len, off + CHUNK);
        const codes = new Array(end - off);
        for (let i = off; i < end; i++) {
          codes[i - off] = view[i] & mask;
        }
        out += String.fromCharCode.apply(null, codes);
      }
      return out;
    }

    class Buffer extends Uint8Array {
      static isBuffer(obj) {
        return obj instanceof Buffer;
      }

      static isEncoding(enc) {
        if (typeof enc !== "string") return false;
        const e = enc.trim().toLowerCase().replace(/[-_]/g, "");
        return (
          e === "utf8" ||
          e === "hex" ||
          e === "base64" ||
          e === "base64url" ||
          e === "latin1" ||
          e === "binary" ||
          e === "ascii"
        );
      }

      static from(value, encodingOrOffset, length) {
        if (typeof value === "string") {
          const raw = encodeStr(value, encodingOrOffset);
          const b = new Buffer(raw.length);
          b.set(raw);
          return b;
        }
        if (value instanceof ArrayBuffer) {
          const off = Number(encodingOrOffset) || 0;
          const len = length !== undefined ? Number(length) : value.byteLength - off;
          const view = new Uint8Array(value, off, len);
          const b = new Buffer(view.length);
          b.set(view);
          return b;
        }
        if (ArrayBuffer.isView(value)) {
          const view = new Uint8Array(value.buffer, value.byteOffset, value.byteLength);
          const b = new Buffer(view.length);
          b.set(view);
          return b;
        }
        if (Array.isArray(value)) {
          const b = new Buffer(value.length);
          for (let i = 0; i < value.length; i++) b[i] = value[i] & 0xff;
          return b;
        }
        if (value && typeof value === "object" && value.type === "Buffer" && Array.isArray(value.data)) {
          return Buffer.from(value.data);
        }
        throw new TypeError("Buffer.from: unsupported input type");
      }

      static alloc(size, fill, encoding) {
        const n = Math.max(0, Math.floor(Number(size) || 0));
        const b = new Buffer(n);
        if (fill !== undefined && n > 0) b.fill(fill, 0, n, encoding);
        return b;
      }

      static allocUnsafe(size) {
        return new Buffer(Math.max(0, Math.floor(Number(size) || 0)));
      }

      static byteLength(value, encoding) {
        if (typeof value === "string") return encodeStr(value, encoding).length;
        if (value && typeof value.byteLength === "number") return value.byteLength;
        return 0;
      }

      static concat(list, totalLength) {
        if (!Array.isArray(list)) throw new TypeError("Buffer.concat expects an array");
        const bufs = list.map((x) => (x instanceof Uint8Array ? x : Buffer.from(x)));
        const len =
          totalLength !== undefined
            ? Math.max(0, Math.floor(Number(totalLength) || 0))
            : bufs.reduce((s, x) => s + x.length, 0);
        const out = new Buffer(len);
        let pos = 0;
        for (let i = 0; i < bufs.length && pos < len; i++) {
          const take = Math.min(bufs[i].length, len - pos);
          out.set(bufs[i].subarray(0, take), pos);
          pos += take;
        }
        return out;
      }

      static compare(a, b) {
        const ua = a instanceof Uint8Array ? a : Buffer.from(a);
        const ub = b instanceof Uint8Array ? b : Buffer.from(b);
        const min = Math.min(ua.length, ub.length);
        for (let i = 0; i < min; i++) {
          if (ua[i] !== ub[i]) return ua[i] < ub[i] ? -1 : 1;
        }
        return ua.length === ub.length ? 0 : ua.length < ub.length ? -1 : 1;
      }

      toString(encoding, start, end) {
        const s = clampIndex(start, 0, this.length);
        const e = clampIndex(end, this.length, this.length);
        if (e <= s) return "";
        const view = s === 0 && e === this.length ? this : this.subarray(s, e);
        const enc = normEnc(encoding);
        if (enc === "utf8") return fs.encoding.utf8Decode(view);
        if (enc === "hex") return fs.encoding.hexEncode(view);
        if (enc === "base64") return fs.encoding.base64Encode(view);
        if (enc === "base64url") return fs.encoding.base64UrlEncode(view);
        return bytesToLatin1(view, enc === "ascii" ? 0x7f : 0xff);
      }

      equals(other) {
        return Buffer.compare(this, other) === 0;
      }

      compare(other) {
        return Buffer.compare(this, other);
      }

      indexOf(val, byteOffset, encoding) {
        if (typeof byteOffset === "string") {
          encoding = byteOffset;
          byteOffset = 0;
        }
        let start = byteOffset === undefined ? 0 : Math.floor(Number(byteOffset) || 0);
        if (start < 0) start = Math.max(0, this.length + start);
        if (typeof val === "number") {
          const b = val & 0xff;
          for (let i = start; i < this.length; i++) {
            if (this[i] === b) return i;
          }
          return -1;
        }
        const needle = typeof val === "string" ? encodeStr(val, encoding) : Buffer.from(val);
        if (needle.length === 0) return Math.min(start, this.length);
        if (needle.length > this.length - start) return -1;
        const limit = this.length - needle.length;
        outer: for (let i = start; i <= limit; i++) {
          for (let j = 0; j < needle.length; j++) {
            if (this[i + j] !== needle[j]) continue outer;
          }
          return i;
        }
        return -1;
      }

      includes(val, byteOffset, encoding) {
        return this.indexOf(val, byteOffset, encoding) !== -1;
      }

      copy(target, targetStart, sourceStart, sourceEnd) {
        const ts = clampIndex(targetStart, 0, target.length);
        const ss = clampIndex(sourceStart, 0, this.length);
        const se = clampIndex(sourceEnd, this.length, this.length);
        const count = Math.max(0, Math.min(se - ss, target.length - ts));
        if (count > 0) target.set(this.subarray(ss, ss + count), ts);
        return count;
      }

      fill(val, offset, end, encoding) {
        if (typeof offset === "string") {
          encoding = offset;
          offset = 0;
          end = this.length;
        } else if (typeof end === "string") {
          encoding = end;
          end = this.length;
        }
        const s = clampIndex(offset, 0, this.length);
        const e = clampIndex(end, this.length, this.length);
        if (e <= s) return this;
        if (typeof val === "number") {
          return super.fill(val & 0xff, s, e);
        }
        const pat = typeof val === "string" ? encodeStr(val, encoding) : Buffer.from(val);
        if (pat.length === 0) return this;
        for (let i = s; i < e; i++) this[i] = pat[(i - s) % pat.length];
        return this;
      }

      write(str, offset, length, encoding) {
        if (typeof offset === "string") {
          encoding = offset;
          offset = 0;
          length = this.length;
        } else if (typeof length === "string") {
          encoding = length;
          length = this.length - clampIndex(offset, 0, this.length);
        }
        const off = clampIndex(offset, 0, this.length);
        const avail = Math.max(0, this.length - off);
        if (avail === 0) return 0;
        const enc = normEnc(encoding);
        const raw = encodeStr(String(str), enc);
        const reqLen = length === undefined ? avail : Math.max(0, Math.floor(Number(length) || 0));
        let cap = Math.min(raw.length, avail, reqLen);
        if (enc === "utf8" && cap < raw.length) {
          cap = utf8SafePrefixLen(raw, cap);
        }
        if (cap > 0) this.set(raw.subarray(0, cap), off);
        return cap;
      }

      readUInt8(off = 0) { return this[off]; }
      readInt8(off = 0) { const v = this[off]; return v > 127 ? v - 256 : v; }
      readUInt16BE(off = 0) { return ((this[off] << 8) | this[off + 1]) >>> 0; }
      readUInt16LE(off = 0) { return (this[off] | (this[off + 1] << 8)) >>> 0; }
      readInt16BE(off = 0) { const v = (this[off] << 8) | this[off + 1]; return (v & 0x8000) ? (v | 0xffff0000) : v; }
      readInt16LE(off = 0) { const v = this[off] | (this[off + 1] << 8); return (v & 0x8000) ? (v | 0xffff0000) : v; }
      readUInt32BE(off = 0) { return (((this[off] << 24) | (this[off + 1] << 16) | (this[off + 2] << 8) | this[off + 3]) >>> 0); }
      readUInt32LE(off = 0) { return ((this[off] | (this[off + 1] << 8) | (this[off + 2] << 16) | (this[off + 3] << 24)) >>> 0); }
      readInt32BE(off = 0) { return (this[off] << 24) | (this[off + 1] << 16) | (this[off + 2] << 8) | this[off + 3]; }
      readInt32LE(off = 0) { return this[off] | (this[off + 1] << 8) | (this[off + 2] << 16) | (this[off + 3] << 24); }
      writeUInt8(v, off = 0) { this[off] = v & 0xff; return off + 1; }
      writeInt8(v, off = 0) { this[off] = v & 0xff; return off + 1; }
      writeUInt16BE(v, off = 0) { this[off] = (v >>> 8) & 0xff; this[off + 1] = v & 0xff; return off + 2; }
      writeUInt16LE(v, off = 0) { this[off] = v & 0xff; this[off + 1] = (v >>> 8) & 0xff; return off + 2; }
      writeInt16BE(v, off = 0) { this[off] = (v >>> 8) & 0xff; this[off + 1] = v & 0xff; return off + 2; }
      writeInt16LE(v, off = 0) { this[off] = v & 0xff; this[off + 1] = (v >>> 8) & 0xff; return off + 2; }
      writeUInt32BE(v, off = 0) { this[off] = (v >>> 24) & 0xff; this[off + 1] = (v >>> 16) & 0xff; this[off + 2] = (v >>> 8) & 0xff; this[off + 3] = v & 0xff; return off + 4; }
      writeUInt32LE(v, off = 0) { this[off] = v & 0xff; this[off + 1] = (v >>> 8) & 0xff; this[off + 2] = (v >>> 16) & 0xff; this[off + 3] = (v >>> 24) & 0xff; return off + 4; }
      writeInt32BE(v, off = 0) { this[off] = (v >>> 24) & 0xff; this[off + 1] = (v >>> 16) & 0xff; this[off + 2] = (v >>> 8) & 0xff; this[off + 3] = v & 0xff; return off + 4; }
      writeInt32LE(v, off = 0) { this[off] = v & 0xff; this[off + 1] = (v >>> 8) & 0xff; this[off + 2] = (v >>> 16) & 0xff; this[off + 3] = (v >>> 24) & 0xff; return off + 4; }

      toJSON() {
        return { type: "Buffer", data: Array.from(this) };
      }
    }

    globalThis.Buffer = Buffer;
  }
})();
"#;

/// Installs the Plugin SDK v2 JS prototype & ergonomics bootstrap layer into `ctx`.
pub(crate) fn install_sdk_v2_js<'js>(ctx: &Ctx<'js>) -> Result<()> {
    ctx.eval::<(), _>(SDK_V2_BOOTSTRAP_JS)?;
    Ok(())
}
