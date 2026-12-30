// detectors/index.js —— 检测器注册表
// 新增检测器只需：在 detectors/ 下新建 xxx.js（导出 meta / applicable / run），然后在下面加一行 import。

import * as shiro from "./shiro.js";
import * as struts from "./struts.js";
import * as traversal from "./traversal.js";
import * as cors from "./cors.js";

export const DETECTORS = [shiro, struts, traversal, cors];

export function detectorById(id) {
  const want = String(id || "");
  if (!want) return null;
  for (let i = 0; i < DETECTORS.length; i++) {
    const d = DETECTORS[i];
    if (d && d.meta && d.meta.id === want) return d;
  }
  return null;
}

export function detectorMetaList() {
  const out = [];
  for (let i = 0; i < DETECTORS.length; i++) {
    const d = DETECTORS[i];
    if (!d || !d.meta || !d.meta.id) continue;
    out.push({
      id: String(d.meta.id),
      name: String(d.meta.name || d.meta.id),
      order: Number(d.meta.order || 100),
      summary: String(d.meta.summary || ""),
      tech: String(d.meta.tech || "通用"),
      techId: String(d.meta.techId || "common"),
    });
  }
  out.sort(function (a, b) {
    return a.order - b.order;
  });
  return out;
}

// 按配置 + applicable 过滤出本次要跑的检测器
export function selectDetectors(target, cfg, onlyIds) {
  if (!target || typeof target !== "object") {
    return { picked: [], skipped: [] };
  }
  const only = Array.isArray(onlyIds) && onlyIds.length ? onlyIds : null;
  const picked = [];
  const skipped = [];
  for (let i = 0; i < DETECTORS.length; i++) {
    const d = DETECTORS[i];
    if (!d || !d.meta || !d.meta.id) continue;
    const id = d.meta.id;
    if (only && only.indexOf(id) < 0) continue;
    if (!only && cfg && cfg.detectors && cfg.detectors[id] === false) {
      skipped.push({ id: id, reason: "已在插件页关闭该检测器" });
      continue;
    }
    let app = { ok: true, reason: "" };
    try {
      app = typeof d.applicable === "function" ? d.applicable(target, cfg) || { ok: true, reason: "" } : { ok: true, reason: "" };
    } catch (e) {
      app = { ok: false, reason: "applicable 异常：" + String(e && e.message ? e.message : e) };
    }
    if (!app.ok) {
      skipped.push({ id: id, reason: String(app.reason || "不适用于该报文") });
      continue;
    }
    picked.push({ d: d, id: id, name: d.meta.name, reason: String(app.reason || "") });
  }
  picked.sort(function (a, b) {
    return Number(a.d.meta.order || 100) - Number(b.d.meta.order || 100);
  });
  return { picked: picked, skipped: skipped };
}
