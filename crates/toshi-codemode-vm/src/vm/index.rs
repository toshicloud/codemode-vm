//! Hash buckets hold offsets only. The ordered backing vectors remain the
//! sole owners of keys and values and determine all observable iteration.
use super::*;
use std::hash::BuildHasher;

const THRESHOLD: usize = 24;
// Prepay one fuel unit per probe in bounded blocks, independently of
// the VM's hash seed for ordinary short probe sequences.
const PROBE_BLOCK: usize = 64;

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
    indexed: usize,
}

impl KeyIndex {
    pub(crate) fn bytes(&self) -> usize {
        size_of::<Self>() + self.buckets.capacity() * size_of::<Bucket>()
    }

    fn grow(&mut self, len: usize, bytes: &mut ByteBudget, fuel: &mut FuelBudget) -> Exec {
        if len <= self.buckets.len() / 2 {
            return Ok(());
        }
        let count = len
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
        Ok(())
    }

    fn insert(&mut self, hash: u64, fuel: &mut FuelBudget) -> Exec {
        for (i, slot) in self.probes(hash) {
            if i % PROBE_BLOCK == 0 {
                fuel.consume(PROBE_BLOCK as u64)?;
            }
            let bucket = &mut self.buckets[slot];
            if bucket.offset == 0 {
                bucket.offset = u32::try_from(self.indexed + 1).map_err(|_| invalid())?;
                bucket.fingerprint = (hash >> 32) as u32;
                self.indexed += 1;
                return Ok(());
            }
        }
        Err(invalid())
    }

    // Meter blocks of probes, including the first one. A half-full table
    // normally needs only a few probes; long clusters still pay for work.
    fn probes(&self, hash: u64) -> impl Iterator<Item = (usize, usize)> + use<> {
        let n = self.buckets.len();
        (0..n).map(move |i| (i, (hash as usize).wrapping_add(i) & (n - 1)))
    }
}

#[derive(Clone, Copy)]
pub(super) enum Keys {
    Fields,
    Collection(usize),
}

impl Keys {
    fn at(self, heap: &Arena, id: Id, pos: usize) -> Exec<Value> {
        match self {
            Self::Fields => {
                let Cell::Object(fields, _, _) = heap.get(id)? else {
                    return Err(invalid());
                };
                fields.get(pos).map(|p| p.0).ok_or_else(invalid)
            }
            Self::Collection(width) => heap
                .array(id)?
                .get(pos * width)
                .copied()
                .ok_or_else(invalid),
        }
    }
}

impl Vm {
    fn key_hash(&mut self, key: Value) -> Exec<u64> {
        let seed = &self.key_seed;
        let hash = match key.kind {
            Kind::Static(_) | Kind::Text(_) => {
                let s = self.heap.text(key)?;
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
                if self.key_equal(key, keys.at(&self.heap, id, pos)?)? {
                    return Ok(Some(pos));
                }
            }
            return Ok(None);
        }
        // Append-only changes are indexed lazily. Deletes invalidate the
        // offsets, so the next lookup rebuilds them from the ordered storage.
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
        index.grow(len, &mut self.bytes, &mut self.fuel)?;
        while index.indexed < len {
            let hash = self.key_hash(keys.at(&self.heap, id, index.indexed)?)?;
            index.insert(hash, &mut self.fuel)?;
        }
        let hash = self.key_hash(key)?;
        for (i, slot) in index.probes(hash) {
            let bucket = index.buckets[slot];
            if i % PROBE_BLOCK == 0 {
                self.fuel.consume(PROBE_BLOCK as u64)?;
            }
            let Some(pos) = bucket.offset.checked_sub(1) else {
                return Ok(None);
            };
            if bucket.fingerprint == (hash >> 32) as u32
                && self.key_equal(key, keys.at(&self.heap, id, pos as usize)?)?
            {
                return Ok(Some(pos as usize));
            }
        }
        Err(invalid())
    }

    pub(super) fn invalidate_keys(&mut self, id: Id) -> Exec {
        if let Some(index) = self.heap.take_index(id)? {
            self.bytes.release(index.bytes());
        }
        Ok(())
    }
}