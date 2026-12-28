//! Regex offsets, resource accounting and feature boundaries.

use super::*;
use crate::budget::{ByteBudget, FuelBudget};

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
            if message == "regex execution limit exceeded"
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
