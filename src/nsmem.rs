// Remembered namespace per context, persisted across restarts.
//
// Picking a namespace (`n`, `0`, `:ns`, `:<kind> <ns>`) records the choice
// for the active context in `<state-dir>/namespaces.toml`, so the next
// for the active context in `<state-dir>/namespaces.toml`, so the next
// launch — and the next `:ctx` switch back — lands where you left off. The
// same file keeps each context's recently visited namespaces (newest
// first), so the `H` modal survives a restart. Like sort memory, this is a
// separate state file: sofka never rewrites the user's config, and
// `default_namespace` there stays the fallback for a context with no
// remembered pick. `-n`/`-A` on the CLI always win.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use serde::{Deserialize, Serialize};

const ALL: &str = "all";

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct NamespaceMemory {
    pub contexts: BTreeMap<String, String>,
    // Recently visited namespaces per context, newest first. Bounded to
    // [`MAX_RECENT_NAMESPACES`] entries.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub recents: BTreeMap<String, Vec<String>>,
    #[serde(skip)]
    dirty: BTreeMap<String, Arc<AtomicBool>>,
}

impl PartialEq for NamespaceMemory {
    fn eq(&self, other: &Self) -> bool {
        self.contexts == other.contexts && self.recents == other.recents
    }
}

// How many recently visited namespaces each context keeps, in the session
// deque and in the state file alike.
pub const MAX_RECENT_NAMESPACES: usize = 8;

impl NamespaceMemory {
    pub fn default_path() -> PathBuf {
        crate::diagnostics::state_dir().join("namespaces.toml")
    }

    fn try_load(path: &Path) -> Result<Self, String> {
        match std::fs::read_to_string(path) {
            Ok(text) => {
                toml::from_str(&text).map_err(|e| format!("parsing {}: {e}", path.display()))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(format!("reading {}: {e}", path.display())),
        }
    }

    pub fn load(path: &Path) -> Self {
        Self::try_load(path).unwrap_or_default()
    }

    pub fn save(&self, path: &Path) -> Result<(), String> {
        let mut merged = Self::try_load(path)?;
        merged.merge_pending(self);
        let text = toml::to_string(&merged).map_err(|e| e.to_string())?;
        crate::atomicfile::write_private(path, &text)?;
        for saved in self.dirty.values() {
            saved.store(true, Ordering::Relaxed);
        }
        Ok(())
    }

    // Apply newer pending changes without losing earlier pending keys.
    // Recents only ever overwrite when the newer snapshot carries them, so
    // a contexts-only save cannot wipe recorded history.
    pub(crate) fn merge_pending(&mut self, newer: &Self) {
        for (key, saved) in &newer.dirty {
            if saved.load(Ordering::Relaxed) {
                continue;
            }
            match newer.contexts.get(key) {
                Some(value) => self.contexts.insert(key.clone(), value.clone()),
                None => self.contexts.remove(key),
            };
            if let Some(value) = newer.recents.get(key) {
                self.recents.insert(key.clone(), value.clone());
            }
            self.dirty.insert(key.clone(), Arc::clone(saved));
        }
    }

    pub fn snapshot(&mut self) -> Self {
        self.dirty.retain(|_, saved| !saved.load(Ordering::Relaxed));
        self.clone()
    }

    pub fn set(&mut self, context: &str, namespace: &str) -> bool {
        if context.is_empty() {
            return false;
        }
        let value = if namespace.is_empty() {
            ALL.to_string()
        } else {
            namespace.to_string()
        };
        if self.contexts.get(context) == Some(&value) {
            return false;
        }
        self.contexts.insert(context.to_string(), value);
        self.dirty
            .insert(context.to_string(), Arc::new(AtomicBool::new(false)));
        true
    }

    // Record `namespace` at the front of `context`'s recents (deduped,
    // bounded). Returns whether anything changed, so callers can skip the
    // disk write. Empty contexts and namespaces are never recorded.
    pub fn note_recent(&mut self, context: &str, namespace: &str) -> bool {
        if context.is_empty() || namespace.is_empty() {
            return false;
        }
        let ns = namespace.to_string();
        let mut list = self.recents.get(context).cloned().unwrap_or_default();
        list.retain(|r| r != &ns);
        list.insert(0, ns);
        list.truncate(MAX_RECENT_NAMESPACES);
        if self.recents.get(context) == Some(&list) {
            return false;
        }
        self.recents.insert(context.to_string(), list);
        self.dirty
            .insert(context.to_string(), Arc::new(AtomicBool::new(false)));
        true
    }

    // The recorded recents for `context`, newest first.
    pub fn get_recents(&self, context: &str) -> Vec<String> {
        self.recents.get(context).cloned().unwrap_or_default()
    }

    // The remembered namespace for `context`, if any; the empty string means
    // all namespaces. Accepts the same `all`/`*` spellings the palette does.
    pub fn get(&self, context: &str) -> Option<String> {
        let v = self.contexts.get(context)?.trim();
        Some(match v {
            "" | "all" | "*" | "<all>" => String::new(),
            ns => ns.to_string(),
        })
    }
}

pub fn resolve_namespace(
    explicit: Option<String>,
    prefer_context_namespace: bool,
    context_namespace: Option<&str>,
    saved: Option<String>,
    configured: Option<&str>,
    fallback: &str,
) -> String {
    explicit
        .or_else(|| {
            prefer_context_namespace
                .then_some(context_namespace)
                .flatten()
                .map(str::to_owned)
        })
        .or(saved)
        .or_else(|| configured.map(str::to_owned))
        .unwrap_or_else(|| fallback.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("sofka-nsmem-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn two_processes_keep_each_others_contexts() {
        let dir = scratch("two-processes");
        let path = dir.join("namespaces.toml");
        let mut a = NamespaceMemory::load(&path);
        let mut b = NamespaceMemory::load(&path);
        a.set("prod", "payments");
        a.snapshot().save(&path).unwrap();
        b.set("staging", "web");
        b.snapshot().save(&path).unwrap();
        let saved = NamespaceMemory::load(&path);
        assert_eq!(saved.get("prod"), Some("payments".into()));
        assert_eq!(saved.get("staging"), Some("web".into()));
        assert!(saved.dirty.is_empty());
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "[contexts]\nprod = \"payments\"\nstaging = \"web\"\n"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_later_writer_wins_for_the_same_context() {
        let dir = scratch("same-context");
        let path = dir.join("namespaces.toml");
        let mut a = NamespaceMemory::load(&path);
        let mut b = NamespaceMemory::load(&path);
        a.set("prod", "payments");
        b.set("prod", "web");
        a.snapshot().save(&path).unwrap();
        b.snapshot().save(&path).unwrap();
        assert_eq!(NamespaceMemory::load(&path).get("prod"), Some("web".into()));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn successful_save_clears_the_pending_changes() {
        let dir = scratch("snapshot");
        let path = dir.join("namespaces.toml");
        let mut a = NamespaceMemory::load(&path);
        a.set("prod", "payments");
        a.snapshot().save(&path).unwrap();
        let mut b = NamespaceMemory::load(&path);
        b.set("prod", "web");
        b.snapshot().save(&path).unwrap();
        assert!(!a.set("prod", "payments"));
        a.snapshot().save(&path).unwrap();
        assert_eq!(NamespaceMemory::load(&path).get("prod"), Some("web".into()));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn older_save_does_not_acknowledge_a_newer_edit() {
        let dir = scratch("older-save");
        let path = dir.join("namespaces.toml");
        let mut memory = NamespaceMemory::default();
        memory.set("prod", "payments");
        let older = memory.snapshot();
        memory.set("prod", "web");
        memory.set("prod", "payments");
        older.save(&path).unwrap();

        let mut external = NamespaceMemory::load(&path);
        external.set("prod", "external");
        external.save(&path).unwrap();
        memory.snapshot().save(&path).unwrap();
        assert_eq!(
            NamespaceMemory::load(&path).get("prod"),
            Some("payments".into())
        );
        assert!(memory.snapshot().dirty.is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn namespace_precedence_keeps_explicit_and_saved_all_namespaces() {
        for explicit in [Some("chosen"), Some("")] {
            assert_eq!(
                resolve_namespace(
                    explicit.map(str::to_owned),
                    true,
                    Some("Y"),
                    Some("X".into()),
                    Some("configured"),
                    "default"
                ),
                explicit.unwrap()
            );
        }
        assert_eq!(
            resolve_namespace(
                None,
                false,
                Some("Y"),
                Some("X".into()),
                Some("configured"),
                "default"
            ),
            "X"
        );
        assert_eq!(
            resolve_namespace(
                None,
                true,
                Some("Y"),
                Some("X".into()),
                Some("configured"),
                "default"
            ),
            "Y"
        );
        assert_eq!(
            resolve_namespace(
                None,
                true,
                None,
                Some(String::new()),
                Some("configured"),
                "default"
            ),
            ""
        );
        assert_eq!(
            resolve_namespace(None, true, None, None, None, "default"),
            "default"
        );
    }

    #[test]
    fn note_recent_dedupes_bounds_and_persists() {
        let mut m = NamespaceMemory::default();
        assert!(m.note_recent("prod", "payments"));
        assert!(m.note_recent("prod", "checkout"));
        assert!(m.note_recent("prod", "payments"));
        assert_eq!(m.get_recents("prod"), ["payments", "checkout"]);
        assert!(
            !m.note_recent("prod", "payments"),
            "unchanged reports no change"
        );
        assert!(
            !m.note_recent("", "payments"),
            "empty context is not recorded"
        );
        assert!(
            !m.note_recent("prod", ""),
            "empty namespace is not recorded"
        );

        for i in 0..12 {
            m.note_recent("prod", &format!("ns-{i}"));
        }
        assert_eq!(m.get_recents("prod").len(), MAX_RECENT_NAMESPACES);
        assert_eq!(m.get_recents("prod")[0], "ns-11");

        let dir = scratch("recents-roundtrip");
        let path = dir.join("namespaces.toml");
        m.save(&path).unwrap();
        let loaded = NamespaceMemory::load(&path);
        assert_eq!(loaded.get_recents("prod"), m.get_recents("prod"));
    }

    #[test]
    fn contexts_only_save_keeps_recorded_recents() {
        let dir = scratch("recents-merge");
        let path = dir.join("namespaces.toml");
        let mut noted = NamespaceMemory::default();
        assert!(noted.note_recent("prod", "payments"));
        noted.save(&path).unwrap();
        // A later session records only the last pick; the merge must not
        // wipe the recents that earlier sessions wrote.
        let mut picker = NamespaceMemory::load(&path);
        assert!(picker.set("prod", "checkout"));
        picker.save(&path).unwrap();
        let loaded = NamespaceMemory::load(&path);
        assert_eq!(loaded.get_recents("prod"), ["payments"]);
        assert_eq!(loaded.get("prod"), Some("checkout".into()));
    }

    #[test]
    fn set_get_roundtrip() {
        let mut m = NamespaceMemory::default();
        assert!(m.set("prod", "payments"));
        assert!(m.set("staging", ""));
        assert!(
            !m.set("prod", "payments"),
            "unchanged pick reports no change"
        );
        assert!(m.set("prod", "checkout"));
        assert_eq!(m.get("prod"), Some("checkout".into()));
        assert_eq!(m.get("staging"), Some(String::new()));
        assert_eq!(m.get("dev"), None);
        assert_eq!(m.contexts.get("staging").map(String::as_str), Some("all"));
    }

    #[test]
    fn empty_context_is_not_recorded() {
        let mut m = NamespaceMemory::default();
        assert!(!m.set("", "payments"));
        assert!(m.contexts.is_empty());
    }

    #[test]
    fn get_parses_hand_edited_specs() {
        let mut m = NamespaceMemory::default();
        m.contexts.insert("a".into(), "*".into());
        m.contexts.insert("b".into(), " <all> ".into());
        m.contexts.insert("c".into(), " kube-system ".into());
        assert_eq!(m.get("a"), Some(String::new()));
        assert_eq!(m.get("b"), Some(String::new()));
        assert_eq!(m.get("c"), Some("kube-system".into()));
    }

    #[test]
    fn save_load_roundtrip() {
        let dir = std::env::temp_dir().join(format!("sofka-nsmem-{}", std::process::id()));
        let path = dir.join("namespaces.toml");
        let mut m = NamespaceMemory::default();
        m.set("prod", "payments");
        m.set("staging", "");
        m.save(&path).unwrap();
        assert_eq!(NamespaceMemory::load(&path), m);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_missing_or_garbage_is_empty() {
        assert_eq!(
            NamespaceMemory::load(Path::new("/nonexistent/namespaces.toml")),
            NamespaceMemory::default()
        );
    }

    #[test]
    fn save_refuses_to_overwrite_corrupt_state_file() {
        let dir = scratch("corrupt");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("namespaces.toml");
        let broken = "[contexts\nprod = \"payments\"\n";
        std::fs::write(&path, broken).unwrap();

        assert_eq!(NamespaceMemory::load(&path), NamespaceMemory::default());
        let mut mem = NamespaceMemory::load(&path);
        mem.set("staging", "web");
        let err = mem.snapshot().save(&path).unwrap_err();
        assert!(err.contains("parsing"), "{err}");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            broken,
            "corrupt file must be preserved untouched"
        );
        assert!(
            !mem.snapshot().dirty.is_empty(),
            "failed save must not mark pending edits as persisted"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
