use serde_json::{Value, json};
use toshi_codemode_vm::{StepResult, Vm, VmConfig, VmError, compile_script};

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

fn run(src: &str) -> Value {
    let result = execute(src, VmConfig::default()).expect("execute");
    let StepResult::Completed(out) = result else {
        panic!("{result:?}")
    };
    out.value
}

#[test]
fn parse_preserves_order_duplicates_and_js_numbers() {
    assert_eq!(
        run(
            r#"const x=JSON.parse('{"z":0,"10":1,"2":3,"z":-0,"x":[1e400,1e-7,1e21,"\\uD83D\\uDE00"]}');
    return [1/x.z===-Infinity,JSON.stringify(x)];"#
        ),
        json!([true, r#"{"2":3,"10":1,"z":0,"x":[null,1e-7,1e+21,"😀"]}"#])
    );
}

#[test]
fn parse_rejects_bad_tokens_and_trailing_commas() {
    assert_eq!(
        run(
            r#"let n=0;for(const s of ['','01','-.2','[1,]','{"a":0,}','null x','"\\q"','1e','[[]']) {
        try {JSON.parse(s);} catch(e){if(e.name==='SyntaxError') n++;}
    }return n;"#
        ),
        json!(9)
    );
}

#[test]
fn property_list_pretty_print_and_omissions() {
    assert_eq!(
        run(r#"const x={a:1,b:[undefined,NaN,()=>0,{a:'\n"\x01'}],c:3};
    return [JSON.stringify(x,['b','a','b',true],2),JSON.stringify(undefined)===undefined,
    JSON.stringify({x:undefined,y:()=>1,z:-0})];"#),
        json!([
            "{\n  \"b\": [\n    null,\n    null,\n    null,\n    {\n      \"a\": \"\\n\\\"\\u0001\"\n    }\n  ],\n  \"a\": 1\n}",
            true,
            r#"{"z":0}"#
        ])
    );
}

#[test]
fn cycles_are_catchable_but_siblings_may_share() {
    assert_eq!(
        run(r#"const a={};const x=[a,a];const s=JSON.stringify(x);a.x=x;
    try{JSON.stringify(x);}catch(e){return [e.name,s];}"#),
        json!(["TypeError", "[{},{}]"])
    );
}

#[test]
fn replacer_visits_preorder_and_can_remove_a_cycle() {
    assert_eq!(
        run(r#"const a={x:1,y:[2]};a.self=a;let seen='';
    const s=JSON.stringify(a,function(k,v){seen+=':'+k;if(k==='self') return undefined;
        if(k==='x') this.y[0]=4;return v;});
    return [seen,s];"#),
        json!(["::x:y:0:self", r#"{"x":1,"y":[4]}"#])
    );
}

#[test]
fn reviver_visits_postorder_deletes_and_replaces_root() {
    assert_eq!(
        run(
            r#"let seen='';return JSON.parse('{"a":[1,2],"b":3}',function(k,v){
    seen+=':'+k;if(k==='0'||k==='b')return undefined;
    if(k==='1')return v+1;
    if(k==='')return [seen,0 in v.a,'b' in v,v.a[1]];return v;});"#
        ),
        json!([":0:1:a:b:", false, false, 3])
    );
}

#[test]
fn resource_limits_stop_traversal() {
    let src = "const a=Array(1000);return JSON.stringify(a,null,10);";
    assert!(matches!(
        execute(
            src,
            VmConfig {
                max_fuel: 3000,
                ..VmConfig::default()
            }
        ),
        Err(VmError::FuelExhausted { .. })
    ));
    assert!(matches!(
        execute(
            src,
            VmConfig {
                max_heap_bytes: 48000,
                ..VmConfig::default()
            }
        ),
        Err(VmError::OutOfMemory { .. })
    ));
    assert!(matches!(
        execute(
            "return JSON.parse('[[[]]]');",
            VmConfig {
                max_call_depth: 2,
                ..VmConfig::default()
            }
        ),
        Err(VmError::CallDepthExceeded { .. })
    ));
}
