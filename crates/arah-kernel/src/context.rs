//! Spatiotemporal `Context` and `Fiber` service container:
//! - Typed `Arc<dyn Any + Send + Sync>` service registry with `provide` / `require`
//! - Realm `isolate()` namespaces with leak tracking (`leaked_services`)
//! - Strict LIFO async disposers
//! - Cycle-safe non-ancestor teardown dependency barriers

use std::any::Any;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, RwLock};

use serde::{Deserialize, Serialize};

use arah_types::{ArahError, Result};

use crate::events::{BoxFuture, EventBus};
use crate::scope::Scope;

pub type AsyncDisposer = Arc<dyn Fn() -> BoxFuture<'static, Result<()>> + Send + Sync>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FiberState {
    Active,
    Disposing,
    Disposed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FiberSnapshot {
    pub fiber_id: String,
    pub parent_id: Option<String>,
    pub realm: String,
    pub state: FiberState,
    pub provides: Vec<String>,
    pub consumes: Vec<String>,
    pub disposer_count: usize,
}

struct FiberRecord {
    fiber_id: String,
    parent_id: Option<String>,
    realm: String,
    declared_requires: BTreeSet<String>,
    state: FiberState,
    provides: BTreeSet<String>,
    consumes: BTreeSet<String>,
    disposers: Vec<AsyncDisposer>,
}

struct ServiceSlot {
    owner_fiber: String,
    realm: String,
    instance: Arc<dyn Any + Send + Sync>,
}

struct KernelInner {
    fibers: RwLock<BTreeMap<String, FiberRecord>>,
    services: RwLock<BTreeMap<(String, String), ServiceSlot>>, // (realm, service_name)
    service_consumers: RwLock<BTreeMap<(String, String), BTreeSet<String>>>,
    events: Arc<EventBus>,
    root_scope: Scope,
}

/// Shared spatiotemporal kernel context handle.
#[derive(Clone)]
pub struct KernelContext {
    inner: Arc<KernelInner>,
    fiber_id: String,
    realm: String,
    scope: Scope,
}

impl KernelContext {
    pub fn new_root() -> Self {
        let root_id = "root".to_string();
        let root_realm = "default".to_string();
        let mut fibers = BTreeMap::new();
        fibers.insert(
            root_id.clone(),
            FiberRecord {
                fiber_id: root_id.clone(),
                parent_id: None,
                realm: root_realm.clone(),
                declared_requires: BTreeSet::new(),
                state: FiberState::Active,
                provides: BTreeSet::new(),
                consumes: BTreeSet::new(),
                disposers: Vec::new(),
            },
        );
        let root_scope = Scope::root("root");
        Self {
            inner: Arc::new(KernelInner {
                fibers: RwLock::new(fibers),
                services: RwLock::new(BTreeMap::new()),
                service_consumers: RwLock::new(BTreeMap::new()),
                events: Arc::new(EventBus::new()),
                root_scope: root_scope.clone(),
            }),
            fiber_id: root_id,
            realm: root_realm,
            scope: root_scope,
        }
    }

    pub fn fiber_id(&self) -> &str {
        &self.fiber_id
    }

    pub fn realm(&self) -> &str {
        &self.realm
    }

    pub fn events(&self) -> &EventBus {
        &self.inner.events
    }

    pub fn events_arc(&self) -> Arc<EventBus> {
        Arc::clone(&self.inner.events)
    }

    pub fn scope(&self) -> &Scope {
        &self.scope
    }

    pub fn root_scope(&self) -> &Scope {
        &self.inner.root_scope
    }

    /// Creates a child fiber bound to this parent fiber in the same realm.
    pub fn fork(
        &self,
        fiber_id: impl Into<String>,
        declared_requires: Vec<String>,
    ) -> Result<Self> {
        self.fork_in_realm(fiber_id, self.realm.clone(), declared_requires)
    }

    /// Creates a child fiber inside an isolated service realm (`isolate()`).
    pub fn isolate(
        &self,
        fiber_id: impl Into<String>,
        realm_name: impl Into<String>,
        declared_requires: Vec<String>,
    ) -> Result<Self> {
        self.fork_in_realm(fiber_id, realm_name.into(), declared_requires)
    }

    fn fork_in_realm(
        &self,
        fiber_id: impl Into<String>,
        realm: String,
        declared_requires: Vec<String>,
    ) -> Result<Self> {
        let fid = fiber_id.into();
        let mut fibers = self
            .inner
            .fibers
            .write()
            .map_err(|_| ArahError::Kernel("fibers lock poisoned".into()))?;
        if fibers.contains_key(&fid) {
            return Err(ArahError::Kernel(format!("fiber '{fid}' already exists")));
        }
        let parent_active = fibers
            .get(&self.fiber_id)
            .is_some_and(|f| f.state == FiberState::Active);
        if !parent_active {
            return Err(ArahError::Kernel(format!(
                "cannot fork from inactive fiber '{}'",
                self.fiber_id
            )));
        }
        fibers.insert(
            fid.clone(),
            FiberRecord {
                fiber_id: fid.clone(),
                parent_id: Some(self.fiber_id.clone()),
                realm: realm.clone(),
                declared_requires: declared_requires.into_iter().collect(),
                state: FiberState::Active,
                provides: BTreeSet::new(),
                consumes: BTreeSet::new(),
                disposers: Vec::new(),
            },
        );
        Ok(Self {
            inner: Arc::clone(&self.inner),
            fiber_id: fid.clone(),
            realm,
            scope: self.scope.child(fid),
        })
    }

    /// Registers a typed service owned by the current fiber in its realm.
    pub fn provide<T: Send + Sync + 'static>(
        &self,
        name: impl Into<String>,
        service: Arc<T>,
    ) -> Result<()> {
        let name = name.into();
        {
            let fibers = self
                .inner
                .fibers
                .read()
                .map_err(|_| ArahError::Kernel("fibers lock poisoned".into()))?;
            let rec = fibers
                .get(&self.fiber_id)
                .ok_or_else(|| ArahError::Kernel(format!("unknown fiber '{}'", self.fiber_id)))?;
            if rec.state != FiberState::Active {
                return Err(ArahError::Kernel(format!(
                    "fiber '{}' is {:?} and cannot provide '{name}'",
                    self.fiber_id, rec.state
                )));
            }
        }
        let key = (self.realm.clone(), name.clone());
        {
            let mut svcs = self
                .inner
                .services
                .write()
                .map_err(|_| ArahError::Kernel("services lock poisoned".into()))?;
            if let Some(existing) = svcs.get(&key)
                && existing.owner_fiber != self.fiber_id
            {
                return Err(ArahError::Kernel(format!(
                    "service '{name}' in realm '{}' already provided by '{}'",
                    self.realm, existing.owner_fiber
                )));
            }
            svcs.insert(
                key,
                ServiceSlot {
                    owner_fiber: self.fiber_id.clone(),
                    realm: self.realm.clone(),
                    instance: service,
                },
            );
        }
        if let Ok(mut fibers) = self.inner.fibers.write()
            && let Some(rec) = fibers.get_mut(&self.fiber_id)
        {
            rec.provides.insert(name);
        }
        Ok(())
    }

    /// Resolves a typed service from the current realm (falling back to `"default"` realm
    /// for shared base services unless shadowed). Records consumer dependency edge for
    /// teardown barriers. If `enforce_declared` is true and this non-root fiber has a
    /// non-empty `declared_requires`, the requested service must be declared.
    pub fn require<T: Send + Sync + 'static>(
        &self,
        name: &str,
        enforce_declared: bool,
    ) -> Result<Arc<T>> {
        if enforce_declared && self.fiber_id != "root" {
            let fibers = self
                .inner
                .fibers
                .read()
                .map_err(|_| ArahError::Kernel("fibers lock poisoned".into()))?;
            if let Some(rec) = fibers.get(&self.fiber_id)
                && !rec.declared_requires.is_empty()
                && !rec.declared_requires.contains(name)
            {
                return Err(ArahError::Kernel(format!(
                    "fiber '{}' attempted to require undeclared service '{name}'",
                    self.fiber_id
                )));
            }
        }

        let (resolved_realm, any_arc) = {
            let svcs = self
                .inner
                .services
                .read()
                .map_err(|_| ArahError::Kernel("services lock poisoned".into()))?;
            if let Some(slot) = svcs.get(&(self.realm.clone(), name.to_string())) {
                (slot.realm.clone(), Arc::clone(&slot.instance))
            } else if self.realm != "default" {
                if let Some(slot) = svcs.get(&("default".to_string(), name.to_string())) {
                    (slot.realm.clone(), Arc::clone(&slot.instance))
                } else {
                    return Err(ArahError::Kernel(format!(
                        "service '{name}' not found in realm '{}' or 'default'",
                        self.realm
                    )));
                }
            } else {
                return Err(ArahError::Kernel(format!(
                    "service '{name}' not found in realm '{}'",
                    self.realm
                )));
            }
        };

        let typed = Arc::downcast::<T>(any_arc).map_err(|_| {
            ArahError::Kernel(format!(
                "service '{name}' type mismatch in realm '{resolved_realm}'"
            ))
        })?;

        if let Ok(mut consumers) = self.inner.service_consumers.write() {
            consumers
                .entry((resolved_realm, name.to_string()))
                .or_default()
                .insert(self.fiber_id.clone());
        }
        if let Ok(mut fibers) = self.inner.fibers.write()
            && let Some(rec) = fibers.get_mut(&self.fiber_id)
        {
            rec.consumes.insert(name.to_string());
        }
        Ok(typed)
    }

    pub fn has_service(&self, name: &str) -> bool {
        self.inner.services.read().ok().is_some_and(|svcs| {
            svcs.contains_key(&(self.realm.clone(), name.to_string()))
                || svcs.contains_key(&("default".to_string(), name.to_string()))
        })
    }

    /// Registers an async cleanup callback executed in strict LIFO order on fiber disposal.
    pub fn on_dispose(&self, disposer: AsyncDisposer) -> Result<()> {
        let mut fibers = self
            .inner
            .fibers
            .write()
            .map_err(|_| ArahError::Kernel("fibers lock poisoned".into()))?;
        let rec = fibers
            .get_mut(&self.fiber_id)
            .ok_or_else(|| ArahError::Kernel(format!("unknown fiber '{}'", self.fiber_id)))?;
        if rec.state != FiberState::Active {
            return Err(ArahError::Kernel(format!(
                "cannot register disposer on {:?} fiber '{}'",
                rec.state, self.fiber_id
            )));
        }
        rec.disposers.push(disposer);
        Ok(())
    }

    /// Disposes this fiber with cycle-safe non-ancestor teardown barriers and LIFO disposers.
    pub async fn dispose(&self) -> Result<()> {
        let mut active_chain = BTreeSet::new();
        self.dispose_fiber_by_id(&self.fiber_id, &mut active_chain)
            .await
    }

    /// Disposes any fiber by ID (used by `PluginLoader::unload`).
    pub async fn dispose_fiber(&self, target_fiber_id: &str) -> Result<()> {
        let mut active_chain = BTreeSet::new();
        self.dispose_fiber_by_id(target_fiber_id, &mut active_chain)
            .await
    }

    fn ancestors_of(&self, target_id: &str) -> BTreeSet<String> {
        let mut ancestors = BTreeSet::new();
        if let Ok(fibers) = self.inner.fibers.read() {
            let mut cur = fibers.get(target_id).and_then(|f| f.parent_id.clone());
            while let Some(pid) = cur {
                if !ancestors.insert(pid.clone()) {
                    break;
                }
                cur = fibers.get(&pid).and_then(|f| f.parent_id.clone());
            }
        }
        ancestors
    }

    fn dispose_fiber_by_id<'a>(
        &'a self,
        target_id: &'a str,
        active_chain: &'a mut BTreeSet<String>,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            if !active_chain.insert(target_id.to_string()) {
                return Ok(());
            }

            let ancestors = self.ancestors_of(target_id);

            // Check state and mark Disposing; gather children & provided services without holding locks across await.
            let (realm, provided_services, children) = {
                let mut fibers = self
                    .inner
                    .fibers
                    .write()
                    .map_err(|_| ArahError::Kernel("fibers lock poisoned".into()))?;
                let Some(rec) = fibers.get_mut(target_id) else {
                    active_chain.remove(target_id);
                    return Ok(());
                };
                if rec.state != FiberState::Active {
                    active_chain.remove(target_id);
                    return Ok(());
                }
                rec.state = FiberState::Disposing;
                let realm = rec.realm.clone();
                let provided: Vec<String> = rec.provides.iter().cloned().collect();
                let kids: Vec<String> = fibers
                    .values()
                    .filter(|f| {
                        f.parent_id.as_deref() == Some(target_id) && f.state == FiberState::Active
                    })
                    .map(|f| f.fiber_id.clone())
                    .collect();
                (realm, provided, kids)
            };

            // 1. Dispose non-ancestor consumer fibers that depend on services provided by `target_id`.
            let mut dependent_fibers: Vec<String> = Vec::new();
            if let Ok(consumers_map) = self.inner.service_consumers.read() {
                for svc in &provided_services {
                    if let Some(cset) = consumers_map.get(&(realm.clone(), svc.clone())) {
                        for cid in cset {
                            if cid != target_id
                                && !ancestors.contains(cid)
                                && !active_chain.contains(cid)
                                && !dependent_fibers.contains(cid)
                            {
                                dependent_fibers.push(cid.clone());
                            }
                        }
                    }
                }
            }
            for dep_id in dependent_fibers {
                self.dispose_fiber_by_id(&dep_id, active_chain).await?;
            }

            // 2. Dispose child fibers in reverse order.
            for child_id in children.into_iter().rev() {
                if !active_chain.contains(&child_id) {
                    self.dispose_fiber_by_id(&child_id, active_chain).await?;
                }
            }

            // 3. Run this fiber's own async disposers in strict LIFO order.
            let disposers: Vec<AsyncDisposer> = {
                let mut fibers = self
                    .inner
                    .fibers
                    .write()
                    .map_err(|_| ArahError::Kernel("fibers lock poisoned".into()))?;
                fibers
                    .get_mut(target_id)
                    .map(|rec| std::mem::take(&mut rec.disposers))
                    .unwrap_or_default()
            };

            let mut first_err: Option<ArahError> = None;
            for disp in disposers.into_iter().rev() {
                if let Err(err) = disp().await
                    && first_err.is_none()
                {
                    first_err = Some(err);
                }
            }

            // 4. Unsubscribe events, unregister provided services, and clean consumer edges.
            self.inner.events.unsubscribe_fiber(target_id);
            if let Ok(mut svcs) = self.inner.services.write() {
                for svc in &provided_services {
                    let key = (realm.clone(), svc.clone());
                    if svcs.get(&key).is_some_and(|s| s.owner_fiber == target_id) {
                        svcs.remove(&key);
                    }
                }
            }
            if let Ok(mut consumers_map) = self.inner.service_consumers.write() {
                for set in consumers_map.values_mut() {
                    set.remove(target_id);
                }
            }
            if let Ok(mut fibers) = self.inner.fibers.write()
                && let Some(rec) = fibers.get_mut(target_id)
            {
                rec.state = FiberState::Disposed;
                rec.provides.clear();
            }

            active_chain.remove(target_id);
            if let Some(err) = first_err {
                return Err(err);
            }
            Ok(())
        })
    }

    /// Returns any services still registered in `realm` (for verifying zero-leak isolated realms).
    pub fn leaked_services(&self, realm: &str) -> Vec<String> {
        self.inner
            .services
            .read()
            .ok()
            .map(|svcs| {
                svcs.iter()
                    .filter(|((r, _), _)| r == realm)
                    .map(|((_, name), _)| name.clone())
                    .collect()
            })
            .unwrap_or_default()
    }

    pub fn snapshot_fibers(&self) -> Vec<FiberSnapshot> {
        self.inner
            .fibers
            .read()
            .ok()
            .map(|m| {
                m.values()
                    .map(|f| FiberSnapshot {
                        fiber_id: f.fiber_id.clone(),
                        parent_id: f.parent_id.clone(),
                        realm: f.realm.clone(),
                        state: f.state,
                        provides: f.provides.iter().cloned().collect(),
                        consumes: f.consumes.iter().cloned().collect(),
                        disposer_count: f.disposers.len(),
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    pub fn list_services(&self) -> BTreeMap<String, Vec<String>> {
        let mut by_realm: BTreeMap<String, Vec<String>> = BTreeMap::new();
        if let Ok(svcs) = self.inner.services.read() {
            for (realm, name) in svcs.keys() {
                by_realm
                    .entry(realm.clone())
                    .or_default()
                    .push(name.clone());
            }
        }
        by_realm
    }
}
