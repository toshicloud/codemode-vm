//! Permit lookaround, not arbitrary backtracking extensions.

use std::borrow::Cow;

use super::RegexFlags;
use crate::budget::FuelBudget;
use crate::error::VmError;
use crate::host::Label;
use fancy_regex::{Expr, Regex, RegexBuilder};

const BACKTRACK_LIMIT: usize = 100_000;
const INPUT_LIMIT: usize = 256 * 1024;
const LIMIT: VmError = VmError::Exception {
    kind: "RangeError",
    message: Cow::Borrowed("regex execution limit exceeded"),
    label: Label::TRUSTED_LOCAL,
};

pub(super) fn charge(input: &str, fuel: &mut FuelBudget) -> Result<(), VmError> {
    // Lookbehind may inspect the prefix. The library limits backtracks, not
    // forward scans, so also bound the whole input, even at nonzero offsets.
    if input.len() > INPUT_LIMIT {
        return Err(LIMIT);
    }
    fuel.consume(BACKTRACK_LIMIT as u64 + input.len() as u64)
}

pub(super) fn runtime(_: fancy_regex::Error) -> VmError {
    LIMIT
}

fn validate(
    expr: &Expr,
    depth: usize,
    mut repeats: usize,
    delegates: &mut usize,
    fuel: &mut FuelBudget,
) -> Result<bool, VmError> {
    fuel.consume(1)?;
    if depth >= 32 {
        return Err(LIMIT);
    }
    // Each leaf may start a separate delegated regex program.
    if expr.children_iter().next().is_none() {
        *delegates += 1;
        if *delegates > 128 {
            return Err(LIMIT);
        }
    }
    let mut found = match expr {
        Expr::LookAround(..) => true,
        Expr::Empty
        | Expr::Any { .. }
        | Expr::Literal { .. }
        | Expr::Assertion(_)
        | Expr::Concat(_)
        | Expr::Alt(_)
        | Expr::Group(_)
        | Expr::Delegate { .. } => false,
        Expr::Repeat { lo, hi, .. } => {
            // Mandatory repetitions of zero-width assertions can multiply
            // without consuming input or incrementing the backtrack counter.
            let bound = if *hi == usize::MAX { (*lo).max(2) } else { *hi };
            repeats /= bound.max(1);
            if repeats == 0 {
                return Err(LIMIT);
            }
            false
        }
        _ => return Err(VmError::Regex("unsupported regex extension".into())),
    };
    for child in expr.children_iter() {
        found |= validate(child, depth + 1, repeats, delegates, fuel)?;
    }
    Ok(found)
}

pub(super) fn compile(
    pattern: &str,
    flags: RegexFlags,
    limit: usize,
    fuel: &mut FuelBudget,
) -> Result<Regex, VmError> {
    let syntax = |err: fancy_regex::Error| VmError::Regex(err.to_string());
    let tree = Expr::parse_tree(pattern).map_err(syntax)?;
    let mut delegates = 0;
    if !validate(&tree.expr, 0, 1024, &mut delegates, fuel)? {
        return Err(VmError::Regex("expected a lookaround expression".into()));
    }
    let per_delegate = limit / delegates.max(1);
    RegexBuilder::new(pattern)
        .case_insensitive(flags.ignore_case)
        .multi_line(flags.multiline)
        .dot_matches_new_line(flags.dot_all)
        .delegate_size_limit(per_delegate)
        .delegate_dfa_size_limit(per_delegate)
        .max_prog_size((limit / 128).min(4096))
        .backtrack_limit(BACKTRACK_LIMIT)
        .build()
        .map_err(syntax)
}
