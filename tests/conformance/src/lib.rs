//! Conformance, differential oracle, and synthetic agent corpus suite for `toshi-codemode-vm`.

#[cfg(test)]
mod corpus;
#[cfg(test)]
mod stdlib;
#[cfg(test)]
mod test262;
#[cfg(test)]
mod test262_harness;

#[cfg(test)]
#[derive(Debug, Clone)]
struct ExecutionResult {
    ok: bool,
    value: serde_json::Value,
    logs: Vec<String>,
    error: Option<String>,
    error_kind: Option<String>,
    is_compile_error: bool,
}

#[cfg(test)]
fn execute_detailed(
    source: &str,
    compile: toshi_codemode_vm::CompileOptions,
    max_fuel: u64,
    max_heap_bytes: usize,
    max_slices: usize,
) -> ExecutionResult {
    use toshi_codemode_vm::{StepResult, Vm, VmConfig, compile_script};

    let config = VmConfig {
        max_fuel,
        max_heap_bytes,
        compile,
        ..VmConfig::default()
    };
    let program = match compile_script(source, &config.compile) {
        Ok(p) => p,
        Err(e) => {
            return ExecutionResult {
                ok: false,
                value: serde_json::Value::Null,
                logs: Vec::new(),
                error: Some(e.to_string()),
                error_kind: Some("CompileError".to_string()),
                is_compile_error: true,
            };
        }
    };
    let mut vm = Vm::new(config);
    vm.load(program);
    for _ in 0..max_slices {
        match vm.step() {
            Ok(StepResult::Yielded) => continue,
            Ok(StepResult::Completed(out)) => {
                let logs = out.console.into_iter().map(|c| c.message).collect();
                return ExecutionResult {
                    ok: true,
                    value: out.value,
                    logs,
                    error: None,
                    error_kind: None,
                    is_compile_error: false,
                };
            }
            Ok(StepResult::Failed(fail)) => {
                let logs = fail.console.into_iter().map(|c| c.message).collect();
                return ExecutionResult {
                    ok: false,
                    value: serde_json::Value::Null,
                    logs,
                    error: Some(fail.error.to_string()),
                    error_kind: Some(fail.error.kind),
                    is_compile_error: false,
                };
            }
            Ok(other) => {
                return ExecutionResult {
                    ok: false,
                    value: serde_json::Value::Null,
                    logs: Vec::new(),
                    error: Some(format!("{other:?}")),
                    error_kind: Some("UnexpectedStep".to_string()),
                    is_compile_error: false,
                };
            }
            Err(e) => {
                return ExecutionResult {
                    ok: false,
                    value: serde_json::Value::Null,
                    logs: Vec::new(),
                    error: Some(e.to_string()),
                    error_kind: Some("VmError".to_string()),
                    is_compile_error: false,
                };
            }
        }
    }
    ExecutionResult {
        ok: false,
        value: serde_json::Value::Null,
        logs: Vec::new(),
        error: Some("too many yield slices".to_string()),
        error_kind: Some("FuelLimit".to_string()),
        is_compile_error: false,
    }
}

#[cfg(test)]
fn execute(source: &str) -> Result<serde_json::Value, String> {
    let res = execute_detailed(
        source,
        toshi_codemode_vm::CompileOptions::default(),
        1_000_000,
        16 << 20,
        1024,
    );
    if res.ok {
        Ok(res.value)
    } else {
        Err(res.error.unwrap_or_else(|| "unknown error".into()))
    }
}

#[cfg(test)]
mod tests {
    use toshi_codemode_vm::{CompileOptions, compile_script};

    #[test]
    fn real_agent_codemode_idioms_parse_and_validate() {
        let scripts = [
            // Implicit async body + Promise.allSettled + destructuring + template literal
            r#"
            const hits = await tools.grep({ pattern: "\\.unwrap\\(", path: "src/" });
            const files = [...new Set(hits.map((m) => m.path))].slice(0, 5);
            const settled = await Promise.allSettled(files.map(async (path: string) => {
                const raw = await tools.read({ path, raw: true });
                return { path, len: raw.length };
            }));
            return settled;
            "#,
            // Try/catch + optional chaining + nullish coalescing + regex literal
            r#"
            try {
                const res = await tools.shell({ command: "cargo test" });
                const m = res?.output?.match(/test result: (\w+)/);
                return m?.[1] ?? "unknown";
            } catch (err) {
                console.error(String(err));
                return null;
            }
            "#,
        ];

        for script in scripts {
            let program = compile_script(script, &CompileOptions::default())
                .expect("representative agent script must parse and validate cleanly");
            assert!(program.uses_top_level_await);
        }
    }
}

#[cfg(test)]
mod synchronous_differential {
    use serde_json::Value;
    use std::process::Command;
    use toshi_codemode_vm::{StepResult, Vm, VmConfig, compile_script};

    #[test]
    fn strict_function_bodies_match_node() {
        let scripts = [
            "return [1,2,3].map(x=>x+1).filter(x=>x%2===0).reduce((a,b)=>a+b,0);",
            "return [3,20,1,2].sort((a,b)=>a-b).flatMap(x=>[x,x*x]);",
            "return [Array.from('😀a'),Array.of(1,2),Array.isArray([]),[1,2,3].at(-1)];",
            "let a=[1,2,3];return [a.splice(-2,1,4,5),a.reverse().join('-'),a.includes(4)];",
            "return [Object.keys({x:1,y:2}),Object.fromEntries([['a',1]]),Object.is(-0,0),Object.hasOwn({x:1},'x')];",
            "return [Number.parseInt('ff',16),Number.isNaN(NaN),Math.floor(-1.5),Math.max(1,3),Math.sign(-5),(2.5).toFixed(1)]",
            "return ['  abc '.trim().toUpperCase(),'a😀b'.slice(1,3),'abc'.padStart(6,'xy'),'😀'.codePointAt(0)]",
            "let m=new Map([['k',1]]);m.set('a',2);return [[...m],[...new Set([2,1,2])],m.size,m.has('a')];",
            "return JSON.stringify(JSON.parse('{\"k\":2}',(k,v)=>k==='k'?v+1:v),['k'],2);",
            "return ['aba'.replaceAll('a',(_,i)=>i),'a2b3'.split(/([0-9])/),'ab'.replace(/(a)(b)/,'$2$1$&')];",
            "const re=/a(b)/gi;let m=re.exec('Abc');return [m[1],m.index,re.lastIndex,re.test('c')];",
            "return [...'a1a2'.matchAll(/a([0-9])/g)].map(m=>[m[0],m[1],m.index]);",
            "let a=[],b=[];for(let i=0;i<4;i++){a.push(()=>++i);b.push(()=>i)}return [a[1](),b[1](),a[2](),b[3]()];",
            "let sum=0;outer:for(let n of [1,2,3]){for(let i=0;i<4;i++){try{if(i===n)continue outer;sum+=n}finally{sum++}}}return sum;",
            "function f(x=1,...r){const [a,b=5]=r;return {x,a,b}}return f(...[undefined,2]);",
            "let x=2;const a={x:3,f(){return ()=>this.x}};return [a.f()(),x,a?.missing?.(x++),x];",
            "let o={a:1};const k='a';let {[k]:a,...r}={...o,b:2};return [a,r];",
            "let xs=[1,,3];let [x,y=4,...z]=xs;return [y,z,1 in xs,[...xs]];",
            "let s=0;for(let i=0;i<500;i++){s+=(i&1)?i:-i}return s;",
            "function f(a){try{if(a)throw 'x';return 1}catch(e){return e}finally{if(a===2)return 3}}return [f(0),f(1),f(2)];",
            "const xs=[];for(var i=0;i<3;i++){let x=i;xs.push(()=>[x,i])}return [xs[0](),xs[2]()];",
            "return [1/0,0/0,false=='0',null==undefined,[],[1,2]+'3',-3>>>1,1<<34];",
            "return [String(1e-7),String(1e20),+'0b11',false||'x',0??1,+'  '];",
            "let x=0;return [null?.[x++],x,({x:null}).x??=7];",
            "function make(){let n=0;return {a:()=>++n,b:()=>n}}let m=make();return [m.a(),m.a(),m.b()];",
            "function f(){return g(3);function g(n){return n?g(n-1)+1:0}}return f();",
            "const obj={a:1};try{obj.x.y}catch(e){return [e.name,e instanceof TypeError]}",
            "let n=0;for(const c of '😀b'){n+=c.length}return n;",
            "const a=[1];a[3]=undefined;return [a,1 in a,3 in a];",
            "let a={x:0};a.x ||= 2;a.x &&= 4;return [a.x++,a.x];",
            "return `value: ${1+2}, ${false}, ${[2,3]}`;",
            "let x=1;do{try{x++}finally{if(x>2)break}}while(true);return x;",
        ];
        let oracle = Command::new("node")
            .args([
                "-e",
                r#"
 const bodies=JSON.parse(process.argv[1]);
 console.log(JSON.stringify(bodies.map(body=>Function('"use strict";\n'+body)())));
 "#,
                &serde_json::to_string(&scripts).unwrap(),
            ])
            .output()
            .expect("Node is required for differential conformance");
        assert!(
            oracle.status.success(),
            "{}",
            String::from_utf8_lossy(&oracle.stderr)
        );
        let expected: Vec<Value> = serde_json::from_slice(&oracle.stdout).unwrap();
        assert_eq!(scripts.len(), expected.len());
        let mut vm = Vm::new(VmConfig::default());
        for (src, want) in scripts.into_iter().zip(expected) {
            vm.load(compile_script(src, &Default::default()).expect(src));
            loop {
                match vm.step().expect(src) {
                    StepResult::Yielded => continue,
                    StepResult::Completed(out) => {
                        assert_eq!(out.value, want, "{src}");
                        break;
                    }
                    result => panic!("{src}: {result:?}"),
                }
            }
        }
    }
}
