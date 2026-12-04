//! `arah-kernel`: Spatiotemporal plugin microkernel with bidirectional `Scope`,
//! 5-mode `EventBus`, LIFO async `Fiber` teardown barriers, realm `isolate()`,
//! topological `PluginLoader`, and multi-language external plugin scaffolder.

pub mod context;
pub mod events;
pub mod registry;
pub mod scaffold;
pub mod scope;

pub use context::{AsyncDisposer, FiberSnapshot, FiberState, KernelContext};
pub use events::{BoxFuture, EventBus, EventHandler, WaterfallDecision, WaterfallHandler};
pub use registry::{InspectionReport, Plugin, PluginLoader};
pub use scaffold::{PluginLanguage, scaffold_plugin};
pub use scope::Scope;

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use arah_config::Config;
    use arah_types::{ArahError, PluginManifest, Result};
    use async_trait::async_trait;
    use tempfile::TempDir;

    use super::*;

    #[tokio::test]
    async fn lifo_disposers_and_three_hop_teardown_barriers() {
        let root = KernelContext::new_root();
        let order = Arc::new(Mutex::new(Vec::<String>::new()));

        let f_a = root.fork("A", vec![]).unwrap();
        let f_b = root.fork("B", vec!["svc_a".into()]).unwrap();
        let f_c = root.fork("C", vec!["svc_b".into()]).unwrap();

        f_a.provide("svc_a", Arc::new(10_u32)).unwrap();
        let _ = f_b.require::<u32>("svc_a", true).unwrap();
        f_b.provide("svc_b", Arc::new(20_u32)).unwrap();
        let _ = f_c.require::<u32>("svc_b", true).unwrap();

        for (fiber, label) in [(&f_a, "A1"), (&f_a, "A2"), (&f_b, "B1"), (&f_c, "C1")] {
            let log = Arc::clone(&order);
            let lbl = label.to_string();
            fiber
                .on_dispose(Arc::new(move || {
                    let log = Arc::clone(&log);
                    let lbl = lbl.clone();
                    Box::pin(async move {
                        log.lock().unwrap().push(lbl);
                        Ok(())
                    })
                }))
                .unwrap();
        }

        // Disposing A must tear down C -> B -> A2 -> A1 (3-hop barrier + LIFO)
        f_a.dispose().await.unwrap();
        assert_eq!(*order.lock().unwrap(), vec!["C1", "B1", "A2", "A1"]);
    }

    #[tokio::test]
    async fn ancestor_consuming_child_service_does_not_deadlock_on_child_dispose() {
        let root = KernelContext::new_root();
        let child = root.fork("child", vec![]).unwrap();
        child
            .provide("child_svc", Arc::new("alive".to_string()))
            .unwrap();
        // Root (ancestor) consumes child's service!
        let v = root.require::<String>("child_svc", false).unwrap();
        assert_eq!(&*v, "alive");

        // Disposing child must NOT recurse into disposing root or deadlock.
        child.dispose().await.unwrap();
        assert!(!root.has_service("child_svc"));
        let root_snap = root
            .snapshot_fibers()
            .into_iter()
            .find(|f| f.fiber_id == "root")
            .unwrap();
        assert_eq!(root_snap.state, FiberState::Active);
    }

    #[tokio::test]
    async fn isolate_realm_and_leak_check() {
        let root = KernelContext::new_root();
        let iso = root.isolate("iso_plugin", "realm_x", vec![]).unwrap();
        iso.provide("secret_svc", Arc::new(42_usize)).unwrap();
        assert!(!root.has_service("secret_svc"));
        assert_eq!(root.leaked_services("realm_x"), vec!["secret_svc"]);
        iso.dispose().await.unwrap();
        assert!(root.leaked_services("realm_x").is_empty());
    }

    #[tokio::test]
    async fn event_bus_five_modes_and_veto() {
        let bus = EventBus::new();
        bus.on(
            "tick",
            "f1",
            10,
            Arc::new(|v| {
                Box::pin(async move { Ok(serde_json::json!(v["n"].as_i64().unwrap() + 1)) })
            }),
        );
        bus.on(
            "tick",
            "f2",
            20,
            Arc::new(|v| {
                Box::pin(async move { Ok(serde_json::json!(v["n"].as_i64().unwrap() + 2)) })
            }),
        );

        let serial = bus
            .serial("tick", serde_json::json!({"n": 10}))
            .await
            .unwrap();
        assert_eq!(serial, vec![serde_json::json!(11), serde_json::json!(12)]);

        let parallel = bus
            .parallel("tick", serde_json::json!({"n": 10}))
            .await
            .unwrap();
        assert_eq!(parallel, vec![serde_json::json!(11), serde_json::json!(12)]);

        let bailed = bus
            .bail("tick", serde_json::json!({"n": 10}))
            .await
            .unwrap();
        assert_eq!(bailed, Some(serde_json::json!(11)));

        bus.on_waterfall(
            "tool.call",
            "f1",
            1,
            Arc::new(|mut v| {
                Box::pin(async move {
                    v["step1"] = serde_json::json!(true);
                    Ok(WaterfallDecision::Continue(v))
                })
            }),
        );
        bus.on_waterfall(
            "tool.call",
            "f2",
            2,
            Arc::new(|v| {
                Box::pin(async move {
                    Ok(WaterfallDecision::Veto {
                        reason: "blocked by policy".into(),
                        value: v,
                    })
                })
            }),
        );
        let wf = bus
            .waterfall("tool.call", serde_json::json!({}))
            .await
            .unwrap();
        assert!(matches!(wf, WaterfallDecision::Veto { reason, .. } if reason.contains("policy")));
    }

    struct FailingPlugin;

    #[async_trait]
    impl Plugin for FailingPlugin {
        fn manifest(&self) -> PluginManifest {
            PluginManifest {
                id: "failing".into(),
                name: "Failing".into(),
                version: "0.1.0".into(),
                description: "fails mid mount".into(),
                requires: vec![],
                optional_requires: vec![],
                provides: vec!["half_svc".into()],
                chains: vec![],
                isolated_services: vec![],
            }
        }

        async fn mount(&self, ctx: &KernelContext, _config: &Config) -> Result<()> {
            ctx.provide("half_svc", Arc::new(99_u8))?;
            Err(ArahError::Kernel("boom mid-mount".into()))
        }
    }

    struct CyclicPlugin {
        id: String,
        req: String,
    }

    #[async_trait]
    impl Plugin for CyclicPlugin {
        fn manifest(&self) -> PluginManifest {
            PluginManifest {
                id: self.id.clone(),
                name: self.id.clone(),
                version: "0.1.0".into(),
                description: "cyclic".into(),
                requires: vec![self.req.clone()],
                optional_requires: vec![],
                provides: vec![],
                chains: vec![],
                isolated_services: vec![],
            }
        }

        async fn mount(&self, _ctx: &KernelContext, _config: &Config) -> Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn loader_rolls_back_partial_mount_and_rejects_cycles() {
        let root = KernelContext::new_root();
        let mut loader = PluginLoader::new(root.clone());
        loader.register(Arc::new(FailingPlugin)).unwrap();
        let res = loader
            .load_selected(&["failing".into()], &Config::default())
            .await;
        assert!(res.is_err());
        assert!(!root.has_service("half_svc"));

        loader
            .register(Arc::new(CyclicPlugin {
                id: "p1".into(),
                req: "p2".into(),
            }))
            .unwrap();
        loader
            .register(Arc::new(CyclicPlugin {
                id: "p2".into(),
                req: "p1".into(),
            }))
            .unwrap();
        let cyc = loader.resolve_order(&["p1".into(), "p2".into()]);
        assert!(cyc.unwrap_err().to_string().contains("circular"));
    }

    #[test]
    fn scaffolder_generates_python_ts_and_rust_plugins() {
        let tmp = TempDir::new().unwrap();
        let py = scaffold_plugin(tmp.path(), "my-metrics", PluginLanguage::Python).unwrap();
        assert!(py.join("plugin.toml").is_file());
        assert!(py.join("plugin.py").is_file());

        let ts = scaffold_plugin(tmp.path(), "ts-tool", PluginLanguage::TypeScript).unwrap();
        assert!(ts.join("plugin.ts").is_file());

        let rs = scaffold_plugin(tmp.path(), "rs-tool", PluginLanguage::Rust).unwrap();
        assert!(rs.join("Cargo.toml").is_file());
        assert!(rs.join("src").join("main.rs").is_file());
    }
}
