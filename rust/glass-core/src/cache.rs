//! Native `26A434` / `26B123` SwiftUI `GlassContainerCache` CPU state-cache lifecycle:
//! `SeedValues<Key, Value>`, `ResolvedIDs`, `AnimationRuntime`, and Copy-on-Write (`COW`)
//! transactional `CacheArena` (`fork` / `commit` rollback).
//!
//! Recovered directly from SwiftUI ARM64 machine code:
//! - `GlassContainerCache.init` (`0x1909e4f60`): initializes `entryStates.seed`, `itemStates.seed`,
//!   and `interactions.seed` to `0xffff_ffff` (`mov w24, #-1`), `animationCount = 0` (`i64`),
//!   `isPendingAnimation = false`, and `resolvedPhase = Idle` (`1 << 63`).
//! - `SeedValues.value(for:)` (`0x2249939c8`) & `entryState(id:)` (`0x2249943b4`) &
//!   `itemState(id:)` (`0x2249948b8`): touches the stored `UInt32` generation seed to `self.seed`
//!   on lookup, cloning dictionary storage via COW (`swift_isUniquelyReferenced_nonNull_native`
//!   `0x228050840` + `_NativeDictionary.copy` `0x224d1b20c` / `0x224d19884`) when shared.
//! - `SeedValues<EntryState>.collect` (`0x224eafea4`) & `SeedValues<ItemState>.collect`
//!   (`0x224eb00e4`): sweeps every bucket whose stored `UInt32` seed `!= self.seed`
//!   (`cmp w8, w9; b.eq keep`), triggering COW only when at least one stale entry is removed.
//! - `ResolvedIDs` (`0x22452ca74`, `0x22453c4f4`, `0x22453e000`, `0x22453e168`, `0x22453c6e8`,
//!   `0x224eb032c`): independent `UInt32` generation domain (`0xffff_ffff` initial sentinel,
//!   wrapping `+ 1` via `add w8, w8, #1`), ordered primary-then-alias lookup (`currentID`
//!   non-refreshing vs `existingID` selected-key-only refresh), `updateID`, `migrateID`,
//!   `modelEntries` with per-pass `usedStableIDs` collision re-allocation (`0x22452cd34..0x22452cdc0`),
//!   and `ResolvedIDs.collect` (`0x224eb032c`).
//! - `AnimationListener` (`animationWasAdded` `0x224995a94`, `animationWasRemoved` `0x224995aa8`)
//!   and `animatingUpdate` (`0x22452d784`) / `resetAnimatedState` (`0x22452e290`).
//!
//! Host boundary: Rust replaces Swift runtime reference counting (`swift_isUniquelyReferenced`)
//! and AttributeGraph subgraph invalidation with `Arc`-backed Copy-on-Write maps (`Arc::make_mut`)
//! and explicit epoch-validated `fork()` / `commit()` transactions so failed submissions roll back
//! atomically without mutating live container state.

use std::{
    collections::{BTreeMap, HashSet},
    sync::Arc,
};

use crate::Result;

/// Initial `UInt32` generation seed stored by `GlassContainerCache.init` (`0x1909e5070`:
/// `mov w24, #-1`) and `ResolvedIDs` (`SELF + 0x08 = 0xffff_ffff`).
/// The first `advance_seed()` (`add w8, w8, #1`) wraps cleanly to `0`.
pub const INITIAL_SEED: u32 = 0xffff_ffff;

/// Bounded per-table entry capacity (`26A434` resolver/producer storage limit, `256` keys).
pub const MAX_CACHE_ENTRIES: usize = 256;

/// Default bounded capacity for `ResolvedIDs` (`256` primary keys + up to `768` alias keys,
/// bounded within the native `2048`-bucket arena).
pub const MAX_RESOLVED_ID_MAPPINGS: usize = 1024;

/// Single value slot paired with its last-touched `UInt32` generation seed (`SwiftUI.SeedValue<V>`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SeedEntry<V> {
    pub value: V,
    pub seed: u32,
}

/// Generic `SwiftUI.SeedValues<Key, Value>` generation-stamped COW dictionary.
///
/// Cloning `SeedValues` (e.g. via [`CacheArena::fork`]) is `O(1)` (`Arc::clone`) with zero heap
/// allocations; mutating a shared instance copies the underlying map on first write (`Arc::make_mut`),
/// mirroring `swift_isUniquelyReferenced_nonNull_native` (`0x228050840`) + `_NativeDictionary.copy`
/// (`0x224d1b20c` / `0x224d19884`).
#[derive(Debug)]
pub struct SeedValues<K: Ord + Clone, V: Clone> {
    storage: Arc<BTreeMap<K, SeedEntry<V>>>,
    seed: u32,
    capacity: usize,
    cow_copies: u64,
}

impl<K: Ord + Clone, V: Clone> Clone for SeedValues<K, V> {
    fn clone(&self) -> Self {
        Self {
            storage: Arc::clone(&self.storage),
            seed: self.seed,
            capacity: self.capacity,
            cow_copies: self.cow_copies,
        }
    }
}

impl<K: Ord + Clone, V: Clone> Default for SeedValues<K, V> {
    fn default() -> Self {
        Self::new()
    }
}

impl<K: Ord + Clone, V: Clone> SeedValues<K, V> {
    /// Create an empty `SeedValues` with `seed = 0xffff_ffff` (`0x1909e5070`) and
    /// `capacity = MAX_CACHE_ENTRIES` (`256`).
    pub fn new() -> Self {
        Self::with_capacity(MAX_CACHE_ENTRIES)
    }

    /// Create an empty `SeedValues` with `seed = 0xffff_ffff` and an explicit key capacity.
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            storage: Arc::new(BTreeMap::new()),
            seed: INITIAL_SEED,
            capacity: capacity.max(1),
            cow_copies: 0,
        }
    }

    /// Current `UInt32` generation seed (`[self + 0x08]`).
    pub fn seed(&self) -> u32 {
        self.seed
    }

    /// Override the current `UInt32` generation seed (`Cache + 0x108` / `+ 0x118`).
    pub fn set_seed(&mut self, seed: u32) {
        self.seed = seed;
    }

    /// Wrapping `UInt32` generation advance (`ldur w8, [x21, #-8]; add w8, w8, #1; stur w8, [x21, #-8]`
    /// at `0x22452caac` / `0x19053bc48`). Wraps `0xffff_ffff -> 0` without skipping `0` or `u32::MAX`.
    pub fn advance_seed(&mut self) -> u32 {
        self.seed = self.seed.wrapping_add(1);
        self.seed
    }

    /// Maximum distinct keys permitted without eviction.
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// Number of currently stored entries.
    pub fn len(&self) -> usize {
        self.storage.len()
    }

    pub fn is_empty(&self) -> bool {
        self.storage.is_empty()
    }

    /// Equivalent to `swift_isUniquelyReferenced_nonNull_native` (`0x228050840`).
    pub fn is_uniquely_referenced(&self) -> bool {
        Arc::strong_count(&self.storage) == 1
    }

    /// Cumulative Copy-on-Write dictionary clones performed by this handle.
    pub fn cow_copies(&self) -> u64 {
        self.cow_copies
    }

    fn make_mut(&mut self) -> &mut BTreeMap<K, SeedEntry<V>> {
        if Arc::strong_count(&self.storage) > 1 {
            self.cow_copies = self.cow_copies.wrapping_add(1);
        }
        Arc::make_mut(&mut self.storage)
    }

    /// Non-refreshing read lookup (`0x22453c4f4`): does **not** touch the entry's stored seed
    /// and never triggers a COW clone.
    pub fn peek(&self, key: &K) -> Option<&V> {
        self.storage.get(key).map(|e| &e.value)
    }

    /// Inspect the stored `UInt32` generation seed for `key` without refreshing it.
    pub fn peek_seed(&self, key: &K) -> Option<u32> {
        self.storage.get(key).map(|e| e.seed)
    }

    /// Read-only iteration over `(key, SeedEntry<V>)` in deterministic key order.
    pub fn iter(&self) -> impl Iterator<Item = (&K, &SeedEntry<V>)> {
        self.storage.iter()
    }

    /// Exact `SeedValues.value(for:)` (`0x2249939c8`) / `existingID` (`0x22453e000`):
    /// if `key` is present, stamps `entry.seed = self.seed` (unsharing via COW if needed)
    /// and returns `&V`.
    pub fn get_and_touch(&mut self, key: &K) -> Option<&V> {
        if !self.storage.contains_key(key) {
            return None;
        }
        let seed = self.seed;
        let map = self.make_mut();
        let entry = map.get_mut(key)?;
        entry.seed = seed;
        Some(&entry.value)
    }

    /// Mutable touch-on-lookup: if `key` is present, stamps `entry.seed = self.seed`
    /// (unsharing via COW if needed) and returns `&mut V`.
    pub fn get_and_touch_mut(&mut self, key: &K) -> Option<&mut V> {
        if !self.storage.contains_key(key) {
            return None;
        }
        let seed = self.seed;
        let map = self.make_mut();
        let entry = map.get_mut(key)?;
        entry.seed = seed;
        Some(&mut entry.value)
    }

    /// Exact `GlassContainerCache.entryState(id:)` (`0x2249943b4`) / `itemState(id:)` (`0x2249948b8`):
    /// - If `key` exists, stamps `entry.seed = self.seed` and returns `&mut V`.
    /// - If `key` is absent, enforces `len() < capacity()` **before** mutating or cloning storage,
    ///   initializes the default state via `init()`, stores `(value, self.seed)`, and returns `&mut V`.
    pub fn get_or_insert_with<F>(&mut self, key: K, init: F) -> Result<&mut V>
    where
        F: FnOnce() -> Result<V>,
    {
        let seed = self.seed;
        if self.storage.contains_key(&key) {
            let map = self.make_mut();
            let entry = map.get_mut(&key).unwrap();
            entry.seed = seed;
            return Ok(&mut entry.value);
        }
        if self.storage.len() >= self.capacity {
            return Err(format!(
                "SeedValues capacity ({}) exceeded; collect stale entries before inserting",
                self.capacity
            ));
        }
        let value = init()?;
        let map = self.make_mut();
        let slot = map.entry(key).or_insert(SeedEntry { value, seed });
        slot.seed = seed;
        Ok(&mut slot.value)
    }

    /// Exact `set_value` (`0x22453e3ec`):
    /// - `Some(value)`: inserts or overwrites `(value, self.seed)` (checking `capacity` on new keys).
    /// - `None`: removes `key` only if present (`tbz w1, #0, skip` at `0x22453e420`, avoiding
    ///   redundant COW clones when removing an absent key).
    pub fn set_value(&mut self, key: K, value: Option<V>) -> Result<Option<V>> {
        match value {
            Some(v) => {
                if !self.storage.contains_key(&key) && self.storage.len() >= self.capacity {
                    return Err(format!(
                        "SeedValues capacity ({}) exceeded; collect stale entries before inserting",
                        self.capacity
                    ));
                }
                let seed = self.seed;
                let map = self.make_mut();
                Ok(map.insert(key, SeedEntry { value: v, seed }).map(|old| old.value))
            }
            None => Ok(self.remove(&key)),
        }
    }

    /// Remove `key` (`0x224970124` / `0x224970044`), performing COW only when `key` is occupied.
    pub fn remove(&mut self, key: &K) -> Option<V> {
        if !self.storage.contains_key(key) {
            return None;
        }
        self.make_mut().remove(key).map(|e| e.value)
    }

    /// Exact `SeedValues.collect()` (`0x224eafea4` / `0x224eb00e4` / `0x224eb032c`):
    /// sweeps every entry where `entry.seed != self.seed` (`cmp w8, w9; b.eq keep`).
    /// If all entries match `self.seed` (or the map is empty), no COW clone occurs.
    pub fn collect(&mut self) -> usize {
        let active_seed = self.seed;
        let has_stale = self.storage.values().any(|e| e.seed != active_seed);
        if !has_stale {
            return 0;
        }
        let map = self.make_mut();
        let before = map.len();
        map.retain(|_, entry| entry.seed == active_seed);
        before - map.len()
    }

    /// Remove all entries while preserving the current generation `seed`.
    pub fn clear(&mut self) {
        if !self.storage.is_empty() {
            self.make_mut().clear();
        }
    }
}

/// Canonical lookup key in [`ResolvedIDs`], distinguishing explicit primary model IDs (`Entry.id`)
/// from secondary implicit/explicit aliases (`match_id` / `Item.ID` fallback loop in `0x22453c4f4`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ModelKey {
    Primary(u64),
    Alias(u64),
}

/// Descriptor for a single model entry passed to [`ResolvedIDs::resolve_model_entries`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelIdSpec<'a> {
    pub primary: u64,
    pub aliases: &'a [u64],
}

/// Native `26A434` `SwiftUI.GlassContainer.ResolvedIDs` (`0x22452ca74`, `0x22453c4f4`,
/// `0x22453e000`, `0x22453e168`, `0x22453c6e8`, `0x224eb032c`).
///
/// Maintains its own independent `UInt32` generation counter (`0xffff_ffff` initial sentinel)
/// and monotonic `pending_next_id: u64` (`0` initial value at `SELF + 0x18`).
#[derive(Clone, Debug)]
pub struct ResolvedIDs {
    mappings: SeedValues<ModelKey, u64>,
    pending_next_id: u64,
}

impl Default for ResolvedIDs {
    fn default() -> Self {
        Self::new()
    }
}

impl ResolvedIDs {
    /// Initialize `ResolvedIDs` with `generation = 0xffff_ffff` and `pending_next_id = 0`
    /// (`SELF` layout `<QI4xQQ>` in `26A434`).
    pub fn new() -> Self {
        Self::with_capacity(MAX_RESOLVED_ID_MAPPINGS)
    }

    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            mappings: SeedValues::with_capacity(capacity),
            pending_next_id: 0,
        }
    }

    /// Current `UInt32` generation (`SELF + 0x08`).
    pub fn generation(&self) -> u32 {
        self.mappings.seed()
    }

    /// Next monotonic `u64` `StableID` to allocate (`SELF + 0x18`).
    pub fn pending_next_id(&self) -> u64 {
        self.pending_next_id
    }

    /// Number of currently stored primary + alias mappings.
    pub fn len(&self) -> usize {
        self.mappings.len()
    }

    pub fn is_empty(&self) -> bool {
        self.mappings.is_empty()
    }

    pub fn is_uniquely_referenced(&self) -> bool {
        self.mappings.is_uniquely_referenced()
    }

    pub fn cow_copies(&self) -> u64 {
        self.mappings.cow_copies()
    }

    /// Advance `generation` by `1` (`wrapping_add(1)` at `0x22452caac`).
    pub fn begin_generation(&mut self) -> u32 {
        self.mappings.advance_seed()
    }

    /// Allocate the next monotonic `StableID` (`SELF + 0x18`) and bind `primary` + `aliases`
    /// to `(id, self.generation())` (`0x22452cbf4..0x22452ce48`).
    pub fn allocate_id(&mut self, primary: u64, aliases: &[u64]) -> Result<u64> {
        let fresh = self.pending_next_id;
        self.update_id(primary, aliases, Some(fresh))?;
        self.pending_next_id = self.pending_next_id.wrapping_add(1);
        Ok(fresh)
    }

    /// Exact `currentID` (`0x22453c4f4`): checks `Primary(primary)` first (`0x22453c53c`),
    /// then `Alias(a)` in slice order (`0x22453c574..0x22453c5a8`), **without** refreshing
    /// any stored generation seed.
    pub fn current_id(&self, primary: u64, aliases: &[u64]) -> Option<u64> {
        if let Some(&id) = self.mappings.peek(&ModelKey::Primary(primary)) {
            return Some(id);
        }
        for &alias in aliases {
            if let Some(&id) = self.mappings.peek(&ModelKey::Alias(alias)) {
                return Some(id);
            }
        }
        None
    }

    /// Exact `existingID` (`0x22453e000`): checks `Primary(primary)` first (`0x22453e04c`);
    /// if found, refreshes **only** `Primary(primary)`'s seed to `self.generation()` (`0x22453e088`).
    /// Otherwise scans `aliases` in order (`0x22453e0c8..0x22453e0fc`) and refreshes **only**
    /// the first matching alias's seed (`0x22453e134`).
    pub fn existing_id(&mut self, primary: u64, aliases: &[u64]) -> Option<u64> {
        if let Some(&id) = self.mappings.get_and_touch(&ModelKey::Primary(primary)) {
            return Some(id);
        }
        for &alias in aliases {
            if let Some(&id) = self.mappings.get_and_touch(&ModelKey::Alias(alias)) {
                return Some(id);
            }
        }
        None
    }

    /// Exact `updateID` (`0x22453e168`) + `set_value` (`0x22453e3ec`):
    /// when `stable_id` is `Some(id)`, binds `Primary(primary)` and every `Alias(a)` to
    /// `(id, self.generation())`; when `None`, deletes `Primary(primary)` and every `Alias(a)`.
    pub fn update_id(
        &mut self,
        primary: u64,
        aliases: &[u64],
        stable_id: Option<u64>,
    ) -> Result<()> {
        if let Some(id) = stable_id {
            // Pre-check total new keys so a capacity failure leaves `self.mappings` untouched!
            let mut needed_new = usize::from(self.mappings.peek(&ModelKey::Primary(primary)).is_none());
            let mut seen_new = HashSet::new();
            for &alias in aliases {
                let k = ModelKey::Alias(alias);
                if self.mappings.peek(&k).is_none() && seen_new.insert(k) {
                    needed_new += 1;
                }
            }
            if self.mappings.len() + needed_new > self.mappings.capacity() {
                return Err(format!(
                    "ResolvedIDs capacity ({}) exceeded; collect stale IDs before inserting",
                    self.mappings.capacity()
                ));
            }
            let _ = self.mappings.set_value(ModelKey::Primary(primary), Some(id))?;
            for &alias in aliases {
                let _ = self.mappings.set_value(ModelKey::Alias(alias), Some(id))?;
            }
        } else {
            let _ = self.mappings.set_value(ModelKey::Primary(primary), None)?;
            for &alias in aliases {
                let _ = self.mappings.set_value(ModelKey::Alias(alias), None)?;
            }
        }
        Ok(())
    }

    /// Exact `migrateID` (`0x22453c6e8`):
    /// queries `existing_id(source_primary, source_aliases)` (`0x22453c794`); if absent, leaves
    /// all mappings unchanged and returns `Ok(None)`. If found (`Some(id)`), removes
    /// `Primary(source_primary)` (`0x22453c810`) and every `Alias(source_alias)` (`0x22453c868`),
    /// then binds `target_primary` and `target_aliases` to `(id, self.generation())` (`0x22453c8e8`).
    pub fn migrate_id(
        &mut self,
        source_primary: u64,
        source_aliases: &[u64],
        target_primary: u64,
        target_aliases: &[u64],
    ) -> Result<Option<u64>> {
        let mut probe = self.clone();
        let Some(id) = probe.existing_id(source_primary, source_aliases) else {
            return Ok(None);
        };
        let _ = probe.update_id(source_primary, source_aliases, None)?;
        probe.update_id(target_primary, target_aliases, Some(id))?;
        *self = probe;
        Ok(Some(id))
    }

    /// Exact `Resolver.modelEntries` (`0x22452ca74`):
    /// 1. Increments `generation = generation.wrapping_add(1)` (`0x22452caac`) and clears
    ///    the per-pass `used_stable_ids` set (`0x22452cac8`).
    /// 2. For each ordered entry:
    ///    - Calls `existing_id(primary, aliases)` (`0x22452cbdc`).
    ///    - If `None` **or** `used_stable_ids.contains(&id)` (`0x22452cda0: b.eq 0x22452cbec`),
    ///      allocates `id = pending_next_id; pending_next_id = pending_next_id.wrapping_add(1)`
    ///      (`0x22452cbf4..0x22452cbfc`) and binds `Primary` + all `Aliases` to `(id, generation)`
    ///      (**without** inserting the newly minted `id` into `used_stable_ids`, matching
    ///      `0x22452cd30 -> 0x22452cf80`).
    ///    - Otherwise inserts `id` into `used_stable_ids` (`0x22452cdcc: bl 0x224559b34`) and
    ///      retains the selected-key-only refresh performed by `existing_id`.
    pub fn resolve_model_entries(&mut self, entries: &[ModelIdSpec<'_>]) -> Result<Vec<u64>> {
        let mut fork = self.clone();
        let _ = fork.begin_generation();
        let mut used_stable_ids: HashSet<u64> = HashSet::with_capacity(entries.len());
        let mut resolved = Vec::with_capacity(entries.len());

        for spec in entries {
            let matched = fork.existing_id(spec.primary, spec.aliases);
            let stable_id = match matched {
                Some(existing) if !used_stable_ids.contains(&existing) => {
                    used_stable_ids.insert(existing);
                    existing
                }
                _ => {
                    let fresh = fork.pending_next_id;
                    fork.pending_next_id = fork.pending_next_id.wrapping_add(1);
                    fork.update_id(spec.primary, spec.aliases, Some(fresh))?;
                    fresh
                }
            };
            resolved.push(stable_id);
        }

        *self = fork;
        Ok(resolved)
    }

    /// Exact `ResolvedIDs.collect()` (`0x224eb032c`): sweeps every primary/alias mapping whose
    /// stored `UInt32` seed `!= self.generation()`.
    pub fn collect(&mut self) -> usize {
        self.mappings.collect()
    }

    /// Inspect `(key, stable_id, seed)` rows in deterministic key order.
    pub fn snapshot(&self) -> Vec<(ModelKey, u64, u32)> {
        self.mappings
            .iter()
            .map(|(&k, entry)| (k, entry.value, entry.seed))
            .collect()
    }
}

/// `GlassContainerCache.resolvedPhase` (`Cache + 0x98`, 16-byte `(phase, update)` pair in `26A434`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResolvedPhase {
    /// `(1 << 63, 0)` — idle / settled phase (`0x1909e4fc4`, `0x22452e2c8`).
    Idle,
    /// `((1 << 62) | 1, 0)` — preparing default (nil-Animation) transition (`0x22452d860`).
    PreparingDefault,
    /// `(1 << 62, 1)` — preparing materialize continuation (`0x22452d7c0`).
    PreparingMaterialize,
    /// `(1 << 62, 0)` — active animation update phase (`0x22452d880`).
    Animating,
}

impl Default for ResolvedPhase {
    fn default() -> Self {
        Self::Idle
    }
}

/// Native `26A434` `GlassContainerCache` animation listener & outer phase gate
/// (`animationWasAdded` `0x224995a94`, `animationWasRemoved` `0x224995aa8`,
/// `animatingUpdate` `0x22452d784`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AnimationRuntime {
    /// Signed 64-bit active animation counter (`Cache + 0x130` in `26A434`, `Swift.Int`).
    pub animation_count: i64,
    /// Pending animation flag (`Cache + 0x138` in `26A434`, `Swift.Bool`).
    pub is_pending_animation: bool,
    /// Outer resolver phase (`Cache + 0x98`).
    pub phase: ResolvedPhase,
}

impl AnimationRuntime {
    pub fn new() -> Self {
        Self::default()
    }

    /// Exact `animationWasAdded` (`0x224995a94`):
    /// ```text
    /// ldr  x8, [x20, #0x130]
    /// add  x8, x8, #1
    /// str  x8, [x20, #0x130]
    /// strb wzr, [x20, #0x138]
    /// ret
    /// ```
    pub fn animation_was_added(&mut self) {
        self.animation_count = self.animation_count.wrapping_add(1);
        self.is_pending_animation = false;
    }

    /// Exact `animationWasRemoved` (`0x224995aa8`):
    /// ```text
    /// ldr  x8, [x20, #0x130]
    /// subs x8, x8, #1
    /// str  x8, [x20, #0x130]
    /// b.eq invalidate_resolved_nil_tx
    /// ret
    /// ```
    /// Returns `true` iff the new `animation_count == 0` (signaling final settle invalidation).
    pub fn animation_was_removed(&mut self) -> bool {
        self.animation_count = self.animation_count.wrapping_sub(1);
        self.animation_count == 0
    }

    /// Exact active-animation branch predicate in `animatingUpdate` (`0x22452d880..0x22452d894`):
    /// signed `animation_count > 0 || is_pending_animation`.
    pub fn should_continue_animating(&self) -> bool {
        self.animation_count > 0 || self.is_pending_animation
    }
}

/// Summary of stale entries removed during an idle settle sweep (`0x22452d930..0x22452d9a4`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SweepReport {
    pub swept_entries: usize,
    pub swept_items: usize,
    pub swept_resolved_ids: usize,
}

/// Live telemetry snapshot of a [`CacheArena`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CacheArenaStats {
    pub epoch: u64,
    pub live_entries: usize,
    pub live_items: usize,
    pub live_resolved_ids: usize,
    pub entry_seed: u32,
    pub item_seed: u32,
    pub resolved_id_generation: u32,
    pub animation_count: i64,
    pub is_pending_animation: bool,
    pub phase: ResolvedPhase,
    pub entry_cow_copies: u64,
    pub item_cow_copies: u64,
    pub resolved_id_cow_copies: u64,
}

/// Isolated Copy-on-Write transaction fork created by [`CacheArena::fork`].
///
/// Shares the parent's `Arc` maps at zero allocation cost until mutated, and records
/// `parent_epoch` so [`CacheArena::commit`] rejects stale concurrent forks.
#[derive(Clone, Debug)]
pub struct CacheFork<E: Clone, I: Clone> {
    parent_epoch: u64,
    pub entry_states: SeedValues<u64, E>,
    pub item_states: SeedValues<u32, I>,
    pub resolved_ids: ResolvedIDs,
    pub animation: AnimationRuntime,
}

impl<E: Clone, I: Clone> CacheFork<E, I> {
    pub fn parent_epoch(&self) -> u64 {
        self.parent_epoch
    }

    /// Begin a new cache evaluation pass: advances both `entry_states.seed` and `item_states.seed`
    /// (`wrapping_add(1)` from initial `0xffff_ffff -> 0`).
    pub fn begin_pass(&mut self) -> (u32, u32) {
        (self.entry_states.advance_seed(), self.item_states.advance_seed())
    }

    /// Exact `animatingUpdate` idle settle sequence (`0x22452d930..0x22452d9a4`):
    /// 1. `resetAnimatedState` (`0x22452e290`): clears `is_pending_animation = false`, sets
    ///    `phase = ResolvedPhase::Idle`, and removes explicitly retired entry/item keys.
    /// 2. `SeedValues<EntryState>.collect()` (`0x224eafea4`).
    /// 3. `SeedValues<ItemState>.collect()` (`0x224eb00e4`).
    /// 4. `ResolvedIDs.collect()` (`0x224eb032c`).
    pub fn settle_and_collect(
        &mut self,
        retired_entries: &[u64],
        retired_items: &[u32],
    ) -> SweepReport {
        self.animation.is_pending_animation = false;
        self.animation.phase = ResolvedPhase::Idle;
        for &id in retired_entries {
            let _ = self.entry_states.remove(&id);
        }
        for &item_id in retired_items {
            let _ = self.item_states.remove(&item_id);
        }
        SweepReport {
            swept_entries: self.entry_states.collect(),
            swept_items: self.item_states.collect(),
            swept_resolved_ids: self.resolved_ids.collect(),
        }
    }
}

/// Bounded Copy-on-Write `GlassContainerCache` arena (`SeedValues<EntryState>`,
/// `SeedValues<ItemState>`, `ResolvedIDs`, `AnimationRuntime`, and epoch-checked `fork`/`commit`).
#[derive(Clone, Debug)]
pub struct CacheArena<E: Clone, I: Clone> {
    epoch: u64,
    entry_states: SeedValues<u64, E>,
    item_states: SeedValues<u32, I>,
    resolved_ids: ResolvedIDs,
    animation: AnimationRuntime,
}

impl<E: Clone, I: Clone> Default for CacheArena<E, I> {
    fn default() -> Self {
        Self::new()
    }
}

impl<E: Clone, I: Clone> CacheArena<E, I> {
    /// Construct a fresh `CacheArena` with `256`-entry `EntryState`/`ItemState` bounds and
    /// `0xffff_ffff` initial `SeedValues` seeds (`0x1909e5070`).
    pub fn new() -> Self {
        Self::with_capacity(MAX_CACHE_ENTRIES)
    }

    pub fn with_capacity(entry_capacity: usize) -> Self {
        let cap = entry_capacity.max(1);
        Self {
            epoch: 0,
            entry_states: SeedValues::with_capacity(cap),
            item_states: SeedValues::with_capacity(cap),
            resolved_ids: ResolvedIDs::with_capacity(cap.saturating_mul(4).max(16)),
            animation: AnimationRuntime::new(),
        }
    }

    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    pub fn entry_states(&self) -> &SeedValues<u64, E> {
        &self.entry_states
    }

    pub fn entry_states_mut(&mut self) -> &mut SeedValues<u64, E> {
        &mut self.entry_states
    }

    pub fn item_states(&self) -> &SeedValues<u32, I> {
        &self.item_states
    }

    pub fn item_states_mut(&mut self) -> &mut SeedValues<u32, I> {
        &mut self.item_states
    }

    pub fn resolved_ids(&self) -> &ResolvedIDs {
        &self.resolved_ids
    }

    pub fn resolved_ids_mut(&mut self) -> &mut ResolvedIDs {
        &mut self.resolved_ids
    }

    pub fn animation(&self) -> &AnimationRuntime {
        &self.animation
    }

    pub fn animation_mut(&mut self) -> &mut AnimationRuntime {
        &mut self.animation
    }

    /// Create an `O(1)` Copy-on-Write snapshot fork bound to `self.epoch`.
    pub fn fork(&self) -> CacheFork<E, I> {
        CacheFork {
            parent_epoch: self.epoch,
            entry_states: self.entry_states.clone(),
            item_states: self.item_states.clone(),
            resolved_ids: self.resolved_ids.clone(),
            animation: self.animation,
        }
    }

    /// Atomically commit a `CacheFork` if no intervening commit changed `self.epoch`.
    pub fn commit(&mut self, fork: CacheFork<E, I>) -> Result<()> {
        if fork.parent_epoch != self.epoch {
            return Err("producer cache epoch changed; create a new fork snapshot".into());
        }
        self.entry_states = fork.entry_states;
        self.item_states = fork.item_states;
        self.resolved_ids = fork.resolved_ids;
        self.animation = fork.animation;
        self.epoch = self.epoch.wrapping_add(1);
        Ok(())
    }

    /// Execute `op` inside an isolated COW fork, committing on `Ok` and rolling back
    /// all partial mutations automatically on `Err`.
    pub fn with_transaction<T, F>(&mut self, op: F) -> Result<T>
    where
        F: FnOnce(&mut CacheFork<E, I>) -> Result<T>,
    {
        let mut fork = self.fork();
        let output = op(&mut fork)?;
        self.commit(fork)?;
        Ok(output)
    }

    /// Run `settle_and_collect` directly in-place when uniquely owned (`0` COW copies) and
    /// advance `epoch`.
    pub fn settle_and_collect(
        &mut self,
        retired_entries: &[u64],
        retired_items: &[u32],
    ) -> SweepReport {
        self.animation.is_pending_animation = false;
        self.animation.phase = ResolvedPhase::Idle;
        for &id in retired_entries {
            let _ = self.entry_states.remove(&id);
        }
        for &item_id in retired_items {
            let _ = self.item_states.remove(&item_id);
        }
        let report = SweepReport {
            swept_entries: self.entry_states.collect(),
            swept_items: self.item_states.collect(),
            swept_resolved_ids: self.resolved_ids.collect(),
        };
        self.epoch = self.epoch.wrapping_add(1);
        report
    }

    /// Clear all cached entry/item states and ID mappings while resetting seeds to `0xffff_ffff`.
    pub fn reset_all(&mut self) {
        let cap = self.entry_states.capacity();
        *self = Self::with_capacity(cap);
    }

    pub fn stats(&self) -> CacheArenaStats {
        CacheArenaStats {
            epoch: self.epoch,
            live_entries: self.entry_states.len(),
            live_items: self.item_states.len(),
            live_resolved_ids: self.resolved_ids.len(),
            entry_seed: self.entry_states.seed(),
            item_seed: self.item_states.seed(),
            resolved_id_generation: self.resolved_ids.generation(),
            animation_count: self.animation.animation_count,
            is_pending_animation: self.animation.is_pending_animation,
            phase: self.animation.phase,
            entry_cow_copies: self.entry_states.cow_copies(),
            item_cow_copies: self.item_states.cow_copies(),
            resolved_id_cow_copies: self.resolved_ids.cow_copies(),
        }
    }
}
