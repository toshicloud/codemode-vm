//! Thread-safe bounded compile cache for BaseImage.
use super::{CompileOptions, Program, compile_script};
use crate::error::VmError;
use std::collections::HashMap;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::{Mutex, MutexGuard};

#[derive(Debug)]
struct CacheEntry {
    hash: u64,
    source: String,
    options: CompileOptions,
    program: Program,
    last_used: u64,
}

#[derive(Debug, Default)]
struct CacheState {
    buckets: HashMap<u64, Vec<CacheEntry>>,
    count: usize,
    source_bytes: usize,
    tick: u64,
}

impl CacheState {
    fn next_tick(&mut self) -> u64 {
        self.tick = self.tick.wrapping_add(1);
        self.tick
    }

    fn evict_lru(&mut self) -> bool {
        let mut oldest: Option<(u64, usize, u64)> = None;
        for (&hash, bucket) in &self.buckets {
            for (idx, entry) in bucket.iter().enumerate() {
                if oldest.is_none_or(|(_, _, tick)| entry.last_used < tick) {
                    oldest = Some((hash, idx, entry.last_used));
                }
            }
        }
        let Some((hash, idx, _)) = oldest else {
            return false;
        };
        if let Some(bucket) = self.buckets.get_mut(&hash) {
            let evicted = bucket.swap_remove(idx);
            self.source_bytes = self.source_bytes.saturating_sub(evicted.source.len());
            self.count = self.count.saturating_sub(1);
            if bucket.is_empty() {
                self.buckets.remove(&hash);
            }
        }
        true
    }
}

/// Thread-safe bounded compiled-program cache shared by [`crate::BaseImage`] clones.
#[derive(Debug)]
pub(crate) struct CompileCache {
    state: Mutex<CacheState>,
    max_entries: usize,
    max_bytes: usize,
}

impl CompileCache {
    pub(crate) fn new(max_entries: usize, max_bytes: usize) -> Self {
        Self {
            state: Mutex::new(CacheState::default()),
            max_entries,
            max_bytes,
        }
    }
    fn lock(&self) -> MutexGuard<'_, CacheState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
    fn key_hash(source: &str, options: &CompileOptions) -> u64 {
        let mut hasher = DefaultHasher::new();
        source.hash(&mut hasher);
        options.hash(&mut hasher);
        hasher.finish()
    }
    fn matches(entry: &CacheEntry, hash: u64, source: &str, options: &CompileOptions) -> bool {
        entry.hash == hash
            && entry.source.len() == source.len()
            && entry.source == source
            && entry.options == *options
    }
    pub(crate) fn compile(
        &self,
        source: &str,
        options: &CompileOptions,
    ) -> Result<Program, VmError> {
        if self.max_entries == 0 || self.max_bytes == 0 || source.len() > self.max_bytes {
            return compile_script(source, options);
        }
        let hash = Self::key_hash(source, options);
        {
            let mut state = self.lock();
            let tick = state.tick.wrapping_add(1);
            if let Some(bucket) = state.buckets.get_mut(&hash)
                && let Some(entry) = bucket
                    .iter_mut()
                    .find(|e| Self::matches(e, hash, source, options))
            {
                let program = entry.program.clone();
                entry.last_used = tick;
                state.tick = tick;
                return Ok(program);
            }
        }
        let program = compile_script(source, options)?;
        let mut state = self.lock();
        if let Some(bucket) = state.buckets.get(&hash)
            && bucket
                .iter()
                .any(|e| Self::matches(e, hash, source, options))
        {
            return Ok(program);
        }
        while state.count > 0
            && (state.count >= self.max_entries
                || state.source_bytes + source.len() > self.max_bytes)
        {
            if !state.evict_lru() {
                break;
            }
        }
        let tick = state.next_tick();
        state.source_bytes += source.len();
        state.count += 1;
        state.buckets.entry(hash).or_default().push(CacheEntry {
            hash,
            source: source.to_owned(),
            options: options.clone(),
            program: program.clone(),
            last_used: tick,
        });
        Ok(program)
    }
    pub(crate) fn len(&self) -> usize {
        self.lock().count
    }
    pub(crate) fn source_bytes(&self) -> usize {
        self.lock().source_bytes
    }
}
