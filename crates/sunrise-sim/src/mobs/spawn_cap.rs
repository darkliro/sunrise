//! Each entity's committed `NaturalSpawner.createState` contribution, kept per chunk for `SpawnState::from_cap_index_in`.
use super::spawn_selection::Category;
use crate::fast_hash::{FxHashMap, FxHashSet};
use crate::store::key::EntityKey;
use std::collections::BTreeSet;
use std::sync::Arc;

/// One entity's committed contribution to `NaturalSpawner.createState`.
#[derive(Clone, Debug, PartialEq)]
pub struct CapRecord {
    /// The entity type the spawn potential's cost is looked up by.
    pub entity: Arc<str>,
    pub category: Category,
    pub is_mob: bool,
    /// `isPersistenceRequired() || requiresCustomPersistence()`.
    pub persistent: bool,
    /// `blockPosition()`.
    pub block: [i32; 3],
    /// The entity's position in `iter_live_bases` at commit; only the relative order is read.
    pub rank: u64,
}

impl CapRecord {
    /// The chunk `createState` tests for being loaded.
    pub fn chunk(&self) -> (i32, i32) {
        (self.block[0] >> 4, self.block[2] >> 4)
    }

    /// Whether `createState` counts it once its chunk is loaded.
    pub fn counted(&self) -> bool {
        !(self.is_mob && self.persistent) && self.category != Category::Misc
    }
}

/// The counted records of one chunk, by [`Category::ALL`].
#[derive(Clone, Debug, Default, PartialEq)]
struct ChunkCell {
    counts: [i32; 8],
    /// The mobs among `counts`: what the local caps charge.
    local: [i32; 8],
}

/// The level's spawn-cap index over committed entity state.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CapIndex {
    /// Every observed record, counted or not: the reverse chunk membership.
    records: FxHashMap<EntityKey, CapRecord>, // LOOKUP
    /// Occupied chunks only; an unloaded chunk keeps its occupants.
    chunks: FxHashMap<(i32, i32), ChunkCell>, // LOOKUP
    /// The loaded chunks, as `createState`'s chunk test answers them.
    visible: FxHashSet<(i32, i32)>, // LOOKUP
    /// The counted records by `(rank, key)`: ascending is `iter_live_bases` order.
    live_order: BTreeSet<(u64, EntityKey)>, // LOOKUP
    /// The counted records in loaded chunks, by [`Category::ALL`].
    loaded: [i32; 8],
}

impl CapIndex {
    /// Replaces every record with `committed`, keeping chunk visibility.
    pub fn rebuild(&mut self, committed: impl IntoIterator<Item = (EntityKey, CapRecord)>) {
        self.records.clear();
        self.chunks.clear();
        self.live_order.clear();
        self.loaded = [0; 8];
        for (key, record) in committed {
            self.observe(key, None, Some(record));
        }
    }

    /// One committed change: subtracts `old` (the stored record, checked in debug) and adds `new`.
    pub fn observe(&mut self, key: EntityKey, old: Option<&CapRecord>, new: Option<CapRecord>) {
        debug_assert!(
            self.records.get(&key) == old,
            "spawn cap index: {key:?} observed with a stale previous record"
        );
        if let Some(previous) = self.records.remove(&key) {
            self.retract(key, &previous);
        }
        if let Some(record) = new {
            self.add(key, &record);
            self.records.insert(key, record);
        }
    }

    /// One key's committed record, if indexed.
    pub fn record(&self, key: EntityKey) -> Option<&CapRecord> {
        self.records.get(&key)
    }

    /// Replaces the loaded-chunk set with `loaded`, recomputing the loaded totals.
    pub fn rebuild_visibility(&mut self, loaded: impl IntoIterator<Item = (i32, i32)>) {
        self.visible.clear();
        self.loaded = [0; 8];
        for chunk in loaded {
            if !self.visible.insert(chunk) {
                continue;
            }
            if let Some(cell) = self.chunks.get(&chunk) {
                for (total, count) in self.loaded.iter_mut().zip(cell.counts) {
                    *total += count;
                }
            }
        }
    }

    /// A chunk turned loaded or unloaded: its occupants join or leave the loaded totals.
    pub fn set_visible(&mut self, cx: i32, cz: i32, visible: bool) {
        let changed = if visible {
            self.visible.insert((cx, cz))
        } else {
            self.visible.remove(&(cx, cz))
        };
        let Some(cell) = self.chunks.get(&(cx, cz)).filter(|_| changed) else {
            return;
        };
        let sign = if visible { 1 } else { -1 };
        for (total, count) in self.loaded.iter_mut().zip(cell.counts) {
            *total += sign * count;
        }
    }

    /// `getMobCategoryCounts` over the loaded chunks, by [`Category::ALL`].
    pub fn loaded_counts(&self) -> [i32; 8] {
        self.loaded
    }

    /// The counted records in loaded chunks, in `iter_live_bases` order.
    pub fn loaded_live_order(&self) -> impl Iterator<Item = &CapRecord> {
        // ORDER-FREE: a BTreeSet keyed by live rank walks in iter_live_bases order
        self.live_order.iter().filter_map(|(_, key)| {
            let record = &self.records[key];
            self.visible.contains(&record.chunk()).then_some(record)
        })
    }

    /// Each loaded chunk with counted mobs and their counts by [`Category::ALL`].
    pub fn loaded_local_mobs(&self) -> impl Iterator<Item = ((i32, i32), &[i32; 8])> {
        // ORDER-FREE: the local caps sum integers per player
        self.chunks.iter().filter_map(|(chunk, cell)| {
            (self.visible.contains(chunk) && cell.local != [0; 8]).then_some((*chunk, &cell.local))
        })
    }

    /// Whether a fresh [`CapIndex::rebuild`] from `committed` under the same visibility matches.
    pub fn verify_against_rebuild(
        &self,
        committed: impl IntoIterator<Item = (EntityKey, CapRecord)>,
    ) -> bool {
        let mut fresh = Self {
            visible: self.visible.clone(),
            ..Self::default()
        };
        fresh.rebuild(committed);
        fresh == *self
    }

    fn add(&mut self, key: EntityKey, record: &CapRecord) {
        self.apply(key, record, 1);
    }

    fn retract(&mut self, key: EntityKey, record: &CapRecord) {
        self.apply(key, record, -1);
    }

    fn apply(&mut self, key: EntityKey, record: &CapRecord, sign: i32) {
        if !record.counted() {
            return;
        }
        let chunk = record.chunk();
        let i = record.category.index();
        let cell = self.chunks.entry(chunk).or_default();
        cell.counts[i] += sign;
        if record.is_mob {
            cell.local[i] += sign;
        }
        if cell.counts == [0; 8] {
            self.chunks.remove(&chunk);
        }
        if self.visible.contains(&chunk) {
            self.loaded[i] += sign;
        }
        if sign > 0 {
            self.live_order.insert((record.rank, key));
        } else {
            self.live_order.remove(&(record.rank, key));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(entity: &str, category: Category, block: [i32; 3], rank: u64) -> CapRecord {
        CapRecord {
            entity: entity.into(),
            category,
            is_mob: true,
            persistent: false,
            block,
            rank,
        }
    }

    #[test]
    fn order_ranks_may_be_reused_and_visibility_rebuilds() {
        let a = EntityKey::from_parts(0, 1);
        let b = EntityKey::from_parts(1, 1);
        let c = EntityKey::from_parts(2, 1);
        let ra = record("minecraft:zombie", Category::Monster, [3, 64, 5], 7);
        let rb = record("minecraft:skeleton", Category::Monster, [20, 64, 5], 2);
        let rc = record("minecraft:cow", Category::Creature, [40, 64, 5], 7);
        let mut index = CapIndex::default();
        index.observe(a, None, Some(ra.clone()));
        index.observe(b, None, Some(rb.clone()));
        index.observe(c, None, Some(rc.clone()));
        assert_eq!(index.record(b), Some(&rb));
        index.rebuild_visibility([(0, 0), (1, 0)]);
        assert_eq!(index.loaded_counts()[Category::Monster.index()], 2);
        assert_eq!(index.loaded_counts()[Category::Creature.index()], 0);
        index.set_visible(2, 0, true);
        assert_eq!(index.loaded_counts()[Category::Monster.index()], 2);
        assert_eq!(index.loaded_counts()[Category::Creature.index()], 1);
        index.rebuild_visibility([(1, 0), (2, 0)]);
        assert_eq!(index.loaded_counts()[Category::Monster.index()], 1);
        assert_eq!(index.loaded_counts()[Category::Creature.index()], 1);
        let order: Vec<_> = index
            .loaded_live_order()
            .map(|r| r.entity.as_ref())
            .collect();
        assert_eq!(order, ["minecraft:skeleton", "minecraft:cow"]);
        index.observe(b, Some(&rb), None);
        assert!(index.verify_against_rebuild([(a, ra), (c, rc)]));
    }
}
