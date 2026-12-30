// detectors/cors.js —— CORS 配置错误（任意 Origin / null 反射 + Allow-Credentials）
// 沿原报文加一个 Origin 头重放，只看响应里的 Access-Control-Allow-* 头。

export const meta = {
  id: "cors",
  name: "CORS 配置错误",
  order: 40,
  tech: "通用",
  techId: "common",
  summary: "加 Origin 头重放原报文，看 ACAO 是否反射且允许携带凭据",
};

export function applicable() {
  return { ok: true, reason: "任意报文均可探测（只加 Origin 头重放，读取 ACAO/ACAC）" };
}

function randTag() {
  try {
    const s = floatsuite.crypto.randomString(8, "abcdefghijklmnopqrstuvwxyz0123456789");
    if (typeof s === "string" && s) return s.toLowerCase();
  } catch (e) {}
  return "fs" + Math.floor(Math.random() * 1e9).toString(36);
}

export async function run(env) {
  const t = env.target;
  const findings = [];
  const notes = [];

  const cases = [
    { origin: "https://" + randTag() + ".floatsuite.invalid", label: "任意 Origin" },
    { origin: "null", label: "Origin: null" },
  ];

  for (let i = 0; i < cases.length; i++) {
    if (env.cancelled()) break;
    if (findings.length) break; // 已确认高危，不再补一条低噪声结论
    const c = cases[i];
    env.progress(i + 1, cases.length, "Origin: " + c.label);
    const r = await env.send({ headers: { Origin: c.origin } });
    if (!r.ok) {
      notes.push("CORS 探测失败（" + c.label + "）：" + (r.error || "HTTP " + r.status));
      continue;
    }
    const acao = String(r.header("access-control-allow-origin") || "");
    const acac = String(r.header("access-control-allow-credentials") || "").toLowerCase() === "true";
    if (!acao) continue;
    const reflected = acao === c.origin;

    if (reflected && acac) {
      findings.push({
        detector: meta.id,
        detectorName: meta.name,
        severity: "high",
        confidence: "confirmed",
        title: "CORS 信任任意 Origin 且允许携带凭据（" + c.label + "）",
        detail:
          "请求 " +
          String(t.url || "") +
          " 带上 Origin: " +
          c.origin +
          " 后，响应返回 Access-Control-Allow-Origin: " +
          acao +
          " 且 Access-Control-Allow-Credentials: true —— 任意站点都可携带受害者 Cookie 读取该接口响应。",
        evidence: "请求头：Origin: " + c.origin + "\n响应头：Access-Control-Allow-Origin: " + acao + "\nAccess-Control-Allow-Credentials: true",
      });
    } else if (reflected) {
      findings.push({
        detector: meta.id,
        detectorName: meta.name,
        severity: "low",
        confidence: "confirmed",
        title: "CORS 反射任意 Origin（未允许凭据）",
        detail:
          "请求 " +
          String(t.url || "") +
          " 带上 Origin: " +
          c.origin +
          " 后，响应返回 Access-Control-Allow-Origin: " +
          acao +
          "，但未声明 Access-Control-Allow-Credentials —— 影响有限（可跨站读取未鉴权响应）。",
        evidence: "请求头：Origin: " + c.origin + "\n响应头：Access-Control-Allow-Origin: " + acao,
      });
    } else if (acao === "*" && acac) {
      findings.push({
        detector: meta.id,
        detectorName: meta.name,
        severity: "low",
        confidence: "confirmed",
        title: "CORS 通配 Origin 同时声明 Allow-Credentials",
        detail: "响应同时返回 Access-Control-Allow-Origin: * 与 Access-Control-Allow-Credentials: true（浏览器会拒绝携带凭据），配置自相矛盾，建议核查实现。",
        evidence: "响应头：Access-Control-Allow-Origin: *\nAccess-Control-Allow-Credentials: true",
      });
    }
  }

  if (!findings.length) notes.push("CORS 探测无命中：任意 Origin 与 null 均未被 Access-Control-Allow-Origin 反射");
  return { findings, notes };
}
