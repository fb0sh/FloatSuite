//! Built-in JS bootstrap layer for Plugin SDK v2 installed once per QuickJS `Context`.
//!
//! Provides zero-dependency, low-allocation JS prototypes and ergonomic helpers on top of
//! Rust-native `floatsuite.*` primitives:
//! - Enriched `HttpResponse` prototype (`header`, `headersAll`, `text`, `json`, `cookies`,
//!   `setCookies`, `contentType`, `title`, `raw`, `bytes`)
//! - `floatsuite.http.{client, parseRaw, buildRaw, toCurl, replay}`
//! - Hook `req` / `res` / `ctx` prototypes (`header`, `json`, `params`, `cookies`, `replay`,
//!   `openInRepeater`, `toCurl`, `notify`, `copy`, `setBadge`)
//! - `floatsuite.state.{update, inc, getOrSet}`
//! - `floatsuite.db.table(name, schema)` parameterized CRUD handle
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
  // 5. floatsuite.state ergonomics: update, inc, getOrSet
  // ---------------------------------------------------------------------------
  if (fs.state) {
    fs.state.update = function update(key, fn, defaultVal) {
      if (typeof fn !== "function") {
        throw new TypeError("floatsuite.state.update expects an updater function");
      }
      const cur = fs.state.get(key, defaultVal);
      const next = fn(cur);
      fs.state.set(key, next);
      return next;
    };

    fs.state.inc = function inc(key, delta) {
      const step = delta === undefined ? 1 : Number(delta);
      const cur = Number(fs.state.get(key, 0)) || 0;
      const next = cur + step;
      fs.state.set(key, next);
      return next;
    };

    fs.state.getOrSet = function getOrSet(key, defaultVal) {
      const cur = fs.state.get(key);
      if (cur !== undefined) return cur;
      const val = typeof defaultVal === "function" ? defaultVal() : defaultVal;
      fs.state.set(key, val);
      return val;
    };
  }

  // ---------------------------------------------------------------------------
  // 6. floatsuite.db.table(name, schema) typed parameterized CRUD helper
  // ---------------------------------------------------------------------------
  if (fs.db) {
    const IDENT_RE = /^[A-Za-z_][A-Za-z0-9_]*$/;
    function checkIdent(col, label) {
      const s = String(col || "");
      if (!IDENT_RE.test(s)) {
        throw new Error(`floatsuite.db.table: invalid ${label} identifier '${s}'`);
      }
      return `"${s}"`;
    }

    function buildWhereClause(where) {
      if (!where || typeof where !== "object") return { sql: "", params: [] };
      const keys = Object.keys(where).filter((k) => where[k] !== undefined);
      if (keys.length === 0) return { sql: "", params: [] };
      const parts = [];
      const params = [];
      for (const k of keys) {
        const qk = checkIdent(k, "column");
        const v = where[k];
        if (v === null) {
          parts.push(`${qk} IS NULL`);
        } else {
          parts.push(`${qk} = ?`);
          params.push(v);
        }
      }
      return { sql: " WHERE " + parts.join(" AND "), params };
    }

    function buildOrderBy(orderBy) {
      if (!orderBy) return "";
      if (typeof orderBy === "string") {
        const items = orderBy
          .split(",")
          .map((seg) => seg.trim())
          .filter(Boolean);
        if (!items.length) return "";
        const clauses = items.map((seg) => {
          const toks = seg.split(/\s+/);
          const col = checkIdent(toks[0], "orderBy column");
          const dir = toks[1] ? toks[1].toUpperCase() : "ASC";
          if (dir !== "ASC" && dir !== "DESC") {
            throw new Error(`floatsuite.db.table: invalid sort direction '${toks[1]}'`);
          }
          return `${col} ${dir}`;
        });
        return " ORDER BY " + clauses.join(", ");
      }
      if (Array.isArray(orderBy) && orderBy.length > 0) {
        const clauses = orderBy.map((entry) => {
          if (Array.isArray(entry)) {
            const col = checkIdent(entry[0], "orderBy column");
            const dir = entry[1] ? String(entry[1]).toUpperCase() : "ASC";
            if (dir !== "ASC" && dir !== "DESC") {
              throw new Error(`floatsuite.db.table: invalid sort direction '${entry[1]}'`);
            }
            return `${col} ${dir}`;
          }
          return checkIdent(entry, "orderBy column") + " ASC";
        });
        return " ORDER BY " + clauses.join(", ");
      }
      return "";
    }

    fs.db.table = function openTable(name, schema) {
      let tableName;
      let readOnlyFallback = false;
      const maxRows =
        schema &&
        typeof schema === "object" &&
        schema.maxRows !== undefined &&
        schema.maxRows !== null &&
        Number.isFinite(Number(schema.maxRows)) &&
        Number(schema.maxRows) > 0
          ? Math.floor(Number(schema.maxRows))
          : 0;

      if (schema !== undefined && schema !== null) {
        try {
          const reg = fs.db.registerPluginTable(name, schema);
          tableName = reg.table;
        } catch (err) {
          const msg = String((err && err.message) || err || "");
          if (msg.includes("render()") || msg.includes("onSearch()")) {
            tableName = fs.db.tableName(name);
            readOnlyFallback = true;
          } else {
            throw err;
          }
        }
      } else {
        tableName = fs.db.tableName(name);
      }
      const quotedTable = checkIdent(tableName, "table");

      function isNoSuchTableErr(err) {
        const msg = String((err && err.message) || err || "");
        return msg.toLowerCase().includes("no such table");
      }

      function insertLike(verb, obj) {
        if (!obj || typeof obj !== "object") {
          throw new Error(`floatsuite.db.table.${verb}: expected row object`);
        }
        const keys = Object.keys(obj).filter((k) => obj[k] !== undefined);
        if (keys.length === 0) {
          throw new Error(`floatsuite.db.table.${verb}: row object has no fields`);
        }
        const cols = keys.map((k) => checkIdent(k, "column")).join(", ");
        const placeholders = keys.map(() => "?").join(", ");
        const params = keys.map((k) => obj[k]);
        const res = fs.db.exec(
          `${verb} INTO ${quotedTable} (${cols}) VALUES (${placeholders})`,
          params
        );
        if (maxRows > 0) {
          fs.db.exec(
            `DELETE FROM ${quotedTable} WHERE rowid NOT IN (SELECT rowid FROM ${quotedTable} ORDER BY rowid DESC LIMIT ?)`,
            [maxRows]
          );
        }
        return res;
      }

      const handle = {
        name: tableName,
        insert(obj) {
          return insertLike("INSERT", obj);
        },
        upsert(obj) {
          return insertLike("INSERT OR REPLACE", obj);
        },
        update(where, patch) {
          if (!patch || typeof patch !== "object") {
            throw new Error("floatsuite.db.table.update: expected patch object");
          }
          const setKeys = Object.keys(patch).filter((k) => patch[k] !== undefined);
          if (setKeys.length === 0) {
            return { changes: 0, lastInsertRowId: 0 };
          }
          const setSql = setKeys.map((k) => `${checkIdent(k, "column")} = ?`).join(", ");
          const params = setKeys.map((k) => patch[k]);
          const w = buildWhereClause(where);
          return fs.db.exec(
            `UPDATE ${quotedTable} SET ${setSql}${w.sql}`,
            params.concat(w.params)
          );
        },
        delete(where) {
          const w = buildWhereClause(where);
          if (!w.sql) {
            throw new Error(
              "floatsuite.db.table.delete requires a non-empty where filter; call clear() to delete all rows"
            );
          }
          return fs.db.exec(`DELETE FROM ${quotedTable}${w.sql}`, w.params);
        },
        find(opts) {
          const o = opts && typeof opts === "object" ? opts : {};
          let colsSql = "*";
          if (typeof o.columns === "string") {
            const list = o.columns
              .split(",")
              .map((c) => c.trim())
              .filter(Boolean);
            if (list.length > 0) {
              colsSql = list.map((c) => checkIdent(c, "column")).join(", ");
            }
          } else if (Array.isArray(o.columns) && o.columns.length > 0) {
            const list = o.columns
              .filter((c) => c !== null && c !== undefined)
              .map((c) => String(c).trim())
              .filter(Boolean);
            if (list.length > 0) {
              colsSql = list.map((c) => checkIdent(c, "column")).join(", ");
            }
          }
          const w = buildWhereClause(o.where);
          const orderSql = buildOrderBy(o.orderBy);
          const params = w.params.slice();
          let limitSql = "";
          if (o.limit !== undefined && o.limit !== null) {
            limitSql = " LIMIT ?";
            params.push(Math.max(0, Math.floor(Number(o.limit) || 0)));
          }
          let offsetSql = "";
          if (o.offset !== undefined && o.offset !== null) {
            if (!limitSql) limitSql = " LIMIT -1";
            offsetSql = " OFFSET ?";
            params.push(Math.max(0, Math.floor(Number(o.offset) || 0)));
          }
          try {
            return fs.db.query(
              `SELECT ${colsSql} FROM ${quotedTable}${w.sql}${orderSql}${limitSql}${offsetSql}`,
              params
            );
          } catch (err) {
            if (readOnlyFallback && isNoSuchTableErr(err)) return [];
            throw err;
          }
        },
        findOne(where) {
          const rows = handle.find({ where, limit: 1 });
          return rows.length > 0 ? rows[0] : null;
        },
        count(where) {
          const w = buildWhereClause(where);
          try {
            const row = fs.db.queryOne(
              `SELECT COUNT(*) AS cnt FROM ${quotedTable}${w.sql}`,
              w.params
            );
            return row ? Number(row.cnt) || 0 : 0;
          } catch (err) {
            if (readOnlyFallback && isNoSuchTableErr(err)) return 0;
            throw err;
          }
        },
        clear() {
          return fs.db.exec(`DELETE FROM ${quotedTable}`);
        },
        query(sql, params) {
          const resolved = String(sql).replace(/\$table\b/g, tableName);
          try {
            return fs.db.query(resolved, params);
          } catch (err) {
            if (readOnlyFallback && isNoSuchTableErr(err)) return [];
            throw err;
          }
        },
      };
      return handle;
    };
  }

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

  ui.select = function select(id, options, opts) {
    const normalized = (options || []).map((opt) =>
      typeof opt === "string" ? { value: opt, label: opt } : opt
    );
    return Object.assign(
      { type: "select", id: String(id), options: normalized },
      opts || {}
    );
  };

  ui.segmented = function segmented(id, options, opts) {
    const normalized = (options || []).map((opt) =>
      typeof opt === "string" ? { value: opt, label: opt } : opt
    );
    return Object.assign(
      { type: "segmented", id: String(id), options: normalized },
      opts || {}
    );
  };

  ui.switch = function switchNode(id, label, opts) {
    return Object.assign({ type: "switch", id: String(id), label: String(label) }, opts || {});
  };

  ui.taskList = function taskList(opts) {
    return Object.assign({ type: "taskList" }, opts || {});
  };

  ui.text = function text(value, opts) {
    return Object.assign({ type: "text", text: String(value ?? "") }, opts || {});
  };

  ui.heading = function heading(value, level) {
    return { type: "heading", text: String(value ?? ""), level: level || 2 };
  };

  ui.badge = function badge(text, tone) {
    return { type: "badge", text: String(text ?? ""), tone: tone || "default" };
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
        out.push({ key: k, value: String(items[k] ?? "") });
      }
    }
    return { type: "kv", items: out };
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
    return Object.assign({ type: "tabs", id: String(id), items: items || [] }, opts || {});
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
})();
"#;

/// Installs the Plugin SDK v2 JS prototype & ergonomics bootstrap layer into `ctx`.
pub(crate) fn install_sdk_v2_js<'js>(ctx: &Ctx<'js>) -> Result<()> {
    ctx.eval::<(), _>(SDK_V2_BOOTSTRAP_JS)?;
    Ok(())
}
