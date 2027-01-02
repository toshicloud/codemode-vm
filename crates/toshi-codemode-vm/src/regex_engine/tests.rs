//! Regex offsets, resource accounting and feature boundaries.

use super::*;
use crate::budget::{ByteBudget, FuelBudget};

#[test]
fn legacy_letter_escapes_are_literals_unless_js_assigns_a_meaning() -> Result<(), VmError> {
    let engine = RegexEngine::default();
    for ch in ('a'..='z').chain('A'..='Z') {
        if "bBcdDfnrsStvwW".contains(ch) {
            continue;
        }
        for pattern in [format!(r"\{ch}"), format!(r"[\{ch}]")] {
            let re = engine.compile(&pattern, "")?;
            assert!(re.is_match(&ch.to_string()), "{pattern}");
            assert_eq!(re.source(), pattern);
            assert!(engine.compile(&pattern, "u").is_err(), "{pattern}");
        }
    }
    for (pattern, text) in [
        (r"^\k<name>$", "k<name>"),
        (r"^\c!$", r"\c!"),
        (r"^[\c0][\c_]$", "\x10\x1f"),
        (r"^\cA\cz\v\f\n\r\t$", "\x01\x1a\x0b\x0c\n\r\t"),
        (r"^\x71\u006a$", "qj"),
        (r"^\\q$", r"\q"),
        (r"^\p{Letter}$", "p{Letter}"),
    ] {
        assert!(engine.compile(pattern, "")?.is_match(text), "{pattern}");
    }
    assert!(engine.compile(r"(?<name>a)\k<name>", "").is_err());
    Ok(())
}

#[cfg(feature = "lookaround-regex")]
#[test]
fn lookaround_uses_normalized_legacy_escapes() -> Result<(), VmError> {
    let (mut bytes, mut fuel) = (ByteBudget::default(), FuelBudget::default());
    let re = RegexEngine::default().compile_budgeted(
        r"(?=\q)\b[\q]\j\B\y\b",
        "",
        &mut bytes,
        &mut fuel,
    )?;
    assert_eq!(bytes.used(), re.charged_bytes());
    assert_eq!(re.search_at(" qjy", 0, &mut bytes, &mut fuel)?, Some(1..4));
    Ok(())
}

#[test]
fn js_boundaries_and_identity_escapes_use_js_character_rules() -> Result<(), VmError> {
    let engine = RegexEngine::default();
    for flags in ["", "u"] {
        let word = engine.compile(r"\b\w+\b", flags)?;
        assert_eq!(word.source(), r"\b\w+\b");
        assert!(word.is_match("éabcé"));
        assert!(!word.is_match("é中"));
        assert!(engine.compile(r"x\b", flags)?.is_match("xé"));
        assert!(!engine.compile(r"x\B", flags)?.is_match("xé"));
        assert!(engine.compile(r"[\b]", flags)?.is_match("\x08"));
    }
    for (pattern, text) in [(r"\<div\>", "<div>"), (r"\A\z", "Az"), (r"[\B]", "B")] {
        assert!(engine.compile(pattern, "")?.is_match(text));
        assert!(engine.compile(pattern, "u").is_err());
    }
    assert!(engine.compile(r"\\A", "")?.is_match(r"\A"));
    Ok(())
}

#[cfg(feature = "lookaround-regex")]
#[test]
fn js_word_boundaries_compose_with_lookaround() -> Result<(), VmError> {
    let (mut bytes, mut fuel) = (ByteBudget::default(), FuelBudget::default());
    let re =
        RegexEngine::default().compile_budgeted(r"\bfoo\b(?=é)", "gu", &mut bytes, &mut fuel)?;
    assert_eq!(re.search_at("éfooé", 0, &mut bytes, &mut fuel)?, Some(2..5));
    Ok(())
}

#[cfg(feature = "lookaround-regex")]
#[test]
fn user_lookaround_limits_count_each_boundary_once() -> Result<(), VmError> {
    let (mut bytes, mut fuel) = (ByteBudget::default(), FuelBudget::default());
    let branches = ('a'..='p')
        .map(|c| format!(r"\b{c}\b"))
        .collect::<Vec<_>>()
        .join("|");
    let source = format!(r"(?=.)(?:{branches})");
    let re = RegexEngine::default().compile_budgeted(&source, "", &mut bytes, &mut fuel)?;
    assert_eq!(re.search_at("éaé", 0, &mut bytes, &mut fuel)?, Some(2..3));
    assert_eq!(re.search_at("a1 p", 0, &mut bytes, &mut fuel)?, Some(3..4));
    let literal =
        RegexEngine::default().compile_budgeted(r"(?=\\)\\b\B!", "", &mut bytes, &mut fuel)?;
    assert_eq!(literal.search_at(r"\b!", 0, &mut bytes, &mut fuel)?, None);
    Ok(())
}

#[test]
fn captures_keep_absolute_offsets_and_missing_groups() -> Result<(), VmError> {
    let (mut bytes, mut fuel) = (ByteBudget::default(), FuelBudget::default());
    let re =
        RegexEngine::default().compile_budgeted("^(A)|(b)(.)", "gimsu", &mut bytes, &mut fuel)?;
    assert_eq!(bytes.used(), re.charged_bytes());
    assert!(re.flags().global);
    let input = "éab\n";
    assert!(re.search_at(input, 1, &mut bytes, &mut fuel).is_err());
    assert_eq!(re.search_at(input, 2, &mut bytes, &mut fuel)?, Some(3..5));
    let hit = re
        .exec_at(input, 2, &mut bytes, &mut fuel)?
        .ok_or(VmError::Regex("missing match".into()))?;
    assert_eq!((hit.start, hit.end), (3, 5));
    assert_eq!(hit.captures, [Some(3..5), None, Some(3..4), Some(4..5)]);
    bytes.release(hit.charged_bytes());
    assert_eq!(re.exec_at(input, 5, &mut bytes, &mut fuel)?, None);
    assert_eq!(bytes.used(), re.charged_bytes());
    Ok(())
}

#[test]
fn failed_operations_do_not_retain_bytes() -> Result<(), VmError> {
    let engine = RegexEngine::default();
    let (mut bytes, mut fuel) = (ByteBudget::default(), FuelBudget::default());
    assert!(
        engine
            .compile_budgeted("(", "", &mut bytes, &mut fuel)
            .is_err()
    );
    assert_eq!(bytes.used(), 0);
    assert!(matches!(
        engine.compile_budgeted("a", "", &mut ByteBudget::new(1), &mut fuel),
        Err(VmError::OutOfMemory { .. })
    ));
    let re = engine.compile_budgeted("", "", &mut bytes, &mut fuel)?;
    assert!(matches!(
        re.exec_at("", 0, &mut ByteBudget::new(0), &mut fuel),
        Err(VmError::OutOfMemory { .. })
    ));
    assert!(matches!(
        re.search_at("", 0, &mut bytes, &mut FuelBudget::new(0)),
        Err(VmError::FuelExhausted { .. })
    ));
    Ok(())
}

#[test]
fn fallback_is_not_a_backreference_engine() {
    for pattern in [r"(a)\1", r"(?=a)(a)\1"] {
        assert!(
            RegexEngine::default()
                .compile_budgeted(
                    pattern,
                    "",
                    &mut ByteBudget::default(),
                    &mut FuelBudget::default()
                )
                .is_err()
        );
    }
}

#[cfg(not(feature = "lookaround-regex"))]
#[test]
fn lookaround_requires_opt_in() {
    assert!(
        RegexEngine::default()
            .compile_budgeted(
                "a(?=b)",
                "",
                &mut ByteBudget::default(),
                &mut FuelBudget::default()
            )
            .is_err()
    );
}

#[cfg(feature = "lookaround-regex")]
#[test]
fn lookaround_keeps_context_and_captures() -> Result<(), VmError> {
    let (mut bytes, mut fuel) = (ByteBudget::default(), FuelBudget::default());
    let re =
        RegexEngine::default().compile_budgeted("(?<=x)a(?=(b))", "i", &mut bytes, &mut fuel)?;
    assert_eq!(re.search_at("XAB", 1, &mut bytes, &mut fuel)?, Some(1..2));
    assert_eq!(
        re.exec_at("XAB", 1, &mut bytes, &mut fuel)?
            .map(|m| m.captures),
        Some(vec![Some(1..2), Some(2..3)])
    );
    Ok(())
}

#[cfg(feature = "lookaround-regex")]
#[test]
fn lookaround_limits_the_whole_input_to_256_kib() -> Result<(), VmError> {
    let (mut bytes, mut fuel) = (ByteBudget::default(), FuelBudget::default());
    let re = RegexEngine::default().compile_budgeted("(?<=a)a(?=a)", "", &mut bytes, &mut fuel)?;
    let input = "a".repeat(256 * 1024 + 1);
    for len in [64 * 1024, 256 * 1024] {
        assert_eq!(
            re.search_at(&input[..len], 1, &mut bytes, &mut fuel)?,
            Some(1..2)
        );
    }
    assert!(matches!(
        re.search_at(&input, 1, &mut bytes, &mut fuel),
        Err(VmError::Exception { kind: "RangeError", message, .. })
            if message == "lookaround input exceeds 256 KiB"
    ));
    Ok(())
}

#[cfg(feature = "lookaround-regex")]
#[test]
fn unbounded_repeats_and_delegates_have_limits() {
    let mut pattern = "(?=a)a?".to_owned();
    for _ in 0..11 {
        pattern = format!("(?:{pattern})*");
    }
    for source in [pattern, "(?=a)".repeat(129)] {
        assert!(
            matches!(
                RegexEngine::default().compile_budgeted(
                    &source,
                    "",
                    &mut ByteBudget::default(),
                    &mut FuelBudget::default()
                ),
                Err(VmError::Exception {
                    kind: "RangeError",
                    ..
                })
            ),
            "{source}"
        );
    }
}

#[cfg(feature = "lookaround-regex")]
#[test]
fn nested_counted_assertions_have_a_combined_limit() {
    assert!(matches!(
        RegexEngine::default().compile_budgeted(
            "(?:(?:(?=a)a?){100}){100}",
            "",
            &mut ByteBudget::default(),
            &mut FuelBudget::default()
        ),
        Err(VmError::Exception {
            kind: "RangeError",
            ..
        })
    ));
}

#[cfg(feature = "lookaround-regex")]
#[test]
fn backtracking_exhaustion_is_catchable() -> Result<(), VmError> {
    let (mut bytes, mut fuel) = (ByteBudget::default(), FuelBudget::default());
    let re =
        RegexEngine::default().compile_budgeted("^(?:(?=a)a|aa)+$", "", &mut bytes, &mut fuel)?;
    let input = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa!";
    assert!(matches!(
        re.exec_at(input, 0, &mut bytes, &mut fuel),
        Err(VmError::Exception {
            kind: "RangeError",
            ..
        })
    ));
    assert_eq!(bytes.used(), re.charged_bytes());
    Ok(())
}

#[test]
fn js_empty_and_nested_character_classes_normalize_and_preserve_source() -> Result<(), VmError> {
    let engine = RegexEngine::default();
    let (mut bytes, mut fuel) = (ByteBudget::default(), FuelBudget::default());

    let any = engine.compile_budgeted(r"a[^]*?b", "", &mut bytes, &mut fuel)?;
    assert_eq!(any.source(), r"a[^]*?b");
    assert_eq!(bytes.used(), any.charged_bytes());
    assert_eq!(
        any.search_at("a\n\r\tb", 0, &mut bytes, &mut fuel)?,
        Some(0..5)
    );
    bytes.release(any.charged_bytes());

    let never = engine.compile_budgeted(r"[]", "", &mut bytes, &mut fuel)?;
    assert_eq!(never.source(), "[]");
    assert_eq!(bytes.used(), never.charged_bytes());
    assert_eq!(never.search_at("abc\n", 0, &mut bytes, &mut fuel)?, None);
    bytes.release(never.charged_bytes());

    let literal_bracket = engine.compile_budgeted(r"[[\]]+", "", &mut bytes, &mut fuel)?;
    assert_eq!(literal_bracket.source(), r"[[\]]+");
    assert_eq!(
        literal_bracket.search_at("x[]y", 0, &mut bytes, &mut fuel)?,
        Some(1..3)
    );
    bytes.release(literal_bracket.charged_bytes());

    let host = engine.compile(r"x[^]+y", "")?;
    assert_eq!(host.source(), r"x[^]+y");
    assert!(host.is_match("x\ny"));
    assert!(!engine.compile("[]", "")?.is_match("a"));
    Ok(())
}

/// Fuel to visit every match, metered and at the full price of each search.
fn visit(pattern: &str, flags: &str, input: &str) -> Result<(u64, u64), VmError> {
    let (mut bytes, mut fuel) = (ByteBudget::default(), FuelBudget::new(u64::MAX));
    let mut re = RegexEngine::default().compile_budgeted(pattern, flags, &mut bytes, &mut fuel)?;
    let program = re.charged_bytes();
    let (mut metered, mut full) = (0, 0);
    let mut start = 0;
    loop {
        let before = fuel.consumed();
        let hit = re.exec_next(input, start, &mut bytes, &mut fuel)?;
        let between = fuel.consumed();
        assert_eq!(hit, re.exec_at(input, start, &mut bytes, &mut fuel)?);
        metered += between - before;
        full += fuel.consumed() - between;
        let Some(hit) = hit else { break };
        bytes.release(2 * hit.charged_bytes());
        let skip = input[hit.end..].chars().next().map_or(1, char::len_utf8);
        start = hit.end + if hit.start == hit.end { skip } else { 0 };
        if start > input.len() {
            break;
        }
    }
    assert!(re.has_meter(), "/{pattern}/{flags} never earned a meter");
    // The heap isn't charged for the meter, so it can't push a script over its limit.
    assert_eq!((bytes.used(), re.charged_bytes()), (program, program));
    Ok((metered, full))
}

#[test]
fn repeated_searches_pay_for_the_text_they_read() -> Result<(), VmError> {
    let code = "let value_1 = compute(alpha, 12);\n".repeat(1000);
    let prose = "naïve — “quoted” 😀 words\n".repeat(1000);
    for (pattern, flags) in [
        ("[a-z]+", "g"),
        ("^.*$", "gm"),
        (r"(\w+)\s*(\S)", "g"),
        (r"\s+|\w+|[^]", "gy"),
        ("", "g"),
    ] {
        for text in [&code, &prose] {
            let (metered, full) = visit(pattern, flags, text)?;
            assert!(
                metered < full / 5,
                "/{pattern}/{flags}: {metered} of {full}"
            );
        }
    }
    Ok(())
}

#[test]
fn searches_that_read_on_past_a_match_pay_in_full() -> Result<(), VmError> {
    // Each match is one letter, but only after looking for a `z` in all the text left.
    for (pattern, text) in [("a.*z|a", "abbb"), ("x[^z]*z|x", "x\"\ny")] {
        let (metered, full) = visit(pattern, "g", &text.repeat(1500))?;
        assert_eq!(metered, full, "/{pattern}/");
    }
    Ok(())
}

#[test]
fn a_bigger_pattern_pays_more_for_the_same_text() -> Result<(), VmError> {
    let text = "plain words ".repeat(1000);
    let (small, _) = visit("[a-z]+", "gu", &text)?;
    let (big, full) = visit(r"(?:\p{L}{2}|\p{L})+", "gu", &text)?;
    assert!(small * 2 < big && big < full, "{small}, {big}, {full}");
    Ok(())
}

#[test]
fn a_meter_reads_as_far_as_the_engine_must() {
    let read = |pattern, text: &str| {
        meter::Meter::build(pattern, RegexFlags::default(), DEFAULT_REGEX_SIZE_LIMIT)
            .expect("fits")
            .settled(text, 0, text.len())
            .expect("the cache has room")
    };
    // A match shows one byte late, and one more byte shows that it can't grow.
    assert_eq!(read("[a-z]+", "abc  xyz"), Some(5));
    assert_eq!(read("z", "abc zz abc"), Some(7));
    // A later `z` would make the match longer: on this line, or anywhere.
    assert_eq!(read("a.*z|a", "abc abc\nabc"), Some(8));
    assert_eq!(read("a[^z]*z|a", "abc abc\nabc"), None);
    // The DFA can't tell a word boundary next to a non-ASCII character.
    assert_eq!(read(r"\b[a-z]+\b", "abc é"), None);
}

#[test]
fn a_pattern_that_fills_its_cache_loses_its_meter() -> Result<(), VmError> {
    let (mut bytes, mut fuel) = (ByteBudget::default(), FuelBudget::new(u64::MAX));
    // Remembering which of the last 16 letters were an `a` takes up to 65,536 DFA states.
    let pattern = "[ab]*?a[ab]{15}c";
    let mut re = RegexEngine::default().compile_budgeted(pattern, "g", &mut bytes, &mut fuel)?;
    let mut seed = 1u32;
    let text: String = (0..24_000)
        .map(|i| {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            match (i % 100, seed % 2) {
                (0, _) => 'c',
                (_, 0) => 'a',
                _ => 'b',
            }
        })
        .collect();
    let (mut start, mut had_meter) = (1, false);
    while let Some(hit) = re.exec_next(&text, start, &mut bytes, &mut fuel)? {
        bytes.release(hit.charged_bytes());
        had_meter |= re.has_meter();
        start = hit.end;
    }
    assert!(had_meter && !re.has_meter());
    Ok(())
}

#[test]
fn large_capture_tables_skip_the_optional_meter() -> Result<(), VmError> {
    let (mut bytes, mut fuel) = (ByteBudget::default(), FuelBudget::new(u64::MAX));
    let input = "a!".repeat(50_000);
    // Many groups, or fewer groups with many states in a repeated expression.
    for pattern in [
        format!(r"{}(\p{{L}}*)\p{{L}}!", "()".repeat(138)),
        format!("(?:{}a?){{20}}!", "()".repeat(24)),
    ] {
        let mut re =
            RegexEngine::default().compile_budgeted(&pattern, "gu", &mut bytes, &mut fuel)?;
        for start in (2..40).step_by(2) {
            let before = fuel.consumed();
            let hit = re
                .exec_next(&input, start, &mut bytes, &mut fuel)?
                .expect("match");
            assert_eq!(hit.start, start);
            assert_eq!(
                fuel.consumed() - before,
                (input.len() - start + hit.captures.len()) as u64
            );
            bytes.release(hit.charged_bytes());
        }
        assert!(!re.has_meter());
        bytes.release(re.charged_bytes());
    }
    assert_eq!(bytes.used(), 0);
    Ok(())
}

#[test]
fn groups_and_the_table_for_them_cost_fuel() {
    let build = |pattern| {
        meter::Meter::build(pattern, RegexFlags::default(), DEFAULT_REGEX_SIZE_LIMIT).expect("fits")
    };
    // A counted repeat copies the groups inside it, and the engine steps every copy.
    let (plain, grouped) = (build("(?:[a-z]?){20}X"), build("(?:()()()()[a-z]?){20}X"));
    assert!(grouped.fuel(4, 0) > 3 * plain.fuel(4, 0));
    // The table grows with the text left, and the engine does without one that's too big.
    let table = build("([a-z]?)?X");
    assert!(table.fuel(3, 150_000) > table.fuel(3, 0) + 100);
    assert_eq!(table.fuel(3, 1 << 30), table.fuel(3, 0));
}
