//! Per-client privacy masks (spec §7.10): for each client SID and volume,
//! the slots that client must not see, kept current with the index.
//!
//! A mask belongs to one [`Volume::generation`]. When the generation
//! changes the mask is recomputed on next use; concurrent searches for the
//! same SID and volume wait for one computation instead of each doing it.
//!
//! Computing a mask has two parts. [`PrivacyMasks::hidden_paths`] reads the
//! machine (registry ProfileList, `$Recycle.Bin` and `Users` listings, the
//! `NTUSER.DAT` scan when the profile list is incomplete) and needs no
//! index, so callers run it before taking any volume lock. Under the
//! volume's read lock, [`PrivacyMasks::mask`] then only marks the slots
//! (`hidden_subtrees`).

use std::collections::HashMap;
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use cari_core::privacy::{PathRules, hidden_subtrees};
use cari_win::HiddenPaths;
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

/// Reads the hide and allow folders of a volume root for a SID from the
/// machine: `cari_win::default_hidden_prefixes` outside tests.
pub type PathsFn = dyn Fn(&str, &str) -> HiddenPaths + Send + Sync;

/// Masks keyed by (client SID, volume number).
pub struct PrivacyMasks {
    slots: Mutex<HashMap<(String, usize), Slot>>,
    paths: Box<PathsFn>,
    /// Masks computed so far.
    computed: AtomicUsize,
}

impl Default for PrivacyMasks {
    fn default() -> Self {
        Self::with_paths(default_paths)
    }
}

/// What a client's mask hides below volume root `root`:
/// `cari_win::default_hidden_prefixes` for `sid`, plus the excluded folders
/// on that volume ([`crate::load::set_exclusions`]), which every client
/// has hidden. On volumes read from the `$MFT` the mask is what keeps
/// excluded folders out of results.
pub fn default_paths(root: &str, sid: &str) -> HiddenPaths {
    let mut p = cari_win::default_hidden_prefixes(root, sid);
    p.hide.extend(
        crate::load::excluded_folders()
            .iter()
            .map(|f| f.display().to_string())
            .filter(|f| crate::load::path_at_or_under(f, root)),
    );
    p
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl PrivacyMasks {
    pub fn new() -> Self {
        Self::default()
    }

    /// Masks whose folders come from `paths` instead of the machine.
    pub fn with_paths(paths: impl Fn(&str, &str) -> HiddenPaths + Send + Sync + 'static) -> Self {
        PrivacyMasks {
            slots: Mutex::new(HashMap::new()),
            paths: Box::new(paths),
            computed: AtomicUsize::new(0),
        }
    }

    /// The folders to hide below volume root `root` from `sid`. Reads the
    /// machine: call it without holding a volume lock.
    pub fn hidden_paths(&self, root: &str, sid: &str) -> HiddenPaths {
        let mut p = (self.paths)(root, sid);
        if p.incomplete {
            // Plan 1 carry: a profile kept outside `Users` may be missing
            // from the hide list, so hide every top-level folder that holds
            // a profile hive, except the client's own.
            p.hide.extend(profile_folders(Path::new(root), &p.allow));
        }
        p
    }

    /// Whether the mask of volume `vol` for `sid` is that of `generation`.
    pub fn is_current(&self, sid: &str, vol: usize, generation: u64) -> bool {
        let slot = lock(&self.slots).get(&key(sid, vol)).map(Arc::clone);
        slot.is_some_and(|s| {
            lock(&s)
                .as_ref()
                .is_some_and(|m| m.generation == generation)
        })
    }

    /// The hidden slots of volume `vol` (whose state is `v`) for `sid`.
    /// May read the machine while the caller holds `v`'s lock; the service
    /// uses [`PrivacyMasks::mask`] with folders read beforehand.
    pub fn get(&self, sid: &str, vol: usize, v: &Volume) -> Arc<FixedBitSet> {
        Arc::clone(&self.mask(sid, vol, v, None).bits)
    }

    /// The mask of volume `vol` (whose state is `v`) for `sid`, computed now
    /// if there is none for `v.generation`, from `paths` (the result of
    /// [`PrivacyMasks::hidden_paths`] for this volume and SID), or from the
    /// machine if `paths` is `None`.
    pub fn mask(
        &self,
        sid: &str,
        vol: usize,
        v: &Volume,
        paths: Option<&HiddenPaths>,
    ) -> Arc<Mask> {
        let slot = Arc::clone(lock(&self.slots).entry(key(sid, vol)).or_default());
        let mut current = lock(&slot);
        if let Some(m) = current.as_ref()
            && m.generation == v.generation
        {
            return Arc::clone(m);
        }
        let read;
        let p = match paths {
            Some(p) => p,
            None => {
                read = self.hidden_paths(&v.index.info().root, sid);
                &read
            }
        };
        let m = Arc::new(Mask {
            generation: v.generation,
            bits: Arc::new(hidden_subtrees(&v.index, &p.hide, &p.allow)),
            rules: Arc::new(PathRules::new(&p.hide, &p.allow)),
        });
        self.computed.fetch_add(1, Ordering::Relaxed);
        *current = Some(Arc::clone(&m));
        m
    }

    /// How many masks have been computed, for tests and diagnostics.
    pub fn computations(&self) -> usize {
        self.computed.load(Ordering::Relaxed)
    }

    /// Forgets every mask, when the set of volumes is replaced.
    pub fn clear(&self) {
        lock(&self.slots).clear();
    }
}

/// SIDs compare case-insensitively.
fn key(sid: &str, vol: usize) -> (String, usize) {
    (sid.to_ascii_uppercase(), vol)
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
