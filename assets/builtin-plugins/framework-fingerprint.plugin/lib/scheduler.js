// lib/scheduler.js — Task Scheduler：授权检查 + 去重/冷却 + 预算 + 任务派发与生命周期
// 任务生命周期：PENDING → RUNNING → COMPLETED / FAILED / CANCELLED（持久化在 tasks_log 表，支持超时恢复与幂等）。
// 五层去重的落点：
//   1 Asset/2 Service/3 Application → store 的 asset_id / service_id / app_id（见 lib/target.js idsOf）
//   4 Fingerprint → fingerprints 主键 (app_id, tech_id)
//   5 Task → task_key = kind|appId|techId|pocId，同一 task_key 在途/刚跑完的不重复派发

import { findFramework, pocsForTech } from "./rules.js";
import { checkScope, loadScope } from "./scope.js";
import { countAuditSince, getCheck, getFingerprint, getService, taskGet, taskSet, writeCheck } from "./store.js";

export const TASK_VERIFY = "fp-verify";
export const TASK_POC = "fp-poc";
export const TASK_PROBE = "fp-probe"; // 用户明确发起的站点识别（保留原「框架主动识别」入口）

export const TASK_TIMEOUT_MS = 90000;
export const TASK_STALE_MS = 120000; // 持久化状态超过该时长仍未结束 → 视为超时，允许重新调度

export function taskKeyVerify(appId, techId) {
  return "verify|" + String(appId) + "|" + String(techId);
}

export function taskKeyPoc(appId, pocId) {
  return "poc|" + String(appId) + "|" + String(pocId);
}

export function taskKeyProbe(serviceKey) {
  return "probe|" + String(serviceKey);
}

// 任务是否仍在途（持久化视角）：PENDING/RUNNING 且未过期
export function isTaskInFlight(taskKey, now) {
  const t = taskGet(taskKey);
  if (!t) return false;
  if (t.state !== "pending" && t.state !== "running") return false;
  return (now || Date.now()) - t.updatedAt < TASK_STALE_MS;
}

export function claimTask(taskKey, kind, appId, techId) {
  const prev = taskGet(taskKey);
  const attempts = (prev && Number(prev.attempts)) || 0;
  taskSet(taskKey, kind, appId, techId, "running", attempts + 1, "");
  return { attempts: attempts + 1, retried: attempts > 0 };
}

export function finishTask(taskKey, kind, appId, techId, state, attempts, error) {
  taskSet(taskKey, kind, appId, techId, state, attempts, error);
}

// 每应用请求预算（窗口内已用 / 剩余）
export function budgetFor(app, scope, now) {
  const s = scope || loadScope();
  const ts = now || Date.now();
  const used = countAuditSince(app.appId, ts - s.budgetWindowMs);
  const remaining = Math.max(0, Number(s.maxRequestsPerApp) - used);
  return { used: used, remaining: remaining, cap: Number(s.maxRequestsPerApp) };
}

// 判定某应用某指纹接下来该做什么（纯决策，不发包）
export function planForFingerprint(app, fp, rules, scope, now) {
  const s = scope || loadScope();
  const ts = now || Date.now();
  const plans = [];
  const blocked = [];

  const gate = checkScope(s, app.host);
  if (!gate.allowed) {
    blocked.push(gate.reason);
    return { plans: plans, blocked: blocked };
  }
  if (!s.activeEnabled) {
    blocked.push("未开启「授权主动验证」");
    return { plans: plans, blocked: blocked };
  }
  if (!fp || !fp.techId) return { plans: plans, blocked: blocked };

  const budget = budgetFor(app, s, ts);
  if (budget.remaining <= 0) {
    blocked.push("本应用请求预算已用尽（" + budget.used + "/" + budget.cap + "）");
    return { plans: plans, blocked: blocked };
  }

  const base = {
    scheme: app.scheme,
    host: app.host,
    port: app.port,
    prefix: app.prefix || "",
    appId: app.appId,
    techId: fp.techId,
    paths: Array.isArray(app.paths) ? app.paths.slice(0, 3) : [],
    triggeredBy: "auto",
  };

  // 阶段一：指纹验证（低风险，仅 suspected / unknown 需要；confirmed 不再重复验证）
  if (fp.status !== "confirmed") {
    const fw = findFramework(rules, fp.techId);
    const canVerify = fw && fw.enabled !== false && Array.isArray(fw.active) && fw.active.length > 0;
    if (canVerify) {
      const key = taskKeyVerify(app.appId, fp.techId);
      const last = Number(fp.lastAttemptAt || 0);
      const cooling = last > 0 && ts - last < Number(s.verifyCooldownMs);
      // 站点识别（fp-probe）会跑完全部框架的主动规则，等同于一次全量验证：
      // 它在途或刚跑完时直接复用它的结论，避免同应用重复发包（任务书 §6 去重）
      const svc = getService(app.serviceId);
      // open = -1 表示只是被动登记、从未主动探测过（touchAsset 插入时的默认值），不算「刚覆盖过」
      const probedAt = svc && Number(svc.open) !== -1 ? Number(svc.updatedAt || 0) : 0;
      const probeInFlight = isTaskInFlight(taskKeyProbe(app.serviceId), ts);
      const probedRecently = probedAt > 0 && ts - probedAt < Number(s.verifyCooldownMs);
      if (cooling) {
        blocked.push("验证冷却中（距上次 " + Math.round((ts - last) / 1000) + "s）");
      } else if (probeInFlight) {
        blocked.push("站点识别在途，跳过重复验证");
      } else if (probedRecently) {
        blocked.push("站点识别刚覆盖过该应用（" + Math.round((ts - probedAt) / 1000) + "s 前），跳过重复验证");
      } else if (isTaskInFlight(key, ts)) {
        blocked.push("验证任务在途");
      } else {
        plans.push({
          kind: TASK_VERIFY,
          taskKey: key,
          appId: app.appId,
          techId: fp.techId,
          title: "指纹验证 " + fp.techName + " · " + app.base + (app.prefix || ""),
          payload: base,
        });
      }
    }
  }

  // 阶段二：漏洞检测（POC）：仅对已确认技术，按检测项逐条去重
  if (fp.status === "confirmed") {
    const pocs = pocsForTech(rules, fp.techId);
    for (const poc of pocs) {
      if (!poc.implemented) {
        blocked.push(poc.id + "：" + (poc.kind === "manual" ? "需人工验证" : "该检测项未实现自动化执行"));
        continue;
      }
      if (poc.requiresApproval && !s.allowStateChanging) {
        blocked.push(poc.id + "：可能修改目标状态，等待审批（allowStateChanging=false）");
        continue;
      }
      const key = taskKeyPoc(app.appId, poc.id);
      const chk = getCheck(app.appId, poc.id);
      const last = chk ? Number(chk.lastAt || 0) : 0;
      if (chk && chk.status === "hit") continue; // 已确认漏洞，不再重复打
      if (last > 0 && ts - last < Number(s.blindCooldownMs)) {
        blocked.push(poc.id + "：漏洞检测冷却中");
        continue;
      }
      if (isTaskInFlight(key, ts)) {
        blocked.push(poc.id + "：漏洞检测任务在途");
        continue;
      }
      plans.push({
        kind: TASK_POC,
        taskKey: key,
        appId: app.appId,
        techId: fp.techId,
        pocId: poc.id,
        title: "漏洞检测 " + poc.id + " · " + app.base + (app.prefix || ""),
        payload: Object.assign({}, base, { pocId: poc.id }),
      });
    }
  }

  return { plans: plans, blocked: blocked };
}

// 派发后台任务；已失败/取消且冷却未过的任务允许重试一次（手动发起绕过自动失败重试上限）
export function spawnPlan(plan) {
  if (!plan || !plan.kind) return null;
  const now = Date.now();
  const prev = taskGet(plan.taskKey);
  if (prev && (prev.state === "pending" || prev.state === "running") && now - prev.updatedAt < TASK_STALE_MS) {
    return null;
  }
  const manual = plan.manual === true;
  const attempts = manual ? 0 : (prev && Number(prev.attempts)) || 0;
  if (!manual && prev && prev.state === "failed" && attempts >= 3) return null; // 自动任务重试预算
  taskSet(plan.taskKey, plan.kind, plan.appId, plan.techId, "pending", attempts, "");
  try {
    return floatsuite.task.spawn(plan.kind, plan.payload, {
      title: plan.title,
      dedupeKey: plan.taskKey,
      ref: plan.appId,
      timeoutMs: TASK_TIMEOUT_MS,
    });
  } catch (e) {
    finishTask(plan.taskKey, plan.kind, plan.appId, plan.techId, "failed", attempts, String((e && e.message) || e));
    return null;
  }
}

// 记录一次检测假设（阴性/命中都写 checks，阴性只更新该条假设）
export function recordCheck(appId, checkId, kind, status, detail, attempts) {
  const prev = getCheck(appId, checkId);
  return writeCheck({
    appId: appId,
    checkId: checkId,
    kind: kind,
    status: status,
    detail: detail,
    attempts: prev ? Number(prev.attempts || 0) + (Number(attempts) > 0 ? Number(attempts) : 1) : Number(attempts) || 1,
    lastAt: Date.now(),
  });
}
