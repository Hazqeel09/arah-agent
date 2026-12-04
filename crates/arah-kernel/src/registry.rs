//! `Plugin` trait, topological `PluginLoader` (with circular dependency detection &
//! rollback on partial mount failure), and `RuntimeInspector`.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use arah_config::Config;
use arah_types::{ArahError, ChainDeclaration, PluginManifest, Result};

use crate::context::{FiberSnapshot, KernelContext};

/// Core trait implemented by every built-in and external plugin in `arah-agent`.
/// No plugin holds privileged access over the microkernel; every capability mounts
/// through its assigned child [`KernelContext`] fiber.
#[async_trait]
pub trait Plugin: Send + Sync {
    fn manifest(&self) -> PluginManifest;

    fn chains(&self) -> Vec<ChainDeclaration> {
        Vec::new()
    }

    async fn mount(&self, ctx: &KernelContext, config: &Config) -> Result<()>;

    async fn unmount(&self, _ctx: &KernelContext) -> Result<()> {
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InspectionReport {
    pub loaded_plugins: Vec<PluginManifest>,
    pub chains: Vec<ChainDeclaration>,
    pub fibers: Vec<FiberSnapshot>,
    pub services_by_realm: BTreeMap<String, Vec<String>>,
    pub event_listeners: BTreeMap<String, usize>,
}

/// Manages plugin registration, topological ordering, atomic rollback on mount error,
/// unloading, and runtime inspection.
pub struct PluginLoader {
    root: KernelContext,
    registered: BTreeMap<String, Arc<dyn Plugin>>,
    loaded_order: Vec<String>,
    plugin_fibers: BTreeMap<String, KernelContext>,
}

impl PluginLoader {
    pub fn new(root: KernelContext) -> Self {
        Self {
            root,
            registered: BTreeMap::new(),
            loaded_order: Vec::new(),
            plugin_fibers: BTreeMap::new(),
        }
    }

    pub fn root(&self) -> &KernelContext {
        &self.root
    }

    pub fn register(&mut self, plugin: Arc<dyn Plugin>) -> Result<()> {
        let id = plugin.manifest().id;
        if id.trim().is_empty() {
            return Err(ArahError::Kernel("plugin id must not be empty".into()));
        }
        if self.registered.contains_key(&id) {
            return Err(ArahError::Kernel(format!(
                "plugin '{id}' is already registered"
            )));
        }
        self.registered.insert(id, plugin);
        Ok(())
    }

    /// Computes a deterministic topological mount order for `selected_ids` using
    /// `provides` / `requires` / `optional_requires` edges. Fails on missing hard
    /// requirements or dependency cycles.
    pub fn resolve_order(&self, selected_ids: &[String]) -> Result<Vec<String>> {
        let selected: BTreeSet<String> = selected_ids.iter().cloned().collect();
        for id in &selected {
            if !self.registered.contains_key(id) {
                return Err(ArahError::Kernel(format!(
                    "requested plugin '{id}' is not registered"
                )));
            }
        }

        // Map service_name -> provider plugin id (within selected set)
        let mut service_owner: BTreeMap<String, String> = BTreeMap::new();
        for id in &selected {
            let m = self.registered[id].manifest();
            for svc in m.provides {
                service_owner.insert(svc, id.clone());
            }
        }

        // Build DAG: provider -> consumer
        let mut adj: BTreeMap<String, BTreeSet<String>> = selected
            .iter()
            .map(|id| (id.clone(), BTreeSet::new()))
            .collect();
        let mut indeg: BTreeMap<String, usize> =
            selected.iter().map(|id| (id.clone(), 0)).collect();

        for id in &selected {
            let m = self.registered[id].manifest();
            for req in &m.requires {
                let provider = if selected.contains(req) {
                    Some(req.clone())
                } else {
                    service_owner.get(req).cloned()
                };
                match provider {
                    Some(prov) if prov != *id => {
                        if adj.get_mut(&prov).expect("prov").insert(id.clone()) {
                            *indeg.get_mut(id).expect("id") += 1;
                        }
                    }
                    Some(_) => {}
                    None => {
                        if !self.root.has_service(req) {
                            return Err(ArahError::Kernel(format!(
                                "plugin '{id}' requires missing dependency/service '{req}'"
                            )));
                        }
                    }
                }
            }
            for opt in &m.optional_requires {
                let provider = if selected.contains(opt) {
                    Some(opt.clone())
                } else {
                    service_owner.get(opt).cloned()
                };
                if let Some(prov) = provider
                    && prov != *id
                    && adj.get_mut(&prov).expect("prov").insert(id.clone())
                {
                    *indeg.get_mut(id).expect("id") += 1;
                }
            }
        }

        let mut q: VecDeque<String> = indeg
            .iter()
            .filter(|(_, d)| **d == 0)
            .map(|(k, _)| k.clone())
            .collect();
        let mut order = Vec::with_capacity(selected.len());
        while let Some(cur) = q.pop_front() {
            order.push(cur.clone());
            if let Some(nexts) = adj.get(&cur) {
                for nxt in nexts {
                    let d = indeg.get_mut(nxt).expect("nxt");
                    *d -= 1;
                    if *d == 0 {
                        q.push_back(nxt.clone());
                    }
                }
            }
        }

        if order.len() != selected.len() {
            let done: BTreeSet<&String> = order.iter().collect();
            let cyclic: Vec<String> = selected
                .iter()
                .filter(|id| !done.contains(id))
                .cloned()
                .collect();
            return Err(ArahError::Kernel(format!(
                "circular plugin dependency detected among {cyclic:?}"
            )));
        }

        Ok(order)
    }

    /// Loads `selected_ids` in topological order. If any plugin fails during `mount()`,
    /// its partially-mounted fiber is immediately disposed cleanly (no leaked services/disposers).
    pub async fn load_selected(
        &mut self,
        selected_ids: &[String],
        config: &Config,
    ) -> Result<Vec<String>> {
        let order = self.resolve_order(selected_ids)?;
        let mut mounted = Vec::new();
        for id in order {
            if self.plugin_fibers.contains_key(&id) {
                continue;
            }
            let plugin = Arc::clone(&self.registered[&id]);
            let manifest = plugin.manifest();
            let fiber_id = format!("plugin:{id}");
            let mut declared = manifest.requires.clone();
            declared.extend(manifest.optional_requires.clone());
            let fiber_ctx = self.root.fork(&fiber_id, declared)?;
            if let Err(err) = plugin.mount(&fiber_ctx, config).await {
                let _ = fiber_ctx.dispose().await;
                return Err(ArahError::Kernel(format!(
                    "plugin '{id}' failed to mount (rolled back cleanly): {err}"
                )));
            }
            self.plugin_fibers.insert(id.clone(), fiber_ctx);
            self.loaded_order.push(id.clone());
            mounted.push(id);
        }
        Ok(mounted)
    }

    /// Unloads a plugin and disposes its fiber (triggering non-ancestor teardown barriers).
    pub async fn unload(&mut self, plugin_id: &str) -> Result<()> {
        if let Some(fiber_ctx) = self.plugin_fibers.remove(plugin_id) {
            if let Some(plugin) = self.registered.get(plugin_id) {
                let _ = plugin.unmount(&fiber_ctx).await;
            }
            fiber_ctx.dispose().await?;
            self.loaded_order.retain(|id| id != plugin_id);
        }
        Ok(())
    }

    /// Unloads all mounted plugins in reverse load order.
    pub async fn shutdown_all(&mut self) -> Result<()> {
        let order: Vec<String> = self.loaded_order.iter().rev().cloned().collect();
        for id in order {
            self.unload(&id).await?;
        }
        self.root.dispose().await
    }

    pub fn loaded_plugins(&self) -> Vec<String> {
        self.loaded_order.clone()
    }

    pub fn inspect(&self) -> InspectionReport {
        let mut loaded_plugins = Vec::new();
        let mut chains = Vec::new();
        for id in &self.loaded_order {
            if let Some(p) = self.registered.get(id) {
                loaded_plugins.push(p.manifest());
                chains.extend(p.chains());
            }
        }
        InspectionReport {
            loaded_plugins,
            chains,
            fibers: self.root.snapshot_fibers(),
            services_by_realm: self.root.list_services(),
            event_listeners: self.root.events().listener_counts(),
        }
    }
}
