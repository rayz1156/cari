//! Per-client privacy masks (spec §7.10): for each client SID and volume,
//! the slots that client must not see, kept current with the index.
//!
//! A mask belongs to one [`Volume::generation`]. When the generation
//! changes the mask is brought up to date on next use; concurrent searches
//! for the same SID and volume wait for one computation instead of each
//! doing it. Live writes mostly add entries (always in new slots), so when
//! the index object, the folders to hide and [`VolumeIndex::relinks`] are
//! all unchanged, the old bits are kept and only the new slots are worked
//! out ([`extend_hidden_subtrees`]); otherwise the whole mask is recomputed
//! (O(n) in the slots).
//!
//! [`VolumeIndex::relinks`]: cari_core::VolumeIndex::relinks
//!
//! Computing a mask has two parts. [`PrivacyMasks::hidden_paths`] reads the
//! machine (registry ProfileList, `$Recycle.Bin` and `Users` listings, the
//! `NTUSER.DAT` scan when the profile list is incomplete) and needs no
//! index, so callers run it before taking any volume lock. Under the
//! volume's read lock, [`PrivacyMasks::mask`] then only marks the slots
//! (`hidden_subtrees`).

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use cari_core::privacy::{PathRules, extend_hidden_subtrees, hidden_subtrees};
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
    /// The folders the rules came from.
    pub paths: Arc<HiddenPaths>,
    /// The [`Volume::index_id`] and [`VolumeIndex::relinks`] of the index
    /// the bits describe.
    ///
    /// [`VolumeIndex::relinks`]: cari_core::VolumeIndex::relinks
    pub index_id: u64,
    pub relinks: u64,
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
    /// Masks computed so far, in full or extended.
    computed: AtomicUsize,
    /// Of those, the ones extended from the previous mask.
    extended: AtomicUsize,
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
            extended: AtomicUsize::new(0),
        }
    }

    /// The folders to hide below volume root `root` from `sid`. Reads the
    /// machine: call it without holding a volume lock.
    pub fn hidden_paths(&self, root: &str, sid: &str) -> HiddenPaths {
        (self.paths)(root, sid)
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
                read = self.hidden_paths(&v.index().info().root, sid);
                &read
            }
        };
        let relinks = v.index().relinks();
        let extendable = current.as_ref().filter(|old| {
            old.index_id == v.index_id()
                && old.relinks == relinks
                && *old.paths == *p
                && old.bits.len() <= v.index().slots() as usize
        });
        let m = Arc::new(match extendable {
            Some(old) => {
                self.extended.fetch_add(1, Ordering::Relaxed);
                Mask {
                    generation: v.generation,
                    bits: Arc::new(extend_hidden_subtrees(
                        v.index(),
                        &p.hide,
                        &p.allow,
                        &old.bits,
                    )),
                    rules: Arc::clone(&old.rules),
                    paths: Arc::clone(&old.paths),
                    index_id: v.index_id(),
                    relinks,
                }
            }
            None => Mask {
                generation: v.generation,
                bits: Arc::new(hidden_subtrees(v.index(), &p.hide, &p.allow)),
                rules: Arc::new(PathRules::new(&p.hide, &p.allow)),
                paths: Arc::new(p.clone()),
                index_id: v.index_id(),
                relinks,
            },
        });
        self.computed.fetch_add(1, Ordering::Relaxed);
        *current = Some(Arc::clone(&m));
        m
    }

    /// How many masks have been computed (in full or extended), for tests
    /// and diagnostics.
    pub fn computations(&self) -> usize {
        self.computed.load(Ordering::Relaxed)
    }

    /// How many of [`PrivacyMasks::computations`] only extended the
    /// previous mask to new slots.
    pub fn extensions(&self) -> usize {
        self.extended.load(Ordering::Relaxed)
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
