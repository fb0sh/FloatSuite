// lib/browser.js — SDK v2.10 `floatsuite.browser.*`：无头动态渲染补充被动指纹
// 背景：SPA / 前端渲染站点的指纹（element-ui、vue-router、next.js 等）静态 HTML 里看不到，
//   只有 JS 执行后的 DOM 才出现 → 主动「识别」时用 Moli 无头渲染一次，把渲染后 HTML 喂给
//   同一套被动规则（scanPassivePart），命中写入 fingerprints（证据 source="browser"）。
// 约束：
//   · 只在 onTask（后台任务）里调用，绝不在 render / onRequest / onResponse 中调用；
//   · proxy: "direct" + insecure：避免把渲染流量再绕回本机代理形成回环；
//   · 渲染不计入 HTTP 请求预算（预算账本只记 floatsuite.http 的发包），但受授权范围闸门约束。

import { mergeEvidence, aggregateConfidence, statusOf, evidenceChanged, scanPassivePart } from "./fingerprint.js";
import { addEvidence, addAudit, getFingerprint, writeFingerprint } from "./store.js";
import { redactSecrets } from "./signals.js";

const RENDER_TIMEOUT_MS = 45000;
const MAX_RENDER_HTML = 300000;

// Moli 就绪状态（只读内存查询，render 里也可安全调用）
export function browserReady() {
  try {
    if (!floatsuite.browser || typeof floatsuite.browser.fetch !== "function") {
      return { ready: false, reason: "当前 SDK 不支持 floatsuite.browser.fetch" };
    }
    let st = {};
    try {
      if (typeof floatsuite.browser.status === "function") st = floatsuite.browser.status() || {};
    } catch (e) {}
    const ready =
      typeof floatsuite.browser.isAvailable === "function"
        ? !!floatsuite.browser.isAvailable()
        : !!st.moliAvailable;
    return {
      ready: ready,
      version: st.moliVersion || "",
      reason: ready ? "" : "未安装 Moli 无头浏览器（设置 → 浏览器 一键下载）",
    };
  } catch (e) {
    return { ready: false, reason: String((e && e.message) || e) };
  }
}

function audit(t, status, note) {
  try {
    addAudit({
      at: Date.now(),
      appId: t.appId || "",
      kind: "browser",
      method: "GET",
      path: "/",
      status: Number(status) || 0,
      note: redactSecrets(note || "").slice(0, 160),
    });
  } catch (e) {}
}

// 渲染页面并对渲染后的 HTML 跑被动规则扫描
// 返回 { ok, skipped?, hits?, title?, htmlLen, elapsedMs, detail }
export async function renderPassiveScan(t, rules, run) {
  const st = browserReady();
  if (!st.ready) return { ok: false, skipped: true, detail: st.reason || "Moli 未就绪" };

  let res = null;
  try {
    res = await floatsuite.browser.fetch(t.base + "/", {
      format: "json",
      wait: "networkidle",
      traceNetwork: false,
      proxy: "direct",
      insecure: true,
      timeoutMs: RENDER_TIMEOUT_MS,
    });
  } catch (e) {
    const msg = String((e && e.message) || e);
    audit(t, 0, "浏览器渲染异常：" + msg);
    return { ok: false, detail: "浏览器渲染异常：" + msg.slice(0, 120) };
  }
  if (!res || res.ok === false) {
    const msg = String((res && res.error) || "渲染失败");
    audit(t, 0, "浏览器渲染失败：" + msg);
    return { ok: false, detail: "浏览器渲染失败：" + msg.slice(0, 120) };
  }

  const html = String(res.html || res.content || "");
  if (!html) {
    audit(t, Number(res.status) || 0, "渲染结果为空");
    return { ok: false, detail: "渲染结果为空（status " + String(res.status || 0) + "）" };
  }

  let part = { hits: [], javaHint: false };
  try {
    part = scanPassivePart(rules, { body: html.slice(0, MAX_RENDER_HTML) }, "body");
  } catch (e) {
    part = { hits: [], javaHint: false };
  }

  const hits = (part && part.hits) || [];
  const title = String(res.title || "").slice(0, 120);
  audit(
    t,
    Number(res.status) || 0,
    "渲染完成 html " + html.length + "B" + (title ? "「" + title + "」" : "") + " → 命中 " + hits.length + " 项"
  );
  return {
    ok: true,
    hits: hits,
    javaHint: !!(part && part.javaHint),
    title: title,
    htmlLen: html.length,
    elapsedMs: Number(res.elapsedMs) || 0,
    detail: "渲染 " + html.length + "B，命中 " + hits.length + " 项",
  };
}

// 把渲染命中的信号并入指纹（证据 source="browser"；证据只增不减、confirmed 不被降级）
export function applyRenderedHits(appId, hit, now) {
  const fw = hit && hit.framework;
  const signals = (hit && hit.signals) || [];
  if (!fw || !signals.length) return null;
  const prev = getFingerprint(appId, fw.id);
  const base = prev
    ? {
        appId: appId,
        techId: fw.id,
        techName: fw.name,
        status: prev.status,
        confidence: prev.confidence || 0,
        evidence: prev.evidence || [],
        hypotheses: prev.hypotheses || {},
        observations: prev.observations || 0,
        attempts: prev.attempts || 0,
        lastAttemptAt: prev.lastAttemptAt || 0,
        updatedAt: prev.updatedAt || 0,
      }
    : {
        appId: appId,
        techId: fw.id,
        techName: fw.name,
        status: "unknown",
        confidence: 0,
        evidence: [],
        hypotheses: {},
        observations: 0,
        attempts: 0,
        lastAttemptAt: 0,
        updatedAt: 0,
      };
  base.techName = fw.name;

  const incoming = signals.map((s) => ({
    ruleId: s.ruleId,
    detail: s.detail,
    confidence: s.confidence,
    source: "browser",
    at: now,
  }));
  const merged = mergeEvidence(base.evidence, incoming);
  const score = aggregateConfidence(merged);
  const status = statusOf(score, fw);
  const finalStatus = base.status === "confirmed" && status !== "confirmed" ? "confirmed" : status;

  const next = Object.assign({}, base, {
    evidence: merged,
    confidence: Math.max(score, base.status === "confirmed" ? base.confidence : 0),
    status: finalStatus,
    observations: (base.observations || 0) + incoming.length,
    updatedAt: now,
  });
  const changed =
    !prev ||
    prev.status !== next.status ||
    prev.confidence !== next.confidence ||
    evidenceChanged(prev.evidence, merged);
  if (changed) {
    writeFingerprint(next);
    for (const s of signals) {
      addEvidence(appId, fw.id, "browser", s.ruleId, s.detail, s.confidence);
    }
  }
  return { fp: next, changed: changed };
}
