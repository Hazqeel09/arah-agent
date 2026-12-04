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

/// Bounded in-memory event ring supporting monotonic `(generation, sequence)` cursor replay
/// and non-blocking burst-cooldown notification deduplication.
pub struct EventStreamRing {
    generation: u64,
    capacity: usize,
    inner: Mutex<RingState>,
    cooldowns: Mutex<HashMap<String, Instant>>,
    live_tx: broadcast::Sender<DaemonEvent>,
}

struct RingState {
    next_seq: u64,
    ring: VecDeque<DaemonEvent>,
}

impl EventStreamRing {
    pub fn new(generation: u64, capacity: usize) -> Self {
        let (live_tx, _) = broadcast::channel(512);
        Self {
            generation,
            capacity: capacity.max(16),
            inner: Mutex::new(RingState {
                next_seq: 1,
                ring: VecDeque::with_capacity(capacity.min(4096)),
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

    pub fn publish(&self, topic: impl Into<String>, payload: Value) -> DaemonEvent {
        let mut guard = self.inner.lock().expect("event ring lock");
        let seq = guard.next_seq;
        guard.next_seq = guard.next_seq.saturating_add(1);
        let ev = DaemonEvent {
            generation: self.generation,
            sequence: seq,
            topic: topic.into(),
            timestamp_ms: now_ms(),
            payload,
        };
        if guard.ring.len() >= self.capacity {
            guard.ring.pop_front();
        }
        guard.ring.push_back(ev.clone());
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
    /// returning `ReplayStatus::Unavailable` on generation mismatch, ahead-of-head cursor, or evicted gap.
    pub fn replay_since(&self, since: Option<&EventCursor>, limit: usize) -> EventReplayBatch {
        let guard = self.inner.lock().expect("event ring lock");
        let latest_seq = guard.next_seq.saturating_sub(1);
        let max_items = limit.clamp(1, 512);

        let Some(cursor) = since else {
            let events: Vec<DaemonEvent> = guard.ring.iter().take(max_items).cloned().collect();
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
            && cursor.sequence + 1 < oldest.sequence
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

        let events: Vec<DaemonEvent> = guard
            .ring
            .iter()
            .filter(|e| e.sequence > cursor.sequence)
            .take(max_items)
            .cloned()
            .collect();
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
