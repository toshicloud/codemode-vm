//! Thread-safe bounded compile cache for BaseImage.
use super::{CompileOptions, Program, compile_script};
use crate::error::VmError;
use std::sync::{Mutex, MutexGuard};

#[derive(Debug)]
struct CacheEntry {
    source: String,
    options: CompileOptions,
    program: Program,
}

#[derive(Debug, Default)]
struct CacheState {
    entries: Vec<CacheEntry>,
    source_bytes: usize,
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
    fn matches(entry: &CacheEntry, source: &str, options: &CompileOptions) -> bool {
        entry.source.len() == source.len()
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
        {
            let mut state = self.lock();
            if let Some(index) = state.entries.iter().position(|e| Self::matches(e, source, options)) {
                let entry = state.entries.remove(index);
                let program = entry.program.clone();
                state.entries.push(entry);
                return Ok(program);
            }
        }
        let program = compile_script(source, options)?;
        let mut state = self.lock();
        if state.entries.iter().any(|e| Self::matches(e, source, options)) {
            return Ok(program);
        }
        while !state.entries.is_empty()
            && (state.entries.len() >= self.max_entries
                || state.source_bytes + source.len() > self.max_bytes)
        {
            let evicted = state.entries.remove(0);
            state.source_bytes = state.source_bytes.saturating_sub(evicted.source.len());
        }
        state.source_bytes += source.len();
        state.entries.push(CacheEntry {
            source: source.to_owned(),
            options: options.clone(),
            program: program.clone(),
        });
        Ok(program)
    }
    pub(crate) fn len(&self) -> usize {
        self.lock().entries.len()
    }
    pub(crate) fn source_bytes(&self) -> usize {
        self.lock().source_bytes
    }
}
