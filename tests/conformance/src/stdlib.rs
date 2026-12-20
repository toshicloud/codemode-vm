//! Fixed scripts only; no external input is evaluated by Node.
use std::process::Command;

#[test]
fn stdlib_matches_node() -> Result<(), Box<dyn std::error::Error>> {
    let bodies = [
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
