//! Hash buckets hold offsets only. The ordered backing vectors remain the
//! sole owners of keys and values and determine all observable iteration.
use super::*;
use std::hash::BuildHasher;

pub(super) const THRESHOLD: usize = 24;
// Prepay one fuel unit per probe in bounded blocks, independently of
// the VM's hash seed for ordinary short probe sequences.
const PROBE_BLOCK: usize = 64;

const EMPTY: u32 = 0;
const TOMBSTONE: u32 = u32::MAX;

// The fingerprint avoids accessing candidate strings on bucket collisions.
// Ordinary randomized probes must not change replay slice boundaries.
#[derive(Clone, Copy, Debug, Default)]
struct Bucket {
    offset: u32,
    fingerprint: u32,
}

#[derive(Debug, Default)]
pub(crate) struct KeyIndex {
    buckets: Vec<Bucket>,
    // Backing entries [0, indexed) have been hashed. Appended entries beyond
    // `indexed` are live until a lookup catches them up.
    indexed: usize,
    // Live entries among [0, indexed); excludes backing holes and tombstones.
    live: usize,
    // Occupied buckets including tombstones, used to schedule rehashes.
    filled: usize,
}

impl KeyIndex {
    pub(crate) fn bytes(&self) -> usize {
        size_of::<Self>() + self.buckets.capacity() * size_of::<Bucket>()
    }

    pub(crate) fn live_total(&self, slots: usize) -> Option<usize> {
        slots
            .checked_sub(self.indexed)
            .map(|pending| self.live + pending)
    }

    pub(crate) fn has_holes(&self) -> bool {
        self.indexed > self.live
    }

    fn probes(&self, hash: u64) -> impl Iterator<Item = (usize, usize)> + use<> {
        let n = self.buckets.len();
        (0..n).map(move |i| (i, (hash as usize).wrapping_add(i) & (n - 1)))
    }

    fn rebuild(&mut self, needed: usize, bytes: &mut ByteBudget, fuel: &mut FuelBudget) -> Exec {
        let count = needed
            .max(2)
            .checked_next_power_of_two()
            .and_then(|n| n.checked_mul(2))
            .ok_or_else(invalid)?;
        fuel.consume(count as u64)?;
        let mut next = Vec::new();
        bytes.try_reserve_vec(&mut next, count)?;
        next.resize(count, Bucket::default());
        bytes.release(self.buckets.capacity() * size_of::<Bucket>());
        self.buckets = next;
        self.indexed = 0;
        self.live = 0;
        self.filled = 0;
        Ok(())
    }

    fn insert(&mut self, hash: u64, pos: usize, fuel: &mut FuelBudget) -> Exec {
        let offset = u32::try_from(pos + 1).map_err(|_| invalid())?;
        if offset == TOMBSTONE {
            return Err(invalid());
        }
        let mut tomb = None;
        let mut empty = None;
        for (i, slot) in self.probes(hash) {
            if i % PROBE_BLOCK == 0 {
                fuel.consume(PROBE_BLOCK as u64)?;
            }
            match self.buckets[slot].offset {
                EMPTY => {
                    empty = Some(slot);
                    break;
                }
                TOMBSTONE if tomb.is_none() => tomb = Some(slot),
                _ => {}
            }
        }
        let (target, fresh) = match (empty, tomb) {
            (Some(_), Some(reuse)) => (reuse, false),
            (Some(slot), None) => (slot, true),
            (None, Some(reuse)) => (reuse, false),
            (None, None) => return Err(invalid()),
        };
        if fresh {
            self.filled += 1;
        }
        self.buckets[target] = Bucket {
            offset,
            fingerprint: (hash >> 32) as u32,
        };
        self.live += 1;
        Ok(())
    }

    fn remove(&mut self, hash: u64, pos: usize, fuel: &mut FuelBudget) -> Exec {
        let offset = u32::try_from(pos + 1).map_err(|_| invalid())?;
        if offset == TOMBSTONE {
            return Err(invalid());
        }
        for (i, slot) in self.probes(hash) {
            if i % PROBE_BLOCK == 0 {
                fuel.consume(PROBE_BLOCK as u64)?;
            }
            let bucket = &mut self.buckets[slot];
            if bucket.offset == EMPTY {
                return Err(invalid());
            }
            if bucket.offset == offset {
                bucket.offset = TOMBSTONE;
                self.live = self.live.saturating_sub(1);
                return Ok(());
            }
        }
        Err(invalid())
    }
}

#[derive(Clone, Copy)]
pub(super) enum Keys {
    Fields,
    Collection(usize),
}

impl Keys {
    // Hash and equality ignore provenance. Fetch the original labels only on a hit.
    fn at(self, heap: &Arena, id: Id, pos: usize) -> Exec<Value> {
        match self {
            Self::Fields => {
                let Cell::Object(fields, _) = heap.get(id)? else {
                    return Err(invalid());
                };
                fields
                    .get_raw(pos)
                    .map(|p| Value::new(p.0.kind()))
                    .ok_or_else(invalid)
            }
            Self::Collection(width) => heap
                .array(id)?
                .get_raw(pos * width)
                .map(|raw| Value::new(raw.kind()))
                .ok_or_else(invalid),
        }
    }
}

impl Vm {
    fn key_hash(&mut self, key: Value) -> Exec<u64> {
        self.flatten_if_rope(key)?;
        let seed = &self.key_seed;
        let hash = match key.kind {
            Kind::Static(_) | Kind::Inline(_) | Kind::Text(_) => {
                let s = &*self.heap.text(key)?;
                self.fuel.consume(s.len() as u64)?;
                seed.hash_one(s)
            }
            Kind::Number(Num(n)) => {
                let bits = if n == 0. {
                    0
                } else if n.is_nan() {
                    f64::NAN.to_bits()
                } else {
                    n.to_bits()
                };
                seed.hash_one(bits)
            }
            Kind::Native(n) => seed.hash_one(n),
            Kind::Bool(b) => seed.hash_one(b),
            _ => seed.hash_one((std::mem::discriminant(&key.kind), key.id())),
        };
        Ok(hash)
    }

    fn key_equal(&mut self, a: Value, b: Value) -> Exec<bool> {
        if matches!((a.kind, b.kind), (Kind::Number(x), Kind::Number(y)) if x.0.is_nan() && y.0.is_nan())
        {
            return Ok(true);
        }
        self.equal(a, b, false)
    }

    // Hash appended entries, skipping deleted holes, and rehash when the
    // bucket table has accumulated too many tombstones or would exceed half
    // full. Deletions never discard a live index.
    fn catch_up_index(
        &mut self,
        index: &mut KeyIndex,
        id: Id,
        keys: Keys,
        slots: usize,
    ) -> Exec<()> {
        if index.indexed > slots {
            return Err(invalid());
        }
        let pending = slots - index.indexed;
        if pending == 0 {
            return Ok(());
        }
        let needed = index.live.checked_add(pending).ok_or_else(invalid)?;
        let capacity = index.buckets.len();
        let too_small = capacity == 0
            || needed.checked_mul(2).is_none_or(|n| n > capacity)
            || index
                .filled
                .checked_add(pending)
                .is_none_or(|n| n.checked_mul(2).is_none_or(|m| m > capacity));
        if too_small {
            index.rebuild(needed, &mut self.bytes, &mut self.fuel)?;
        }
        while index.indexed < slots {
            let pos = index.indexed;
            let key = keys.at(&self.heap, id, pos)?;
            if key.kind != Kind::Hole {
                let hash = self.key_hash(key)?;
                index.insert(hash, pos, &mut self.fuel)?;
            }
            index.indexed = pos + 1;
        }
        Ok(())
    }

    pub(super) fn find_key(
        &mut self,
        id: Id,
        keys: Keys,
        len: usize,
        key: Value,
    ) -> Exec<Option<usize>> {
        if len <= THRESHOLD {
            for pos in 0..len {
                self.fuel.consume(1)?;
                let candidate = keys.at(&self.heap, id, pos)?;
                if candidate.kind == Kind::Hole {
                    continue;
                }
                if self.key_equal(key, candidate)? {
                    return Ok(Some(pos));
                }
            }
            return Ok(None);
        }
        let mut index = match self.heap.take_index(id)? {
            Some(index) => index,
            None => {
                self.bytes.try_alloc(size_of::<KeyIndex>())?;
                Box::default()
            }
        };
        let found = self.lookup_index(&mut index, id, keys, len, key);
        self.heap.put_index(&mut self.bytes, id, index)?;
        found
    }

    fn lookup_index(
        &mut self,
        index: &mut KeyIndex,
        id: Id,
        keys: Keys,
        len: usize,
        key: Value,
    ) -> Exec<Option<usize>> {
        self.catch_up_index(index, id, keys, len)?;
        let hash = self.key_hash(key)?;
        for (i, slot) in index.probes(hash) {
            if i % PROBE_BLOCK == 0 {
                self.fuel.consume(PROBE_BLOCK as u64)?;
            }
            let bucket = index.buckets[slot];
            if bucket.offset == EMPTY {
                return Ok(None);
            }
            if bucket.offset == TOMBSTONE {
                continue;
            }
            let pos = (bucket.offset - 1) as usize;
            if bucket.fingerprint == (hash >> 32) as u32
                && self.key_equal(key, keys.at(&self.heap, id, pos)?)?
            {
                return Ok(Some(pos));
            }
        }
        Err(invalid())
    }

    // Remove one live entry from an existing index and return the remaining
    // live count (only valid when indexed == slots after catch-up).
    pub(super) fn remove_index_entry(
        &mut self,
        id: Id,
        keys: Keys,
        slots: usize,
        pos: usize,
    ) -> Exec<usize> {
        let mut index = self.heap.take_index(id)?.ok_or_else(invalid)?;
        let result = (|| -> Exec<usize> {
            self.catch_up_index(&mut index, id, keys, slots)?;
            let key = keys.at(&self.heap, id, pos)?;
            let hash = self.key_hash(key)?;
            index.remove(hash, pos, &mut self.fuel)?;
            Ok(index.live)
        })();
        self.heap.put_index(&mut self.bytes, id, index)?;
        result
    }

    // Tail removal keeps every other entry offset intact; syncing `indexed`
    // lets a later append catch up without rebuilding the table.
    pub(super) fn remove_index_tail(
        &mut self,
        id: Id,
        keys: Keys,
        old_slots: usize,
        pos: usize,
    ) -> Exec {
        let Some(mut index) = self.heap.take_index(id)? else {
            return Ok(());
        };
        let result = (|| -> Exec {
            self.catch_up_index(&mut index, id, keys, old_slots)?;
            let key = keys.at(&self.heap, id, pos)?;
            let hash = self.key_hash(key)?;
            index.remove(hash, pos, &mut self.fuel)?;
            index.indexed = old_slots.checked_sub(1).ok_or_else(invalid)?;
            Ok(())
        })();
        self.heap.put_index(&mut self.bytes, id, index)?;
        result
    }

    pub(super) fn invalidate_keys(&mut self, id: Id) -> Exec {
        if let Some(index) = self.heap.take_index(id)? {
            self.bytes.release(index.bytes());
        }
        Ok(())
    }
}
