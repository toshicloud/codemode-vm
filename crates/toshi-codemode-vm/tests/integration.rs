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
        let program =
            compile_script(src, &CompileOptions::default()).expect("valid TS agent script");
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
        budget
            .try_reserve_string(&mut buf, 40)
            .expect("within budget");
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
        assert!(matches!(
            fuel.consume(1),
            Err(VmError::FuelExhausted { .. })
        ));
    }
}

mod nursery {
    use serde_json::json;
    use toshi_codemode_vm::{CallDisposition, CallNursery, EffectClass, Label};

    #[test]
    fn shutdown_drain_cancels_reads_aborts_queued_and_quiesces_mutations() {
        let mut nursery = CallNursery::new();
        let read_id = nursery.register(
            "read",
            json!({"path": "a.rs"}),
            Label::TRUSTED_LOCAL,
            EffectClass::PureRead,
        );
        let edit_id = nursery.register(
            "edit",
            json!({"path": "b.rs"}),
            Label::TRUSTED_LOCAL,
            EffectClass::Mutating,
        );
        let dispatched = nursery.take_dispatchable();
        assert_eq!(dispatched.len(), 2);

        // Register a 3rd call that never gets dispatched before sibling failure.
        let queued_id = nursery.register(
            "write",
            json!({"path": "c.rs"}),
            Label::TRUSTED_LOCAL,
            EffectClass::Mutating,
        );
        nursery.mark_awaited(edit_id).expect("valid");

        let wait = nursery.begin_shutdown_drain();
        assert_eq!(wait.to_cancel, vec![read_id]);
        assert_eq!(wait.draining, vec![edit_id]);

        // Host confirms edit_id finished during the quiesce window.
        nursery.settle(edit_id, true).expect("settle");
        let report = nursery.finish_drain();
        assert!(report.has_completed_mutations());
        assert!(!report.has_unknown_outcomes());

        let by_id = |target| {
            report
                .entries
                .iter()
                .find(|e| e.id == target)
                .expect("entry")
        };
        assert_eq!(by_id(read_id).disposition, CallDisposition::Cancelled);
        assert_eq!(by_id(edit_id).disposition, CallDisposition::Completed);
        assert_eq!(
            by_id(queued_id).disposition,
            CallDisposition::NeverDispatched
        );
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
        assert_eq!(
            view.lines(2, 3),
            vec!["  \"mode\": \"code\",", "  \"enabled\": true"]
        );

        let re = RegexEngine::default()
            .compile("enabled", "")
            .expect("regex");
        assert_eq!(view.grep(&re, 10), vec![(3, "  \"enabled\": true")]);

        let parsed = view.parse_json().expect("valid json");
        assert_eq!(parsed.label, Label::TRUSTED_LOCAL);
    }

    #[test]
    fn per_field_labels_stay_isolated_in_objects_and_join_monotonically() {
        let mut map = IndexMap::new();
        map.insert(
            "lsp".to_owned(),
            LabeledValue::trusted(Value::String("ok".into())),
        );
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

mod synchronous {
    use serde_json::json;
    use toshi_codemode_vm::{ConsoleLevel, StepResult, Vm, VmConfig, VmError, compile_script};

    fn execute(src: &str, config: VmConfig) -> Result<StepResult, VmError> {
        let program = compile_script(src, &config.compile)?;
        let mut vm = Vm::new(config);
        vm.load(program);
        loop {
            match vm.step()? {
                StepResult::Yielded => continue,
                result => return Ok(result),
            }
        }
    }

    macro_rules! cases {
        ($($name:ident: $source:literal => $expected:tt;)*) => {
            $(
                #[test]
                fn $name() {
                    let result = execute($source, VmConfig::default()).expect($source);
                    let StepResult::Completed(out) = result else {
                        panic!("{}: {result:?}", $source)
                    };
                    assert_eq!(out.value, json!($expected), "{}", $source);
                }
            )*
        };
    }

    cases! {
        empty_body: "" => null;
        expressions_do_not_return: "1+2;" => null;
        arithmetic: "return 2 + 3 * 4 - 9 / 3;" => 11;
        exponentiation: "return 2**3**2;" => 512;
        remainder: "return -7%3;" => (-1);
        unary_negation: "return -(-7);" => 7;
        shift_sign: "return -8>>2;" => (-2);
        logical_shift: "return -1>>>0;" => 4294967295u64;
        wrapping_shift: "return 1<<34;" => 4;
        bitwise: "return (13&7) ^ (1|8);" => 12;
        invert: "return ~4294967296;" => (-1);
        fractional: "return 1.25 + .125;" => 1.375;
        nan_comparisons: "return [NaN===NaN,NaN<=0,NaN!=NaN];" => [false,false,true];
        infinity_json: "return [1/0,0/0,-Infinity];" => [null,null,null];
        to_number: "return [+'  4 ',+true,+false,+null,+'0x10',+'0b101',+'0o17',+''];" => [4,1,0,0,16,5,15,0];
        loose_equality: "return [null==undefined,0=='',false=='0',null==0,[]==false];" => [true,true,true,false,true];
        identity: "const a={};return [a===a,{}==={},[]!=[],1!=='1'];" => [true,false,true,true];
        string_order: "return ['11'<'2','11'<2,'a'>='a','😀'<'Ｚ'];" => [true,false,true,true];
        concat: "return 'x'+1+true+null+undefined;" => "x1truenullundefined";
        negative_zero: "return String(-0);" => "0";
        typeof_missing: "return typeof undeclared;" => "undefined";
        typeof_values: "return [typeof null,typeof [],typeof (()=>1),typeof 'x',typeof 1,typeof true];" => ["object","object","function","string","number","boolean"];
        not: "return [!0,!NaN,!'',!{},![]];" => [true,true,true,false,false];
        void_side_effect: "let x=0;return [void ++x,x];" => [null,1];
        comma: "let i=0;return (++i,i+=2,i);" => 3;
        logical_and: "let n=0;return [0&&++n,1&&++n,n];" => [0,1,1];
        logical_or: "return [''||'abc',true||missing];" => ["abc",true];
        nullish: "return [null??3,false??1,0??9,undefined??2];" => [3,false,0,2];
        logical_assignment: "let x=0;x||=1;x&&=4;x??=0;return x;" => 4;
        compound: "let x=4;x*=3;x>>=1;x^=3;return x;" => 5;
        prefix_and_postfix: "let n='7';return [n++,++n,--n,n--,n];" => [7,9,8,8,7];
        conditional: "return false?missing:true?2:3;" => 2;
        if_else: "let x=1;if(x===2)x=4;else x=5;return x;" => 5;
        lexical_shadow: "let x=1;{let x=2;x++;}return x;" => 1;
        var_hoist: "return x;var x=2;" => null;
        block_var: "if(true){var value=7;}return value;" => 7;
        var_redeclaration: "var x=4;var x;return x;" => 4;
        temporal_dead_zone: "let x=1;try{let y=x;let x=4;}catch(e){return e.name;}" => "ReferenceError";
        const_assignment: "const x=1;try{x=2;}catch(e){return e.name;}" => "TypeError";
        function_hoist: "return f(4);function f(x){return x*2}" => 8;
        recursion: "function f(x){return x<=1?1:x*f(x-1)}return f(6);" => 720;
        named_function: "const x=function count(n){return n?1+count(n-1):0};return x(5);" => 5;
        mutual_recursion: "function a(n){return n?b(n-1):true} function b(n){return n?a(n-1):false}return a(9);" => false;
        upvalue: "function make(n){return ()=>++n}let a=make(3),b=make(8);return [a(),a(),b()];" => [4,5,9];
        nested_arrow: "return (a=>b=>c=>a+b+c)(1)(2)(3);" => 6;
        arrow_block: "const f=x=>{let y=x+1;return y*y};return f(5);" => 36;
        parameters: "function f(a=2,b=a*3,...rest){return [a,b,rest]}return f(undefined,undefined,4,5);" => [2,6,[4,5]];
        default_lazy: "let x=0;function f(a=++x){return a}return [f(null),f(),x];" => [null,1,1];
        destructured_param: "const f=({x=3},[a,b])=>x+a+b;return f({},[2,1]);" => 6;
        method_receiver: "const o={x:5,m(n){return this.x+n}};return o.m(2);" => 7;
        lexical_receiver: "const o={x:5,m(){return ()=>this.x}};return o.m()();" => 5;
        array_spread: "return [0,...[1,2],...['x']];" => [0,1,2,"x"];
        call_spread: "const f=(x,y,z)=>x*y*z;return f(2,...[3,4]);" => 24;
        object_spread: "const x={a:1,b:2};return {...x,b:3,...null};" => {"a":1,"b":3};
        numeric_key: "const a={2:'b'};return a[1+1];" => "b";
        computed_key: "let k='z';return {[k]:1,[k+'z']:2};" => {"z":1,"zz":2};
        shorthand: "let x=4;return {x};" => {"x":4};
        destructure_object: "const {a:x=1,b:{c},...r}={b:{c:3},k:4};return [x,c,r];" => [1,3,{"k":4}];
        destructure_array: "const [a,,c=5,...rest]=[1,2,undefined,4];return [a,c,rest];" => [1,5,[4]];
        destructure_assignment: "let a,b;[a,b]=[3,4];({a:b}={a:7});return [a,b];" => [3,7];
        assignment_default: "let x,y;[x=7,...y]=[undefined,4,5];return [x,y];" => [7,[4,5]];
        member_assignment: "let a=[1];a[3]=4;return [a,a.length,1 in a];" => [[1,null,null,4],4,false];
        member_update: "let o={a:2};return [o.a++,++o.a,o.a];" => [2,4,4];
        member_compound: "let i=0,a=[2];a[i++]**=3;return [i,a];" => [1,[8]];
        member_short_circuit: "let a={x:1};a.x||=missing;a.z??=2;return a;" => {"x":1,"z":2};
        array_length: "const a=[1,2,3];a.length=1;return a;" => [1];
        membership: "return ['a' in {a:undefined},'x' in {},'length' in []];" => [true,false,true];
        hole: "return [0 in [,],0 in [undefined]];" => [false,true];
        optional_chain: "const a=null;return a?.b.c??'none';" => "none";
        optional_computed: "let i=0;null?.[++i];return i;" => 0;
        optional_call: "const a={};return a.f?.(missing)??5;" => 5;
        optional_method: "const a={x:3,f(){return this.x}};return a?.f?.();" => 3;
        grouped_method: "const o={a:1,getA(){return this.a}};return [(o?.getA)(),((o?.getA))(),(o?.getA)?.()];" => [1,1,1];
        grouped_nested_method: "const o={nested:{a:2,getA(){return this.a}}};return [(o?.nested?.getA)(),(o?.nested['getA'])()];" => [2,2];
        grouped_asserted_method: "const o={a:3,getA(){return this.a}};return (o?.getA!!)();" => 3;
        grouped_null_method: "try{(null?.getA)()}catch(e){return e.name}" => "TypeError";
        grouped_undefined_method: "try{(undefined?.getA)()}catch(e){return e.name}" => "TypeError";
        grouped_missing_method: "const o={};try{(o?.missing)()}catch(e){return e.name}" => "TypeError";
        grouped_optional_call: "const o=null;return [1,(o?.getA)?.(missing)===undefined,2]" => [1,true,2];
        grouped_optional_factory: "const o={};let n=0;try{(o.make?.().getA)(++n)}catch(e){return [e.name,n]}" => ["TypeError",1];
        string_index: "return ['hello'[1],'a😀'.length];" => ["e",3];
        interpolation: "let x=7;return `n=${x+1};${false}!`;" => "n=8;false!";
        array_conversion: "return ''+[1,[2,3],null];" => "1,2,3,";
        object_conversion: "return 'a'+{};" => "a[object Object]";
        for_loop: "let n=0;for(let i=0;i<5;i++)n+=i;return n;" => 10;
        for_closures: "const f=[];for(let i=0;i<3;i++){f.push(()=>i)}return [f[0](),f[1](),f[2]()];" => [0,1,2];
        for_var_closures: "const f=[];for(var i=0;i<3;i++)f.push(()=>i);return [f[0](),f[2]()];" => [3,3];
        for_continue_capture: "let f=[];for(let i=0;i<5;i++){if(i%2)continue;f.push(()=>i)}return [f[0](),f[1](),f[2]()];" => [0,2,4];
        for_of_capture: "let f=[];for(const x of [3,4])f.push(()=>x);return [f[0](),f[1]()];" => [3,4];
        for_of_destructure: "let s=0;for(let [x,y] of [[1,2],[3,4]])s+=x*y;return s;" => 14;
        for_of_string: "let a=[];for(const c of 'a😀')a.push(c);return a;" => ["a","😀"];
        while_break: "let n=0;while(true){if(++n===3)break;}return n;" => 3;
        do_while: "let x=0;do{x++}while(false);return x;" => 1;
        do_continue: "let x=0;do{++x;continue}while(x<3);return x;" => 3;
        labeled_continue: "let n=0;outer:for(let i=0;i<3;i++){for(let j of [1,2]){n+=j;continue outer}}return n;" => 3;
        labeled_break: "let n=0;outer:while(true){for(;;){n++;break outer}}return n;" => 1;
        catch_value: "try{throw 7}catch(x){return x+1}" => 8;
        catch_destructure: "try{throw {msg:'ok'}}catch({msg}){return msg}" => "ok";
        catch_call: "function f(){throw 'bad'}try{f()}catch(e){return e}" => "bad";
        catch_type: "try{null.a}catch(e){return e instanceof TypeError}" => true;
        catch_optional: "try{throw 3}catch{return 4}" => 4;
        error_message: "try{throw new Error('oops')}catch(e){return e.message}" => "oops";
        finally_normal: "let x=0;try{x++}finally{x*=4}return x;" => 4;
        finally_return: "try{return 1}finally{return 2}" => 2;
        finally_rethrow: "let s='';try{try{throw 'x'}finally{s+='a'}}catch(e){s+=e}return s;" => "ax";
        finally_continue: "let x=0;for(let i=0;i<3;i++){try{continue}finally{x++}}return x;" => 3;
        finally_break: "let x=0;while(true){try{break}finally{x=9}}return x;" => 9;
        finally_nested: "let a=[];function f(){try{try{return 4}finally{a.push(1)}}finally{a.push(2)}}return [f(),a];" => [4,[1,2]];
        array_instance: "return [] instanceof Array;" => true;
        type_erasure: "interface A{x:number} type B=A;const a:B={x:3} satisfies A;return (a!.x as number);" => 3;
        generic_arrow: "const id=<T>(x:T):T=>x;return id<number>(8);" => 8;
        ts_assertion: "const n=<number>42;return n;" => 42;
        parameter_tdz: "function f(a=b,b=1){return a}try{f()}catch(e){return e.name}" => "ReferenceError";
        error_brand: "return [{name:'Error'} instanceof Error,new TypeError() instanceof Error];" => [false,true];
        repeated_destructuring_key: "let {a:x,a:y,...r}={a:1,b:2};return [x,y,r];" => [1,1,{"b":2}];
        array_object_rest: "let {length,...r}=[4,5];return [length,r];" => [2,{"0":4,"1":5}];
        nested_loop_capture: "let a=[];for(let i=0;i<2;i++){for(let j=0;j<2;j++){a.push(()=>[i,j]);}}return [a[1](),a[2]()];" => [[0,1],[1,0]];
    }

    #[test]
    fn deadline_is_not_catchable() {
        let mut vm = Vm::new(VmConfig::default());
        vm.load(compile_script("try{for(;;){}}catch{return 1}", &Default::default()).unwrap());
        vm.set_deadline(Some(std::time::Instant::now()));
        assert!(matches!(vm.step(), Err(VmError::DeadlineExceeded)));
    }

    #[test]
    fn console_levels_and_byte_cap() {
        let StepResult::Completed(out) = execute(
            "console.log(1,true);console.info('x');console.warn('y');console.error('éé');return 3;",
            VmConfig {
                max_console_bytes: 11,
                ..VmConfig::default()
            },
        )
        .unwrap() else {
            panic!()
        };
        assert_eq!(
            out.console
                .iter()
                .map(|e| (e.level, e.message.as_str()))
                .collect::<Vec<_>>(),
            [
                (ConsoleLevel::Log, "1 true"),
                (ConsoleLevel::Info, "x"),
                (ConsoleLevel::Warn, "y"),
                (ConsoleLevel::Error, "é")
            ]
        );
    }
    #[test]
    fn uncaught_trace_and_console() {
        let StepResult::Failed(out) = execute(
            "function boom(){\n throw new TypeError('bad');\n}\nconsole.log('before');\nboom();",
            VmConfig::default(),
        )
        .unwrap() else {
            panic!()
        };
        assert_eq!(out.error.kind, "TypeError");
        assert_eq!(out.error.message, "bad");
        assert_eq!(out.error.stack, ["at boom (2:2)", "at <script> (5:1)"]);
        assert_eq!(out.console[0].message, "before");
    }
    #[test]
    fn resource_errors_are_not_catchable() {
        let config = VmConfig {
            max_fuel: 500,
            ..VmConfig::default()
        };
        assert!(matches!(
            execute("try{while(true){}}catch{return 1}", config),
            Err(VmError::FuelExhausted { .. })
        ));
    }
    #[test]
    fn depth_exhaustion_is_stackless() {
        let config = VmConfig {
            max_call_depth: 2500,
            ..VmConfig::default()
        };
        assert!(matches!(
            execute("function f(){return f()}return f()", config),
            Err(VmError::CallDepthExceeded { limit: 2500 })
        ));
    }
    #[test]
    fn heap_limit_stops_sparse_growth() {
        assert!(matches!(
            execute("let a=[];a[999999999]=1;", VmConfig::default()),
            Err(VmError::OutOfMemory { .. })
        ));
    }
    #[test]
    fn tiny_budget_stops_before_first_frame() {
        assert!(matches!(
            execute(
                "return 1;",
                VmConfig {
                    max_heap_bytes: 1,
                    ..VmConfig::default()
                }
            ),
            Err(VmError::OutOfMemory { .. })
        ));
    }
    #[test]
    fn gc_collects_cycles_and_preserves_captured_state() {
        let src = "let saved;for(let i=0;i<1000;i++){let x={i};x.self=x;if(i===2)saved=()=>x.self.i}return saved();";
        let StepResult::Completed(out) = execute(
            src,
            VmConfig {
                max_heap_bytes: 16384,
                ..VmConfig::default()
            },
        )
        .unwrap() else {
            panic!()
        };
        assert_eq!(out.value, json!(2));
    }
    #[test]
    fn yielding_preserves_frames_and_finally_roots() {
        let mut vm = Vm::new(VmConfig {
            max_heap_bytes: 16384,
            ..VmConfig::default()
        });
        let src =
            "function f(){try{return {x:42}}finally{for(let i=0;i<800;i++){let x=[i]}}}return f()";
        vm.load(compile_script(src, &Default::default()).unwrap());
        assert!(matches!(vm.step(), Ok(StepResult::Yielded)));
        loop {
            match vm.step().unwrap() {
                StepResult::Yielded => continue,
                StepResult::Completed(out) => {
                    assert_eq!(out.value, json!({"x":42}));
                    break;
                }
                other => panic!("{other:?}"),
            }
        }
    }
    #[test]
    fn cyclic_return_is_a_failure() {
        let result = execute("let a=[];a.push(a);return a;", VmConfig::default()).unwrap();
        assert!(matches!(result,StepResult::Failed(f) if f.error.kind=="TypeError"));
    }
    #[test]
    fn deep_return_is_bounded() {
        let result = execute(
            "let a=1;for(let i=0;i<300;i++)a=[a];return a;",
            VmConfig::default(),
        );
        assert!(matches!(result, Err(VmError::CallDepthExceeded { .. })));
    }
    #[test]
    fn recursive_syntax_is_rejected_before_parsing() {
        let code = format!("return {}true", "!".repeat(32000));
        assert!(matches!(
            execute(&code, VmConfig::default()),
            Err(VmError::Compile(_))
        ));
    }

    #[test]
    fn not_a_function_type_error_names_runtime_kind() {
        let cases = [
            ("const o = { a: 1 }; return o.map(x => x);", "undefined is not a function (missing property 'map' on object)"),
            ("const a = [1]; return a.missing();", "undefined is not a function (missing property 'missing' on array)"),
            ("const f = undefined; return f();", "undefined is not a function"),
            ("const f = null; return f();", "null is not a function"),
            ("const f = 42; return f();", "number is not a function"),
            ("const f = 'hi'; return f();", "string is not a function"),
            ("const f = {}; return f();", "object is not a function"),
        ];
        for (src, expected) in cases {
            match execute(src, VmConfig::default()).expect(src) {
                StepResult::Failed(report) => {
                    assert_eq!(report.error.kind, "TypeError", "{src}");
                    assert_eq!(report.error.message, expected, "{src}");
                }
                other => panic!("{src}: expected Failed(TypeError), got {other:?}"),
            }
        }
    }
}

#[path = "integration/asynchronous.rs"]
mod asynchronous;

#[path = "integration/arrays.rs"]
mod arrays;
#[path = "integration/callbacks.rs"]
mod callbacks;
#[path = "integration/collections.rs"]
mod collections;
#[path = "integration/thenables_and_collections.rs"]
mod thenables_and_collections;
#[path = "integration/ifc.rs"]
mod ifc;
#[path = "integration/json.rs"]
mod json;
#[path = "integration/matching.rs"]
mod matching;
#[path = "integration/numeric.rs"]
mod numeric;
#[path = "integration/strings.rs"]
mod strings;

#[path = "integration/es2025_builtins.rs"]
mod es2025_builtins;

#[path = "integration/objects.rs"]
mod objects;
#[path = "integration/session.rs"]
mod session;
#[path = "integration/persistent_session.rs"]
mod persistent_session;
#[path = "integration/control.rs"]
mod control;
#[path = "integration/corpus_compile.rs"]
mod corpus_compile;
#[path = "integration/date_url.rs"]
mod date_url;
#[path = "integration/performance.rs"]
mod performance;
#[path = "integration/diagnostics.rs"]
mod diagnostics;
#[path = "integration/diagnostics_and_ifc.rs"]
mod diagnostics_and_ifc;
#[path = "integration/policy.rs"]
mod policy;
#[path = "integration/iterators_and_cache.rs"]
mod iterators_and_cache;
