//! Price a repeated search by the text it reads, not by all the text left.
//!
//! The linear engine stops as soon as no live state remains: for `/[a-z]+/g`, just past each match. It
//! doesn't report that position, so a lazy DFA of the same pattern finds it first. The end of the
//! match would not do. `/a.*z|a/g` matches single letters, yet each search reads the whole line.

use regex_automata::hybrid::dfa::{Cache, DFA};
use regex_automata::hybrid::{CacheError, StartError};
use regex_automata::nfa::thompson;
use regex_automata::util::{start::Config, syntax};
use regex_automata::{Input, MatchKind};

use super::RegexFlags;

/// At worst the engine steps every state of the pattern for every byte. A unit of fuel buys about this
/// many steps.
const STATES_PER_FUEL: usize = 8;

#[derive(Debug)]
pub(super) struct Meter {
    dfa: DFA,
    cache: Cache,
    /// Fuel for each byte read.
    pub(super) rate: usize,
}

impl Meter {
    /// Build from a pattern the linear engine accepted. `None` when it doesn't fit.
    ///
    /// The heap isn't charged for a meter. Every regex reserves `size_limit` bytes for its program, and
    /// one this small leaves room there for the meter's NFA and DFA states.
    pub(super) fn build(pattern: &str, flags: RegexFlags, size_limit: usize) -> Option<Self> {
        let limit = size_limit / 8;
        let dfa = DFA::builder()
            .syntax(
                syntax::Config::new()
                    .case_insensitive(flags.ignore_case)
                    .multi_line(flags.multiline)
                    .dot_matches_new_line(flags.dot_all),
            )
            .thompson(thompson::Config::new().nfa_size_limit(Some(limit)))
            .configure(
                DFA::config()
                    .match_kind(MatchKind::LeftmostFirst)
                    // Quit at the first non-ASCII byte if the pattern has a word boundary.
                    .unicode_word_boundary(true)
                    .cache_capacity(limit)
                    // Fail when the cache is full instead of starting over.
                    .minimum_cache_clear_count(Some(0)),
            )
            .build(pattern)
            .ok()?;
        let cache = dfa.create_cache();
        let rate = 1 + dfa.get_nfa().states().len() / STATES_PER_FUEL;
        Some(Self { dfa, cache, rate })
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
