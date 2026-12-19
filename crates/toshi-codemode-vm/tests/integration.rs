//! Integration test suite for `toshi-codemode-vm`.

mod compiler {
    use toshi_codemode_vm::{CompileOptions, VmError, compile_script};

    #[test]
    fn parses_implicit_async_body_with_erasable_typescript() {
        let src = r#"
            interface Item { path: string; lines: number }
            const items: Item[] = await tools.glob({ pattern: "**/*.rs" });
            return items.map((x: Item) => x.path);
        "#;
        let program = compile_script(src, &CompileOptions::default()).expect("valid TS agent script");
        assert!(program.uses_top_level_await);
        assert!(program.has_return);
        assert_eq!(program.statement_count, 3);
    }

    #[test]
    fn rejects_unsupported_subset_constructs_with_line_numbers() {
        let cases = [
            ("class Foo {}", "class"),
            ("with (obj) { x = 1; }", "with"),
            ("function* gen() { yield 1; }", "generator"),
            ("enum Color { Red, Blue }", "enum"),
            ("import fs from 'fs';", "import"),
            ("const n = 123n;", "BigInt"),
            ("const f = new Function('return 1');", "Function"),
        ];
        for (src, needle) in cases {
            let err = compile_script(src, &CompileOptions::default()).expect_err(src);
            let msg = err.to_string();
            assert!(msg.contains(needle), "expected {needle:?} in {msg:?}");
        }
    }

    #[test]
    fn rejects_oversized_scripts() {
        let opts = CompileOptions {
            max_script_bytes: 16,
            ..CompileOptions::default()
        };
        let err = compile_script("const x = 12345678901234567890;", &opts).expect_err("too large");
        assert!(matches!(err, VmError::ScriptTooLarge { .. }));
    }
}

mod budgets {
    use toshi_codemode_vm::{ByteBudget, FuelBudget, VmError};

    #[test]
    fn byte_budget_enforces_limit_and_releases_cleanly() {
        let mut budget = ByteBudget::new(64);
        let mut buf = String::new();
        budget.try_reserve_string(&mut buf, 40).expect("within budget");
        assert_eq!(budget.used(), 40);
        assert!(matches!(
            budget.try_reserve_string(&mut buf, 30),
            Err(VmError::OutOfMemory { .. })
        ));
        budget.release(40);
        assert_eq!(budget.remaining(), 64);
    }

    #[test]
    fn fuel_budget_stops_deterministically() {
        let mut fuel = FuelBudget::new(100);
        fuel.consume(60).expect("ok");
        fuel.consume(40).expect("exact limit ok");
        assert!(matches!(fuel.consume(1), Err(VmError::FuelExhausted { .. })));
    }
}

mod nursery {
    use serde_json::json;
    use toshi_codemode_vm::{CallDisposition, CallNursery, EffectClass, Label};

    #[test]
    fn shutdown_drain_cancels_reads_aborts_queued_and_quiesces_mutations() {
        let mut nursery = CallNursery::new();
        let read_id = nursery.register("read", json!({"path": "a.rs"}), Label::TRUSTED_LOCAL, EffectClass::PureRead);
        let edit_id = nursery.register("edit", json!({"path": "b.rs"}), Label::TRUSTED_LOCAL, EffectClass::Mutating);
        let dispatched = nursery.take_dispatchable();
        assert_eq!(dispatched.len(), 2);

        // Register a 3rd call that never gets dispatched before sibling failure.
        let queued_id = nursery.register("write", json!({"path": "c.rs"}), Label::TRUSTED_LOCAL, EffectClass::Mutating);
        nursery.mark_awaited(edit_id).expect("valid");

        let wait = nursery.begin_shutdown_drain();
        assert_eq!(wait.to_cancel, vec![read_id]);
        assert_eq!(wait.draining, vec![edit_id]);

        // Host confirms edit_id finished during the quiesce window.
        nursery.settle(edit_id, true).expect("settle");
        let report = nursery.finish_drain();
        assert!(report.has_completed_mutations());
        assert!(!report.has_unknown_outcomes());

        let by_id = |target| report.entries.iter().find(|e| e.id == target).expect("entry");
        assert_eq!(by_id(read_id).disposition, CallDisposition::Cancelled);
        assert_eq!(by_id(edit_id).disposition, CallDisposition::Completed);
        assert_eq!(by_id(queued_id).disposition, CallDisposition::NeverDispatched);
    }
}

mod host_and_labels {
    use indexmap::IndexMap;
    use toshi_codemode_vm::{FileView, Label, LabeledValue, RegexEngine, Value};

    #[test]
    fn file_view_supports_zero_copy_lines_grep_and_json_with_label_preservation() {
        let view = FileView::new(
            "config.json",
            "{\n  \"mode\": \"code\",\n  \"enabled\": true\n}\n",
            Some("sha256:abc".into()),
            Label::TRUSTED_LOCAL,
        );
        assert_eq!(view.lines(2, 3), vec!["  \"mode\": \"code\",", "  \"enabled\": true"]);

        let re = RegexEngine::default().compile("enabled", "").expect("regex");
        assert_eq!(view.grep(&re, 10), vec![(3, "  \"enabled\": true")]);

        let parsed = view.parse_json().expect("valid json");
        assert_eq!(parsed.label, Label::TRUSTED_LOCAL);
    }

    #[test]
    fn per_field_labels_stay_isolated_in_objects_and_join_monotonically() {
        let mut map = IndexMap::new();
        map.insert("lsp".to_owned(), LabeledValue::trusted(Value::String("ok".into())));
        map.insert(
            "web".to_owned(),
            LabeledValue::with_label(Value::String("untrusted".into()), Label::UNTRUSTED_EXTERNAL),
        );
        assert!(!map["lsp"].label.is_untrusted());
        assert!(map["web"].label.is_untrusted());

        let (_, aggregate) = Value::Object(map).to_json();
        assert!(aggregate.is_untrusted());
        assert!(!aggregate.is_secret());
    }
}

mod regex_safety {
    use toshi_codemode_vm::RegexEngine;

    #[test]
    fn catastrophic_backtracking_pattern_finishes_in_linear_time() {
        let engine = RegexEngine::default();
        let re = engine.compile("(a+)+$", "").expect("linear regex compiles");
        let evil = format!("{}!", "a".repeat(5_000));
        assert!(!re.is_match(&evil));
    }
}
