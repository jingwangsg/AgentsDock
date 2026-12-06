//! Unified zero-copy event broadcast bus (`Arc<SafeWireEvent>`) and `tokio::sync::watch`
//! coalescing hub for revision-based state updates.

use agentsdock_core::timeline::client_safe_persisted_event_json;
use agentsdock_proto::Event;
use bytes::Bytes;
use std::sync::Arc;
use tokio::sync::{broadcast, watch};

pub const DEFAULT_EVENT_BUS_CAPACITY: usize = 1024;

/// Pre-serialized, pre-sanitized wire event shared across all live subscribers
/// (WebSocket, SSE, Interactive Share, QUIC) via `Arc<SafeWireEvent>`.
#[derive(Debug, Clone)]
pub struct SafeWireEvent {
    pub session_id: String,
    pub seq: u64,
    pub event_type: String,
    pub raw_json: Bytes,
    pub safe_json: Bytes,
    pub hidden_from_client: bool,
}

impl SafeWireEvent {
    /// Serializes and egress-sanitizes `ev` once so every subscriber shares one `Arc<Self>`.
    pub fn from_event(session_id: &str, ev: &Event) -> Arc<Self> {
        let sid = if session_id.trim().is_empty() {
            ev.session_id.as_str()
        } else {
            session_id
        };
        let seq = ev.seq.max(0) as u64;
        let raw_json = serde_json::to_string(ev).unwrap_or_else(|_| "{}".to_string());
        Self::from_persisted_json(sid, seq, &ev.event_type, raw_json)
    }

    /// Egress-sanitizes an already-serialized JSON payload once and builds a shared `Arc<Self>`.
    /// When the fast-path sanitizer leaves the payload untouched, `safe_json` shares the exact
    /// same backing `Bytes` allocation as `raw_json` without copying.
    pub fn from_persisted_json(
        session_id: &str,
        seq: u64,
        event_type: &str,
        raw_json: String,
    ) -> Arc<Self> {
        let raw_bytes = Bytes::from(raw_json.into_bytes());
        let raw_str = std::str::from_utf8(&raw_bytes).unwrap_or("");
        let (safe_json, hidden_from_client) =
            match client_safe_persisted_event_json(raw_str, session_id) {
                Some(sanitized) => {
                    let bytes = if sanitized.as_bytes() == raw_bytes.as_ref() {
                        raw_bytes.clone()
                    } else {
                        Bytes::from(sanitized.into_bytes())
                    };
                    (bytes, false)
                }
                None => (Bytes::new(), true),
            };
        Arc::new(Self {
            session_id: session_id.to_string(),
            seq,
            event_type: event_type.to_string(),
            raw_json: raw_bytes,
            safe_json,
            hidden_from_client,
        })
    }

    /// Returns the sanitized UTF-8 JSON wire slice, or `None` when the event is hidden from clients.
    pub fn safe_str(&self) -> Option<&str> {
        (!self.hidden_from_client)
            .then(|| std::str::from_utf8(&self.safe_json).ok())
            .flatten()
    }
}

/// Coalescing `tokio::sync::watch` revision hub for server-wide mutable views.
/// Slow subscribers coalesce burst updates automatically and never suffer `Lagged` drops.
#[derive(Debug)]
pub struct StateWatchHub {
    pub health_rev: watch::Sender<u64>,
    pub summary_rev: watch::Sender<u64>,
    pub folder_order_rev: watch::Sender<u64>,
    pub surfaces_rev: watch::Sender<u64>,
    pub emergency_rev: watch::Sender<u64>,
    pub mail_hints_rev: watch::Sender<u64>,
}

impl Default for StateWatchHub {
    fn default() -> Self {
        Self::new()
    }
}

impl StateWatchHub {
    pub fn new() -> Self {
        Self {
            health_rev: watch::channel(0u64).0,
            summary_rev: watch::channel(0u64).0,
            folder_order_rev: watch::channel(0u64).0,
            surfaces_rev: watch::channel(0u64).0,
            emergency_rev: watch::channel(0u64).0,
            mail_hints_rev: watch::channel(0u64).0,
        }
    }

    fn bump(tx: &watch::Sender<u64>) -> u64 {
        let mut next = 0u64;
        tx.send_modify(|rev| {
            *rev = rev.saturating_add(1);
            next = *rev;
        });
        next
    }

    pub fn bump_health(&self) -> u64 {
        Self::bump(&self.health_rev)
    }

    pub fn bump_summary(&self) -> u64 {
        Self::bump(&self.summary_rev)
    }

    pub fn bump_folder_order(&self) -> u64 {
        Self::bump(&self.folder_order_rev)
    }

    pub fn bump_surfaces(&self) -> u64 {
        Self::bump(&self.surfaces_rev)
    }

    pub fn bump_emergency(&self) -> u64 {
        Self::bump(&self.emergency_rev)
    }

    pub fn bump_mail_hints(&self) -> u64 {
        Self::bump(&self.mail_hints_rev)
    }

    pub fn subscribe_health(&self) -> watch::Receiver<u64> {
        self.health_rev.subscribe()
    }

    pub fn subscribe_summary(&self) -> watch::Receiver<u64> {
        self.summary_rev.subscribe()
    }

    pub fn subscribe_folder_order(&self) -> watch::Receiver<u64> {
        self.folder_order_rev.subscribe()
    }

    pub fn subscribe_surfaces(&self) -> watch::Receiver<u64> {
        self.surfaces_rev.subscribe()
    }

    pub fn subscribe_emergency(&self) -> watch::Receiver<u64> {
        self.emergency_rev.subscribe()
    }

    pub fn subscribe_mail_hints(&self) -> watch::Receiver<u64> {
        self.mail_hints_rev.subscribe()
    }
}

/// Unified event broadcast channel + coalescing `StateWatchHub`.
#[derive(Debug)]
pub struct EventBus {
    events_tx: broadcast::Sender<Arc<SafeWireEvent>>,
    pub state: StateWatchHub,
}

impl Default for EventBus {
    fn default() -> Self {
        Self::new()
    }
}

impl EventBus {
    pub fn new() -> Self {
        Self::with_capacity(DEFAULT_EVENT_BUS_CAPACITY)
    }

    pub fn with_capacity(capacity: usize) -> Self {
        let (events_tx, _) = broadcast::channel(capacity.max(1));
        Self {
            events_tx,
            state: StateWatchHub::new(),
        }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Arc<SafeWireEvent>> {
        self.events_tx.subscribe()
    }

    pub fn publish(&self, event: Arc<SafeWireEvent>) -> usize {
        self.events_tx.send(event).unwrap_or(0)
    }

    pub fn publish_event(&self, session_id: &str, ev: &Event) -> (Arc<SafeWireEvent>, usize) {
        let wire = SafeWireEvent::from_event(session_id, ev);
        let delivered = self.publish(Arc::clone(&wire));
        (wire, delivered)
    }

    pub fn publish_persisted_json(
        &self,
        session_id: &str,
        seq: u64,
        event_type: &str,
        raw_json: String,
    ) -> (Arc<SafeWireEvent>, usize) {
        let wire = SafeWireEvent::from_persisted_json(session_id, seq, event_type, raw_json);
        let delivered = self.publish(Arc::clone(&wire));
        (wire, delivered)
    }

    pub fn receiver_count(&self) -> usize {
        self.events_tx.receiver_count()
    }

    pub fn state(&self) -> &StateWatchHub {
        &self.state
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};
    use std::collections::BTreeMap;
    use std::time::Instant;

    #[test]
    fn safe_wire_event_sanitizes_once_hides_internal_and_shares_fast_path_bytes() {
        // Fast path: ordinary event shares the exact same Bytes buffer for raw_json and safe_json.
        let ordinary = Event {
            seq: 7,
            id: "ev_7".into(),
            session_id: "sess_1".into(),
            event_type: "assistant_text".into(),
            text: Some("hello world".into()),
            ..Default::default()
        };
        let wire = SafeWireEvent::from_event("sess_1", &ordinary);
        assert!(!wire.hidden_from_client);
        assert_eq!(wire.seq, 7);
        assert_eq!(wire.session_id, "sess_1");
        assert_eq!(wire.event_type, "assistant_text");
        assert_eq!(wire.raw_json.as_ptr(), wire.safe_json.as_ptr());
        let parsed: Value = serde_json::from_str(wire.safe_str().unwrap()).unwrap();
        assert_eq!(parsed["text"], "hello world");

        // Internal event -> hidden_from_client = true, empty safe_json.
        let internal = Event {
            seq: 8,
            session_id: "sess_1".into(),
            event_type: "turn_started".into(),
            server_internal: true,
            ..Default::default()
        };
        let hidden = SafeWireEvent::from_event("sess_1", &internal);
        assert!(hidden.hidden_from_client);
        assert!(hidden.safe_json.is_empty());
        assert!(hidden.safe_str().is_none());

        // Checkpoint event -> hidden_from_client = true.
        let ckpt = SafeWireEvent::from_persisted_json(
            "sess_1",
            9,
            "_event_sequence_checkpoint",
            r#"{"type":"_event_sequence_checkpoint","seq":9}"#.into(),
        );
        assert!(ckpt.hidden_from_client);
        assert!(ckpt.safe_json.is_empty());

        // Foreign file ownership -> hidden_from_client = true.
        let foreign = SafeWireEvent::from_persisted_json(
            "sess_1",
            10,
            "file_uploaded",
            r#"{"type":"file_uploaded","file":{"id":"f1","session_id":"sess_other"}}"#.into(),
        );
        assert!(foreign.hidden_from_client);

        // Slow path: strips internal extra keys, normalizes restart_resume_binding, fills job.prompt.
        let mut extra = BTreeMap::new();
        extra.insert("provider_cross_chat_route_snapshot".into(), json!({"secret": true}));
        extra.insert("restart_resume_binding".into(), json!({"token": "internal"}));
        extra.insert("job".into(), json!({"id": "job_1"}));
        let slow_ev = Event {
            seq: 11,
            session_id: "sess_1".into(),
            event_type: "job_update".into(),
            extra,
            ..Default::default()
        };
        let sanitized = SafeWireEvent::from_event("sess_1", &slow_ev);
        assert!(!sanitized.hidden_from_client);
        let sv: Value = serde_json::from_str(sanitized.safe_str().unwrap()).unwrap();
        assert!(sv.get("provider_cross_chat_route_snapshot").is_none());
        assert!(sv.get("restart_resume_binding").is_none());
        assert_eq!(sv["local_resume_enrolled"], true);
        assert_eq!(sv["job"]["prompt"], "");
    }

    #[tokio::test]
    async fn state_watch_hub_coalesces_1000_burst_updates_cleanly() {
        let bus = EventBus::new();
        let hub = bus.state();

        let mut rx_health = hub.subscribe_health();
        let mut rx_summary = hub.subscribe_summary();
        let mut rx_folder = hub.subscribe_folder_order();
        let mut rx_surfaces = hub.subscribe_surfaces();
        let mut rx_emergency = hub.subscribe_emergency();
        let mut rx_mail = hub.subscribe_mail_hints();

        for i in 1..=1_000u64 {
            assert_eq!(hub.bump_health(), i);
            assert_eq!(hub.bump_summary(), i);
            assert_eq!(hub.bump_folder_order(), i);
            assert_eq!(hub.bump_surfaces(), i);
            assert_eq!(hub.bump_emergency(), i);
            assert_eq!(hub.bump_mail_hints(), i);
        }

        // Each slow subscriber wakes exactly once and sees the coalesced latest revision 1000.
        for rx in [
            &mut rx_health,
            &mut rx_summary,
            &mut rx_folder,
            &mut rx_surfaces,
            &mut rx_emergency,
            &mut rx_mail,
        ] {
            rx.changed().await.unwrap();
            assert_eq!(*rx.borrow_and_update(), 1_000);
            assert!(!rx.has_changed().unwrap());
        }
    }

    #[tokio::test]
    async fn fanout_100_concurrent_subscribers_zero_copy_arc_and_bytes_microbench() {
        const SUBSCRIBERS: usize = 100;
        const EVENTS: usize = 200;

        let bus = Arc::new(EventBus::new());
        let mut rxs: Vec<broadcast::Receiver<Arc<SafeWireEvent>>> =
            (0..SUBSCRIBERS).map(|_| bus.subscribe()).collect();
        assert_eq!(bus.receiver_count(), SUBSCRIBERS);

        let expected: Arc<Vec<Arc<SafeWireEvent>>> = Arc::new(
            (1..=EVENTS as u64)
                .map(|seq| {
                    SafeWireEvent::from_persisted_json(
                        "sess_bench",
                        seq,
                        "assistant_delta",
                        format!(
                            r#"{{"type":"assistant_delta","session_id":"sess_bench","seq":{seq},"text":"chunk-{seq}"}}"#
                        ),
                    )
                })
                .collect(),
        );

        let start = Instant::now();
        let mut handles = Vec::with_capacity(SUBSCRIBERS);
        for mut rx in rxs.drain(..) {
            let exp = Arc::clone(&expected);
            handles.push(tokio::spawn(async move {
                for want in exp.iter() {
                    let got = rx.recv().await.expect("subscriber must not lag");
                    assert!(Arc::ptr_eq(&got, want), "subscribers must share the exact Arc");
                    assert_eq!(
                        got.safe_json.as_ptr(),
                        want.safe_json.as_ptr(),
                        "subscribers must share the exact zero-copy Bytes buffer"
                    );
                }
            }));
        }

        for ev in expected.iter() {
            assert_eq!(bus.publish(Arc::clone(ev)), SUBSCRIBERS);
        }
        for h in handles {
            h.await.unwrap();
        }
        let elapsed = start.elapsed();
        let deliveries = SUBSCRIBERS * EVENTS;
        let rate = deliveries as f64 / elapsed.as_secs_f64().max(1e-9);
        eprintln!(
            "[event_bus microbench] subscribers={} events={} deliveries={} elapsed_ms={:.3} rate={:.0} deliveries/s",
            SUBSCRIBERS,
            EVENTS,
            deliveries,
            elapsed.as_secs_f64() * 1000.0,
            rate
        );
    }
}
