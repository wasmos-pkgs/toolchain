//! Protocol tests: run fork-instrumented modules through the unwind/rewind sequence.
//!
//! Each fixture is run twice. The *reference* run executes the original module with a
//! `SYS_fork` that simply returns a value. The *protocol* run executes the rewritten module
//! with a host that plays the kernel's part of `docs/abi.md` section 8.1: `SYS_fork` sets the
//! state to unwinding and returns; when `_start` returns, the host writes `fork_result`, sets
//! the state to rewinding and calls `_start` again. Both runs must log the same calls in the
//! same order and leave the same data in memory, for every combination of "this fork returned
//! in the parent" and "this fork returned in the child".
//!
//! No kernel is involved. Tests that boot the real kernel belong to the conformance runner.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects
)]

use wasmos_abi::kernel_block as kb;
use wasmos_abi::{TargetHeader, TARGET_SECTION_NAME};
use wasmos_postlink::{rewrite_module, PostlinkError};
use wasmparser::{Name, NameSectionReader, Parser, Payload};
use wasmtime::{
    Caller, Config, Engine, Global, GlobalType, Linker, Memory, MemoryType, Module, Mutability,
    Store, Val, ValType,
};

const PAGES: u64 = 4;
const KB_ADDR: u64 = 0x1000;
const FRAME_BUF_START: u64 = 0x2000;
const FRAME_BUF_END: u64 = 0xF000;
/// Fixtures keep their data at or above this address; everything below belongs to the host.
const DATA_START: usize = 0x1_0000;
const PARENT_RESULT: i64 = 4242;
const CHILD_RESULT: i64 = 0;

struct Host {
    instrumented: bool,
    decisions: Vec<i64>,
    forks: usize,
    log: Vec<i64>,
}

#[derive(Debug, PartialEq)]
struct Outcome {
    forks: usize,
    log: Vec<i64>,
    data: Vec<u8>,
}

fn engine() -> Engine {
    let mut cfg = Config::new();
    cfg.wasm_memory64(true);
    cfg.wasm_threads(true);
    cfg.wasm_tail_call(true);
    cfg.wasm_function_references(true);
    cfg.wasm_gc(true);
    cfg.wasm_exceptions(true);
    Engine::new(&cfg).unwrap()
}

fn read_u32(mem: Memory, store: &Store<Host>, addr: u64) -> u32 {
    let a = usize::try_from(addr).unwrap();
    u32::from_le_bytes(mem.data(store)[a..a + 4].try_into().unwrap())
}

fn read_u64(mem: Memory, store: &Store<Host>, addr: u64) -> u64 {
    let a = usize::try_from(addr).unwrap();
    u64::from_le_bytes(mem.data(store)[a..a + 8].try_into().unwrap())
}

/// Run `_start` to completion, driving the fork protocol when `instrumented`.
fn run(wasm: &[u8], decisions: &[i64], instrumented: bool) -> Outcome {
    let engine = engine();
    let module = Module::new(&engine, wasm).unwrap();
    let mut store = Store::new(
        &engine,
        Host {
            instrumented,
            decisions: decisions.to_vec(),
            forks: 0,
            log: Vec::new(),
        },
    );
    let memory = Memory::new(&mut store, MemoryType::new64(PAGES, None)).unwrap();
    let kb_global = Global::new(
        &mut store,
        GlobalType::new(ValType::I64, Mutability::Var),
        Val::I64(i64::try_from(KB_ADDR).unwrap()),
    )
    .unwrap();

    // The kernel's part of step 1: the frame buffer exists before the first unwind.
    for (off, v) in [
        (kb::FRAME_BUF_START_OFFSET, FRAME_BUF_START),
        (kb::FRAME_BUF_END_OFFSET, FRAME_BUF_END),
        (kb::FRAME_BUF_TOP_OFFSET, FRAME_BUF_START),
    ] {
        memory
            .write(
                &mut store,
                usize::try_from(KB_ADDR + off).unwrap(),
                &v.to_le_bytes(),
            )
            .unwrap();
    }

    let mut linker: Linker<Host> = Linker::new(&engine);
    linker.define(&store, "submilli", "memory", memory).unwrap();
    linker
        .define(&store, "submilli", "__kernel_block", kb_global)
        .unwrap();
    linker
        .func_wrap("test", "log", |mut caller: Caller<'_, Host>, v: i64| {
            caller.data_mut().log.push(v);
        })
        .unwrap();
    linker
        .func_wrap(
            "linux",
            "SYS_fork",
            move |mut caller: Caller<'_, Host>| -> i64 {
                if !caller.data().instrumented {
                    let host = caller.data_mut();
                    let v = host.decisions[host.forks];
                    host.forks += 1;
                    return v;
                }
                let state_addr = usize::try_from(KB_ADDR + kb::STATE_OFFSET).unwrap();
                let mut state = [0_u8; 4];
                memory.read(&caller, state_addr, &mut state).unwrap();
                assert_eq!(
                    u32::from_le_bytes(state),
                    kb::STATE_RUNNING,
                    "SYS_fork reached the host while not running"
                );
                memory
                    .write(&mut caller, state_addr, &kb::STATE_UNWINDING.to_le_bytes())
                    .unwrap();
                0
            },
        )
        .unwrap();

    let instance = linker.instantiate(&mut store, &module).unwrap();
    let start = instance
        .get_typed_func::<(), ()>(&mut store, "_start")
        .unwrap();

    loop {
        start.call(&mut store, ()).unwrap();
        let state = read_u32(memory, &store, KB_ADDR + kb::STATE_OFFSET);
        if instrumented && state == kb::STATE_UNWINDING {
            // The entry function returned to the "kernel" with every frame saved. Continue as
            // the parent or the child: write the result and rewind.
            let host = store.data_mut();
            let result = host.decisions[host.forks];
            host.forks += 1;
            assert!(
                read_u64(memory, &store, KB_ADDR + kb::FRAME_BUF_TOP_OFFSET) > FRAME_BUF_START,
                "unwound without saving a frame"
            );
            memory
                .write(
                    &mut store,
                    usize::try_from(KB_ADDR + kb::FORK_RESULT_OFFSET).unwrap(),
                    &result.to_le_bytes(),
                )
                .unwrap();
            memory
                .write(
                    &mut store,
                    usize::try_from(KB_ADDR + kb::STATE_OFFSET).unwrap(),
                    &kb::STATE_REWINDING.to_le_bytes(),
                )
                .unwrap();
            continue;
        }
        assert_eq!(state, kb::STATE_RUNNING, "finished in a fork state");
        assert_eq!(
            read_u64(memory, &store, KB_ADDR + kb::FRAME_BUF_TOP_OFFSET),
            FRAME_BUF_START,
            "frames left in the frame buffer"
        );
        break;
    }

    Outcome {
        forks: store.data().forks,
        log: store.data().log.clone(),
        data: memory.data(&store)[DATA_START..].to_vec(),
    }
}

/// Wrap fixture functions in the module every fixture shares.
fn fixture(extra_imports: &str, body: &str) -> Vec<u8> {
    let text = format!(
        r#"(module
  (import "submilli" "memory" (memory i64 4))
  (import "linux" "SYS_fork" (func $fork (result i64)))
  (import "test" "log" (func $log (param i64)))
  {extra_imports}
  ;; result slot `slot` lives at 0x10000 + 8 * slot
  (func $put (param $slot i64) (param $v i64)
    (i64.store
      (i64.add (i64.const 0x10000) (i64.mul (local.get $slot) (i64.const 8)))
      (local.get $v)))
  {body}
  (export "_start" (func $start))
  (@custom "submilli.target" "smli\02\00\00\00\00\00\00\00\00\00\00\00")
)"#
    );
    wat::parse_str(&text).unwrap()
}

/// Rewrite `wasm` and compare protocol runs with reference runs for every decision vector of
/// length `forks`. Every path through the fixture must fork exactly `forks` times.
fn differential(wasm: &[u8], forks: usize) -> Vec<u8> {
    let (rewritten, stats) = rewrite_module(wasm).unwrap();
    assert!(stats.instrumented, "fixture was not instrumented");
    for bits in 0..(1_u32 << forks) {
        let decisions: Vec<i64> = (0..forks)
            .map(|i| {
                if bits & (1 << i) == 0 {
                    PARENT_RESULT
                } else {
                    CHILD_RESULT
                }
            })
            .collect();
        let reference = run(wasm, &decisions, false);
        let actual = run(&rewritten, &decisions, true);
        assert_eq!(reference.forks, forks, "reference run fork count");
        assert_eq!(
            actual.forks, reference.forks,
            "fork count, decisions {decisions:?}"
        );
        assert_eq!(
            actual.log, reference.log,
            "call log, decisions {decisions:?}"
        );
        assert!(
            actual.data == reference.data,
            "memory differs, decisions {decisions:?}"
        );
    }
    rewritten
}

fn check(body: &str, forks: usize) {
    let _ = differential(&fixture("", body), forks);
}

#[test]
fn straight_line() {
    check(
        r#"(func $start
             (call $log (i64.const 1))
             (call $put (i64.const 0) (call $fork))
             (call $log (i64.const 2)))"#,
        1,
    );
}

#[test]
fn value_live_on_the_operand_stack() {
    check(
        r#"(func $start (local $x i64)
             (local.set $x (i64.const 7))
             (call $put (i64.const 0)
               (i64.add (i64.mul (local.get $x) (i64.const 6)) (call $fork)))
             (call $put (i64.const 1) (local.get $x)))"#,
        1,
    );
}

#[test]
fn nested_calls_and_locals_of_every_scalar_type() {
    check(
        r#"(func $leaf (param $a i64) (result i64)
             (local $f f64) (local $g f32) (local $i i32)
             (local.set $f (f64.const 1.5))
             (local.set $g (f32.const 2.5))
             (local.set $i (i32.const 9))
             (call $log (i64.const 10))
             (local.set $a (i64.add (local.get $a) (call $fork)))
             (call $log (i64.const 11))
             (call $put (i64.const 4) (i64.trunc_f64_s (f64.mul (local.get $f) (f64.const 2))))
             (call $put (i64.const 5) (i64.trunc_f32_s (local.get $g)))
             (call $put (i64.const 6) (i64.extend_i32_s (local.get $i)))
             (local.get $a))
           (func $mid (param $a i64) (result i64)
             (local $t i64)
             (local.set $t (i64.const 100))
             (call $log (i64.const 20))
             (i64.add (local.get $t) (call $leaf (i64.add (local.get $a) (i64.const 1)))))
           (func $start
             (call $put (i64.const 0) (call $mid (i64.const 5)))
             (call $log (i64.const 30)))"#,
        1,
    );
}

#[test]
fn fork_in_a_loop() {
    check(
        r#"(func $start (local $i i64) (local $acc i64)
             (loop $l
               (call $log (local.get $i))
               (local.set $acc
                 (i64.add (i64.mul (local.get $acc) (i64.const 3)) (call $fork)))
               (local.set $i (i64.add (local.get $i) (i64.const 1)))
               (br_if $l (i64.lt_u (local.get $i) (i64.const 3))))
             (call $put (i64.const 0) (local.get $acc)))"#,
        3,
    );
}

#[test]
fn fork_in_both_arms_of_an_if() {
    check(
        r#"(func $branchy (param $sel i64) (result i64)
             (if (result i64) (i64.eqz (local.get $sel))
               (then (call $log (i64.const 1)) (i64.add (i64.const 1000) (call $fork)))
               (else (call $log (i64.const 2)) (i64.sub (i64.const 2000) (call $fork)))))
           (func $start
             (call $put (i64.const 0) (call $branchy (i64.const 0)))
             (call $put (i64.const 1) (call $branchy (i64.const 1))))"#,
        2,
    );
}

#[test]
fn fork_under_br_table() {
    check(
        r#"(func $sw (param $k i32) (result i64)
             (local $r i64)
             (block $out
               (block $b2
                 (block $b1
                   (block $b0
                     (br_table $b0 $b1 $b2 (local.get $k)))
                   (local.set $r (i64.add (i64.const 10) (call $fork)))
                   (br $out))
                 (local.set $r (i64.const 77))
                 (br $out))
               (local.set $r (i64.sub (i64.const 5) (call $fork))))
             (local.get $r))
           (func $start
             (call $put (i64.const 0) (call $sw (i32.const 0)))
             (call $put (i64.const 1) (call $sw (i32.const 1)))
             (call $put (i64.const 2) (call $sw (i32.const 2))))"#,
        2,
    );
}

#[test]
fn fork_through_an_indirect_call() {
    check(
        r#"(type $cb (func (param i64) (result i64)))
           (table $t i64 4 4 funcref)
           (elem (table $t) (i64.const 2) func $forker $plain)
           (func $forker (type $cb) (i64.add (local.get 0) (call $fork)))
           (func $plain (type $cb) (i64.mul (local.get 0) (i64.const 2)))
           (func $apply (param $f i64) (param $x i64) (result i64)
             (call $log (local.get $f))
             (call_indirect $t (type $cb) (local.get $x) (local.get $f)))
           (func $start
             (call $put (i64.const 0) (call $apply (i64.const 2) (i64.const 50)))
             (call $put (i64.const 1) (call $apply (i64.const 3) (i64.const 50))))"#,
        1,
    );
}

#[test]
fn fork_inside_try_table_and_exception_after_rewind() {
    check(
        r#"(tag $e (param i64))
           (func $thrower (param $x i64)
             (call $log (i64.const 5))
             (throw $e (i64.add (local.get $x) (call $fork))))
           (func $start (local $v i64)
             (local.set $v
               (block $h (result i64)
                 (try_table (catch $e $h)
                   (call $log (i64.const 1))
                   (call $thrower (i64.const 300)))
                 (i64.const -1)))
             (call $put (i64.const 0) (local.get $v))
             (drop
               (block $h2 (result i64)
                 (try_table (catch $e $h2)
                   (call $put (i64.const 1) (i64.add (i64.const 9) (call $fork))))
                 (i64.const 0))))"#,
        2,
    );
}

#[test]
fn tail_call_to_a_forking_function() {
    check(
        r#"(func $forker (param $x i64) (result i64)
             (i64.add (local.get $x) (call $fork)))
           (func $tail (param $x i64) (result i64)
             (call $log (i64.const 3))
             (return_call $forker (i64.mul (local.get $x) (i64.const 2))))
           (func $start
             (call $put (i64.const 0) (call $tail (i64.const 21))))"#,
        1,
    );
}

#[test]
fn recursion_with_a_fork_at_every_depth() {
    check(
        r#"(func $rec (param $n i64) (result i64)
             (if (result i64) (i64.eqz (local.get $n))
               (then (i64.const 1))
               (else
                 (i64.add
                   (i64.mul (local.get $n) (call $fork))
                   (call $rec (i64.sub (local.get $n) (i64.const 1)))))))
           (func $start
             (call $put (i64.const 0) (call $rec (i64.const 3))))"#,
        3,
    );
}

#[test]
fn atomic_instructions_in_a_forking_function() {
    check(
        r#"(func $start (local $old i64)
             (i64.atomic.store (i64.const 0x10100) (i64.const 5))
             (local.set $old (i64.atomic.rmw.add (i64.const 0x10100) (i64.const 3)))
             (call $put (i64.const 0)
               (i64.add (i64.atomic.load (i64.const 0x10100)) (call $fork)))
             (drop (i64.atomic.rmw.cmpxchg (i64.const 0x10100) (i64.const 8) (i64.const 99)))
             (call $put (i64.const 1) (i64.atomic.load (i64.const 0x10100)))
             (call $put (i64.const 2)
               (i64.extend_i32_u (i32.atomic.rmw8.xchg_u (i64.const 0x10108) (i32.const 7))))
             (i32.atomic.store16 (i64.const 0x10110) (i32.const 513))
             (call $put (i64.const 3)
               (i64.add
                 (i64.atomic.load32_u (i64.const 0x10110))
                 (i64.atomic.rmw16.sub_u (i64.const 0x10110) (i64.const 1))))
             (atomic.fence)
             (call $put (i64.const 4) (local.get $old)))"#,
        1,
    );
}

#[test]
fn vector_values_across_a_fork() {
    check(
        r#"(func $start (local $v v128)
             (local.set $v (i64x2.splat (i64.const 11)))
             (call $put (i64.const 0) (call $fork))
             (call $put (i64.const 1) (i64x2.extract_lane 1 (local.get $v)))
             (call $put (i64.const 2)
               (i64x2.extract_lane 0
                 (i64x2.add (local.get $v) (i64x2.splat (call $fork))))))"#,
        2,
    );
}

#[test]
fn block_and_if_with_parameters() {
    check(
        r#"(type $two (func (param i64 i64) (result i64)))
           (func $start
             i64.const 0
             i64.const 6
             i64.const 7
             block (type $two)
               i64.mul
               call $fork
               i64.add
             end
             call $put
             i64.const 1
             i64.const 100
             i32.const 1
             if (param i64) (result i64)
               call $fork
               i64.add
             else
               i64.const 1
               i64.add
             end
             call $put)"#,
        2,
    );
}

/// A statically linked module does not import the kernel block. postlink appends the import,
/// which shifts every defined global by one: in the instrumented function, in the function
/// that is only re-encoded, and in the export.
#[test]
fn appended_kernel_block_import_shifts_defined_globals() {
    let wasm = fixture(
        "",
        r#"(global $counter (mut i64) (i64.const 100))
           (global $step i64 (i64.const 3))
           (export "counter" (global $counter))
           (func $bump (result i64)
             (global.set $counter (i64.add (global.get $counter) (global.get $step)))
             (global.get $counter))
           (func $start
             (drop (call $bump))
             (call $put (i64.const 0) (i64.add (global.get $counter) (call $fork)))
             (call $put (i64.const 1) (call $bump)))"#,
    );
    let rewritten = differential(&wasm, 1);

    let mut kb_imports = 0;
    let mut counter_export = None;
    for payload in Parser::new(0).parse_all(&rewritten) {
        match payload.unwrap() {
            Payload::ImportSection(reader) => {
                for import in reader.into_imports() {
                    let import = import.unwrap();
                    if import.module == "submilli" && import.name == "__kernel_block" {
                        kb_imports += 1;
                    }
                }
            }
            Payload::ExportSection(reader) => {
                for export in reader {
                    let export = export.unwrap();
                    if export.name == "counter" {
                        counter_export = Some(export.index);
                    }
                }
            }
            _ => {}
        }
    }
    assert_eq!(kb_imports, 1);
    // Global 0 is now the import; `$counter` moved from 0 to 1.
    assert_eq!(counter_export, Some(1));
}

/// A module that already imports the kernel block (every position-independent module does)
/// keeps its import and its indices.
#[test]
fn existing_kernel_block_import_is_reused() {
    let wasm = fixture(
        r#"(import "submilli" "__kernel_block" (global $kb (mut i64)))"#,
        r#"(global $counter (mut i64) (i64.const 5))
           (func $start
             (global.set $counter (i64.add (global.get $counter) (i64.const 1)))
             (call $put (i64.const 0) (i64.add (global.get $counter) (call $fork))))"#,
    );
    let rewritten = differential(&wasm, 1);
    let mut kb_imports = 0;
    for payload in Parser::new(0).parse_all(&rewritten) {
        if let Payload::ImportSection(reader) = payload.unwrap() {
            for import in reader.into_imports() {
                let import = import.unwrap();
                if import.module == "submilli" && import.name == "__kernel_block" {
                    kb_imports += 1;
                }
            }
        }
    }
    assert_eq!(kb_imports, 1);
}

type NameList = Vec<(u32, String)>;

fn function_and_global_names(wasm: &[u8]) -> (NameList, NameList) {
    let mut funcs = Vec::new();
    let mut globals = Vec::new();
    for payload in Parser::new(0).parse_all(wasm) {
        if let Payload::CustomSection(sec) = payload.unwrap() {
            if sec.name() != "name" {
                continue;
            }
            let reader = NameSectionReader::new(wasmparser::BinaryReader::new(
                sec.data(),
                sec.data_offset(),
            ));
            for sub in reader {
                match sub.unwrap() {
                    Name::Function(map) => {
                        for n in map {
                            let n = n.unwrap();
                            funcs.push((n.index, n.name.to_string()));
                        }
                    }
                    Name::Global(map) => {
                        for n in map {
                            let n = n.unwrap();
                            globals.push((n.index, n.name.to_string()));
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    (funcs, globals)
}

#[test]
fn rewritten_module_keeps_its_names() {
    let wasm = fixture(
        "",
        r#"(global $counter (mut i64) (i64.const 0))
           (func $helper (result i64) (global.get $counter))
           (func $start
             (call $put (i64.const 0) (i64.add (call $helper) (call $fork))))"#,
    );
    let (before_funcs, before_globals) = function_and_global_names(&wasm);
    assert!(before_funcs.iter().any(|(_, n)| n == "start"));
    let rewritten = differential(&wasm, 1);
    let (funcs, globals) = function_and_global_names(&rewritten);

    // No function import was added, so every function keeps its index and its name.
    for entry in &before_funcs {
        assert!(funcs.contains(entry), "lost function name {entry:?}");
    }
    // The trampoline that replaces the fork import at call sites is named too.
    let trampoline: Vec<_> = funcs
        .iter()
        .filter(|(_, n)| n == "__postlink_fork_trampoline.SYS_fork")
        .collect();
    assert_eq!(trampoline.len(), 1);
    assert!(
        funcs.windows(2).all(|w| w[0].0 < w[1].0),
        "function names out of order"
    );

    // The appended global import took index 0 and is named; `$counter` moved to 1.
    assert_eq!(before_globals, vec![(0, "counter".to_string())]);
    assert_eq!(
        globals,
        vec![
            (0, "__kernel_block".to_string()),
            (1, "counter".to_string())
        ]
    );
}

#[test]
fn target_header_gets_the_fork_flag() {
    let wasm = fixture(
        "",
        r#"(func $start (call $put (i64.const 0) (call $fork)))"#,
    );
    let rewritten = differential(&wasm, 1);
    let mut flags = None;
    for payload in Parser::new(0).parse_all(&rewritten) {
        if let Payload::CustomSection(sec) = payload.unwrap() {
            if sec.name() == TARGET_SECTION_NAME {
                flags = Some(TargetHeader::decode(sec.data()).unwrap().flags);
            }
        }
    }
    assert_eq!(flags, Some(TargetHeader::FLAG_FORK_INSTRUMENTED));
}

#[test]
fn module_that_cannot_fork_is_returned_unchanged() {
    let wasm = fixture(
        "",
        r#"(func $start (call $put (i64.const 0) (i64.const 1)))
           (func $unused (result i64) (i64.atomic.load (i64.const 0x10100)))"#,
    );
    // `$fork` is imported but never called, so nothing can reach it.
    let (out, stats) = rewrite_module(&wasm).unwrap();
    assert!(!stats.instrumented);
    assert_eq!(out, wasm);
}

#[test]
fn reference_typed_argument_at_a_fork_site_is_rejected() {
    let wasm = fixture(
        "",
        r#"(func $takes_ref (param externref) (param i64) (result i64)
             (i64.add (local.get 1) (call $fork)))
           (func $start
             (drop (call $takes_ref (ref.null extern) (i64.const 1))))"#,
    );
    match rewrite_module(&wasm) {
        Err(PostlinkError::UnsupportedForkConstruct(msg)) => {
            assert!(msg.contains("reference-typed argument"), "{msg}");
        }
        other => panic!("expected a rejection, got {:?}", other.map(|(_, s)| s)),
    }
}

fn forbidden(body: &str) -> &'static str {
    match rewrite_module(&fixture("", body)) {
        Err(PostlinkError::ForbiddenInstruction { name, .. }) => name,
        other => panic!(
            "expected a forbidden instruction, got {:?}",
            other.map(|(_, s)| s)
        ),
    }
}

/// These are rejected in any function, whether or not the module forks.
#[test]
fn instructions_outside_the_abi_are_rejected() {
    assert_eq!(
        forbidden(r#"(func $start (drop (memory.grow (i64.const 1))))"#),
        "memory.grow"
    );
    assert_eq!(
        forbidden(
            r#"(func $start
                 (drop (memory.atomic.wait32 (i64.const 0x10100) (i32.const 0) (i64.const -1))))"#
        ),
        "memory.atomic.wait32"
    );
    assert_eq!(
        forbidden(
            r#"(func $start
                 (drop (memory.atomic.wait64 (i64.const 0x10100) (i64.const 0) (i64.const -1))))"#
        ),
        "memory.atomic.wait64"
    );
    assert_eq!(
        forbidden(
            r#"(func $start
                 (drop (memory.atomic.notify (i64.const 0x10100) (i32.const 1))))"#
        ),
        "memory.atomic.notify"
    );
}

/// libc's signal poll calls handlers through function pointers and is itself called at the end
/// of every syscall wrapper. A handler-shaped function that forks must not drag the poll, and
/// with it every caller of every syscall, into fork instrumentation: the kernel refuses `fork`
/// inside a handler, so nothing ever unwinds through the poll.
#[test]
fn signal_poll_is_a_barrier_for_fork_reachability() {
    let wasm = fixture(
        "",
        r#"(type $handler (func (param i32)))
           (table $t i64 4 4 funcref)
           (elem (table $t) (i64.const 2) func $forking_handler)
           ;; shaped like a signal handler, and it forks
           (func $forking_handler (type $handler)
             (call $put (i64.const 5) (call $fork)))
           ;; stands in for libc's __submilli_signal_poll: calls a handler by pointer
           (func $poll (export "__submilli_signal_poll")
             (if (i64.ne (i64.load (i64.const 0x10200)) (i64.const 0))
               (then (call_indirect $t (type $handler) (i32.const 10) (i64.const 2)))))
           ;; stands in for a syscall wrapper: everything calls the poll
           (func $wrapper (call $poll))
           (func $leaf (result i64) (call $wrapper) (i64.const 1))
           (func $start
             (call $wrapper)
             (call $put (i64.const 0) (i64.add (call $leaf) (call $fork))))"#,
    );
    let (_, stats) = rewrite_module(&wasm).unwrap();
    assert!(stats.instrumented);
    // Only `$start` and `$forking_handler` can complete a fork. `$poll`, `$wrapper` and
    // `$leaf` are left alone.
    assert_eq!(stats.fork_reachable_functions, 2);
    // And the program still behaves the same through a fork.
    let _ = differential(&wasm, 1);
}
