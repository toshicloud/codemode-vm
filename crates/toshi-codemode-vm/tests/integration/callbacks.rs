use serde_json::{Value, json};
use toshi_codemode_vm::{StepResult, Vm, VmConfig, VmError, compile_script};

fn run(src: &str) -> Result<Value, VmError> {
    let mut vm = Vm::new(VmConfig::default());
    vm.load(compile_script(src, &Default::default())?);
    loop {
        match vm.step()? {
            StepResult::Yielded => continue,
            StepResult::Completed(o) => return Ok(o.value),
            r => panic!("{src}: {r:?}"),
        }
    }
}

#[test]
fn nested_callback_returns_and_early_exit() {
    let src = "let seen=[];let xs=[1,2,3,4];let result=xs.filter(x=>x%2).flatMap(x=>[x,x+1].map(y=>x*y));let found=xs.find(x=>{seen.push(x);return x===2});return [result,found,seen,xs.findIndex(x=>x>9),xs.some(x=>x===2),xs.every(x=>x>0)]";
    assert_eq!(
        run(src).unwrap(),
        json!([[1, 2, 9, 12], 2, [1, 2], -1, true, true])
    );
}
#[test]
fn stable_comparator_and_holes() {
    let src = "let a=[3,,undefined,1,2,10];a.sort((x,y)=>x-y);let b=[{x:2,id:0},{x:1,id:1},{x:1,id:2}];return [a,5 in a,b.sort((x,y)=>x.x-y.x).map(o=>o.id)]";
    assert_eq!(
        run(src).unwrap(),
        json!([[1, 2, 3, 10, null, null], false, [1, 2, 0]])
    );
}
#[test]
fn comparator_throw_after_partial_merges_leaves_original_intact() {
    let src = r#"
        const items = [5,4,3,2,1];
        let calls = 0;
        try {
            items.sort((a,b) => {
                if (++calls === 4) throw 17;
                return a-b;
            });
        } catch (e) { return [items, calls, e]; }
    "#;
    assert_eq!(run(src).unwrap(), json!([[5, 4, 3, 2, 1], 4, 17]));
}

#[test]
fn sparse_reduce_and_receiver() {
    let src = "let a=[,1,2,,3];let b=a.map(function(x){return this.n*x},{n:3});return [b,0 in b,a.reduce((x,y)=>x+y),a.reduceRight((s,x)=>s+x,''),Array.from(new Set([2,3,2]),(v,i)=>v+i)]";
    assert_eq!(
        run(src).unwrap(),
        json!([[null, 3, 6, null, 9], false, 6, "321", [2, 4]])
    );
}
#[test]
fn callback_throws_unwind_across_intrinsics() {
    assert_eq!(
        run("try{[1].map(x=>[x].forEach(y=>{throw y}))}catch(e){return e}").unwrap(),
        json!(1)
    );
}
#[test]
fn async_mapper_and_collection_receivers() {
    let src = "let a=[];new Map([['x',1]]).forEach((v,k,m)=>a.push([v,k,m.size]));new Set([2,2]).forEach((v,k)=>a.push(v+k));let xs=await Promise.all([2,3].map(async x=>x+await 1));return [a,xs]";
    assert_eq!(run(src).unwrap(), json!([[[1, "x", 1], 4], [3, 4]]));
}
#[test]
fn callback_depth_is_bounded() {
    assert!(matches!(
        run("function f(){return [1].map(f)}return f()"),
        Err(VmError::CallDepthExceeded { .. })
    ));
}
#[test]
fn prototype_names_do_not_mutate_intrinsics() {
    assert_eq!(
        run("const x={};x.__proto__={bad:1};try{Math.PI=3}catch(e){}return [({}).bad,Math.PI>3];")
            .unwrap(),
        json!([null, true])
    );
}

#[test]
fn find_last_to_sorted_and_group_by_use_stackless_drivers() {
    let src = r#"
        const a = [1, 2, 3, 2, 5];
        const fl = a.findLast(x => x < 4);
        const fli = a.findLastIndex(x => x === 2);
        const miss = a.findLastIndex(x => x === 99);
        const sorted = a.toSorted((x, y) => y - x);
        const g = Object.groupBy(["ant", "bear", "ape", "bat"], (w, i) => w[0]);
        const asyncG = Object.groupBy([1, 2, 3, 4], x => x % 2 === 0 ? "even" : "odd");
        return [fl, fli, miss, sorted, a, g, asyncG];
    "#;
    assert_eq!(
        run(src).unwrap(),
        json!([
            2,
            3,
            -1,
            [5, 3, 2, 2, 1],
            [1, 2, 3, 2, 5],
            { "a": ["ant", "ape"], "b": ["bear", "bat"] },
            { "odd": [1, 3], "even": [2, 4] },
        ])
    );
}
