//! FIFO Intercept queue and controller shared between proxy tasks and UI callers.

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use crossbeam_channel::Sender;
use floatsuite_core::http_wire::{RequestBody, TargetEndpoint};
use floatsuite_core::ws_wire::{WsDirection, WsOpcode};
use tokio::sync::oneshot;

use crate::ProxyEvent;

/// Direction of a queued intercepted message (HTTP Request/Response or WebSocket C→S/S→C frame).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum InterceptDirection {
    #[default]
    Request,
    Response,
    WsClientToServer,
    WsServerToClient,
}

impl InterceptDirection {
    /// Returns `true` when this queue item represents a WebSocket frame.
    pub const fn is_ws(self) -> bool {
        matches!(self, Self::WsClientToServer | Self::WsServerToClient)
    }

    /// Returns the WebSocket direction when `self` is a WebSocket frame.
    pub const fn ws_direction(self) -> Option<WsDirection> {
        match self {
            Self::WsClientToServer => Some(WsDirection::ClientToServer),
            Self::WsServerToClient => Some(WsDirection::ServerToClient),
            Self::Request | Self::Response => None,
        }
    }
}

/// Captured HTTP request/response or WebSocket frame held in the Intercept queue awaiting a decision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InterceptedRequest {
    pub id: u64,
    pub direction: InterceptDirection,
    pub received_at_ms: i64,
    pub target: TargetEndpoint,
    pub head_text: String,
    pub body: RequestBody,
    pub original_wire: Vec<u8>,
    pub was_chunked: bool,
    /// Associated request summary (e.g. `"GET /api/user"`) populated when `direction == Response`.
    pub request_summary: Option<String>,
    /// Formatted original HTTP request text sent upstream, populated when `direction == Response`
    /// so the Proxy Intercept UI can show a side-by-side `Request | Response` dual-pane view.
    pub associated_request: Option<String>,
    /// HTTP status code populated when `direction == Response`.
    pub status_code: Option<u16>,
    /// `true` when a compressed response body (`gzip`/`deflate`/`br`) was transparently
    /// decompressed into `body` for readable editing (so `Content-Encoding` is stripped on edit).
    pub body_decompressed: bool,
    /// Associated WebSocket connection ID in `history.flow` (`ws_connections.id`).
    pub ws_connection_id: Option<i64>,
    /// RFC 6455 opcode when `direction.is_ws()`.
    pub ws_opcode: Option<WsOpcode>,
    /// Upgrade request path (e.g. `"/ws/chat"`) when `direction.is_ws()`.
    pub ws_path: Option<String>,
}

/// Resolution decision applied to a queued [`InterceptedRequest`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InterceptDecision {
    /// Forward the original message bytes (`original_wire`) verbatim.
    ForwardOriginal,
    /// Forward the original request verbatim AND pause its response in the Intercept queue
    /// (Burp's `Do intercept -> Response to this request`).
    ForwardOriginalAndInterceptResponse,
    /// Forward an edited request or response head and body.
    ///
    /// When `auto_content_length` is `true`, `Transfer-Encoding: chunked` is stripped and
    /// `Content-Length` is recalculated from `body` before writing.
    /// When `target_override` is `Some`, dials the overridden upstream endpoint (requests only).
    /// When `intercept_response` is `true`, pauses the corresponding response in the Intercept queue.
    ForwardModified {
        head_text: String,
        body: RequestBody,
        auto_content_length: bool,
        target_override: Option<TargetEndpoint>,
        intercept_response: bool,
    },
    /// Abort the exchange and close the client connection.
    Drop,
}

struct InterceptState {
    enabled: bool,
    next_id: u64,
    order: VecDeque<u64>,
    pending: HashMap<u64, oneshot::Sender<InterceptDecision>>,
}

struct InterceptInner {
    enabled: AtomicBool,
    state: Mutex<InterceptState>,
    events: Sender<ProxyEvent>,
    wake: Arc<dyn Fn() + Send + Sync>,
}

/// Cloneable thread-safe controller for enabling/disabling interception and resolving queued items.
#[derive(Clone)]
pub struct InterceptController {
    inner: Arc<InterceptInner>,
}

impl fmt::Debug for InterceptController {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        f.debug_struct("InterceptController")
            .field("enabled", &state.enabled)
            .field("pending_len", &state.pending.len())
            .finish()
    }
}

fn remove_from_order(order: &mut VecDeque<u64>, id: u64) {
    if order.front() == Some(&id) {
        order.pop_front();
    } else if order.back() == Some(&id) {
        order.pop_back();
    } else if let Some(pos) = order.iter().position(|&queued_id| queued_id == id) {
        order.remove(pos);
    }
}

impl InterceptController {
    pub(crate) fn new(events: Sender<ProxyEvent>, wake: Arc<dyn Fn() + Send + Sync>) -> Self {
        Self {
            inner: Arc::new(InterceptInner {
                enabled: AtomicBool::new(false),
                state: Mutex::new(InterceptState {
                    enabled: false,
                    next_id: 1,
                    order: VecDeque::new(),
                    pending: HashMap::new(),
                }),
                events,
                wake,
            }),
        }
    }

    /// Enables or disables interception.
    ///
    /// When set to `false`, all currently queued requests are immediately flushed in FIFO order
    /// with [`InterceptDecision::ForwardOriginal`] and emit [`ProxyEvent::InterceptResolved`].
    pub fn set_enabled(&self, enabled: bool) {
        let flushed = {
            let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            state.enabled = enabled;
            self.inner.enabled.store(enabled, Ordering::Release);
            if enabled {
                Vec::new()
            } else {
                self.drain_all_locked(&mut state)
            }
        };

        if !flushed.is_empty() {
            for tx in flushed {
                let _ = tx.send(InterceptDecision::ForwardOriginal);
            }
            (self.inner.wake)();
        }
    }

    /// Returns whether new eligible requests are currently queued for interception.
    pub fn is_enabled(&self) -> bool {
        self.inner.enabled.load(Ordering::Acquire)
    }

    /// Resolves queued request `id` with `decision`.
    ///
    /// Returns `true` if `id` was pending and successfully delivered to the waiting proxy task.
    pub fn decide(&self, id: u64, decision: InterceptDecision) -> bool {
        let tx = {
            let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            let Some(tx) = state.pending.remove(&id) else {
                return false;
            };
            remove_from_order(&mut state.order, id);
            // Send event while holding state lock (requires unbounded channel) to guarantee
            // InterceptQueued precedes InterceptResolved, and InterceptResolved precedes any
            // HistoryAdded emitted after `tx.send` resumes the proxy task.
            let _ = self.inner.events.send(ProxyEvent::InterceptResolved(id));
            tx
        };

        let sent = tx.send(decision).is_ok();
        (self.inner.wake)();
        sent
    }

    /// Forwards all currently queued requests in FIFO order without changing the enabled state.
    pub fn forward_all(&self) {
        let flushed = {
            let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            self.drain_all_locked(&mut state)
        };

        if !flushed.is_empty() {
            for tx in flushed {
                let _ = tx.send(InterceptDecision::ForwardOriginal);
            }
            (self.inner.wake)();
        }
    }

    /// Drops all currently queued requests in FIFO order without changing the enabled state.
    pub fn drop_all(&self) {
        let flushed = {
            let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            self.drain_all_locked(&mut state)
        };

        if !flushed.is_empty() {
            for tx in flushed {
                let _ = tx.send(InterceptDecision::Drop);
            }
            (self.inner.wake)();
        }
    }

    /// Returns queued request IDs in FIFO order.
    pub fn pending_ids(&self) -> Vec<u64> {
        let state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        state.order.iter().copied().collect()
    }

    pub(crate) fn enqueue(
        &self,
        target: TargetEndpoint,
        head_text: String,
        body: RequestBody,
        original_wire: Vec<u8>,
        was_chunked: bool,
    ) -> Option<PendingIntercept> {
        let (id, rx) = {
            let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            if !state.enabled {
                return None;
            }
            let id = state.next_id;
            state.next_id = state.next_id.saturating_add(1);
            let (tx, rx) = oneshot::channel();
            state.order.push_back(id);
            state.pending.insert(id, tx);

            let received_at_ms = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_millis() as i64)
                .unwrap_or(0);
            let req = InterceptedRequest {
                id,
                direction: InterceptDirection::Request,
                received_at_ms,
                target,
                head_text,
                body,
                original_wire,
                was_chunked,
                request_summary: None,
                associated_request: None,
                status_code: None,
                body_decompressed: false,
                ws_connection_id: None,
                ws_opcode: None,
                ws_path: None,
            };
            // Send event while holding state lock (requires unbounded channel) to guarantee
            // InterceptQueued precedes InterceptResolved.
            let _ = self.inner.events.send(ProxyEvent::InterceptQueued(req));
            (id, rx)
        };

        (self.inner.wake)();
        Some(PendingIntercept {
            id,
            rx: Some(rx),
            controller: self.clone(),
            resolved: false,
        })
    }

    /// Enqueues a captured HTTP response for interactive inspection/editing.
    ///
    /// When `force_intercept` is `true` (user explicitly selected `Do intercept -> Response to
    /// this request`), the response is queued even if global `Intercept` was toggled off in the
    /// meantime.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn enqueue_response(
        &self,
        target: TargetEndpoint,
        request_summary: String,
        associated_request: Option<String>,
        status_code: u16,
        head_text: String,
        body: RequestBody,
        original_wire: Vec<u8>,
        was_chunked: bool,
        body_decompressed: bool,
        force_intercept: bool,
    ) -> Option<PendingIntercept> {
        let (id, rx) = {
            let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            if !force_intercept && !state.enabled {
                return None;
            }
            let id = state.next_id;
            state.next_id = state.next_id.saturating_add(1);
            let (tx, rx) = oneshot::channel();
            state.order.push_back(id);
            state.pending.insert(id, tx);

            let received_at_ms = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_millis() as i64)
                .unwrap_or(0);
            let item = InterceptedRequest {
                id,
                direction: InterceptDirection::Response,
                received_at_ms,
                target,
                head_text,
                body,
                original_wire,
                was_chunked,
                request_summary: Some(request_summary),
                associated_request,
                status_code: Some(status_code),
                body_decompressed,
                ws_connection_id: None,
                ws_opcode: None,
                ws_path: None,
            };
            let _ = self.inner.events.send(ProxyEvent::InterceptQueued(item));
            (id, rx)
        };

        (self.inner.wake)();
        Some(PendingIntercept {
            id,
            rx: Some(rx),
            controller: self.clone(),
            resolved: false,
        })
    }

    /// Enqueues a single bidirectional WebSocket frame for interactive inspection/editing.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn enqueue_ws_frame(
        &self,
        connection_id: i64,
        target: TargetEndpoint,
        ws_path: String,
        ws_dir: WsDirection,
        opcode: WsOpcode,
        body: RequestBody,
        original_payload: Vec<u8>,
    ) -> Option<PendingIntercept> {
        let (id, rx) = {
            let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            if !state.enabled {
                return None;
            }
            let id = state.next_id;
            state.next_id = state.next_id.saturating_add(1);
            let (tx, rx) = oneshot::channel();
            state.order.push_back(id);
            state.pending.insert(id, tx);

            let received_at_ms = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_millis() as i64)
                .unwrap_or(0);
            let direction = match ws_dir {
                WsDirection::ClientToServer => InterceptDirection::WsClientToServer,
                WsDirection::ServerToClient => InterceptDirection::WsServerToClient,
            };
            let ws_scheme = if target.scheme.eq_ignore_ascii_case("https")
                || target.scheme.eq_ignore_ascii_case("wss")
            {
                "wss"
            } else {
                "ws"
            };
            let head_text = format!(
                "WS {} {} · {ws_scheme}://{}:{}{ws_path} · Conn #{connection_id}",
                ws_dir.short_label(),
                opcode.label(),
                target.host,
                target.port
            );
            let item = InterceptedRequest {
                id,
                direction,
                received_at_ms,
                target,
                head_text,
                body,
                original_wire: original_payload,
                was_chunked: false,
                request_summary: Some(format!("WS {} {}", opcode.label(), ws_path)),
                associated_request: None,
                status_code: None,
                body_decompressed: false,
                ws_connection_id: Some(connection_id),
                ws_opcode: Some(opcode),
                ws_path: Some(ws_path),
            };
            let _ = self.inner.events.send(ProxyEvent::InterceptQueued(item));
            (id, rx)
        };

        (self.inner.wake)();
        Some(PendingIntercept {
            id,
            rx: Some(rx),
            controller: self.clone(),
            resolved: false,
        })
    }

    fn drain_all_locked(
        &self,
        state: &mut InterceptState,
    ) -> Vec<oneshot::Sender<InterceptDecision>> {
        let mut senders = Vec::with_capacity(state.order.len());
        while let Some(id) = state.order.pop_front() {
            if let Some(tx) = state.pending.remove(&id) {
                let _ = self.inner.events.send(ProxyEvent::InterceptResolved(id));
                senders.push(tx);
            }
        }
        if !state.pending.is_empty() {
            for (id, tx) in state.pending.drain() {
                let _ = self.inner.events.send(ProxyEvent::InterceptResolved(id));
                senders.push(tx);
            }
        }
        senders
    }

    fn remove_cancelled(&self, id: u64) {
        let removed = {
            let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.pending.remove(&id).is_some() {
                remove_from_order(&mut state.order, id);
                let _ = self.inner.events.send(ProxyEvent::InterceptResolved(id));
                true
            } else {
                false
            }
        };

        if removed {
            (self.inner.wake)();
        }
    }
}

pub(crate) struct PendingIntercept {
    id: u64,
    rx: Option<oneshot::Receiver<InterceptDecision>>,
    controller: InterceptController,
    resolved: bool,
}

impl PendingIntercept {
    pub(crate) async fn wait(mut self) -> InterceptDecision {
        let rx = self.rx.take().expect("PendingIntercept waited once");
        let decision = rx.await.unwrap_or(InterceptDecision::ForwardOriginal);
        self.resolved = true;
        decision
    }
}

impl Drop for PendingIntercept {
    fn drop(&mut self) {
        if !self.resolved {
            self.controller.remove_cancelled(self.id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossbeam_channel::unbounded;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn test_target() -> TargetEndpoint {
        TargetEndpoint {
            scheme: "http".to_string(),
            host: "127.0.0.1".to_string(),
            port: 8080,
        }
    }

    #[tokio::test]
    async fn fifo_order_forward_all_unknown_id_and_drop_cancellation() {
        let (tx, rx) = unbounded();
        let wakes = Arc::new(AtomicUsize::new(0));
        let wakes_cb = Arc::clone(&wakes);
        let ctrl = InterceptController::new(
            tx,
            Arc::new(move || {
                wakes_cb.fetch_add(1, Ordering::Relaxed);
            }),
        );

        assert!(!ctrl.is_enabled());
        assert!(
            ctrl.enqueue(
                test_target(),
                "GET /skip HTTP/1.1".into(),
                RequestBody::Utf8(String::new()),
                Vec::new(),
                false,
            )
            .is_none()
        );
        assert!(!ctrl.decide(999, InterceptDecision::Drop));

        ctrl.set_enabled(true);
        let p1 = ctrl
            .enqueue(
                test_target(),
                "GET /1 HTTP/1.1".into(),
                RequestBody::Utf8(String::new()),
                Vec::new(),
                false,
            )
            .expect("enqueue 1");
        let p2 = ctrl
            .enqueue(
                test_target(),
                "GET /2 HTTP/1.1".into(),
                RequestBody::Utf8(String::new()),
                Vec::new(),
                false,
            )
            .expect("enqueue 2");
        assert_eq!(ctrl.pending_ids(), vec![p1.id, p2.id]);

        // forward_all flushes in FIFO order without disabling intercept.
        ctrl.forward_all();
        assert!(ctrl.is_enabled());
        assert!(ctrl.pending_ids().is_empty());
        assert_eq!(p1.wait().await, InterceptDecision::ForwardOriginal);
        assert_eq!(p2.wait().await, InterceptDecision::ForwardOriginal);

        // Dropping an unawaited PendingIntercept removes it and emits InterceptResolved.
        let p3 = ctrl
            .enqueue(
                test_target(),
                "GET /3 HTTP/1.1".into(),
                RequestBody::Utf8(String::new()),
                Vec::new(),
                false,
            )
            .expect("enqueue 3");
        let p3_id = p3.id;
        drop(p3);
        assert!(ctrl.pending_ids().is_empty());

        let events: Vec<ProxyEvent> = rx.try_iter().collect();
        assert!(events.contains(&ProxyEvent::InterceptResolved(p3_id)));
        assert!(wakes.load(Ordering::Relaxed) >= 4);
    }

    #[tokio::test]
    async fn out_of_order_decide_and_event_ordering_stay_consistent() {
        let (tx, rx) = unbounded();
        let ctrl = InterceptController::new(tx, Arc::new(|| {}));
        ctrl.set_enabled(true);

        let p1 = ctrl
            .enqueue(
                test_target(),
                "GET /1 HTTP/1.1".into(),
                RequestBody::Utf8(String::new()),
                Vec::new(),
                false,
            )
            .expect("p1");
        let p2 = ctrl
            .enqueue(
                test_target(),
                "GET /2 HTTP/1.1".into(),
                RequestBody::Utf8(String::new()),
                Vec::new(),
                false,
            )
            .expect("p2");
        let p3 = ctrl
            .enqueue(
                test_target(),
                "GET /3 HTTP/1.1".into(),
                RequestBody::Utf8(String::new()),
                Vec::new(),
                false,
            )
            .expect("p3");
        let (id1, id2, id3) = (p1.id, p2.id, p3.id);

        // Remove middle, then back, then front.
        assert!(ctrl.decide(id2, InterceptDecision::Drop));
        assert_eq!(ctrl.pending_ids(), vec![id1, id3]);
        assert!(ctrl.decide(id3, InterceptDecision::ForwardOriginal));
        assert_eq!(ctrl.pending_ids(), vec![id1]);
        assert!(ctrl.decide(id1, InterceptDecision::ForwardOriginal));
        assert!(ctrl.pending_ids().is_empty());

        assert_eq!(p2.wait().await, InterceptDecision::Drop);
        assert_eq!(p3.wait().await, InterceptDecision::ForwardOriginal);
        assert_eq!(p1.wait().await, InterceptDecision::ForwardOriginal);

        let events: Vec<ProxyEvent> = rx.try_iter().collect();
        for id in [id1, id2, id3] {
            let q_pos = events
                .iter()
                .position(|e| matches!(e, ProxyEvent::InterceptQueued(r) if r.id == id))
                .expect("queued event");
            let r_pos = events
                .iter()
                .position(|e| *e == ProxyEvent::InterceptResolved(id))
                .expect("resolved event");
            assert!(q_pos < r_pos, "queued must precede resolved for id {id}");
        }
    }
}
