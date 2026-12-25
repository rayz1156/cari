//! Per-client privacy masks (spec §7.10): for each client SID and volume,
//! the slots that client must not see, kept current with the index.
//!
//! A mask belongs to one [`Volume::generation`]. When the generation
//! changes the mask is recomputed on next use; concurrent searches for the
//! same SID and volume wait for one computation instead of each doing it.
//! Between a change to the index and the bump of its generation, slots
//! added since the mask was computed lie beyond its length and count as
//! hidden (`cari_core::search` fails closed), and moved folders are caught
//! by the per-row path check that uses [`Mask::rules`].

use std::collections::HashMap;
use std::io;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use cari_core::privacy::{PathRules, hidden_subtrees};
use fixedbitset::FixedBitSet;

use crate::service::Volume;

/// One client's mask of one volume.
pub struct Mask {
    /// The [`Volume::generation`] it was computed for.
    pub generation: u64,
    /// Hidden slots; slots at or beyond its length are hidden too.
    pub bits: Arc<FixedBitSet>,
    /// The hide and allow rules the bits were computed from, to check one
    /// full path.
    pub rules: Arc<PathRules>,
}

/// One mask slot, locked while its mask is being computed.
type Slot = Arc<Mutex<Option<Arc<Mask>>>>;

/// Masks keyed by (client SID, volume number).
#[derive(Default)]
pub struct PrivacyMasks {
    slots: Mutex<HashMap<(String, usize), Slot>>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl PrivacyMasks {
    pub fn new() -> Self {
        Self::default()
    }

    /// The hidden slots of volume `vol` (whose state is `v`) for `sid`.
    pub fn get(&self, sid: &str, vol: usize, v: &Volume) -> Arc<FixedBitSet> {
        Arc::clone(&self.mask(sid, vol, v).bits)
    }

    /// The mask of volume `vol` (whose state is `v`) for `sid`, computed now
    /// if there is none for `v.generation`.
    pub fn mask(&self, sid: &str, vol: usize, v: &Volume) -> Arc<Mask> {
        let key = (sid.to_ascii_uppercase(), vol);
        let slot = Arc::clone(lock(&self.slots).entry(key).or_default());
        let mut current = lock(&slot);
        if let Some(m) = current.as_ref()
            && m.generation == v.generation
        {
            return Arc::clone(m);
        }
        let m = Arc::new(compute(sid, v));
        *current = Some(Arc::clone(&m));
        m
    }

    /// Forgets every mask, when the set of volumes is replaced.
    pub fn clear(&self) {
        lock(&self.slots).clear();
    }
}

/// The mask of `v` for `sid`, from the machine's current state.
fn compute(sid: &str, v: &Volume) -> Mask {
    let root = &v.index.info().root;
    let mut p = cari_win::default_hidden_prefixes(root, sid);
    if p.incomplete {
        // Plan 1 carry: a profile kept outside `Users` may be missing from
        // the hide list, so hide every top-level folder that holds a
        // profile hive, except the client's own.
        p.hide.extend(profile_folders(Path::new(root), &p.allow));
    }
    Mask {
        generation: v.generation,
        bits: Arc::new(hidden_subtrees(&v.index, &p.hide, &p.allow)),
        rules: Arc::new(PathRules::new(&p.hide, &p.allow)),
    }
}

/// The top-level folders of `root` (lowercased, no trailing backslash) that
/// may be someone's profile: they hold `NTUSER.DAT`, or whether they do
/// cannot be told. Folders in `allow` (the client's own) are left out. If
/// `root` cannot be listed, the root itself, so that only `allow` stays
/// visible.
fn profile_folders(root: &Path, allow: &[String]) -> Vec<String> {
    let folded = |p: &Path| {
        p.to_string_lossy()
            .to_lowercase()
            .trim_end_matches('\\')
            .to_string()
    };
    let entries = match std::fs::read_dir(root) {
        Ok(e) => e,
        Err(_) => return vec![folded(root)],
    };
    let mut out = Vec::new();
    for entry in entries {
        let Ok(entry) = entry else {
            return vec![folded(root)];
        };
        if !entry.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let dir = entry.path();
        let maybe_profile = match std::fs::symlink_metadata(dir.join("NTUSER.DAT")) {
            Ok(_) => true,
            Err(e) => e.kind() != io::ErrorKind::NotFound,
        };
        let name = folded(&dir);
        if maybe_profile && !allow.contains(&name) {
            out.push(name);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_folders_are_those_with_a_hive_except_own() {
        let root = std::env::temp_dir().join(format!("cari-hive-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for (dir, hive) in [("Siti", true), ("Data", false), ("Saya", true)] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
            if hive {
                std::fs::write(root.join(dir).join("NTUSER.DAT"), b"x").unwrap();
            }
        }
        std::fs::write(root.join("NTUSER.DAT"), b"not a folder").unwrap();
        let base = root.to_string_lossy().to_lowercase();
        let own = format!("{base}\\saya");
        let got = profile_folders(&root, std::slice::from_ref(&own));
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(got, [format!("{base}\\siti")]);
    }

    #[test]
    fn unlistable_root_hides_the_root() {
        let root = std::env::temp_dir().join(format!("cari-hive-missing-{}", std::process::id()));
        let got = profile_folders(&root, &[]);
        assert_eq!(got, [root.to_string_lossy().to_lowercase()]);
    }
}
