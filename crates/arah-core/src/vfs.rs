//! Internal URL VFS (`file://`, `tape://`, `session://`, plus reversible plugin schemes).
//! Fixes relative `file://sub/dir/file.txt` host-recomposition and blocks symlink escapes.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use arah_kernel::BoxFuture;
use arah_tape::TapeStore;
use arah_types::{ArahError, Result};

use crate::edit::{enforce_max_file_size, reject_special_file};
use crate::session::SessionStore;

pub type SchemeHandler = Arc<dyn Fn(String) -> BoxFuture<'static, Result<String>> + Send + Sync>;

pub struct InternalVFS {
    workspace_root: PathBuf,
    tape: Arc<RwLock<TapeStore>>,
    sessions: Arc<RwLock<BTreeMap<String, Arc<RwLock<SessionStore>>>>>,
    active_session_id: RwLock<Option<String>>,
    plugin_schemes: Arc<RwLock<BTreeMap<String, SchemeHandler>>>,
}

impl InternalVFS {
    pub fn new(workspace_root: impl AsRef<Path>, tape: Arc<RwLock<TapeStore>>) -> Self {
        let canon = fs::canonicalize(workspace_root.as_ref())
            .unwrap_or_else(|_| workspace_root.as_ref().to_path_buf());
        Self {
            workspace_root: canon,
            tape,
            sessions: Arc::new(RwLock::new(BTreeMap::new())),
            active_session_id: RwLock::new(None),
            plugin_schemes: Arc::new(RwLock::new(BTreeMap::new())),
        }
    }

    pub fn attach_session(&self, session: Arc<RwLock<SessionStore>>) {
        let maybe_sid = session.read().ok().map(|g| g.session_id().to_string());
        if let Some(sid) = maybe_sid {
            if let Ok(mut map) = self.sessions.write() {
                map.insert(sid.clone(), session);
            }
            if let Ok(mut active) = self.active_session_id.write() {
                *active = Some(sid);
            }
        }
    }

    /// Returns the most recently attached active `SessionStore`, if any.
    pub fn primary_session(&self) -> Option<Arc<RwLock<SessionStore>>> {
        let active_id = self.active_session_id.read().ok().and_then(|g| g.clone());
        let map = self.sessions.read().ok()?;
        if let Some(id) = active_id
            && let Some(sess) = map.get(&id)
        {
            return Some(Arc::clone(sess));
        }
        map.values().last().cloned()
    }

    /// Registers a dynamic plugin URI scheme (e.g. `arah://`, `demotic://`, `metrics://`).
    pub fn register_scheme(&self, scheme: impl Into<String>, handler: SchemeHandler) -> Result<()> {
        let scheme = scheme.into().to_ascii_lowercase();
        if matches!(scheme.as_str(), "file" | "tape" | "session") {
            return Err(ArahError::Security(format!(
                "cannot override built-in VFS scheme '{scheme}://'"
            )));
        }
        let mut map = self
            .plugin_schemes
            .write()
            .map_err(|_| ArahError::Runtime("vfs scheme lock poisoned".into()))?;
        map.insert(scheme, handler);
        Ok(())
    }

    pub fn unregister_scheme(&self, scheme: &str) {
        if let Ok(mut map) = self.plugin_schemes.write() {
            map.remove(&scheme.to_ascii_lowercase());
        }
    }

    pub fn list_schemes(&self) -> Vec<String> {
        let mut out = vec![
            "file".to_string(),
            "session".to_string(),
            "tape".to_string(),
        ];
        if let Ok(map) = self.plugin_schemes.read() {
            out.extend(map.keys().cloned());
        }
        out.sort();
        out
    }

    pub async fn read(&self, uri: &str) -> Result<String> {
        let Some((scheme_raw, rest)) = uri.split_once("://") else {
            return self.read_file_rel(uri);
        };
        let scheme = scheme_raw.to_ascii_lowercase();
        match scheme.as_str() {
            "file" => self.read_file_uri(rest),
            "tape" => self.read_tape_uri(rest),
            "session" => self.read_session_uri(rest),
            other => {
                let handler = self
                    .plugin_schemes
                    .read()
                    .ok()
                    .and_then(|m| m.get(other).cloned())
                    .ok_or_else(|| {
                        ArahError::Runtime(format!("unknown VFS scheme '{other}://' in '{uri}'"))
                    })?;
                handler(uri.to_string()).await
            }
        }
    }

    fn read_file_uri(&self, rest: &str) -> Result<String> {
        // Handle both `file:///abs/path` (starts with `/`) and relative `file://sub/dir/file.txt`
        // (where naive URL parsers split `sub` into host and `/dir/file.txt` into path!).
        self.read_file_rel(rest)
    }

    fn read_file_rel(&self, raw: &str) -> Result<String> {
        let root_raw = crate::swarm::current_workspace_override()
            .unwrap_or_else(|| self.workspace_root.clone());
        let root = fs::canonicalize(&root_raw).unwrap_or(root_raw);
        let p = Path::new(raw);
        let candidate = if p.is_absolute() {
            p.to_path_buf()
        } else {
            root.join(p)
        };
        let canon = fs::canonicalize(&candidate)
            .map_err(|e| ArahError::Runtime(format!("VFS file:// cannot resolve '{raw}': {e}")))?;
        if !canon.starts_with(&root) {
            return Err(ArahError::Security(format!(
                "VFS file:// escape denied: '{raw}' resolves outside '{}'",
                root.display()
            )));
        }
        reject_special_file(&canon)?;
        enforce_max_file_size(&canon)?;
        Ok(fs::read_to_string(&canon)?)
    }

    fn read_tape_uri(&self, uid: &str) -> Result<String> {
        let uid = uid.trim_start_matches('/');
        let store = self
            .tape
            .read()
            .map_err(|_| ArahError::Tape("tape lock poisoned".into()))?;
        if uid.is_empty() || uid == "list" {
            return Ok(serde_json::to_string_pretty(&store.list_entries())?);
        }
        let val = store.get_value(uid)?;
        Ok(serde_json::to_string_pretty(&val)?)
    }

    fn read_session_uri(&self, rest: &str) -> Result<String> {
        let trimmed = rest.trim_matches('/');
        let map = self
            .sessions
            .read()
            .map_err(|_| ArahError::Runtime("sessions lock poisoned".into()))?;
        if let Some(sha) = trimmed.strip_prefix("blob/") {
            for sess in map.values() {
                if let Ok(guard) = sess.read()
                    && let Ok(content) = guard.read_blob(sha)
                {
                    return Ok(content);
                }
            }
            return Err(ArahError::Runtime(format!(
                "session blob '{sha}' not found in any attached session"
            )));
        }
        let sid = trimmed;
        if sid.is_empty() || sid == "list" {
            let ids: Vec<String> = map.keys().cloned().collect();
            return Ok(serde_json::to_string_pretty(&ids)?);
        }
        let sess = map
            .get(sid)
            .ok_or_else(|| ArahError::Runtime(format!("unknown session '{sid}'")))?;
        let guard = sess
            .read()
            .map_err(|_| ArahError::Runtime("session lock poisoned".into()))?;
        let msgs = guard.derive_messages(None)?;
        Ok(serde_json::to_string_pretty(&serde_json::json!({
            "session_id": guard.session_id(),
            "title": guard.title(),
            "messages": msgs,
        }))?)
    }
}
