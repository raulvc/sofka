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
    // Recently visited namespaces per context with their visit times.
    // Bounded to [`MAX_RECENT_NAMESPACES`] namespaces per context and
    // [`MAX_RECORDED_VISITS`] visits per namespace.
    #[serde(
        default,
        skip_serializing_if = "BTreeMap::is_empty",
        with = "recents_format"
    )]
    pub recents: BTreeMap<String, BTreeMap<String, NamespaceVisits>>,
    #[serde(skip)]
    dirty: BTreeMap<String, Arc<AtomicBool>>,
}

impl PartialEq for NamespaceMemory {
    fn eq(&self, other: &Self) -> bool {
        self.contexts == other.contexts && self.recents == other.recents
    }
}

// How many recently visited namespaces each context keeps, in the state
// file and in the switcher alike.
pub const MAX_RECENT_NAMESPACES: usize = 8;

// Visits recorded per namespace for the score: enough to tell a daily
// driver from a one-off without the file growing per switch.
const MAX_RECORDED_VISITS: usize = 10;

// Per-namespace visit history: epoch seconds of recent visits, newest
// first.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NamespaceVisits {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub visits: Vec<i64>,
}

// Mozilla-style frecency buckets, scaled to a namespace switcher: each
// recorded visit scores by its age, and the namespace's score is the sum.
// Visit times are epoch milliseconds, so rapid switches keep their order.
const HOUR: i64 = 3_600_000;

pub fn frecency_score(visits: &[i64], now: i64) -> i64 {
    visits
        .iter()
        .map(|&t| match (now - t).max(0) {
            age if age < 4 * HOUR => 4,
            age if age < 24 * HOUR => 3,
            age if age < 96 * HOUR => 2,
            age if age < 240 * HOUR => 1,
            _ => 0,
        })
        .sum()
}

// Backward compatible shape for the `recents` table: the pre-frecency
// format stored one ordered list of names per context, the current format
// stores visit times per namespace.
mod recents_format {
    use super::{NamespaceVisits, now_secs};
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    use std::collections::BTreeMap;

    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Raw {
        Names(BTreeMap<String, Vec<String>>),
        Timed(BTreeMap<String, BTreeMap<String, NamespaceVisits>>),
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        d: D,
    ) -> Result<BTreeMap<String, BTreeMap<String, NamespaceVisits>>, D::Error> {
        match Raw::deserialize(d)? {
            Raw::Timed(map) => Ok(map),
            Raw::Names(map) => {
                // Each name keeps its list position as its age: the first
                // entry counts as visited now, each following one a minute
                // earlier, so the old newest-first ordering survives the
                // upgrade.
                let now = now_secs();
                Ok(map
                    .into_iter()
                    .map(|(ctx, names)| {
                        let inner = names
                            .into_iter()
                            .enumerate()
                            .map(|(i, name)| {
                                (
                                    name,
                                    NamespaceVisits {
                                        visits: vec![now - 60_000 * i as i64],
                                    },
                                )
                            })
                            .collect();
                        (ctx, inner)
                    })
                    .collect())
            }
        }
    }

    pub fn serialize<S: Serializer>(
        map: &BTreeMap<String, BTreeMap<String, NamespaceVisits>>,
        s: S,
    ) -> Result<S::Ok, S::Error> {
        map.serialize(s)
    }
}

// Epoch seconds for the migration path; the app passes explicit times
// everywhere else so tests stay deterministic.
fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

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

    // Record a visit to `namespace` in `context` at `now`. Returns whether
    // anything changed, so callers can skip the disk write. Empty contexts
    // and namespaces are never recorded.
    pub fn note_recent(&mut self, context: &str, namespace: &str, now: i64) -> bool {
        if context.is_empty() || namespace.is_empty() {
            return false;
        }
        let before = self.recents.get(context).cloned().unwrap_or_default();
        let inner = self.recents.entry(context.to_string()).or_default();
        let visits = inner.entry(namespace.to_string()).or_default();
        visits.visits.insert(0, now);
        visits.visits.truncate(MAX_RECORDED_VISITS);
        // Housekeeping: namespaces whose visits all aged out drop off, and
        // the list keeps only the strongest MAX_RECENT_NAMESPACES.
        inner.retain(|_, v| frecency_score(&v.visits, now) > 0);
        if inner.len() > MAX_RECENT_NAMESPACES {
            let mut ranked: Vec<(String, i64, i64)> = inner
                .iter()
                .map(|(ns, v)| {
                    (
                        ns.clone(),
                        frecency_score(&v.visits, now),
                        v.visits.first().copied().unwrap_or(0),
                    )
                })
                .collect();
            ranked.sort_by(|a, b| b.1.cmp(&a.1).then(b.2.cmp(&a.2)).then(a.0.cmp(&b.0)));
            let keep: std::collections::HashSet<String> = ranked
                .into_iter()
                .take(MAX_RECENT_NAMESPACES)
                .map(|e| e.0)
                .collect();
            inner.retain(|ns, _| keep.contains(ns));
        }
        if self.recents.get(context) == Some(&before) {
            return false;
        }
        self.dirty
            .insert(context.to_string(), Arc::new(AtomicBool::new(false)));
        true
    }

    // Re-key every recorded value after a context rename, so the last pick
    // and the recents follow the new name. Both sides flag as pending: the
    // old key must vanish from the file and the new one must appear.
    pub fn rename_context(&mut self, old: &str, new: &str) {
        if old == new || old.is_empty() || new.is_empty() {
            return;
        }
        if let Some(v) = self.contexts.remove(old) {
            self.contexts.insert(new.to_string(), v);
            self.dirty
                .insert(new.to_string(), Arc::new(AtomicBool::new(false)));
        }
        if let Some(v) = self.recents.remove(old) {
            self.recents.insert(new.to_string(), v);
            self.dirty
                .insert(new.to_string(), Arc::new(AtomicBool::new(false)));
        }
        self.dirty
            .insert(old.to_string(), Arc::new(AtomicBool::new(false)));
    }

    // The recorded recents for `context`, strongest by frecency first.
    // Ties (one visit each, same freshness) keep the newest visit on top.
    pub fn get_recents(&self, context: &str, now: i64) -> Vec<String> {
        let Some(inner) = self.recents.get(context) else {
            return Vec::new();
        };
        let mut ranked: Vec<(String, i64, i64)> = inner
            .iter()
            .map(|(ns, v)| {
                (
                    ns.clone(),
                    frecency_score(&v.visits, now),
                    v.visits.first().copied().unwrap_or(0),
                )
            })
            .collect();
        ranked.sort_by(|a, b| b.1.cmp(&a.1).then(b.2.cmp(&a.2)).then(a.0.cmp(&b.0)));
        ranked.into_iter().map(|e| e.0).collect()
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
    fn frecency_orders_by_frequency_then_recency() {
        let mut m = NamespaceMemory::default();
        let now = 1_800_000_000_000;
        let hour = 3_600_000;
        // payments: three visits yesterday (score 9); scratch: one just now
        // (4). Frequency beats raw recency.
        m.note_recent("prod", "payments", now - 27 * hour);
        m.note_recent("prod", "payments", now - 26 * hour);
        m.note_recent("prod", "payments", now - 25 * hour);
        m.note_recent("prod", "scratch", now);
        assert_eq!(m.get_recents("prod", now), ["payments", "scratch"]);

        // Two more visits today lift scratch above the daily driver.
        m.note_recent("prod", "scratch", now);
        m.note_recent("prod", "scratch", now);
        assert_eq!(m.get_recents("prod", now), ["scratch", "payments"]);
        assert!(!m.note_recent("", "scratch", now), "empty context skipped");
        assert!(!m.note_recent("prod", "", now), "empty namespace skipped");

        let dir = scratch("recents-roundtrip");
        let path = dir.join("namespaces.toml");
        m.save(&path).unwrap();
        let loaded = NamespaceMemory::load(&path);
        assert_eq!(loaded.get_recents("prod", now), m.get_recents("prod", now));
    }

    #[test]
    fn stale_visits_drop_out_and_the_list_stays_bounded() {
        let mut m = NamespaceMemory::default();
        let now = 1_800_000_000_000;
        let day = 24 * 3_600_000;
        // Twelve namespaces, one visit each, spaced a day apart.
        for i in 0..12 {
            m.note_recent("prod", &format!("ns-{i:02}"), now - i * day);
        }
        let recents = m.get_recents("prod", now);
        assert_eq!(recents.len(), MAX_RECENT_NAMESPACES);
        // ns-11 sits eleven days back: past the last bucket, dropped.
        assert!(!recents.contains(&"ns-11".to_string()));
        assert_eq!(recents[0], "ns-00");
    }

    #[test]
    fn pre_frecency_files_keep_their_ordering() {
        let dir = scratch("recents-migration");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("namespaces.toml");
        std::fs::write(
            &path,
            "[recents]\nprod = [\"gamma\", \"beta\", \"alpha\"]\n",
        )
        .unwrap();
        let m = NamespaceMemory::load(&path);
        let now = 1_800_000_000;
        assert_eq!(
            m.get_recents("prod", now),
            ["gamma".to_string(), "beta".into(), "alpha".into()]
        );
    }

    #[test]
    fn contexts_only_save_keeps_recorded_recents() {
        let dir = scratch("recents-merge");
        let path = dir.join("namespaces.toml");
        let mut noted = NamespaceMemory::default();
        let now = 1_800_000_000;
        assert!(noted.note_recent("prod", "payments", now));
        noted.save(&path).unwrap();
        // A later session records only the last pick; the merge must not
        // wipe the recents that earlier sessions wrote.
        let mut picker = NamespaceMemory::load(&path);
        assert!(picker.set("prod", "checkout"));
        picker.save(&path).unwrap();
        let loaded = NamespaceMemory::load(&path);
        assert_eq!(loaded.get_recents("prod", now), ["payments"]);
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
