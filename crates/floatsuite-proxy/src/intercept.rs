//! FIFO Intercept queue and controller shared between proxy tasks and UI callers.

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::sync::{Arc, Mutex};

use crossbeam_channel::Sender;
use floatsuite_core::http_wire::{RequestBody, TargetEndpoint};
use tokio::sync::oneshot;

use crate::ProxyEvent;

/// Captured HTTP request held in the Intercept queue awaiting a user decision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InterceptedRequest {
    pub id: u64,
    pub target: TargetEndpoint,
    pub head_text: String,
    pub body: RequestBody,
    pub original_wire: Vec<u8>,
    pub was_chunked: bool,
}

/// Resolution decision applied to a queued [`InterceptedRequest`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InterceptDecision {
    /// Forward the original request bytes (`original_wire`) verbatim.
    ForwardOriginal,
    /// Forward an edited request head and body.
    ///
    /// When `auto_content_length` is `true`, `Transfer-Encoding: chunked` is stripped and
    /// `Content-Length` is recalculated from `body` before writing to upstream.
    /// When `false`, `head_text` and `body` are written directly (raw wire mode).
    ForwardModified {
        head_text: String,
        body: RequestBody,
        auto_content_length: bool,
    },
    /// Abort the exchange and close the client connection without contacting upstream.
    Drop,
}

struct InterceptState {
    enabled: bool,
    next_id: u64,
    order: VecDeque<u64>,
    pending: HashMap<u64, oneshot::Sender<InterceptDecision>>,
}

/// Cloneable thread-safe controller for enabling/disabling interception and resolving queued items.
#[derive(Clone)]
pub struct InterceptController {
    state: Arc<Mutex<InterceptState>>,
    events: Sender<ProxyEvent>,
    wake: Arc<dyn Fn() + Send + Sync>,
}

impl fmt::Debug for InterceptController {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        f.debug_struct("InterceptController")
            .field("enabled", &state.enabled)
            .field("pending_len", &state.pending.len())
            .finish()
    }
}

impl InterceptController {
    pub(crate) fn new(events: Sender<ProxyEvent>, wake: Arc<dyn Fn() + Send + Sync>) -> Self {
        Self {
            state: Arc::new(Mutex::new(InterceptState {
                enabled: false,
                next_id: 1,
                order: VecDeque::new(),
                pending: HashMap::new(),
            })),
            events,
            wake,
        }
    }

    /// Enables or disables interception.
    ///
    /// When set to `false`, all currently queued requests are immediately flushed in FIFO order
    /// with [`InterceptDecision::ForwardOriginal`] and emit [`ProxyEvent::InterceptResolved`].
    pub fn set_enabled(&self, enabled: bool) {
        let flushed_any = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.enabled = enabled;
            if enabled {
                false
            } else {
                self.flush_locked(&mut state)
            }
        };

        if flushed_any {
            (self.wake)();
        }
    }

    /// Returns whether new eligible requests are currently queued for interception.
    pub fn is_enabled(&self) -> bool {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.enabled
    }

    /// Resolves queued request `id` with `decision`.
    ///
    /// Returns `true` if `id` was pending and successfully delivered to the waiting proxy task.
    pub fn decide(&self, id: u64, decision: InterceptDecision) -> bool {
        let sent = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let Some(tx) = state.pending.remove(&id) else {
                return false;
            };
            state.order.retain(|&queued_id| queued_id != id);
            let sent = tx.send(decision).is_ok();
            // Send event while holding state lock to guarantee InterceptQueued precedes InterceptResolved.
            let _ = self.events.send(ProxyEvent::InterceptResolved(id));
            sent
        };

        (self.wake)();
        sent
    }

    /// Forwards all currently queued requests in FIFO order without changing the enabled state.
    pub fn forward_all(&self) {
        let flushed_any = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            self.flush_locked(&mut state)
        };

        if flushed_any {
            (self.wake)();
        }
    }

    /// Returns queued request IDs in FIFO order.
    pub fn pending_ids(&self) -> Vec<u64> {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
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
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if !state.enabled {
                return None;
            }
            let id = state.next_id;
            state.next_id = state.next_id.saturating_add(1);
            let (tx, rx) = oneshot::channel();
            state.order.push_back(id);
            state.pending.insert(id, tx);

            let req = InterceptedRequest {
                id,
                target,
                head_text,
                body,
                original_wire,
                was_chunked,
            };
            // Send event while holding state lock to guarantee InterceptQueued precedes InterceptResolved.
            let _ = self.events.send(ProxyEvent::InterceptQueued(req));
            (id, rx)
        };

        (self.wake)();
        Some(PendingIntercept {
            id,
            rx: Some(rx),
            controller: self.clone(),
            resolved: false,
        })
    }

    fn flush_locked(&self, state: &mut InterceptState) -> bool {
        let mut flushed_any = false;
        while let Some(id) = state.order.pop_front() {
            if let Some(tx) = state.pending.remove(&id) {
                let _ = tx.send(InterceptDecision::ForwardOriginal);
                let _ = self.events.send(ProxyEvent::InterceptResolved(id));
                flushed_any = true;
            }
        }
        flushed_any
    }

    fn remove_cancelled(&self, id: u64) {
        let removed = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.pending.remove(&id).is_some() {
                state.order.retain(|&queued_id| queued_id != id);
                let _ = self.events.send(ProxyEvent::InterceptResolved(id));
                true
            } else {
                false
            }
        };

        if removed {
            (self.wake)();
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
}
