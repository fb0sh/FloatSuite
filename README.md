# FloatSuite Plugin Registry

Official decentralized **1-repo = 1-plugin** registry branch (`registry`) for [FloatSuite](https://github.com/fb0sh/FloatSuite).

FloatSuite Desktop fetches [`index.json`](./index.json) directly from this branch and double-verifies every plugin locally inside its embedded QuickJS-NG sandbox before installing into `~/.floatsuite/plugins/`.

---

## How It Works / 工作机制

- **One GitHub Repository = One Plugin**：插件作者在自己独立的 GitHub 仓库维护插件代码（根目录包含 `package.json` 与 `index.js` 等，可选通过 `subdir` 指定子目录）。
- **Immutable Commit Pinning**：本分支仅保存每个插件的声明文件 `plugins/<id>.json`（锁定 **40 位 Git commit SHA**）与自动汇总的 `index.json`，不存放第三方源码。
- **Mandatory 5-Layer Verification（强制五重有效性校验）**：
  1. **元数据与 ID 规范**：文件名必须等于 `<id>.json`，`repo` 为合法 `owner/repo`，`commit` 为 40 位小写十六进制 SHA；
  2. **归档安全边界**：下载 `codeload.github.com/<owner>/<repo>/tar.gz/<commit>`，拒绝符号链接、硬链接、路径穿越、原生二进制/脚本可执行文件（`.exe/.dll/.so/.dylib/.sh` 等），限制文件数 ≤ 256、单文件 ≤ 4 MiB、总解压大小 ≤ 10 MiB；
  3. **清单一致性**：`package.json` 与插件 `manifest` 解析出的 `id`、`version` 必须与 `plugins/<id>.json` 严格一致；
  4. **QuickJS-NG 真机沙箱实测**：通过主仓的 `floatsuite-plugin-verify` 真实编译 ESM 及子模块、执行 `render(ctx)`（含空态与重挂载校验）校验声明式 UI schema，零编译错误、零渲染错误、零 `error` 日志；
  5. **内容完整性哈希与能力提取**：按规范路径排序计算确定性 `sha256` 并自动标注权限能力徽章（`ui` / `proxy` / `actions` / `http` / `ai` / `browser` / `sqlite` / `workspace`），写入 `index.json`；桌面端安装前会再次校验 `sha256` 并重跑本地 QuickJS-NG 沙箱验证。

## Submitting or Updating a Plugin / 提交或更新插件

1. 在你自己的 GitHub 仓库根目录准备好 `package.json` 和入口 JS（如 `index.js`）。
2. 本地使用 FloatSuite 主仓自带校验器先自检：
   ```bash
   cargo run -p floatsuite-plugin --bin floatsuite-plugin-verify -- verify-dir /path/to/your-plugin-repo
   ```
3. Fork `fb0sh/FloatSuite`，切到 `registry` 分支，新增或更新 `plugins/<id>.json`（格式详见 [SCHEMA.md](./SCHEMA.md)）。
4. 向 `fb0sh/FloatSuite` 的 `registry` 分支提交 Pull Request；CI 将自动拉取你锁定的 `commit` 并运行 `floatsuite-plugin-verify`。
5. PR 合并后，工作流会自动重建 `index.json`，所有 FloatSuite 用户的「插件商店」即可立即搜索、校验并一键安装或更新。
