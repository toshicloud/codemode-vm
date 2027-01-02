//! Price a repeated search by the text it reads, not by all the text left.
//!
//! The linear engine stops as soon as no live state remains: for `/[a-z]+/g`, one byte past each
//! match. It doesn't report that position, so a lazy DFA of the same pattern finds it first. The end
//! of the match would not do. `/a.*z|a/g` matches single letters, yet each search reads the whole line.

use regex_automata::hybrid::dfa::{Cache, DFA};
use regex_automata::nfa::thompson;
use regex_automata::util::syntax;
use regex_automata::{Input, MatchKind};

use super::RegexFlags;
use crate::budget::ByteBudget;

/// Ceiling on the cached DFA states.
const CACHE_BYTES: usize = 512 * 1024;
/// At worst the engine steps every state of the pattern for every byte. A unit of fuel buys about this
/// many steps.
const STATES_PER_FUEL: usize = 8;

#[derive(Debug)]
pub(super) struct Meter {
    dfa: DFA,
    cache: Cache,
    /// Fuel for each byte read.
    rate: usize,
}

impl Meter {
    /// Build from a pattern the linear engine accepted, and return the bytes reserved for it. `None`
    /// when it doesn't fit, or would leave the program short of memory.
    pub(super) fn build(
        pattern: &str,
        flags: RegexFlags,
        size_limit: usize,
        bytes: &mut ByteBudget,
    ) -> Option<(Self, usize)> {
        let ceiling = size_limit.saturating_add(CACHE_BYTES);
        if bytes.remaining() / 4 < ceiling {
            return None;
        }
        let dfa = DFA::builder()
            .syntax(
                syntax::Config::new()
                    .case_insensitive(flags.ignore_case)
                    .multi_line(flags.multiline)
                    .dot_matches_new_line(flags.dot_all),
            )
            .thompson(thompson::Config::new().nfa_size_limit(Some(size_limit)))
            .configure(
                DFA::config()
                    .match_kind(MatchKind::LeftmostFirst)
                    // Quit at the first non-ASCII byte if the pattern has a word boundary.
                    .unicode_word_boundary(true)
                    .cache_capacity(CACHE_BYTES)
                    // A pattern that keeps filling the cache isn't worth measuring.
                    .minimum_cache_clear_count(Some(3)),
            )
            .build(pattern)
            .ok()?;
        let reserved = dfa.get_nfa().memory_usage() + CACHE_BYTES;
        bytes.try_alloc(reserved).ok()?;
        let cache = dfa.create_cache();
        let rate = 1 + dfa.get_nfa().states().len() / STATES_PER_FUEL;
        Some((Self { dfa, cache, rate }, reserved))
    }

    /// Fuel for the bytes after `start` that settle the search: nothing later can change its result.
    /// `None` when `cap` bytes don't settle it, or the DFA can't tell.
    pub(super) fn measure(&mut self, input: &str, start: usize, cap: usize) -> Option<usize> {
        let Self { dfa, cache, rate } = self;
        let mut state = dfa
            .start_state_forward(cache, &Input::new(input).range(start..))
            .ok()?;
        for (i, &byte) in input.as_bytes().get(start..)?.iter().take(cap).enumerate() {
            state = dfa.next_state(cache, state, byte).ok()?;
            // Dead once the search is settled, or else the DFA quit.
            if state.is_tagged() && !state.is_match() {
                return state.is_dead().then_some((i + 1) * *rate);
            }
        }
        None
    }
}
