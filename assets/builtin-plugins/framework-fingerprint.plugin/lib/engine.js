// lib/engine.js — Active Scanner 原语：端口探测 + HTTP 探测（SDK 黄金路径）+ 主动验证 + POC 执行
// 只负责「发一个授权过的请求并判断结果」，不做调度、不管预算判定（由 scheduler 决定是否允许、预算多少）。
// 每次请求都会写一条脱敏审计（audit 表）；命中/阴性结论交回调用方写入 checks / fingerprints。

import { errText, originBase, pathnameOf, siteLabel } from "./target.js";
import {
  bodyTextOf,
  channelOf,
  errorKindOf,
  failureText,
  locationOf,
  logAttempts,
  maskPathEcho,
  matchSignal,
  rawOf,
  reachedOf,
  redactSecrets,
  responseContexts,
  sameOriginPath,
  setCookieText,
} from "./signals.js";
import { canonLocation, classifyDiff, newMarker } from "./diff.js";
import { addAudit, listAppParams } from "./store.js";

const PORT_PROBE_TIMEOUT_MS = 1200;

export function portOpen(t) {
  if (t._portOpen !== undefined) return t._portOpen;
  let open = false;
  try {
    if (floatsuite.net && typeof floatsuite.net.probePort === "function") {
      const r = floatsuite.net.probePort(t.host, t.port, PORT_PROBE_TIMEOUT_MS);
      open = !!(r && r.open);
    }
  } catch (e) {
    open = false;
  }
  t._portOpen = open;
  return open;
}

function auditOf(t, kind, method, path, status, note) {
  try {
    addAudit({
      at: Date.now(),
      appId: t.appId || "",
      kind: kind,
      method: method || "GET",
      path: path || "/",
      status: Number(status) || 0,
      note: redactSecrets(note || ""),
    });
  } catch (e) {}
}

function sendOnce(url, method, opts) {
  if (method && method !== "GET" && typeof floatsuite.http.tryRequest === "function") {
    return floatsuite.http.tryRequest(Object.assign({ url: url, method: String(method).toUpperCase() }, opts));
  }
  return floatsuite.http.tryGet(url, opts);
}

export function probeHttp(t, path, run, cfg, extra) {
  const ex = extra || {};
  const url = t.base + path;
  const method = String(ex.method || "GET").toUpperCase();
  const opts = Object.assign(
    {
      headers: Object.assign({}, cfg.headers, ex.headers && typeof ex.headers === "object" ? ex.headers : {}),
      cookies: Object.assign({}, cfg.cookies, ex.cookies && typeof ex.cookies === "object" ? ex.cookies : {}),
      proxy: cfg.proxy,
      timeoutMs: cfg.timeoutMs,
      readIdleTimeoutMs: cfg.readIdleTimeoutMs,
      retries: 0,
      followRedirects: false,
      recordToHistory: false,
      maxResponseBytes: cfg.maxResponseBytes,
    },
    ex.opts || {}
  );

  let res;
  try {
    res = sendOnce(url, method, opts);
  } catch (e) {
    const msg = "请求异常：" + errText(e);
    run.log("  · " + path + " 异常：" + msg);
    return { reached: false, status: 0, res: null, channel: "http", error: msg, kind: "other", text: "", url: url };
  }

  logAttempts(run, res, (ex.tag || "") + " " + path);

  if (reachedOf(res)) {
    return {
      reached: true,
      status: Number(res.status || 0),
      res: res,
      channel: channelOf(res),
      text: rawOf(res),
      error: null,
      kind: "",
      url: url,
    };
  }
  return {
    reached: false,
    status: 0,
    res: res,
    channel: "http",
    error: failureText(res),
    kind: errorKindOf(res),
    text: rawOf(res),
    url: url,
  };
}

// 单次请求 + 协议兜底：当前协议拿不到 HTTP 应答而端口又是开放的 → 换协议再试一次
export function probeGet(t, path, run, cfg, extra) {
  const first = probeHttp(t, path, run, cfg, extra);
  if (first.reached) return first;
  if (first.kind === "cancelled" || (run && typeof run.cancelled === "function" && run.cancelled())) return first;

  const altScheme = t.scheme === "https" ? "http" : "https";
  const worthRetry = first.kind === "tls_plain_http" || first.kind === "tls_handshake" || portOpen(t);
  if (!worthRetry) return first;

  const altOrigin = originBase(altScheme, t.host, t.port);
  const altBase = altOrigin + (t.prefix || "");
  const alt = {
    key: altOrigin,
    scheme: altScheme,
    host: t.host,
    port: t.port,
    prefix: t.prefix || "",
    base: altBase,
    triggeredBy: t.triggeredBy,
  };
  run.log("  " + t.scheme.toUpperCase() + " 无应答（" + first.error + "），改试 " + alt.base + path);
  const second = probeHttp(
    alt,
    path,
    run,
    cfg,
    Object.assign({}, extra || {}, altScheme === "https" ? { opts: { fallbackPlainHttp: true } } : null)
  );
  if (second.reached) {
    run.log("  改用 " + altScheme.toUpperCase() + " 可达：HTTP " + (second.status || 0));
    t.scheme = alt.scheme;
    t.base = alt.base;
    t.schemeHint = altScheme;
    return second;
  }
  run.log("  改用 " + altScheme.toUpperCase() + " 仍不通：" + second.error);
  return {
    reached: false,
    status: 0,
    res: second.res || null,
    channel: "http",
    text: "",
    kind: first.kind,
    error: (first.error + "；" + altScheme.toUpperCase() + " 也不通（" + second.error + "）").slice(0, 260),
  };
}

/* ---------------- 主动验证（指纹验证阶段，低风险） ---------------- */

// 主动探测的匹配上下文：错误页（状态码 ≥ 400）里常把请求路径原样回显
// （Jetty: HTTP ERROR 404 Problem accessing /wp-login.php），先把它从正文抹掉再匹配，
// 避免「路径回显」被当成框架特征。200 页面不做屏蔽，防止正常页面里出现路径词被误抹。
function maskedContexts(res, path, status) {
  const ctxs = responseContexts(res);
  if (!(Number(status) >= 400)) return ctxs;
  const body = maskPathEcho(ctxs.body, path);
  if (body !== ctxs.body) ctxs.body = body;
  if (ctxs.raw) {
    const raw = maskPathEcho(ctxs.raw, path);
    if (raw !== ctxs.raw) ctxs.raw = raw;
  }
  return ctxs;
}

// 规则级状态码白名单（requireStatus）：登录表单/控制台这类特征只该在 200 上成立，
// 404 页面几乎不含登录表单，匹配成功多半是路径回显或通用错误页
function statusAllowed(rule, status) {
  const list = rule && rule.requireStatus;
  if (!Array.isArray(list) || !list.length) return true;
  for (const s of list) if (Number(s) === Number(status)) return true;
  return false;
}

// budget: { remaining, perRule? } 由 scheduler 传入，每发一个请求递减，归零即停
//   remaining = 应用剩余预算；perRule = 单条规则请求上限（每条规则拿到 min(remaining, perRule) 的独立子预算）
// 三种模式分派：expect（固定路径 + 正则信号）/ diff（基线-变异差分）/ echo（可回显参数改写）
export function runActiveRules(fw, t, run, cfg, budget, kind) {
  const rules = Array.isArray(fw && fw.active) ? fw.active : [];
  const b = budget || { remaining: 8 };
  const perRuleRaw = Number(b.perRule);
  const perRule = Math.max(1, Math.min(perRuleRaw > 0 ? perRuleRaw : 6, 12));
  const acc = { reached: false, requests: 0, lastStatus: 0, lastCheckId: "" };
  const maxPaths = Math.max(1, Math.min(Number((fw && fw.maxPaths) || 2), 3));

  if (!rules.length) {
    return { hit: false, reached: false, requests: 0, checkId: "", detail: "该框架没有配置主动验证规则", skipped: true };
  }

  for (const rule of rules) {
    if (run.cancelled()) return { hit: false, reached: acc.reached, requests: acc.requests, checkId: rule.id, detail: "已取消" };
    if (b.remaining <= 0) {
      run.log("  预算用尽，停止主动验证");
      break;
    }
    acc.lastCheckId = rule.id;
    const mode = String(rule.mode || "expect");
    // 每条规则只能用自己的子预算，避免差分/回显类规则把后续规则的额度吃光
    const cap = Math.min(b.remaining, perRule);
    const sub = { remaining: cap };
    let hit = null;
    if (mode === "diff") hit = runDiffRule(fw, rule, t, run, cfg, sub, acc, kind, maxPaths);
    else if (mode === "echo") hit = runEchoRule(fw, rule, t, run, cfg, sub, acc, kind, maxPaths);
    else hit = runExpectRule(fw, rule, t, run, cfg, sub, acc, kind, maxPaths);
    const used = cap - sub.remaining;
    b.remaining = Math.max(0, b.remaining - used);
    if (used >= cap && cap > 0 && sub.remaining === 0) {
      run.log("  " + rule.id + " 用尽规则预算（" + cap + " 次请求）");
    }
    if (hit) return hit;
  }

  const detail = acc.reached
    ? "已请求 " + acc.requests + " 次（最后 HTTP " + acc.lastStatus + "），未命中 " + (fw ? fw.name : "") + " 验证特征"
    : "目标不可达，未能完成主动验证";
  return { hit: false, reached: acc.reached, requests: acc.requests, checkId: acc.lastCheckId, detail: detail, status: acc.lastStatus };
}

function hitResult(rule, acc, ev) {
  return {
    hit: true,
    reached: true,
    requests: acc.requests,
    checkId: rule.id,
    confidence: Number(ev.confidence) || Number(rule.confidence) || 88,
    detail: (rule.note ? rule.note + " | " : "") + ev.detail,
    evidence: ev.detail,
    status: acc.lastStatus,
  };
}

// 把 Location 之类的绝对路径折成「相对应用前缀」的路径；空值或不在本应用边界内返回 ""
function relToPrefix(p, prefix) {
  if (!p) return "";
  const s = pathnameOf(p);
  const pre = String(prefix || "");
  if (!pre) return s;
  if (s === pre) return "/";
  if (s.indexOf(pre + "/") === 0) return s.slice(pre.length);
  return "";
}

function diffPaths(rule, t, maxPaths) {
  const out = [];
  const push = (p) => {
    const s = relToPrefix(p, t.prefix || "");
    if (!s) return;
    if (out.indexOf(s) < 0) out.push(s);
  };
  const appPaths = Array.isArray(t.appPaths) ? t.appPaths : [];
  // 优先用被动观测到的真实页面：差分/回显只有在真实业务入口上才有效（"根路径" 常是静态页或反代默认页）
  for (const p of appPaths) push(p);
  for (const p of rule.paths) push(p);
  if (!out.length) out.push("/");
  return out.slice(0, Math.max(1, maxPaths));
}

function queryString(tpl, marker, param) {
  const out = [];
  const src = tpl || {};
  for (const k of Object.keys(src)) {
    const name = String(k).replace(/\{\{param\}\}/g, param || "");
    if (!name) continue;
    const val = String(src[k]).replace(/\{\{marker\}\}/g, marker || "").replace(/\{\{param\}\}/g, param || "");
    out.push(name + "=" + encodeURIComponent(val));
  }
  return out.join("&");
}

function withQuery(path, qs) {
  if (!qs) return path;
  return path + (path.indexOf("?") >= 0 ? "&" : "?") + qs;
}

/* --- 模式一：固定路径 + 正则信号 --- */

function runExpectRule(fw, rule, t, run, cfg, b, acc, kind, maxPaths) {
  const paths = (rule.paths.length ? rule.paths : ["/"]).slice(0, maxPaths);
  let maxHops = 0;

  for (const p of paths) {
    if (run.cancelled()) return null;
    if (b.remaining <= 0) break;
    acc.lastCheckId = rule.id;
    run.log("主动验证 " + fw.name + " · " + rule.id + " → " + t.base + p);
    const r = probeGet(t, p, run, cfg, { headers: rule.headers, cookies: rule.cookies, tag: rule.id });
    acc.requests++;
    b.remaining--;
    if (run.throttle) run.throttle();

    if (!r.reached) {
      run.log("  " + p + " 不可达：" + r.error);
      auditOf(t, kind || "verify", "GET", p, 0, rule.id + " 不可达：" + r.error);
      continue;
    }
    acc.reached = true;
    acc.lastStatus = r.status || 0;
    const ctxs = maskedContexts(r.res, p, acc.lastStatus);
    const sc = setCookieText(r.res);
    run.log(
      "  " + p + " -> HTTP " + acc.lastStatus + "（" + r.channel + "，" + r.text.length + "B）" +
        (sc ? " | " + sc.replace(/\r\n/g, " ; ").slice(0, 140) : "")
    );
    auditOf(t, kind || "verify", "GET", p, acc.lastStatus, rule.id + (sc ? " " + sc.slice(0, 60) : ""));

    const okStatus = statusAllowed(rule, acc.lastStatus);
    if (!okStatus) {
      run.log("  状态码 " + acc.lastStatus + " 不在规则允许范围（requireStatus " + JSON.stringify(rule.requireStatus) + "），跳过匹配");
    }
    const ev = okStatus ? matchSignal(rule.expect, ctxs) : null;
    if (ev) {
      run.log("  命中 " + fw.name + " · " + rule.id + "：" + ev.detail);
      return hitResult(rule, acc, ev);
    }

    // 同源 3xx 跟随（最多 2 跳），有些框架只在跳转后的页面下发标记
    if (acc.lastStatus >= 300 && acc.lastStatus < 400 && maxHops < 2 && b.remaining > 0 && !run.cancelled()) {
      const next = relToPrefix(sameOriginPath(ctxs.location, t), t.prefix || "");
      if (next && next !== p && paths.indexOf(next) < 0) {
        maxHops++;
        run.log("  HTTP " + acc.lastStatus + " 跳转 -> " + next + "，跟随验证");
        const r2 = probeGet(t, next, run, cfg, { headers: rule.headers, cookies: rule.cookies, tag: rule.id });
        acc.requests++;
        b.remaining--;
        if (run.throttle) run.throttle();
        if (r2.reached) {
          acc.lastStatus = r2.status || 0;
          const ctxs2 = maskedContexts(r2.res, next, acc.lastStatus);
          auditOf(t, kind || "verify", "GET", next, acc.lastStatus, rule.id + " 跳转跟随");
          const ev2 = statusAllowed(rule, acc.lastStatus) ? matchSignal(rule.expect, ctxs2) : null;
          if (ev2) {
            run.log("  命中 " + fw.name + " · " + rule.id + "（跳转后）：" + ev2.detail);
            return hitResult(rule, acc, ev2);
          }
        }
      }
    }
  }
  return null;
}

/* --- 模式二：三段式差分（基线 → 对照 → 变异；actionErrors / request_only_locale 等） --- */

function runDiffRule(fw, rule, t, run, cfg, b, acc, kind, maxPaths) {
  const marker = newMarker();
  const paths = diffPaths(rule, t, Math.min(maxPaths, 2));
  const qs = queryString(rule.query, marker, "");
  if (!qs) return null;
  const useControl = rule.control !== false;
  const ctlTpl = rule.controlQuery && Object.keys(rule.controlQuery).length ? rule.controlQuery : { __fs_ctl: "{{marker}}" };
  const ctlQs = queryString(ctlTpl, marker, "");

  for (const p of paths) {
    if (run.cancelled()) return null;
    if (b.remaining < 2) {
      run.log("  预算不足（差分探测至少需 2 次请求），停止 " + rule.id);
      return null;
    }
    acc.lastCheckId = rule.id;

    run.log("差分验证 " + fw.name + " · " + rule.id + " 基线 → " + t.base + p);
    const base = probeGet(t, p, run, cfg, { headers: rule.headers, cookies: rule.cookies, tag: rule.id + "#base" });
    acc.requests++;
    b.remaining--;
    if (run.throttle) run.throttle();
    if (!base.reached) {
      run.log("  基线不可达：" + base.error);
      auditOf(t, kind || "verify", "GET", p, 0, rule.id + " 基线不可达：" + base.error);
      continue;
    }
    acc.reached = true;
    acc.lastStatus = base.status || 0;
    run.log("  基线 " + p + " -> HTTP " + acc.lastStatus + "（" + base.channel + "，" + base.text.length + "B）");
    auditOf(t, kind || "verify", "GET", p, acc.lastStatus, rule.id + " 基线");

    if (b.remaining <= 0) break;
    const probePath = withQuery(p, qs);
    run.log("差分验证 " + fw.name + " · " + rule.id + " 变异 → " + t.base + probePath);
    const probe = probeGet(t, probePath, run, cfg, { headers: rule.headers, cookies: rule.cookies, tag: rule.id + "#probe" });
    acc.requests++;
    b.remaining--;
    if (run.throttle) run.throttle();
    if (!probe.reached) {
      run.log("  变异请求不可达：" + probe.error);
      auditOf(t, kind || "verify", "GET", probePath, 0, rule.id + " 变异不可达：" + probe.error);
      continue;
    }
    acc.lastStatus = probe.status || 0;
    run.log("  变异 " + probePath + " -> HTTP " + acc.lastStatus + "（" + probe.channel + "，" + probe.text.length + "B）");
    auditOf(t, kind || "verify", "GET", probePath, acc.lastStatus, rule.id + " 变异");

    // 对照请求：追加一个无关参数，用来排除「任何多余参数都会让页面变化」的通用差异（只读，无副作用）
    let control = null;
    if (useControl && ctlQs && b.remaining > 0 && !run.cancelled()) {
      const ctlPath = withQuery(p, ctlQs);
      run.log("差分验证 " + fw.name + " · " + rule.id + " 对照 → " + t.base + ctlPath);
      const ctl = probeGet(t, ctlPath, run, cfg, { headers: rule.headers, cookies: rule.cookies, tag: rule.id + "#ctl" });
      acc.requests++;
      b.remaining--;
      if (run.throttle) run.throttle();
      if (ctl.reached) {
        control = { status: ctl.status || 0, text: bodyTextOf(ctl.res), location: locationOf(ctl.res, ctl.text) };
        run.log("  对照 " + ctlPath + " -> HTTP " + (ctl.status || 0) + "（" + ctl.channel + "，" + ctl.text.length + "B）");
        auditOf(t, kind || "verify", "GET", ctlPath, ctl.status, rule.id + " 对照");
      } else {
        run.log("  对照请求不可达（" + ctl.error + "），按无对照判定（弱信号只能到疑似）");
        auditOf(t, kind || "verify", "GET", ctlPath, 0, rule.id + " 对照不可达：" + ctl.error);
      }
    }

    const ctxs = maskedContexts(probe.res, probePath, acc.lastStatus);
    const ev = rule.expect.length && statusAllowed(rule, acc.lastStatus) ? matchSignal(rule.expect, ctxs) : null;
    if (ev) {
      run.log("  命中 " + fw.name + " · " + rule.id + "：" + ev.detail);
      return hitResult(rule, acc, ev);
    }

    const baseFact = { status: base.status, text: bodyTextOf(base.res), location: locationOf(base.res, base.text) };
    const probeFact = { status: probe.status, text: bodyTextOf(probe.res), location: locationOf(probe.res, probe.text) };

    const cls = classifyDiff(baseFact, probeFact, rule.diff, marker, { control: control });
    if (cls.excluded && cls.excluded.length) {
      run.log("  差分排除：" + cls.excluded.map((s) => s.kind).join(" + ") + " 在对照请求上同样出现（非该参数特有）");
    }
    run.log(
      "  差分信号：" +
        (cls.signals.length
          ? cls.signals.map((s) => s.kind + "(" + s.confidence + ")").join(" + ")
          : "无变化（相似度 " + Math.round(cls.similarity * 100) + "%）")
    );
    if (cls.hit) {
      run.log("  命中 " + fw.name + " · " + rule.id + "：" + cls.detail + (control ? " [已对照]" : ""));
      return hitResult(rule, acc, cls);
    }

    // 变异响应被跳转（workflow 的 input result 常是 redirect）时必须「对称跟随」后再比：
    // 基线若同样是 3xx，也要跟到落地页，否则拿 302 的空正文去比 200 的落地页必然产生假差异
    // —— 这正是「登录跳转型站点」被误判成 Struts2 的根源（302 → 跟随 200 → 假 status-change）。
    const baseIs3xx = baseFact.status >= 300 && baseFact.status < 400;
    const probeIs3xx = probeFact.status >= 300 && probeFact.status < 400;
    if (probeIs3xx && b.remaining > 0 && !run.cancelled()) {
      const next = relToPrefix(sameOriginPath(ctxs.location, t), t.prefix || "");
      const baseLoc = canonLocation(baseFact.location);
      const probeLoc = canonLocation(probeFact.location);

      // 基线与变异跳到同一个地方（规范化后一致，只差 jsessionid 之类动态参数）→ 该入口无可比性
      if (baseIs3xx && baseLoc && probeLoc && baseLoc === probeLoc) {
        run.log("  基线与变异跳转目标一致（" + baseLoc + "），差异仅为会话参数，该入口不做差分判定");
        auditOf(t, kind || "verify", "GET", probePath, acc.lastStatus, rule.id + " 跳转目标一致，不去差分");
        continue;
      }

      if (next && next !== p) {
        // 基线若也是跳转：先跟到落地页，保证两侧可比
        let baseFinal = baseFact;
        if (baseIs3xx && b.remaining > 0) {
          const bNext = relToPrefix(sameOriginPath(baseFact.location, t), t.prefix || "");
          if (bNext && bNext !== p) {
            run.log("  基线响应 HTTP " + baseFact.status + " 跳转 -> " + bNext + "，对称跟随后再比");
            const rb = probeGet(t, bNext, run, cfg, { headers: rule.headers, cookies: rule.cookies, tag: rule.id + "#basehop" });
            acc.requests++;
            b.remaining--;
            if (run.throttle) run.throttle();
            if (!rb.reached) {
              run.log("  基线落地页不可达（" + rb.error + "），无法对称比较，跳过该入口");
              continue;
            }
            baseFinal = { status: rb.status || 0, text: bodyTextOf(rb.res), location: locationOf(rb.res, rb.text) };
            auditOf(t, kind || "verify", "GET", bNext, baseFinal.status, rule.id + " 基线跳转跟随");
            run.log("  基线落地页 " + bNext + " -> HTTP " + baseFinal.status + "（" + rb.channel + "，" + rb.text.length + "B）");
          }
        }

        // 对照若也是跳转：同样跟到落地页，否则对照比的是 302 空页、无法排除跳转后的差异
        let ctlFinal = control;
        if (control && control.status >= 300 && control.status < 400 && b.remaining > 0) {
          const cNext = relToPrefix(sameOriginPath(control.location, t), t.prefix || "");
          if (cNext && cNext !== p) {
            const rc = probeGet(t, cNext, run, cfg, { headers: rule.headers, cookies: rule.cookies, tag: rule.id + "#ctlhop" });
            acc.requests++;
            b.remaining--;
            if (run.throttle) run.throttle();
            if (rc.reached) {
              ctlFinal = { status: rc.status || 0, text: bodyTextOf(rc.res), location: locationOf(rc.res, rc.text) };
              auditOf(t, kind || "verify", "GET", cNext, ctlFinal.status, rule.id + " 对照跳转跟随");
            } else {
              run.log("  对照落地页不可达（" + rc.error + "），本入口不给出差分命中（避免无对照佐证）");
              continue;
            }
          }
        }

        if (b.remaining <= 0) {
          run.log("  预算用尽，未能跟随跳转判定");
          break;
        }
        run.log("  变异响应 HTTP " + probeFact.status + " 跳转 -> " + next + "，跟随判定");
        const r2 = probeGet(t, next, run, cfg, { headers: rule.headers, cookies: rule.cookies, tag: rule.id + "#hop" });
        acc.requests++;
        b.remaining--;
        if (run.throttle) run.throttle();
        if (r2.reached) {
          acc.lastStatus = r2.status || 0;
          auditOf(t, kind || "verify", "GET", next, acc.lastStatus, rule.id + " 跳转跟随");
          const ctxs2 = maskedContexts(r2.res, next, acc.lastStatus);
          const ev2 = rule.expect.length && statusAllowed(rule, acc.lastStatus) ? matchSignal(rule.expect, ctxs2) : null;
          if (ev2) return hitResult(rule, acc, ev2);
          const hopFact = { status: r2.status || 0, text: bodyTextOf(r2.res), location: locationOf(r2.res, r2.text) };
          const cls2 = classifyDiff(baseFinal, hopFact, rule.diff, marker, { control: ctlFinal });
          if (cls2.excluded && cls2.excluded.length) {
            run.log("  差分排除（落地页）：" + cls2.excluded.map((s) => s.kind).join(" + "));
          }
          if (cls2.hit) {
            run.log("  命中 " + fw.name + " · " + rule.id + "（跳转后）：" + cls2.detail);
            return hitResult(rule, acc, cls2);
          }
        }
      }
    }
  }
  return null;
}

/* --- 模式三：可回显参数探测（CheckboxInterceptor：__checkbox_<param> → 回显变 false） --- */

function runEchoRule(fw, rule, t, run, cfg, b, acc, kind, maxPaths) {
  const marker = newMarker();
  // 回显探测只打「最具代表性的一个入口」：候选参数 × 路径 会成倍消耗请求，路径只取 1 个
  const paths = diffPaths(rule, t, 1);
  const probeQ = rule.query && Object.keys(rule.query).length ? rule.query : { "__checkbox_{{param}}": "{{marker}}" };
  const baseQ = rule.baseQuery && Object.keys(rule.baseQuery).length ? rule.baseQuery : { "{{param}}": "{{marker}}" };

  // 候选参数：优先用被动流量里观测到的真实参数名（只存名字不存值），再退到规则词表
  const observed = listAppParams(t.appId || "", 6);
  const candidates = [];
  for (const n of observed.concat(rule.paramCandidates || [])) {
    if (n && candidates.indexOf(n) < 0) candidates.push(n);
  }
  const cfgMax = Number(rule.maxCandidates) > 0 ? Math.min(Number(rule.maxCandidates), 8) : 3;
  const maxCand = Math.max(0, Math.min(candidates.length, cfgMax, Math.floor(Math.max(0, b.remaining) / 2)));
  if (maxCand < 1) {
    run.log("  无可用候选回显参数，跳过 " + rule.id + (candidates.length ? "（预算不足）" : "（未观测到参数名）"));
    return null;
  }

  for (const p of paths) {
    for (let i = 0; i < maxCand; i++) {
      if (run.cancelled()) return null;
      if (b.remaining < 2) {
        run.log("  预算不足（回显探测每候选需 2 次请求），停止 " + rule.id);
        return null;
      }
      const param = candidates[i];
      acc.lastCheckId = rule.id;

      const basePath = withQuery(p, queryString(baseQ, marker, param));
      run.log("回显探测 " + fw.name + " · " + rule.id + " 基线 → " + t.base + basePath);
      const base = probeGet(t, basePath, run, cfg, { headers: rule.headers, cookies: rule.cookies, tag: rule.id + "#base" });
      acc.requests++;
      b.remaining--;
      if (run.throttle) run.throttle();
      if (!base.reached) {
        run.log("  基线不可达：" + base.error);
        auditOf(t, kind || "verify", "GET", basePath, 0, rule.id + " 基线不可达：" + base.error);
        continue;
      }
      acc.reached = true;
      acc.lastStatus = base.status || 0;
      const baseBody = bodyTextOf(base.res);
      auditOf(t, kind || "verify", "GET", basePath, acc.lastStatus, rule.id + " 基线 param=" + param);

      if (baseBody.indexOf(marker) < 0) {
        run.log("  参数 " + param + " 未被页面回显，换下一个候选");
        continue;
      }
      run.log("  参数 " + param + " 可回显（HTTP " + acc.lastStatus + "），改用 __checkbox_ 变体");

      if (b.remaining <= 0) return null;
      const probePath = withQuery(p, queryString(probeQ, marker, param));
      run.log("回显探测 " + fw.name + " · " + rule.id + " 变异 → " + t.base + probePath);
      const probe = probeGet(t, probePath, run, cfg, { headers: rule.headers, cookies: rule.cookies, tag: rule.id + "#probe" });
      acc.requests++;
      b.remaining--;
      if (run.throttle) run.throttle();
      if (!probe.reached) {
        run.log("  变异请求不可达：" + probe.error);
        auditOf(t, kind || "verify", "GET", probePath, 0, rule.id + " 变异不可达：" + probe.error);
        continue;
      }
      acc.lastStatus = probe.status || 0;
      run.log("  变异 " + probePath + " -> HTTP " + acc.lastStatus + "（" + probe.channel + "，" + probe.text.length + "B）");
      auditOf(t, kind || "verify", "GET", probePath, acc.lastStatus, rule.id + " 变异 param=" + param);

      const ev =
        rule.expect.length && statusAllowed(rule, acc.lastStatus)
          ? matchSignal(rule.expect, maskedContexts(probe.res, probePath, acc.lastStatus))
          : null;
      if (ev) {
        run.log("  命中 " + fw.name + " · " + rule.id + "（" + param + "）：" + ev.detail);
        return hitResult(rule, acc, ev);
      }

      const cls = classifyDiff(
        { status: base.status, text: baseBody },
        { status: probe.status, text: bodyTextOf(probe.res) },
        rule.diff,
        marker
      );
      run.log(
        "  差分信号：" +
          (cls.signals.length
            ? cls.signals.map((s) => s.kind + "(" + s.confidence + ")").join(" + ")
            : "回显未改写（参数 " + param + "）")
      );
      if (cls.hit) {
        const evd = { confidence: cls.confidence, detail: cls.detail + "（参数 " + param + " @ " + p + "）" };
        run.log("  命中 " + fw.name + " · " + rule.id + "：" + evd.detail);
        return hitResult(rule, acc, evd);
      }
    }
  }
  return null;
}

/* ---------------- POC 执行（漏洞检测阶段） ---------------- */

export function runPoc(poc, t, run, cfg, budget) {
  const b = budget || { remaining: 2 };
  if (b.remaining <= 0) {
    return { hit: false, reached: false, requests: 0, detail: "预算用尽", blocked: true };
  }
  const p = poc.path || "/";
  run.log("漏洞检测 " + poc.id + " → " + poc.method + " " + t.base + p);
  const r = probeHttp(t, p, run, cfg, { method: poc.method, headers: poc.headers, tag: poc.id });
  b.remaining--;
  if (run.throttle) run.throttle();
  if (!r.reached) {
    auditOf(t, "poc", poc.method, p, 0, poc.id + " 不可达：" + r.error);
    run.log("  " + poc.id + " 不可达：" + r.error);
    return { hit: false, reached: false, requests: 1, detail: "目标不可达：" + r.error };
  }
  auditOf(t, "poc", poc.method, p, r.status, poc.id);
  run.log("  HTTP " + r.status + "（" + r.channel + "，" + r.text.length + "B）");
  const ctxs = responseContexts(r.res);
  const ev = matchSignal(poc.expect, ctxs);
  if (ev) {
    run.log("  命中 " + poc.id + "：" + ev.detail);
    return {
      hit: true,
      reached: true,
      requests: 1,
      confidence: Number(ev.confidence) || 92,
      detail: ev.detail,
      evidence: ev.detail,
      status: r.status,
    };
  }
  return { hit: false, reached: true, requests: 1, detail: "HTTP " + r.status + "，未出现预期回显", status: r.status };
}

export { siteLabel, errorKindOf };
