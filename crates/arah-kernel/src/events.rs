//! 5-mode async `EventBus`: `emit`, `parallel`, `serial`, `bail`, and `waterfall`
//! around-middleware with veto support and automatic fiber-bound unsubscribe.

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

use serde_json::Value;

use arah_types::{ArahError, Result};

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

pub type EventHandler = Arc<dyn Fn(Value) -> BoxFuture<'static, Result<Value>> + Send + Sync>;

/// Outcome of a `waterfall` around-middleware step.
#[derive(Debug, Clone)]
pub enum WaterfallDecision {
    Continue(Value),
    Veto { reason: String, value: Value },
}

pub type WaterfallHandler =
    Arc<dyn Fn(Value) -> BoxFuture<'static, Result<WaterfallDecision>> + Send + Sync>;

#[derive(Clone)]
struct EventEntry {
    id: u64,
    priority: i32,
    owner_fiber: String,
    handler: EventHandler,
}

#[derive(Clone)]
struct WaterfallEntry {
    id: u64,
    priority: i32,
    owner_fiber: String,
    handler: WaterfallHandler,
}

#[derive(Default)]
pub struct EventBus {
    next_id: AtomicU64,
    handlers: RwLock<BTreeMap<String, Vec<EventEntry>>>,
    waterfalls: RwLock<BTreeMap<String, Vec<WaterfallEntry>>>,
}

impl EventBus {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn on(
        &self,
        event: impl Into<String>,
        owner_fiber: impl Into<String>,
        priority: i32,
        handler: EventHandler,
    ) -> u64 {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        let event = event.into();
        if let Ok(mut map) = self.handlers.write() {
            let list = map.entry(event).or_default();
            list.push(EventEntry {
                id,
                priority,
                owner_fiber: owner_fiber.into(),
                handler,
            });
            list.sort_by_key(|e| (e.priority, e.id));
        }
        id
    }

    pub fn on_waterfall(
        &self,
        event: impl Into<String>,
        owner_fiber: impl Into<String>,
        priority: i32,
        handler: WaterfallHandler,
    ) -> u64 {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        let event = event.into();
        if let Ok(mut map) = self.waterfalls.write() {
            let list = map.entry(event).or_default();
            list.push(WaterfallEntry {
                id,
                priority,
                owner_fiber: owner_fiber.into(),
                handler,
            });
            list.sort_by_key(|e| (e.priority, e.id));
        }
        id
    }

    pub fn off(&self, event: &str, id: u64) {
        if let Ok(mut map) = self.handlers.write()
            && let Some(list) = map.get_mut(event)
        {
            list.retain(|e| e.id != id);
        }
        if let Ok(mut map) = self.waterfalls.write()
            && let Some(list) = map.get_mut(event)
        {
            list.retain(|e| e.id != id);
        }
    }

    /// Removes every listener owned by a disposed fiber.
    pub fn unsubscribe_fiber(&self, fiber_id: &str) {
        if let Ok(mut map) = self.handlers.write() {
            for list in map.values_mut() {
                list.retain(|e| e.owner_fiber != fiber_id);
            }
        }
        if let Ok(mut map) = self.waterfalls.write() {
            for list in map.values_mut() {
                list.retain(|e| e.owner_fiber != fiber_id);
            }
        }
    }

    fn snapshot_handlers(&self, event: &str) -> Vec<EventHandler> {
        self.handlers
            .read()
            .ok()
            .and_then(|m| {
                m.get(event)
                    .map(|v| v.iter().map(|e| Arc::clone(&e.handler)).collect())
            })
            .unwrap_or_default()
    }

    fn snapshot_waterfalls(&self, event: &str) -> Vec<WaterfallHandler> {
        self.waterfalls
            .read()
            .ok()
            .and_then(|m| {
                m.get(event)
                    .map(|v| v.iter().map(|e| Arc::clone(&e.handler)).collect())
            })
            .unwrap_or_default()
    }

    /// Mode 1: Fire-and-collect serial notification ignoring return values (errors still propagate).
    pub async fn emit(&self, event: &str, payload: Value) -> Result<()> {
        for h in self.snapshot_handlers(event) {
            let _ = h(payload.clone()).await?;
        }
        Ok(())
    }

    /// Mode 2: Concurrent fan-out collecting all results in handler order.
    pub async fn parallel(&self, event: &str, payload: Value) -> Result<Vec<Value>> {
        let handlers = self.snapshot_handlers(event);
        let mut join_handles = Vec::with_capacity(handlers.len());
        for h in handlers {
            let p = payload.clone();
            join_handles.push(tokio::spawn(async move { h(p).await }));
        }
        let mut out = Vec::with_capacity(join_handles.len());
        for jh in join_handles {
            let res = jh
                .await
                .map_err(|e| ArahError::Kernel(format!("parallel event task join error: {e}")))??;
            out.push(res);
        }
        Ok(out)
    }

    /// Mode 3: Strict priority-ordered serial execution returning all outputs.
    pub async fn serial(&self, event: &str, payload: Value) -> Result<Vec<Value>> {
        let mut out = Vec::new();
        for h in self.snapshot_handlers(event) {
            out.push(h(payload.clone()).await?);
        }
        Ok(out)
    }

    /// Mode 4: Short-circuiting bail; returns the first non-null handler result.
    pub async fn bail(&self, event: &str, payload: Value) -> Result<Option<Value>> {
        for h in self.snapshot_handlers(event) {
            let v = h(payload.clone()).await?;
            if !v.is_null() {
                return Ok(Some(v));
            }
        }
        Ok(None)
    }

    /// Mode 5: Waterfall transform/veto chain passing each handler's transformed payload
    /// to the next handler, halting immediately on `WaterfallDecision::Veto`.
    pub async fn waterfall(&self, event: &str, mut payload: Value) -> Result<WaterfallDecision> {
        for h in self.snapshot_waterfalls(event) {
            match h(payload).await? {
                WaterfallDecision::Continue(next) => payload = next,
                veto @ WaterfallDecision::Veto { .. } => return Ok(veto),
            }
        }
        Ok(WaterfallDecision::Continue(payload))
    }

    pub fn listener_counts(&self) -> BTreeMap<String, usize> {
        let mut counts = BTreeMap::new();
        if let Ok(map) = self.handlers.read() {
            for (k, v) in map.iter() {
                if !v.is_empty() {
                    *counts.entry(k.clone()).or_insert(0) += v.len();
                }
            }
        }
        if let Ok(map) = self.waterfalls.read() {
            for (k, v) in map.iter() {
                if !v.is_empty() {
                    *counts.entry(format!("waterfall:{k}")).or_insert(0) += v.len();
                }
            }
        }
        counts
    }
}
