//! Bidirectional scoped values with cycle-safe fallback chains.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, RwLock};

use arah_types::{ArahError, Result};

/// Hierarchical key/value scope with parent inheritance and safe lookup.
#[derive(Debug, Clone)]
pub struct Scope {
    inner: Arc<ScopeNode>,
}

#[derive(Debug)]
struct ScopeNode {
    id: String,
    parent: Option<Arc<ScopeNode>>,
    values: RwLock<BTreeMap<String, serde_json::Value>>,
}

impl Scope {
    pub fn root(id: impl Into<String>) -> Self {
        Self {
            inner: Arc::new(ScopeNode {
                id: id.into(),
                parent: None,
                values: RwLock::new(BTreeMap::new()),
            }),
        }
    }

    pub fn child(&self, id: impl Into<String>) -> Self {
        Self {
            inner: Arc::new(ScopeNode {
                id: id.into(),
                parent: Some(Arc::clone(&self.inner)),
                values: RwLock::new(BTreeMap::new()),
            }),
        }
    }

    pub fn id(&self) -> &str {
        &self.inner.id
    }

    pub fn set(&self, key: impl Into<String>, value: serde_json::Value) -> Result<()> {
        let mut guard = self
            .inner
            .values
            .write()
            .map_err(|_| ArahError::Kernel("scope lock poisoned".into()))?;
        guard.insert(key.into(), value);
        Ok(())
    }

    pub fn get(&self, key: &str) -> Option<serde_json::Value> {
        let mut cur = Some(Arc::clone(&self.inner));
        let mut visited = BTreeSet::new();
        while let Some(node) = cur {
            let ptr = Arc::as_ptr(&node) as usize;
            if !visited.insert(ptr) {
                break;
            }
            if let Ok(guard) = node.values.read()
                && let Some(v) = guard.get(key)
            {
                return Some(v.clone());
            }
            cur = node.parent.clone();
        }
        None
    }

    pub fn snapshot(&self) -> BTreeMap<String, serde_json::Value> {
        let mut chain = Vec::new();
        let mut cur = Some(Arc::clone(&self.inner));
        let mut visited = BTreeSet::new();
        while let Some(node) = cur {
            let ptr = Arc::as_ptr(&node) as usize;
            if !visited.insert(ptr) {
                break;
            }
            chain.push(Arc::clone(&node));
            cur = node.parent.clone();
        }
        let mut out = BTreeMap::new();
        for node in chain.into_iter().rev() {
            if let Ok(guard) = node.values.read() {
                for (k, v) in guard.iter() {
                    out.insert(k.clone(), v.clone());
                }
            }
        }
        out
    }
}
