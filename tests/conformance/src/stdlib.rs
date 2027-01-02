//! Fixed scripts only; no external input is evaluated by Node.
use std::process::Command;

#[test]
fn stdlib_matches_node() -> Result<(), Box<dyn std::error::Error>> {
    let bodies = [
        r#"return ['naïve café'.match(/\b\w+\b/g),'über uns'.match(/\b[a-z]+\b/gu),'aé'.match(/a\B/),'éΣ'.match(/\B/g)]"#,
        r#"return ['<div>'.match(/\<div\>/), 'AzZ'.match(/\A/), 'AzZ'.match(/\z/), 'foo'.match(new RegExp('\\<foo\\>'))]"#,
        r#"return ['éä'.match(/\w/u), 'éA'.match(/[\W]/gu), '٤4'.match(/[\d]/gu), '٤'.match(/\D/u), /[\b]/.test('\b'), /[\B]/.test('B')]"#,
        r#"return ['A'.match(/[\\A]/), 'a\\b'.match(/\\b/), /\\A/.source, /\bfoo\b/.source, /\<div\>/.source]"#,
        r#"return [/\u0041/.test('A'),/\w/.test('é'),/\d/.test('٤'),/[\w\d]/.test('٤'),/\0/.test('\0'),/[^]/.test('\n'),/[]/.test('A')]"#,
        r#"const r=/a/yusmig; r.lastIndex=2;return [r.flags,r.sticky,r.exec('😺A').index,r.lastIndex,r.test('😺A'),r.lastIndex]"#,
        r#"const re=/(?<k>\w+)=(?<v>\d+)/g;return ['n=42'.replace(re,'$<v>:$<k>'),[...'a=1 n=2'.matchAll(re)].map(m=>m.groups)]"#,
        r#"return [await new Promise(r=>r(7)),await new Promise((r,j)=>j('no')).catch(x=>x),await new Promise(()=>{throw 4}).catch(x=>x)]"#,
        r#"const x=Object.create(null); x.k=7;return [x instanceof Object,typeof x.hasOwnProperty, Object.hasOwn(x,'k'),({a:2}).hasOwnProperty('a'),[] instanceof Object, (()=>0) instanceof Object, 1 instanceof Object]"#,
        r#"return [Object.fromEntries(new Map([['k',3]])),Object.fromEntries(new URLSearchParams('a=1&b=2')),Object.fromEntries(new Set([['c',4]]))]"#,
        r#"return [isNaN('abc'),isFinite('42'),isFinite(null),Number.isNaN('abc'),Number.isFinite('42'),Number.isSafeInteger(2**53),Number.isSafeInteger(42),Number.MAX_SAFE_INTEGER,Number.MIN_SAFE_INTEGER]"#,
        r#"const s="a:/?x=☃+🏖#&!";return [encodeURI(s),encodeURIComponent(s),decodeURI('%2f%3F%20%20'),decodeURIComponent(encodeURIComponent(s))]"#,
        r#"try{decodeURIComponent('%f0%aa')}catch(e){return [e.name,e instanceof URIError,e instanceof Error]}"#,
        r#"const e=new AggregateError([1,2],'oops');return [e.name,e.message,e.errors,e instanceof AggregateError,e instanceof Error]"#,
        r#"const s='a\0ÿ';return [btoa(s),atob(btoa(s)),atob('Y Q=='),atob('YWI')]"#,
        r#"const b=new TextEncoder().encode('✈abc');return [[...b],new TextDecoder('utf-8').decode(b),new TextDecoder().decode(new Uint8Array([255]))]"#,
        r#"return [String.fromCharCode(65,0xd83d,0xde00),String.fromCodePoint(128512,98),(-255).toString(16),(11.5).toString(2),(35).toString(36)]"#,
        r#"const a=[1,,3];return [[...a.keys()],[...a.values()],[...a.entries()]]"#,
        r#"function f(a,b){return this.n+a+b}const o={n:5};const b=f.bind(o,1);return [f.call(o,2,3),f.apply(o,[2,3]),b(2),b.bind({n:9})(3),Math.max.apply(null,[2,4,0])]"#,
        r#"globalThis.myNumber=7;return myNumber"#,
        r#"const u=new URL('https://x:8080/a?k=2');const p=u.searchParams;u.pathname='dir/a b';u.search='?a=xyz#2';u.hash='x y';const first=u.href;u.host='EXAMPLE.org:81';u.hostname='www.example.org';u.port='080';u.protocol='http:';return [first,u.href,u.origin,u.host,u.port,p.get('a'),p===u.searchParams]"#,
        r#"const u=new URL('https://x/a');const p=u.searchParams;u.href='https://abc.org:443/b?k=v#test';p.set('k','x y');return [u.href,p===u.searchParams,u.search,p.get('k')]"#,
        r#"return [Math.E,Math.LN10,Math.LN2,Math.LOG2E,Math.LOG10E,Math.PI,Math.SQRT1_2,Math.SQRT2]"#,
        r#"return [String(Math.fround(1.337)),String(Math.fround(5.05)),String(Math.fround(2**-149)),Math.clz32(0),Math.clz32(1),Math.clz32(-1),Math.clz32(1000),Math.clz32(NaN),Math.clz32(Infinity),Math.imul(0xffffffff,5),Math.imul(0x7fffffff,2),Math.imul(-2,-3),Math.imul(NaN,5)]"#,
        r#"return [Math.hypot(),Math.hypot(-0),Math.hypot(3,4),Math.hypot(3,4,12),Math.hypot(NaN,Infinity)===Infinity,Math.hypot(Infinity,NaN)===Infinity,Math.hypot(NaN,-Infinity)===Infinity,Number.isNaN(Math.hypot(NaN,1)),Math.hypot(1e300,1e300)>1e300&&Number.isFinite(Math.hypot(1e300,1e300)),Math.hypot(1e-300,1e-300)>0]"#,
        r#"return [Object.is(Math.sin(-0),-0),Object.is(Math.tan(-0),-0),Object.is(Math.asin(-0),-0),Object.is(Math.atan(-0),-0),Object.is(Math.atan2(-0,1),-0),Object.is(Math.atan2(-0,-0),-Math.PI),Object.is(Math.sinh(-0),-0),Object.is(Math.tanh(-0),-0),Object.is(Math.asinh(-0),-0),Object.is(Math.atanh(-0),-0),Object.is(Math.expm1(-0),-0),Object.is(Math.log1p(-0),-0),Object.is(Math.cbrt(-0),-0),Object.is(Math.fround(-0),-0),Object.is(Math.hypot(-0),0),Object.is(Math.imul(-0,1),0)]"#,
        r#"const r=v=>v.toFixed(10);return [r(Math.sin(0.7)),r(Math.cos(0.7)),r(Math.tan(0.7)),r(Math.asin(0.5)),r(Math.acos(0.5)),r(Math.atan(2)),r(Math.atan2(3,-4)),r(Math.sinh(1.2)),r(Math.cosh(1.2)),r(Math.tanh(1.2)),r(Math.asinh(2.5)),r(Math.acosh(2.5)),r(Math.atanh(0.5)),r(Math.exp(1.5)),r(Math.expm1(0.25)),r(Math.log1p(0.25)),r(Math.cbrt(-27))]"#,
        r#"return [Number.isNaN(Math.asin(2)),Number.isNaN(Math.acos(-2)),Number.isNaN(Math.acosh(0.5)),Math.atanh(1)===Infinity,Math.atanh(-1)===-Infinity,Number.isNaN(Math.atanh(2)),Math.log(0)===-Infinity,Number.isNaN(Math.log(-1)),Math.log1p(-1)===-Infinity,Number.isNaN(Math.log1p(-2)),Math.expm1(-Infinity)===-1,Math.tanh(Infinity)===1,Math.tanh(-Infinity)===-1]"#,
    ];
    let output = Command::new("node")
        .args([
            "-e",
            r#"
        const AsyncFunction = (async()=>{}).constructor;
        Promise.all(JSON.parse(process.argv[1]).map(s=>AsyncFunction('"use strict";'+s)()))
            .then(r=>console.log(JSON.stringify(r)));
    "#,
        ])
        .arg(serde_json::to_string(&bodies)?)
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let expected: Vec<serde_json::Value> = serde_json::from_slice(&output.stdout)?;
    assert_eq!(expected.len(), bodies.len());
    for (source, want) in bodies.into_iter().zip(expected) {
        assert_eq!(super::execute(source), Ok(want), "{source}");
    }
    Ok(())
}
