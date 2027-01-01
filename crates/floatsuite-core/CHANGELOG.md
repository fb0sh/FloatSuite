# Changelog

<!-- semifold:release version=0.2.0 -->
## v0.2.0

### New Features

- 新增原生 SSE 增量解析与 LLM Delta 聚合引擎（`sse`）、RFC 6455 WebSocket 编解码（`ws_wire`）、`.ws` 文件优先模型（`ws_file`）及带 FTS5 全文检索的 WebSocket 历史 SQLite 存储。

### Performance Improvements

- R6 核心引擎性能优化与协议加固：SWAR `u64` WebSocket 掩码、非掩码零拷贝直写、O(N) SSE 解析器与批量事务 WebSocket SQLite 写入器，同步修复分片与边界解析问题。
<!-- semifold:release:end -->

<!-- semifold:release version=0.1.0 -->
## v0.1.0

### Performance Improvements

- R5 核心引擎性能优化：拆分 `HistoryStore` 元数据与 FTS 全文检索索引，优化 `PluginStorage` SQLite 缓存（可达 596k rec/s）、Fuzzer、ChatStore、Site 站点树、SQLite 查看器与工作区扫描性能。
<!-- semifold:release:end -->

<!-- semifold:release version=0.1.0-beta.2 -->
## v0.1.0-beta.2
<!-- semifold:release:end -->

<!-- semifold:release version=0.1.0-beta.1 -->
## v0.1.0-beta.1
<!-- semifold:release:end -->

<!-- semifold:release version=0.1.0-beta.0 -->
## v0.1.0-beta.0
<!-- semifold:release:end -->
