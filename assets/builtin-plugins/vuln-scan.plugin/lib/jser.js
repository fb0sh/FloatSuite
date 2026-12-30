// lib/jser.js —— 手工拼装 Java 序列化流（只用于 Shiro 默认密钥「快速校验」）
//
// 为什么需要它：
//   Shiro 的 AbstractRememberMeManager 对「AES 解密失败」和「反序列化失败」都回
//   Set-Cookie: rememberMe=deleteMe，只有「解密成功 + 反序列化成功」才不回。
//   所以把「一个能正常反序列化的空 PrincipalCollection」用候选 key 加密后发出，
//   响应里没有 deleteMe ⇒ 这个 key 是对的（不用回连平台）。
//
// 字节布局（Java Object Serialization Stream Protocol）：
//   AC ED 00 05                                    STREAM_MAGIC + STREAM_VERSION
//   73                                             TC_OBJECT
//   72                                             TC_CLASSDESC
//   00 32                                         类名长度 50
//   "org.apache.shiro.subject.SimplePrincipalCollection"
//   <8 字节 serialVersionUID>                      -6145136208209324225（Shiro 1.x）
//   02                                             SC_SERIALIZABLE
//   00 02                                          字段数 = 2
//     4C 00 0A "principals" 74 00 0F "Ljava/util/Map;"
//     4C 00 07 "realms"     74 00 0F "Ljava/util/Map;"
//   78                                             TC_ENDBLOCKDATA（类注解结束）
//   70                                             TC_NULL（父类 Object 不可序列化）
//   70 70                                          字段值：principals = null, realms = null
//
// 注意：两个 Map 字段置 null 是「检测」用的最省事形态 —— 反序列化本身会成功（不进异常分支），
// 因此不会误触发 deleteMe；Shiro 后面若再去读这两个 Map 可能抛 NPE，但那时 Cookie 已经没被删，
// 结论不受影响。序列化流里不出现任何 Map 实现，才能避开 JDK7 / JDK8 对 HashMap 自定义写法的差异。

export const SPC_CLASS = "org.apache.shiro.subject.SimplePrincipalCollection";

// serialVersionUID：-6145136208209324225 的 64 位补码大端字节
const SPC_UID_HEX = "AAB8172D4D4AD73F";

const TC_NULL = 0x70;
const TC_OBJECT = 0x73;
const TC_CLASSDESC = 0x72;
const TC_STRING = 0x74;
const TC_ENDBLOCKDATA = 0x78;
const SC_SERIALIZABLE = 0x02;

const FIELD_LIST = [
  { name: "principals", type: "Ljava/util/Map;" },
  { name: "realms", type: "Ljava/util/Map;" },
];

function encode(className) {
  const a = [];
  const u1 = function (v) {
    a.push(v & 0xff);
  };
  const u2 = function (v) {
    a.push((v >> 8) & 0xff);
    a.push(v & 0xff);
  };
  const utf = function (s) {
    u2(s.length);
    for (let i = 0; i < s.length; i++) u1(s.charCodeAt(i));
  };
  const typeStr = function (s) {
    u1(TC_STRING);
    utf(s);
  };
  const hex = function (h) {
    for (let i = 0; i < h.length; i += 2) u1(parseInt(h.substr(i, 2), 16));
  };

  u1(0xac);
  u1(0xed);
  u2(5);
  u1(TC_OBJECT);
  u1(TC_CLASSDESC);
  utf(className);
  hex(SPC_UID_HEX);
  u1(SC_SERIALIZABLE);
  u2(FIELD_LIST.length);
  for (let i = 0; i < FIELD_LIST.length; i++) {
    u1(0x4c); // 'L'：对象字段
    utf(FIELD_LIST[i].name);
    typeStr(FIELD_LIST[i].type);
  }
  u1(TC_ENDBLOCKDATA);
  u1(TC_NULL); // 父类
  for (let i = 0; i < FIELD_LIST.length; i++) u1(TC_NULL); // 字段值全 null
  return new Uint8Array(a);
}

// 空 SimplePrincipalCollection 的序列化体（用于判定「密钥正确」）
export function emptyPrincipalsBlob() {
  return encode(SPC_CLASS);
}

// 同长度但类名坏掉的序列化体：同一把 key 加密后发给目标，必须回 deleteMe，
// 用来证明「deleteMe 与否」真的受密钥支配（对照样本）。
export function brokenBlob() {
  const b = emptyPrincipalsBlob();
  const out = new Uint8Array(b.length);
  out.set(b, 0);
  // 类名首字符 'o' → 'n'：类不存在 → 反序列化必失败
  out[8] = "n".charCodeAt(0);
  return out;
}

export function hexOf(bytes) {
  let s = "";
  for (let i = 0; i < bytes.length; i++) {
    const h = bytes[i].toString(16);
    s += (h.length < 2 ? "0" : "") + h;
  }
  return s;
}

// 结构自检：把自己拼出来的字节按规范读回来，检查长度前缀 / 字段数 / 结尾对齐。
// （沙箱里没有 JVM，无法做真正的 Java 侧回归，这里只能保证「流本身自洽」。）
export function selfCheck() {
  try {
    const b = emptyPrincipalsBlob();
    let p = 0;
    const r1 = function () {
      return b[p++];
    };
    const r2 = function () {
      const v = (b[p] << 8) | b[p + 1];
      p += 2;
      return v;
    };
    const rutf = function () {
      const n = r2();
      let s = "";
      for (let i = 0; i < n; i++) s += String.fromCharCode(b[p + i]);
      p += n;
      return s;
    };
    const fail = function (why) {
      return { ok: false, reason: why, bytes: b.length };
    };
    if (r1() !== 0xac || r1() !== 0xed) return fail("STREAM_MAGIC");
    if (r2() !== 5) return fail("STREAM_VERSION");
    if (r1() !== TC_OBJECT) return fail("TC_OBJECT");
    if (r1() !== TC_CLASSDESC) return fail("TC_CLASSDESC");
    const cls = rutf();
    if (cls !== SPC_CLASS) return fail("class name");
    let uid = "";
    for (let i = 0; i < 8; i++) {
      const h = r1().toString(16);
      uid += (h.length < 2 ? "0" : "") + h;
    }
    if (uid.toUpperCase() !== SPC_UID_HEX) return fail("serialVersionUID");
    if ((r1() & SC_SERIALIZABLE) === 0) return fail("SC_SERIALIZABLE");
    const fc = r2();
    if (fc !== FIELD_LIST.length) return fail("field count");
    for (let i = 0; i < fc; i++) {
      if (r1() !== 0x4c) return fail("field type code");
      const name = rutf();
      if (r1() !== TC_STRING) return fail("field type string");
      const type = rutf();
      if (name !== FIELD_LIST[i].name || type !== FIELD_LIST[i].type) return fail("field " + name);
    }
    if (r1() !== TC_ENDBLOCKDATA) return fail("TC_ENDBLOCKDATA");
    if (r1() !== TC_NULL) return fail("superclass desc");
    for (let i = 0; i < fc; i++) {
      if (r1() !== TC_NULL) return fail("field value #" + (i + 1));
    }
    if (p !== b.length) return fail("trailing bytes: " + (b.length - p));
    return { ok: true, bytes: b.length, hex: hexOf(b), class: cls, uid: uid.toUpperCase() };
  } catch (e) {
    return { ok: false, reason: String((e && e.message) || e) };
  }
}
