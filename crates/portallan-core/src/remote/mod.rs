use crate::error::CoreError;
use crate::storage::db::{now_unix, AgentAuditRecord, StateDb};
use portallan_proto::message::{
    PointerButtonAction, RemoteCommand, RemoteControlCaps, RemoteErrorCode, RemotePointerMsg,
    RemoteScope, MAX_REMOTE_POINTER_DELTA,
};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use tokio::sync::Notify;

/// Platform input executor for authorized remote-control commands.
pub trait RemoteInputExecutor: Send + Sync {
    fn capabilities(&self) -> RemoteControlCaps;
    fn execute_cmd(&self, cmd: RemoteCommand) -> Result<(), RemoteErrorCode>;
    fn apply_pointer(&self, event: RemotePointerMsg) -> Result<(), RemoteErrorCode>;
    fn release_all_held(&self);
}

/// Default executor that advertises no capabilities and never performs input.
#[derive(Debug, Default)]
pub struct NoopRemoteExecutor;

impl RemoteInputExecutor for NoopRemoteExecutor {
    fn capabilities(&self) -> RemoteControlCaps {
        RemoteControlCaps::default()
    }

    fn execute_cmd(&self, _cmd: RemoteCommand) -> Result<(), RemoteErrorCode> {
        Err(RemoteErrorCode::NotSupported)
    }

    fn apply_pointer(&self, _event: RemotePointerMsg) -> Result<(), RemoteErrorCode> {
        Err(RemoteErrorCode::NotSupported)
    }

    fn release_all_held(&self) {}
}

/// Shared runtime state injected into every session: executor swap, capability advertisement and
/// the local emergency-stop switch. Policy itself always comes from `StateDb`.
pub struct RemoteControlContext {
    executor: RwLock<Arc<dyn RemoteInputExecutor>>,
    enabled: AtomicBool,
    exec_gate: tokio::sync::Mutex<()>,
}

impl Default for RemoteControlContext {
    fn default() -> Self {
        Self::new()
    }
}

impl RemoteControlContext {
    pub fn new() -> Self {
        Self {
            executor: RwLock::new(Arc::new(NoopRemoteExecutor)),
            enabled: AtomicBool::new(true),
            exec_gate: tokio::sync::Mutex::new(()),
        }
    }

    /// Serializes authorization checks + executor calls against revocation/emergency stop so no
    /// command can execute after a revocation (or emergency stop) API call returns.
    pub async fn exec_guard(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.exec_gate.lock().await
    }

    pub fn capabilities(&self) -> RemoteControlCaps {
        self.executor
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .capabilities()
    }

    pub fn executor(&self) -> Arc<dyn RemoteInputExecutor> {
        self.executor
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn set_executor(&self, executor: Arc<dyn RemoteInputExecutor>) {
        let old = {
            let mut guard = self.executor.write().unwrap_or_else(|e| e.into_inner());
            std::mem::replace(&mut *guard, executor)
        };
        old.release_all_held();
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::SeqCst)
    }

    pub fn set_enabled(&self, enabled: bool) {
        self.enabled.store(enabled, Ordering::SeqCst);
        if !enabled {
            self.release_all_held();
        }
    }

    pub fn emergency_stop(&self) {
        self.enabled.store(false, Ordering::SeqCst);
        self.release_all_held();
    }

    pub fn release_all_held(&self) {
        self.executor().release_all_held();
    }
}

pub fn scope_supported_by_caps(caps: RemoteControlCaps, scope: RemoteScope) -> bool {
    match scope {
        RemoteScope::Media => caps.media,
        RemoteScope::Presentation => caps.presentation,
        RemoteScope::Power => caps.power,
        RemoteScope::Pointer => caps.pointer,
    }
}

pub fn caps_support_scope(caps: Option<RemoteControlCaps>, scope: RemoteScope) -> bool {
    caps.is_some_and(|c| scope_supported_by_caps(c, scope))
}

/// Live policy check used on every inbound command/pointer event. Fails closed on DB errors,
/// missing/revoked devices, disabled runtime switch, or missing scope.
pub fn check_remote_authorization(
    db: &StateDb,
    peer_device_id: &str,
    enabled: bool,
    scope: RemoteScope,
) -> Result<(), RemoteErrorCode> {
    if !enabled {
        return Err(RemoteErrorCode::Unauthorized);
    }
    match db.get_paired_device(peer_device_id) {
        Ok(Some(rec))
            if !rec.revoked
                && rec.remote_control_allowed
                && rec.remote_control_scopes.contains(&scope) =>
        {
            Ok(())
        }
        Ok(_) => Err(RemoteErrorCode::Unauthorized),
        Err(e) => {
            tracing::warn!(peer = %peer_device_id, "remote policy lookup failed: {e}");
            Err(RemoteErrorCode::Unauthorized)
        }
    }
}

/// Writes one security-relevant remote-control audit row. High-frequency pointer moves must
/// never call this.
pub fn audit_remote_event(
    db: &StateDb,
    peer_device_id: &str,
    tool_name: &str,
    path_or_item: Option<&str>,
    decision: &str,
    outcome: &str,
) {
    let rec = AgentAuditRecord {
        id: uuid::Uuid::new_v4().to_string(),
        ts_unix: now_unix(),
        client_label: "remote_control".to_string(),
        tool_name: tool_name.to_string(),
        target_device: Some(peer_device_id.to_string()),
        path_or_item: path_or_item.map(|s| s.to_string()),
        decision: decision.to_string(),
        outcome: outcome.to_string(),
    };
    if let Err(e) = db.record_audit(&rec) {
        tracing::warn!(peer = %peer_device_id, tool = tool_name, "remote audit write failed: {e}");
    }
}

/// Outbound pointer frame pacing interval (between coalesced frames; 8–16 ms target).
pub const REMOTE_POINTER_FRAME_INTERVAL: std::time::Duration =
    std::time::Duration::from_millis(9);
/// Bounded separate queue for button actions so clicks are never merged or dropped silently.
pub const MAX_REMOTE_POINTER_BUTTON_QUEUE: usize = 16;
const MAX_REMOTE_POINTER_SEGMENTS: usize = MAX_REMOTE_POINTER_BUTTON_QUEUE * 2 + 2;

enum OutItem {
    Move {
        dx: i32,
        dy: i32,
        scroll_x: i32,
        scroll_y: i32,
    },
    Button {
        dx: i16,
        dy: i16,
        scroll_x: i16,
        scroll_y: i16,
        button: PointerButtonAction,
    },
}

struct PointerQueueState {
    items: VecDeque<OutItem>,
    button_count: usize,
    next_seq: u32,
}

/// Ordered coalescing pointer outbox isolated from the session control lane. Consecutive pure
/// movement is merged into one segment; button actions are ordered barriers and use a bounded
/// FIFO that returns an error instead of silently dropping input. `ReleaseAll` is a safety valve
/// that clears pending state and jumps to the head.
pub struct PointerOutbox {
    state: Mutex<PointerQueueState>,
    notify: Notify,
    closed: AtomicBool,
}

impl Default for PointerOutbox {
    fn default() -> Self {
        Self::new()
    }
}

impl PointerOutbox {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(PointerQueueState {
                items: VecDeque::new(),
                button_count: 0,
                next_seq: 1,
            }),
            notify: Notify::new(),
            closed: AtomicBool::new(false),
        }
    }

    pub fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        self.notify.notify_waiters();
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    pub fn notified(&self) -> tokio::sync::futures::Notified<'_> {
        self.notify.notified()
    }

    pub fn enqueue_event(&self, event: RemotePointerMsg) -> Result<(), CoreError> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(CoreError::SessionClosed);
        }
        let has_motion =
            event.dx != 0 || event.dy != 0 || event.scroll_x != 0 || event.scroll_y != 0;
        if let Some(button) = event.button {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if button == PointerButtonAction::ReleaseAll {
                st.items.clear();
                st.button_count = 0;
                st.items.push_back(OutItem::Button {
                    dx: 0,
                    dy: 0,
                    scroll_x: 0,
                    scroll_y: 0,
                    button,
                });
            } else {
                if st.button_count >= MAX_REMOTE_POINTER_BUTTON_QUEUE {
                    return Err(CoreError::InvalidArgument(
                        "remote pointer button queue full".into(),
                    ));
                }
                if st.items.len() >= MAX_REMOTE_POINTER_SEGMENTS {
                    return Err(CoreError::InvalidArgument(
                        "remote pointer queue full".into(),
                    ));
                }
                st.items.push_back(OutItem::Button {
                    dx: event.dx,
                    dy: event.dy,
                    scroll_x: event.scroll_x,
                    scroll_y: event.scroll_y,
                    button,
                });
                st.button_count += 1;
            }
        } else if has_motion {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            match st.items.back_mut() {
                Some(OutItem::Move {
                    dx,
                    dy,
                    scroll_x,
                    scroll_y,
                }) => {
                    *dx = dx.saturating_add(event.dx as i32);
                    *dy = dy.saturating_add(event.dy as i32);
                    *scroll_x = scroll_x.saturating_add(event.scroll_x as i32);
                    *scroll_y = scroll_y.saturating_add(event.scroll_y as i32);
                }
                _ => {
                    if st.items.len() >= MAX_REMOTE_POINTER_SEGMENTS {
                        return Err(CoreError::InvalidArgument(
                            "remote pointer queue full".into(),
                        ));
                    }
                    st.items.push_back(OutItem::Move {
                        dx: event.dx as i32,
                        dy: event.dy as i32,
                        scroll_x: event.scroll_x as i32,
                        scroll_y: event.scroll_y as i32,
                    });
                }
            }
        } else {
            return Ok(());
        }
        self.notify.notify_one();
        Ok(())
    }

    /// Returns the next frame in order, splitting oversized movement into <= 512 residuals.
    pub fn take_next(&self) -> Option<RemotePointerMsg> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let item = st.items.pop_front()?;
        let seq = st.next_seq;
        st.next_seq = st.next_seq.wrapping_add(1).max(1);
        match item {
            OutItem::Move {
                dx,
                dy,
                scroll_x,
                scroll_y,
            } => {
                let bound = MAX_REMOTE_POINTER_DELTA as i32;
                let cdx = dx.clamp(-bound, bound);
                let cdy = dy.clamp(-bound, bound);
                let csx = scroll_x.clamp(-bound, bound);
                let csy = scroll_y.clamp(-bound, bound);
                let rem = (
                    dx - cdx,
                    dy - cdy,
                    scroll_x - csx,
                    scroll_y - csy,
                );
                if rem.0 != 0 || rem.1 != 0 || rem.2 != 0 || rem.3 != 0 {
                    st.items.push_front(OutItem::Move {
                        dx: rem.0,
                        dy: rem.1,
                        scroll_x: rem.2,
                        scroll_y: rem.3,
                    });
                }
                Some(RemotePointerMsg {
                    seq,
                    dx: cdx as i16,
                    dy: cdy as i16,
                    scroll_x: csx as i16,
                    scroll_y: csy as i16,
                    button: None,
                })
            }
            OutItem::Button {
                dx,
                dy,
                scroll_x,
                scroll_y,
                button,
            } => {
                st.button_count = st.button_count.saturating_sub(1);
                let bound = MAX_REMOTE_POINTER_DELTA;
                Some(RemotePointerMsg {
                    seq,
                    dx: dx.clamp(-bound, bound),
                    dy: dy.clamp(-bound, bound),
                    scroll_x: scroll_x.clamp(-bound, bound),
                    scroll_y: scroll_y.clamp(-bound, bound),
                    button: Some(button),
                })
            }
        }
    }

    pub fn has_pending(&self) -> bool {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        !st.items.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn move_evt(dx: i16, dy: i16) -> RemotePointerMsg {
        RemotePointerMsg {
            seq: 0,
            dx,
            dy,
            scroll_x: 0,
            scroll_y: 0,
            button: None,
        }
    }

    #[test]
    fn outbox_coalesces_moves_and_preserves_buttons() {
        let outbox = PointerOutbox::new();
        for _ in 0..50 {
            outbox.enqueue_event(move_evt(3, -2)).unwrap();
        }
        let merged = outbox.take_next().unwrap();
        assert_eq!((merged.dx, merged.dy, merged.button), (150, -100, None));
        assert!(outbox.take_next().is_none());

        let mut down = move_evt(0, 0);
        down.button = Some(PointerButtonAction::LeftDown);
        let mut up = move_evt(0, 0);
        up.button = Some(PointerButtonAction::LeftUp);
        outbox.enqueue_event(down).unwrap();
        outbox.enqueue_event(up).unwrap();
        let a = outbox.take_next().unwrap();
        let b = outbox.take_next().unwrap();
        assert_eq!(a.button, Some(PointerButtonAction::LeftDown));
        assert_eq!(b.button, Some(PointerButtonAction::LeftUp));
        assert_eq!(a.seq + 1, b.seq);
    }

    #[test]
    fn outbox_button_queue_is_bounded_and_release_all_clears_pending() {
        let outbox = PointerOutbox::new();
        let mut down = move_evt(9, 9);
        down.button = Some(PointerButtonAction::LeftDown);
        for _ in 0..MAX_REMOTE_POINTER_BUTTON_QUEUE {
            outbox.enqueue_event(down.clone()).unwrap();
        }
        assert!(outbox.enqueue_event(down).is_err());

        let mut release = move_evt(0, 0);
        release.button = Some(PointerButtonAction::ReleaseAll);
        outbox.enqueue_event(release).unwrap();
        let first = outbox.take_next().unwrap();
        assert_eq!(first.button, Some(PointerButtonAction::ReleaseAll));
        assert!(outbox.take_next().is_none());
        // ReleaseAll cleared queued buttons and did not leak the button-capacity counter.
        let mut click = move_evt(0, 0);
        click.button = Some(PointerButtonAction::LeftClick);
        outbox.enqueue_event(click).unwrap();
        assert!(outbox.take_next().is_some());
    }

    #[test]
    fn outbox_preserves_frame_order_and_never_duplicates_button_motion() {
        let outbox = PointerOutbox::new();
        outbox.enqueue_event(move_evt(100, 0)).unwrap();
        let mut click = move_evt(0, 0);
        click.button = Some(PointerButtonAction::LeftClick);
        outbox.enqueue_event(click).unwrap();
        let first = outbox.take_next().unwrap();
        assert_eq!((first.dx, first.button), (100, None));
        let second = outbox.take_next().unwrap();
        assert_eq!(second.button, Some(PointerButtonAction::LeftClick));

        // Drag order: Down -> Move -> Up must stay strictly ordered.
        let mut down = move_evt(0, 0);
        down.button = Some(PointerButtonAction::LeftDown);
        let mut up = move_evt(0, 0);
        up.button = Some(PointerButtonAction::LeftUp);
        outbox.enqueue_event(down).unwrap();
        outbox.enqueue_event(move_evt(20, 5)).unwrap();
        outbox.enqueue_event(up).unwrap();
        let a = outbox.take_next().unwrap();
        let b = outbox.take_next().unwrap();
        let c = outbox.take_next().unwrap();
        assert_eq!(a.button, Some(PointerButtonAction::LeftDown));
        assert_eq!((b.dx, b.dy, b.button), (20, 5, None));
        assert_eq!(c.button, Some(PointerButtonAction::LeftUp));

        // A button frame carrying its own delta keeps it exactly once.
        let mut click_with_motion = move_evt(7, -3);
        click_with_motion.button = Some(PointerButtonAction::LeftClick);
        outbox.enqueue_event(click_with_motion).unwrap();
        let one = outbox.take_next().unwrap();
        assert_eq!((one.dx, one.dy, one.button), (7, -3, Some(PointerButtonAction::LeftClick)));
        assert!(outbox.take_next().is_none());
    }

    #[test]
    fn outbox_splits_oversized_motion_into_clamped_frames() {
        let outbox = PointerOutbox::new();
        outbox.enqueue_event(move_evt(700, -600)).unwrap();
        let first = outbox.take_next().unwrap();
        assert_eq!((first.dx, first.dy), (512, -512));
        let second = outbox.take_next().unwrap();
        assert_eq!((second.dx, second.dy), (188, -88));
        assert!(outbox.take_next().is_none());
    }
}
