//! Price a repeated search by the text it reads, not by all the text left.
//!
//! The linear engine stops as soon as no live state remains: for `/[a-z]+/g`, just past each match. It
//! doesn't report that position, so a lazy DFA of the same pattern finds it first. The end of the
//! match would not do. `/a.*z|a/g` matches single letters, yet each search reads the whole line.

use regex_automata::hybrid::dfa::{Cache, DFA};
use regex_automata::hybrid::{CacheError, StartError};
use regex_automata::nfa::thompson::NFA;
use regex_automata::util::{start::Config, syntax};
use regex_automata::{Input, MatchKind};

use super::RegexFlags;

/// At worst the engine steps every state of the pattern for every byte. A unit of fuel buys about this
/// many steps.
const STATES_PER_FUEL: usize = 8;
/// Largest table the engine's backtracker clears before it looks for groups: a bit for every state and
/// byte left. A unit of fuel buys about a KiB.
const MAX_TABLE: usize = 256 * 1024;

#[derive(Debug)]
pub(super) struct Meter {
    dfa: DFA,
    cache: Cache,
    states: usize,
    groups: bool,
}

impl Meter {
    // The engine keeps two sets of capture offsets, one row per NFA state.
    // Only meter when these tables together need at most a quarter of the
    // program allowance. Estimate with 64-bit slots on every platform so fuel
    // stays reproducible. Check before compiling, then include repeated states.
    pub(super) fn fits_tables(states: usize, slots: usize, size_limit: usize) -> bool {
        let table = states
            .saturating_add(1)
            .saturating_mul(slots)
            .saturating_mul(size_of::<u64>());
        table <= size_limit / 8
    }

    /// Build from a pattern the linear engine accepted. `None` when it doesn't fit.
    ///
    /// The heap isn't charged for a meter, which keeps about a sixteenth of the `size_limit` bytes that
    /// every regex reserves for its program: half for the NFA and half for DFA states.
    pub(super) fn build(pattern: &str, flags: RegexFlags, size_limit: usize) -> Option<Self> {
        let limit = size_limit / 32;
        // Keep the groups. The engine steps their states too, and a counted repeat copies them.
        let nfa = NFA::compiler()
            .syntax(
                syntax::Config::new()
                    .case_insensitive(flags.ignore_case)
                    .multi_line(flags.multiline)
                    .dot_matches_new_line(flags.dot_all),
            )
            .configure(NFA::config().nfa_size_limit(Some(limit)))
            .build(pattern)
            .ok()?;
        let states = nfa.states().len();
        if !Self::fits_tables(states, nfa.group_info().slot_len(), size_limit) {
            return None;
        }
        let groups = nfa.group_info().explicit_slot_len() > 0;
        let dfa = DFA::builder()
            .configure(
                DFA::config()
                    .match_kind(MatchKind::LeftmostFirst)
                    // Quit at the first non-ASCII byte if the pattern has a word boundary.
                    .unicode_word_boundary(true)
                    .cache_capacity(limit)
                    // Fail when the cache is full instead of starting over.
                    .minimum_cache_clear_count(Some(0)),
            )
            .build_from_nfa(nfa)
            .ok()?;
        let cache = dfa.create_cache();
        Some(Self {
            dfa,
            cache,
            states,
            groups,
        })
    }

    /// Estimated fuel for a search settled by `read` of the `rest` bytes left.
    pub(super) fn fuel(&self, read: usize, rest: usize) -> usize {
        let steps = read.saturating_mul(1 + self.states / STATES_PER_FUEL);
        let table = self.states.saturating_mul(rest) / 8;
        if self.groups && table <= MAX_TABLE {
            steps.saturating_add(table / 1024)
        } else {
            steps
        }
    }

    /// How many bytes after `start` settle the search: nothing later can change its result. `None` when
    /// `cap` bytes don't settle it, or the DFA can't tell. An error once the cache is full.
    pub(super) fn settled(
        &mut self,
        input: &str,
        start: usize,
        cap: usize,
    ) -> Result<Option<usize>, CacheError> {
        let Self { dfa, cache, .. } = self;
        let from = Config::from_input_forward(&Input::new(input).range(start..));
        let mut state = match dfa.start_state(cache, &from) {
            Ok(state) => state,
            Err(StartError::Cache { err }) => return Err(err),
            Err(_) => return Ok(None),
        };
        for (i, &byte) in input.as_bytes().iter().skip(start).take(cap).enumerate() {
            state = dfa.next_state(cache, state, byte)?;
            // Dead once the search is settled, or else the DFA quit.
            if state.is_tagged() && !state.is_match() {
                return Ok(state.is_dead().then_some(i + 1));
            }
        }
        Ok(None)
    }
}
