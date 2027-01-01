# Changelog

<!-- semifold:release version=0.2.0 -->
## v0.2.0

### Bug Fixes

- R6 代理层 SSE/WebSocket 协议健壮性加固与高吞吐流式转发优化，完善 MITM 端到端集成测试。

### New Features

- 代理引擎原生支持 SSE 流式透传实时事件采集与 Burp 风格 WebSocket MITM 双向帧级拦截（放行 / 修改 / 丢弃 / 注入）与连接生命周期追踪。

### Dependencies

- Update floatsuite-core to 0.2.0.
<!-- semifold:release:end -->

<!-- semifold:release version=0.1.0 -->
## v0.1.0

### Performance Improvements

- 新增上游 HTTP/HTTPS Keep-Alive 连接池、零拷贝 Browser Tunnel 转发与流式请求/响应头 Match & Replace，降低代理转发延迟与内存分配。

### Dependencies

- Update floatsuite-core to 0.1.0.
<!-- semifold:release:end -->

<!-- semifold:release version=0.1.0-beta.2 -->
## v0.1.0-beta.2

### Dependencies

- Update floatsuite-core to 0.1.0-beta.2.
<!-- semifold:release:end -->

<!-- semifold:release version=0.1.0-beta.1 -->
## v0.1.0-beta.1

### Dependencies

- Update floatsuite-core to 0.1.0-beta.1.
<!-- semifold:release:end -->

<!-- semifold:release version=0.1.0-beta.0 -->
## v0.1.0-beta.0

### Dependencies

- Update floatsuite-core to 0.1.0-beta.0.
<!-- semifold:release:end -->
