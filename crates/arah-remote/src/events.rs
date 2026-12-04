//! Bounded `(generation, sequence)` daemon event stream ring with replay cursors,
//! peer presence registry, and burst-cooldown notification deduplication
//! (inspired by `prime-agent/crates/pa-daemon/{protocol,backpressure}.rs` and `orca`).

use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::broadcast;

pub const DEFAULT_EVENT_RING_CAPACITY: usize = 4096;
pub const DEFAULT_EVENT_RING_MAX_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_REPLAY_BATCH_BYTES: usize = 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventCursor {
    pub generation: u64,
    pub sequence: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DaemonEvent {
    pub generation: u64,
    pub sequence: u64,
    pub topic: String,
    pub timestamp_ms: u64,
    pub payload: Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReplayStatus {
    Complete,
    Unavailable { reason: String },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EventReplayBatch {
    pub status: ReplayStatus,
    pub cursor: EventCursor,
    pub events: Vec<DaemonEvent>,
}

/// Bounded in-memory event ring supporting monotonic `(generation, sequence)` cursor replay,
/// approximate byte-budget eviction, and non-blocking burst-cooldown notification deduplication.
pub struct EventStreamRing {
    generation: u64,
    capacity: usize,
    max_bytes: usize,
    inner: Mutex<RingState>,
    cooldowns: Mutex<HashMap<String, Instant>>,
    live_tx: broadcast::Sender<DaemonEvent>,
}

struct StoredEvent {
    event: DaemonEvent,
    approx_bytes: usize,
}

struct RingState {
    next_seq: u64,
    retained_bytes: usize,
    ring: VecDeque<StoredEvent>,
}

struct ByteCounter(usize);

impl std::io::Write for ByteCounter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0 = self.0.saturating_add(buf.len());
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn approx_event_bytes(topic: &str, payload: &Value) -> usize {
    let mut counter = ByteCounter(0);
    let _ = serde_json::to_writer(&mut counter, payload);
    topic.len().saturating_add(counter.0).saturating_add(64)
}

fn collect_replay_batch<'a>(
    iter: impl Iterator<Item = &'a StoredEvent>,
    max_items: usize,
    max_batch_bytes: usize,
) -> Vec<DaemonEvent> {
    let mut events = Vec::new();
    let mut batch_bytes = 0usize;
    for stored in iter.take(max_items) {
        if !events.is_empty() && batch_bytes.saturating_add(stored.approx_bytes) > max_batch_bytes {
            break;
        }
        batch_bytes = batch_bytes.saturating_add(stored.approx_bytes);
        events.push(stored.event.clone());
        if batch_bytes >= max_batch_bytes {
            break;
        }
    }
    events
}

impl EventStreamRing {
    pub fn new(generation: u64, capacity: usize) -> Self {
        Self::with_max_bytes(generation, capacity, DEFAULT_EVENT_RING_MAX_BYTES)
    }

    pub fn with_max_bytes(generation: u64, capacity: usize, max_bytes: usize) -> Self {
        let cap = capacity.max(16);
        let (live_tx, _) = broadcast::channel(512);
        Self {
            generation,
            capacity: cap,
            max_bytes: max_bytes.max(1),
            inner: Mutex::new(RingState {
                next_seq: 1,
                retained_bytes: 0,
                ring: VecDeque::with_capacity(cap.min(4096)),
            }),
            cooldowns: Mutex::new(HashMap::new()),
            live_tx,
        }
    }

    /// Subscribes to real-time live `DaemonEvent` broadcasts for multiplexed E2EE push.
    pub fn subscribe(&self) -> broadcast::Receiver<DaemonEvent> {
        self.live_tx.subscribe()
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn retained_bytes(&self) -> usize {
        self.inner.lock().expect("event ring lock").retained_bytes
    }

    pub fn publish(&self, topic: impl Into<String>, payload: Value) -> DaemonEvent {
        let topic_str = topic.into();
        let ev_bytes = approx_event_bytes(&topic_str, &payload);
        let mut guard = self.inner.lock().expect("event ring lock");
        let seq = guard.next_seq;
        guard.next_seq = guard.next_seq.saturating_add(1);
        let ev = DaemonEvent {
            generation: self.generation,
            sequence: seq,
            topic: topic_str,
            timestamp_ms: now_ms(),
            payload,
        };
        while !guard.ring.is_empty()
            && (guard.ring.len() >= self.capacity
                || guard.retained_bytes.saturating_add(ev_bytes) > self.max_bytes)
        {
            if let Some(old) = guard.ring.pop_front() {
                guard.retained_bytes = guard.retained_bytes.saturating_sub(old.approx_bytes);
            }
        }
        guard.retained_bytes = guard.retained_bytes.saturating_add(ev_bytes);
        guard.ring.push_back(StoredEvent {
            event: ev.clone(),
            approx_bytes: ev_bytes,
        });
        let _ = self.live_tx.send(ev.clone());
        ev
    }

    /// Publishes an event ONLY if `dedup_key` has not fired within `cooldown` (Orca burst cooldown).
    pub fn publish_with_cooldown(
        &self,
        dedup_key: &str,
        cooldown: Duration,
        topic: impl Into<String>,
        payload: Value,
    ) -> Option<DaemonEvent> {
        let now = Instant::now();
        {
            let mut map = self.cooldowns.lock().expect("cooldown lock");
            if map.len() >= 256 {
                map.retain(|_, &mut prev| now.duration_since(prev) < cooldown);
                if map.len() >= 256
                    && let Some(oldest) = map
                        .iter()
                        .min_by_key(|(_, ts)| **ts)
                        .map(|(k, _)| k.clone())
                {
                    map.remove(&oldest);
                }
            }
            if let Some(&prev) = map.get(dedup_key)
                && now.duration_since(prev) < cooldown
            {
                return None;
            }
            map.insert(dedup_key.to_string(), now);
        }
        Some(self.publish(topic, payload))
    }

    /// Replays all events strictly after `since` (or all retained events when `since` is `None`),
    /// capping the returned batch at `MAX_REPLAY_BATCH_BYTES` (while always including at least
    /// one event when available so the client cursor makes forward progress), and returning
    /// `ReplayStatus::Unavailable` on generation mismatch, ahead-of-head cursor, or evicted gap.
    pub fn replay_since(&self, since: Option<&EventCursor>, limit: usize) -> EventReplayBatch {
        let guard = self.inner.lock().expect("event ring lock");
        let latest_seq = guard.next_seq.saturating_sub(1);
        let max_items = limit.clamp(1, 512);

        let Some(cursor) = since else {
            let events = collect_replay_batch(guard.ring.iter(), max_items, MAX_REPLAY_BATCH_BYTES);
            let last = events.last().map(|e| e.sequence).unwrap_or(latest_seq);
            return EventReplayBatch {
                status: ReplayStatus::Complete,
                cursor: EventCursor {
                    generation: self.generation,
                    sequence: last,
                },
                events,
            };
        };

        if cursor.generation != self.generation {
            return EventReplayBatch {
                status: ReplayStatus::Unavailable {
                    reason: "event_generation_changed".into(),
                },
                cursor: EventCursor {
                    generation: self.generation,
                    sequence: latest_seq,
                },
                events: Vec::new(),
            };
        }

        if cursor.sequence > latest_seq {
            return EventReplayBatch {
                status: ReplayStatus::Unavailable {
                    reason: "resume_cursor_ahead_of_session".into(),
                },
                cursor: EventCursor {
                    generation: self.generation,
                    sequence: latest_seq,
                },
                events: Vec::new(),
            };
        }

        if let Some(oldest) = guard.ring.front()
            && cursor.sequence.saturating_add(1) < oldest.event.sequence
        {
            return EventReplayBatch {
                status: ReplayStatus::Unavailable {
                    reason: "event_ring_evicted_gap".into(),
                },
                cursor: EventCursor {
                    generation: self.generation,
                    sequence: latest_seq,
                },
                events: Vec::new(),
            };
        }

        let events = collect_replay_batch(
            guard
                .ring
                .iter()
                .filter(|stored| stored.event.sequence > cursor.sequence),
            max_items,
            MAX_REPLAY_BATCH_BYTES,
        );
        let next_cursor_seq = events.last().map(|e| e.sequence).unwrap_or(cursor.sequence);
        EventReplayBatch {
            status: ReplayStatus::Complete,
            cursor: EventCursor {
                generation: self.generation,
                sequence: next_cursor_seq,
            },
            events,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectedPeerInfo {
    pub session_id: String,
    pub remote_addr: String,
    pub connected_ms: u64,
    pub last_activity_ms: u64,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn byte_budget_eviction_retains_newest_even_when_single_event_exceeds_cap() {
        let ring = EventStreamRing::with_max_bytes(7, 64, 512);
        let chunk = "a".repeat(160);
        for i in 0..5 {
            ring.publish("turn.delta", json!({"i": i, "text": chunk}));
        }

        assert!(ring.retained_bytes() <= 512);
        let all = ring.replay_since(None, 50);
        assert_eq!(all.status, ReplayStatus::Complete);
        assert!(all.events.len() < 5);
        assert_eq!(all.events.last().unwrap().sequence, 5);

        let gapped = ring.replay_since(
            Some(&EventCursor {
                generation: 7,
                sequence: 1,
            }),
            50,
        );
        assert!(matches!(
            gapped.status,
            ReplayStatus::Unavailable { ref reason } if reason == "event_ring_evicted_gap"
        ));

        // A single event larger than max_bytes still evicts older items and is retained cleanly.
        let huge = "b".repeat(1024);
        let ev = ring.publish("tool.end", json!({"output_full": huge}));
        assert_eq!(ev.sequence, 6);
        let after_huge = ring.replay_since(None, 50);
        assert_eq!(after_huge.status, ReplayStatus::Complete);
        assert_eq!(after_huge.events.len(), 1);
        assert_eq!(after_huge.events[0].sequence, 6);
    }

    #[test]
    fn replay_since_enforces_batch_byte_cap_with_forward_progress() {
        let ring = EventStreamRing::new(9, 64);
        let medium = "x".repeat(450 * 1024);
        ring.publish("tool.end", json!({"n": 1, "body": medium}));
        ring.publish("tool.end", json!({"n": 2, "body": medium}));
        ring.publish("tool.end", json!({"n": 3, "body": medium}));

        // First batch fits 2 x ~450 KiB (~900 KiB <= 1 MiB) and stops before the 3rd event.
        let b1 = ring.replay_since(None, 50);
        assert_eq!(b1.status, ReplayStatus::Complete);
        assert_eq!(b1.events.len(), 2);
        assert_eq!(b1.cursor.sequence, 2);

        // Next batch resumes cleanly at sequence 3.
        let b2 = ring.replay_since(Some(&b1.cursor), 50);
        assert_eq!(b2.status, ReplayStatus::Complete);
        assert_eq!(b2.events.len(), 1);
        assert_eq!(b2.events[0].sequence, 3);
        assert_eq!(b2.cursor.sequence, 3);

        // A single event exceeding MAX_REPLAY_BATCH_BYTES is still returned so the cursor advances.
        let oversized = "y".repeat(MAX_REPLAY_BATCH_BYTES + 2048);
        ring.publish("tool.end", json!({"n": 4, "body": oversized}));
        ring.publish("turn.delta", json!({"n": 5, "text": "tail"}));

        let b3 = ring.replay_since(Some(&b2.cursor), 50);
        assert_eq!(b3.status, ReplayStatus::Complete);
        assert_eq!(b3.events.len(), 1);
        assert_eq!(b3.events[0].sequence, 4);
        assert_eq!(b3.cursor.sequence, 4);

        let b4 = ring.replay_since(Some(&b3.cursor), 50);
        assert_eq!(b4.status, ReplayStatus::Complete);
        assert_eq!(b4.events.len(), 1);
        assert_eq!(b4.events[0].sequence, 5);
        assert_eq!(b4.cursor.sequence, 5);
    }
}
