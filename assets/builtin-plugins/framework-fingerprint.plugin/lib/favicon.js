// lib/favicon.js — favicon hash 主动识别（Shodan / FOFA 标准有符号 MurmurHash3）
// 指纹库里 faviconhash 条目占比最高（且几乎不受语言/改版影响），一次 GET /favicon.ico
// 就能确认整类 CMS / 安全设备 / VPN。hash 一律交给 SDK 的 floatsuite.httpUtil.faviconHash(bytes)
// 在 Rust 侧计算（不在 JS 里遍历字节）。
// 约束：仍走授权范围闸门与每应用预算（1 次请求）；请求留痕脱敏写入 audit 表。

import { probeGet } from "./engine.js";
import { addAudit } from "./store.js";
import { redactSecrets } from "./signals.js";
import { loadRules } from "./rules.js";
import { originBase } from "./target.js";

const ICON_PATH = "/favicon.ico";
const MAX_ICON_BYTES = 262144;
const MAX_CMS_PER_HASH = 3;

function audit(t, status, note) {
  try {
    addAudit({
      at: Date.now(),
      appId: t.appId || "",
      kind: "favicon",
      method: "GET",
      path: ICON_PATH,
      status: Number(status) || 0,
      note: redactSecrets(note || "").slice(0, 160),
    });
  } catch (e) {}
}

function isHtmlResponse(res) {
  try {
    const ct = String((res && (res.contentType || (typeof res.header === "function" ? res.header("content-type") : ""))) || "").toLowerCase();
    return ct.indexOf("text/html") >= 0;
  } catch (e) {
    return false;
  }
}

// 返回 { hit, reached?, skipped?, hash?, cms?: [{techId,name,type,important}], detail }
export function probeFavicon(t, run, cfg, budget) {
  const b = budget || { remaining: 0 };
  if (b.remaining <= 0) return { hit: false, skipped: true, detail: "预算不足" };

  const db = loadRules().fingerDb;
  if (!db || !db.favicons || !db.favicons.size) {
    return { hit: false, skipped: true, detail: "指纹库无 favicon 指纹" };
  }
  let hashFn = null;
  try {
    if (floatsuite.httpUtil && typeof floatsuite.httpUtil.faviconHash === "function") {
      hashFn = floatsuite.httpUtil.faviconHash;
    }
  } catch (e) {}
  if (!hashFn) return { hit: false, skipped: true, detail: "当前 SDK 不支持 faviconHash" };

  run.log("favicon 指纹探测 → " + t.base + ICON_PATH);
  let r = probeGet(t, ICON_PATH, run, cfg, { tag: "favicon" });
  b.remaining--;
  if (run.throttle) run.throttle();

  // 带路径前缀的应用若子路径下无 favicon.ico，预算允许时回落试一次根域名 /favicon.ico
  if (t.prefix && (!r.reached || r.status !== 200 || isHtmlResponse(r.res)) && b.remaining > 0 && !run.cancelled()) {
    const rootOrigin = originBase(t.scheme, t.host, t.port);
    if (rootOrigin && rootOrigin !== t.base) {
      const rootTarget = Object.assign({}, t, { base: rootOrigin, prefix: "" });
      run.log("  子路径无有效 favicon，回落探测根路径 → " + rootOrigin + ICON_PATH);
      const rRoot = probeGet(rootTarget, ICON_PATH, run, cfg, { tag: "favicon#root" });
      b.remaining--;
      if (run.throttle) run.throttle();
      if (rRoot.reached && rRoot.status === 200 && !isHtmlResponse(rRoot.res)) r = rRoot;
    }
  }

  if (!r.reached) {
    audit(t, 0, "favicon 不可达：" + r.error);
    run.log("  favicon 不可达：" + r.error);
    return { hit: false, reached: false, detail: "favicon 不可达：" + String(r.error || "").slice(0, 80) };
  }
  if (r.status !== 200) {
    audit(t, r.status, "favicon HTTP " + r.status);
    run.log("  favicon HTTP " + r.status + "，跳过哈希匹配");
    return { hit: false, reached: true, detail: "favicon HTTP " + r.status };
  }
  if (isHtmlResponse(r.res)) {
    audit(t, 200, "favicon 返回 HTML（软 404），跳过哈希匹配");
    run.log("  favicon 返回 HTML 页面，跳过哈希匹配");
    return { hit: false, reached: true, detail: "favicon 返回 HTML（非图标）" };
  }

  let bytes = null;
  try {
    bytes = r.res ? r.res.bodyBytes || r.res.bytes || null : null;
  } catch (e) {
    bytes = null;
  }
  if (!bytes || !bytes.length) {
    run.log("  favicon 响应体为空，跳过哈希匹配");
    return { hit: false, reached: true, detail: "favicon 响应体为空" };
  }
  if (bytes.length > MAX_ICON_BYTES) {
    run.log("  favicon 体积 " + bytes.length + "B 超出上限，跳过哈希匹配");
    return { hit: false, reached: true, detail: "favicon 体积过大" };
  }

  let hash = "";
  try {
    const v = hashFn(bytes);
    hash = String(v == null ? "" : v).trim();
  } catch (e) {
    run.log("  favicon 哈希计算失败：" + String((e && e.message) || e));
    return { hit: false, reached: true, detail: "favicon 哈希计算失败" };
  }
  if (!hash) return { hit: false, reached: true, detail: "favicon 哈希为空" };

  const list = db.favicons.get(hash) || [];
  if (!list.length) {
    audit(t, 200, "favicon hash " + hash + "（指纹库无匹配）");
    run.log("  favicon hash " + hash + " → 指纹库无匹配");
    return { hit: false, reached: true, hash: hash, detail: "favicon hash " + hash + "（指纹库无匹配）" };
  }

  const cms = list.slice(0, MAX_CMS_PER_HASH);
  const detail = "favicon hash " + hash + " → " + cms.map((x) => x.name).join(" / ");
  audit(t, 200, detail);
  run.log("  " + detail);
  return { hit: true, reached: true, hash: hash, cms: cms, detail: detail };
}
