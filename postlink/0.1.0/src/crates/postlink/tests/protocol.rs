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
//! The host also plays RV64 dynamic code (`docs/abi.md` section 12): the gates' imports,
//! `submilli.dyncall_<sig>`, lead to a few fixed host routines that behave as machine code
//! behind a function pointer would, including forking and calling back into Wasm. See
//! [`dynamic_code`].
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
use wasmos_abi::syscalls::nr;
use wasmos_abi::{TargetHeader, DYN_BASE, TARGET_SECTION_NAME};
use wasmos_postlink::{
    dyncall_report, rewrite_module, rewrite_module_with_options, ForkClass, PostlinkError,
    PostlinkOptions,
};
use wasmparser::{Name, NameSectionReader, Parser, Payload, TypeRef};
use wasmtime::{
    Caller, Config, Engine, Extern, ExternType, Global, GlobalType, Linker, Memory, MemoryType,
    Module, Mutability, Ref, Store, Val, ValType,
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
    /// Whether `test.dyn` hands out addresses of dynamic code or table indices.
    dynamic: bool,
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

fn kb_u32(caller: &Caller<'_, Host>, memory: Memory, off: u64) -> u32 {
    let a = usize::try_from(KB_ADDR + off).unwrap();
    u32::from_le_bytes(memory.data(caller)[a..a + 4].try_into().unwrap())
}

fn kb_u64(caller: &Caller<'_, Host>, memory: Memory, off: u64) -> u64 {
    let a = usize::try_from(KB_ADDR + off).unwrap();
    u64::from_le_bytes(memory.data(caller)[a..a + 8].try_into().unwrap())
}

fn kb_write(caller: &mut Caller<'_, Host>, memory: Memory, off: u64, bytes: &[u8]) {
    let a = usize::try_from(KB_ADDR + off).unwrap();
    memory.write(caller, a, bytes).unwrap();
}

/// The interpreter's record in the frame buffer (`docs/arch.md` section 8.7): here, just the
/// one register the routines below need back.
fn push_record(caller: &mut Caller<'_, Host>, memory: Memory, x: i64) {
    let top = kb_u64(caller, memory, kb::FRAME_BUF_TOP_OFFSET);
    assert!(top + 8 <= FRAME_BUF_END, "frame buffer overflow");
    memory
        .write(
            &mut *caller,
            usize::try_from(top).unwrap(),
            &x.to_le_bytes(),
        )
        .unwrap();
    kb_write(
        caller,
        memory,
        kb::FRAME_BUF_TOP_OFFSET,
        &(top + 8).to_le_bytes(),
    );
}

fn pop_record(caller: &mut Caller<'_, Host>, memory: Memory) -> i64 {
    let top = kb_u64(caller, memory, kb::FRAME_BUF_TOP_OFFSET) - 8;
    assert!(top >= FRAME_BUF_START, "no record to pop");
    let a = usize::try_from(top).unwrap();
    let x = i64::from_le_bytes(memory.data(&*caller)[a..a + 8].try_into().unwrap());
    kb_write(caller, memory, kb::FRAME_BUF_TOP_OFFSET, &top.to_le_bytes());
    x
}

/// Table slot of the Wasm function that [`DYN_CALLS_BACK`] calls.
const CALLBACK_SLOT: u64 = 5;
/// The three pieces of "RV64 code" the host knows, all `i64 -> i64`. `test.dyn(k)` returns
/// the address of routine `k`.
const DYN_ADDS: i64 = 1;
const DYN_FORKS: i64 = 2;
const DYN_CALLS_BACK: i64 = 3;

fn dyn_address(routine: i64) -> i64 {
    i64::try_from(DYN_BASE).unwrap() + 16 * routine
}

/// The host as the RV64 interpreter, entered through a gate's `submilli.dyncall_j_j`.
///
/// - [`DYN_ADDS`]: logs 111 and returns `x + 1000`.
/// - [`DYN_FORKS`]: forks with a raw `ecall` and returns `x * 10 + fork()`.
/// - [`DYN_CALLS_BACK`]: returns `table[CALLBACK_SLOT](x, x + 1) + 7`.
///
/// Each fixture has a Wasm function that does the same, for the reference run.
///
/// The interpreter takes part in a fork as `docs/arch.md` section 8.7 says. When it has to
/// unwind it saves what it needs in the frame buffer and returns to its Wasm caller. That
/// caller, being instrumented, calls the gate again during rewind with the original target
/// and unspecified arguments; the interpreter then takes everything from its record.
fn dynamic_code(caller: &mut Caller<'_, Host>, memory: Memory, target: i64, x: i64) -> i64 {
    assert!(caller.data().instrumented || target != dyn_address(DYN_FORKS));
    let rewinding = kb_u32(caller, memory, kb::STATE_OFFSET) == kb::STATE_REWINDING;
    let x = if rewinding {
        pop_record(caller, memory)
    } else {
        x
    };

    if target == dyn_address(DYN_ADDS) {
        assert!(!rewinding, "a routine that cannot fork was rewound into");
        caller.data_mut().log.push(111);
        x + 1000
    } else if target == dyn_address(DYN_FORKS) {
        if rewinding {
            // The innermost frame: the fork is complete.
            kb_write(
                caller,
                memory,
                kb::STATE_OFFSET,
                &kb::STATE_RUNNING.to_le_bytes(),
            );
            let result = kb_u64(caller, memory, kb::FORK_RESULT_OFFSET);
            x * 10 + i64::from_le_bytes(result.to_le_bytes())
        } else {
            kb_write(
                caller,
                memory,
                kb::STATE_OFFSET,
                &kb::STATE_UNWINDING.to_le_bytes(),
            );
            push_record(caller, memory, x);
            0
        }
    } else if target == dyn_address(DYN_CALLS_BACK) {
        let Some(Extern::Table(table)) = caller.get_export("__indirect_function_table") else {
            panic!("the function table is not exported");
        };
        let Some(Ref::Func(Some(callee))) = table.get(&mut *caller, CALLBACK_SLOT) else {
            panic!("no function in the callback slot");
        };
        let mut out = [Val::I64(0)];
        // During rewind these arguments are stale too; the callee restores its own.
        callee
            .call(&mut *caller, &[Val::I64(x), Val::I64(x + 1)], &mut out)
            .unwrap();
        if kb_u32(caller, memory, kb::STATE_OFFSET) == kb::STATE_UNWINDING {
            push_record(caller, memory, x);
            return 0;
        }
        out[0].unwrap_i64() + 7
    } else {
        panic!("call to unknown dynamic code at {target:#x}");
    }
}

/// The host's side of a call that creates a process. Without instrumentation it returns the
/// next decision at once; with it, it starts the unwind (`docs/abi.md` section 8.1, step 1).
fn host_fork(caller: &mut Caller<'_, Host>, memory: Memory) -> i64 {
    if !caller.data().instrumented {
        let host = caller.data_mut();
        let v = host.decisions[host.forks];
        host.forks += 1;
        return v;
    }
    let state_addr = usize::try_from(KB_ADDR + kb::STATE_OFFSET).unwrap();
    let mut state = [0_u8; 4];
    memory.read(&*caller, state_addr, &mut state).unwrap();
    assert_eq!(
        u32::from_le_bytes(state),
        kb::STATE_RUNNING,
        "a forking call reached the host while not running"
    );
    memory
        .write(caller, state_addr, &kb::STATE_UNWINDING.to_le_bytes())
        .unwrap();
    0
}

/// Run `_start` to completion, driving the fork protocol when `instrumented`.
fn run(wasm: &[u8], decisions: &[i64], instrumented: bool) -> Outcome {
    run_with(wasm, decisions, instrumented, false)
}

/// [`run`], with `test.dyn` handing out addresses of dynamic code when `dynamic`.
fn run_with(wasm: &[u8], decisions: &[i64], instrumented: bool, dynamic: bool) -> Outcome {
    let engine = engine();
    let module = Module::new(&engine, wasm).unwrap();
    let mut store = Store::new(
        &engine,
        Host {
            instrumented,
            dynamic,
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
        .func_wrap("test", "dyn", |caller: Caller<'_, Host>, routine: i64| {
            if caller.data().dynamic {
                dyn_address(routine)
            } else {
                routine
            }
        })
        .unwrap();
    // The signal-poll import postlink adds to position-independent modules. Only the patched
    // engine calls it (`tests/safepoint`), so here it must never run.
    for import in module.imports() {
        if import.name() == "__submilli_signal_poll" {
            linker
                .func_wrap(
                    import.module(),
                    import.name(),
                    || -> wasmtime::Result<()> {
                        panic!("__submilli_signal_poll called by stock Wasmtime")
                    },
                )
                .unwrap();
        }
    }
    // The gates' imports. Only `i64 -> i64` has dynamic code behind it here.
    for import in module.imports() {
        let ExternType::Func(ty) = import.ty() else {
            continue;
        };
        if import.module() != "submilli" || !import.name().starts_with("dyncall_") {
            continue;
        }
        let name = import.name().to_string();
        linker
            .func_new(
                "submilli",
                import.name(),
                ty,
                move |mut caller, args, out| {
                    assert_eq!(name, "dyncall_j_j", "no dynamic code with this signature");
                    let (x, target) = (args[0].unwrap_i64(), args[1].unwrap_i64());
                    out[0] = Val::I64(dynamic_code(&mut caller, memory, target, x));
                    Ok(())
                },
            )
            .unwrap();
    }
    linker
        .func_wrap(
            "linux",
            "SYS_fork",
            move |mut caller: Caller<'_, Host>| -> i64 { host_fork(&mut caller, memory) },
        )
        .unwrap();
    // The import for a syscall whose number is only known at run time. `clone` creates a
    // process through it as `SYS_fork` does; any other number here returns its first argument.
    linker
        .func_wrap(
            "linux",
            "SYS__syscall",
            move |mut caller: Caller<'_, Host>,
                  number: i64,
                  a: i64,
                  _: i64,
                  _: i64,
                  _: i64,
                  _: i64,
                  _: i64|
                  -> i64 {
                if number == i64::from(nr::CLONE) {
                    host_fork(&mut caller, memory)
                } else {
                    a
                }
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

/// [`fixture`] for a position-independent module: the same, with a `dylink.0` section.
fn pic_fixture(extra_imports: &str, body: &str) -> Vec<u8> {
    let mut wasm = fixture(extra_imports, body);
    // An empty `dylink.0` section: a custom section is id 0, its size, then its name.
    let name = b"dylink.0";
    let mut section = vec![
        0_u8,
        u8::try_from(name.len() + 1).unwrap(),
        u8::try_from(name.len()).unwrap(),
    ];
    section.extend_from_slice(name);
    // Custom sections may appear anywhere after the header; put it first.
    wasm.splice(8..8, section);
    wasm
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

/// The number of a syscall made through `linux.SYS__syscall` is only known at run time and can
/// be `clone`'s (`docs/abi.md` section 8.2), so every caller of that import can unwind. A call
/// with another number goes through the same instrumented frames and just returns.
#[test]
fn clone_through_the_generic_syscall_import() {
    let wasm = fixture(
        r#"(import "linux" "SYS__syscall"
             (func $syscall (param i64 i64 i64 i64 i64 i64 i64) (result i64)))"#,
        r#"(func $raw (param $nr i64) (param $a i64) (result i64)
             (call $log (local.get $nr))
             (call $syscall (local.get $nr) (local.get $a)
               (i64.const 0) (i64.const 0) (i64.const 0) (i64.const 0) (i64.const 0)))
           (func $start
             (local $kept i64)
             (local.set $kept (i64.const 31))
             ;; getpid's number: no process is created.
             (call $put (i64.const 0) (call $raw (i64.const 172) (i64.const 5)))
             ;; clone(SIGCHLD)
             (call $put (i64.const 1) (call $raw (i64.const 220) (i64.const 17)))
             (call $put (i64.const 2) (local.get $kept)))"#,
    );
    let _ = differential(&wasm, 1);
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

// ---- dynamic-call gates ---------------------------------------------------------------------

fn header_flags(wasm: &[u8]) -> Option<u32> {
    for payload in Parser::new(0).parse_all(wasm) {
        if let Payload::CustomSection(sec) = payload.unwrap() {
            if sec.name() == TARGET_SECTION_NAME {
                return Some(TargetHeader::decode(sec.data()).unwrap().flags);
            }
        }
    }
    None
}

fn function_imports(wasm: &[u8]) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for payload in Parser::new(0).parse_all(wasm) {
        if let Payload::ImportSection(reader) = payload.unwrap() {
            for import in reader.into_imports() {
                let import = import.unwrap();
                if matches!(import.ty, TypeRef::Func(_)) {
                    out.push((import.module.to_string(), import.name.to_string()));
                }
            }
        }
    }
    out
}

fn dyncall_imports(wasm: &[u8]) -> Vec<String> {
    function_imports(wasm)
        .into_iter()
        .filter(|(module, _)| module == "submilli")
        .map(|(_, name)| name)
        .collect()
}

const MAY_FORK: PostlinkOptions = PostlinkOptions {
    dyncall_may_fork: true,
};

/// A fixture that calls function pointers obtained from `test.dyn`.
///
/// The reference module has Wasm functions in table slots 1 to 3 that do what the host's
/// dynamic routines do, and `test.dyn(k)` returns `k`. The module under test has those slots
/// empty and gets the routines' addresses instead. `rest` is the same in both.
fn dyn_fixture(reference: bool, rest: &str) -> Vec<u8> {
    let stand_ins = if reference {
        r#"(elem (table $t) (i64.const 1) func $adds $forks $calls_back)
           (func $adds (type $j_j)
             (call $log (i64.const 111))
             (i64.add (local.get 0) (i64.const 1000)))
           (func $forks (type $j_j)
             (i64.add (i64.mul (local.get 0) (i64.const 10)) (call $fork)))
           (func $calls_back (type $j_j)
             (i64.add
               (call_indirect $t (type $jj_j)
                 (local.get 0) (i64.add (local.get 0) (i64.const 1)) (i64.const 5))
               (i64.const 7)))"#
    } else {
        ""
    };
    fixture(
        r#"(import "test" "dyn" (func $dyn (param i64) (result i64)))"#,
        &format!(
            r#"(type $j_j (func (param i64) (result i64)))
               (type $jj_j (func (param i64 i64) (result i64)))
               (table $t i64 8 8 funcref)
               {stand_ins}
               {rest}"#
        ),
    )
}

/// Rewrite the module under test with `options` and compare it, with dynamic code behind its
/// function pointers, against the reference module for every decision vector.
fn dyn_differential(rest: &str, forks: usize, options: PostlinkOptions) -> Vec<u8> {
    let reference = dyn_fixture(true, rest);
    let (rewritten, _) =
        rewrite_module_with_options(&dyn_fixture(false, rest), &[], options).unwrap();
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
        let expected = run(&reference, &decisions, false);
        let instrumented =
            header_flags(&rewritten).unwrap() & TargetHeader::FLAG_FORK_INSTRUMENTED != 0;
        let actual = run_with(&rewritten, &decisions, instrumented, true);
        assert_eq!(expected.forks, forks, "reference run fork count");
        assert_eq!(actual.forks, forks, "fork count, decisions {decisions:?}");
        assert_eq!(
            actual.log, expected.log,
            "call log, decisions {decisions:?}"
        );
        assert!(
            actual.data == expected.data,
            "memory differs, decisions {decisions:?}"
        );
    }
    rewritten
}

/// A pointer at or above `DYN_BASE` goes to the bridge and one below it to the table, through
/// the same call site, in a module that has nothing to do with `fork`.
#[test]
fn gate_sends_dynamic_targets_to_the_bridge() {
    let rest = r#"(elem (table $t) (i64.const 4) func $double)
           (func $double (type $j_j) (i64.mul (local.get 0) (i64.const 2)))
           (func $apply (param $f i64) (param $x i64) (result i64)
             (call_indirect $t (type $j_j) (local.get $x) (local.get $f)))
           (func $start
             (call $put (i64.const 0) (call $apply (i64.const 4) (i64.const 21)))
             (call $put (i64.const 1) (call $apply (call $dyn (i64.const 1)) (i64.const 21))))"#;
    let (rewritten, stats) =
        rewrite_module_with_options(&dyn_fixture(false, rest), &[], PostlinkOptions::default())
            .unwrap();
    assert!(!stats.instrumented);
    assert_eq!((stats.gates, stats.gated_calls), (1, 1));
    assert_eq!(stats.fork_class, Some(ForkClass::CannotFork));
    assert_eq!(dyncall_imports(&rewritten), ["dyncall_j_j"]);
    assert_eq!(header_flags(&rewritten), Some(0));
    let _ = dyn_differential(rest, 0, PostlinkOptions::default());
}

/// Gates are named after the signature, one per signature however many sites call it, and a
/// signature the bridge cannot carry gets a gate without an import.
#[test]
fn one_gate_per_signature_named_as_the_abi_says() {
    let wasm = fixture(
        "",
        r#"(type $v_v (func))
           (type $i_jji (func (param i64 i64 i32) (result i32)))
           (type $d_fd (func (param f32 f64) (result f64)))
           (type $two (func (result i64 i64)))
           (type $vec (func (param v128)))
           (table $t i64 8 8 funcref)
           (func $start
             (call_indirect $t (type $v_v) (i64.const 2))
             (call_indirect $t (type $v_v) (i64.const 3))
             (drop (call_indirect $t (type $i_jji)
               (i64.const 1) (i64.const 2) (i32.const 3) (i64.const 2)))
             (drop (call_indirect $t (type $d_fd) (f32.const 1) (f64.const 2) (i64.const 2)))
             (call_indirect $t (type $two) (i64.const 2)) (drop) (drop)
             (call_indirect $t (type $vec) (v128.const i64x2 0 0) (i64.const 2)))"#,
    );
    let (rewritten, stats) = rewrite_module(&wasm).unwrap();
    assert_eq!((stats.gates, stats.gated_calls), (5, 6));
    let mut imports = dyncall_imports(&rewritten);
    imports.sort();
    assert_eq!(imports, ["dyncall_d_fd", "dyncall_i_jji", "dyncall_v_v"]);
    let (funcs, _) = function_and_global_names(&rewritten);
    let gates = funcs
        .iter()
        .filter(|(_, name)| name.starts_with("__postlink_gate."))
        .count();
    assert_eq!(gates, 5);
    assert!(funcs.iter().any(|(_, n)| n == "__postlink_gate.i_jji"));
}

/// A signature without a bridge still works for table targets and traps for dynamic ones.
#[test]
fn signature_without_a_bridge_traps_for_dynamic_targets() {
    let module = |target: &str| {
        fixture(
            "",
            &format!(
                r#"(type $two (func (param i64) (result i64 i64)))
                   (table $t i64 4 4 funcref)
                   (elem (table $t) (i64.const 2) func $pair)
                   (func $pair (type $two) (local.get 0) (i64.add (local.get 0) (i64.const 1)))
                   (func $start
                     (call_indirect $t (type $two) (i64.const 40) (i64.const {target}))
                     (call $put (i64.const 1))
                     (call $put (i64.const 0)))"#
            ),
        )
    };
    let (table_call, _) = rewrite_module(&module("2")).unwrap();
    assert!(dyncall_imports(&table_call).is_empty());
    assert_eq!(
        run(&table_call, &[], false),
        run(&module("2"), &[], false),
        "a table target behaves as before"
    );

    let (dynamic_call, _) = rewrite_module(&module("0x1000040")).unwrap();
    let engine = engine();
    let compiled = Module::new(&engine, &dynamic_call).unwrap();
    let mut store = Store::new(
        &engine,
        Host {
            instrumented: false,
            dynamic: true,
            decisions: Vec::new(),
            forks: 0,
            log: Vec::new(),
        },
    );
    let memory = Memory::new(&mut store, MemoryType::new64(PAGES, None)).unwrap();
    let mut linker: Linker<Host> = Linker::new(&engine);
    linker.define(&store, "submilli", "memory", memory).unwrap();
    linker
        .func_wrap("linux", "SYS_fork", || -> i64 { 0 })
        .unwrap();
    linker.func_wrap("test", "log", |_: i64| {}).unwrap();
    let instance = linker.instantiate(&mut store, &compiled).unwrap();
    let start = instance
        .get_typed_func::<(), ()>(&mut store, "_start")
        .unwrap();
    let trap = start.call(&mut store, ()).unwrap_err();
    assert_eq!(
        trap.downcast_ref::<wasmtime::Trap>(),
        Some(&wasmtime::Trap::UnreachableCodeReached)
    );
}

/// A tail call through a gate is still a tail call: a million of them fit in the stack.
#[test]
fn tail_call_through_a_gate_runs_in_constant_stack() {
    check_no_fork(
        r#"(type $count (func (param i64 i64) (result i64)))
           (table $t i64 4 4 funcref)
           (elem (table $t) (i64.const 2) func $down)
           (func $down (type $count)
             (if (i64.eqz (local.get 0)) (then (return (local.get 1))))
             (return_call_indirect $t (type $count)
               (i64.sub (local.get 0) (i64.const 1))
               (i64.add (local.get 1) (i64.const 3))
               (i64.const 2)))
           (func $start
             (call $put (i64.const 0)
               (call_indirect $t (type $count) (i64.const 1000000) (i64.const 0) (i64.const 2))))"#,
    );
}

/// Run a fixture that never forks before and after rewriting; it must behave the same.
fn check_no_fork(body: &str) {
    let wasm = fixture("", body);
    let (rewritten, stats) = rewrite_module(&wasm).unwrap();
    assert!(!stats.instrumented);
    assert!(stats.gates > 0, "fixture has no indirect call");
    assert_eq!(run(&rewritten, &[], false), run(&wasm, &[], false));
}

/// Running the tool on its own output adds nothing: gates are recognised and left alone.
#[test]
fn rewriting_a_gated_module_again_changes_nothing() {
    let wasm = fixture(
        "",
        r#"(type $j_j (func (param i64) (result i64)))
           (type $two (func (result i64 i64)))
           (table $t i64 4 4 funcref)
           (elem (table $t) (i64.const 2) func $double)
           (func $double (type $j_j) (i64.mul (local.get 0) (i64.const 2)))
           (func $start
             (call $put (i64.const 0) (call_indirect $t (type $j_j) (i64.const 4) (i64.const 2)))
             (if (i64.eqz (i64.const 1))
               (then (call_indirect $t (type $two) (i64.const 3)) (drop) (drop))))"#,
    );
    let (once, first) = rewrite_module(&wasm).unwrap();
    assert_eq!(first.gates, 2);
    let (twice, second) = rewrite_module(&once).unwrap();
    assert_eq!(second.gates, 0);
    assert_eq!(twice, once);
}

#[test]
fn function_table_with_32_bit_indices_is_rejected() {
    let wasm = fixture(
        "",
        r#"(type $v_v (func))
           (table $t 4 4 funcref)
           (func $start (call_indirect $t (type $v_v) (i32.const 2)))"#,
    );
    assert!(matches!(
        rewrite_module(&wasm),
        Err(PostlinkError::FunctionTableIndexType)
    ));
}

/// RV64 code that forks with a raw `ecall`. Nothing in the Wasm module reaches `fork`, so
/// only `--dyncall-may-fork` makes the frames above the gate able to unwind.
#[test]
fn fork_by_dynamic_code_under_dyncall_may_fork() {
    let rest = r#"(func $apply (param $f i64) (param $x i64) (result i64)
             (local $kept i64)
             (local.set $kept (i64.mul (local.get $x) (i64.const 3)))
             (i64.add
               (call_indirect $t (type $j_j) (local.get $x) (local.get $f))
               (local.get $kept)))
           (func $start
             (call $put (i64.const 0) (call $apply (call $dyn (i64.const 2)) (i64.const 6)))
             (call $put (i64.const 1) (call $apply (call $dyn (i64.const 1)) (i64.const 6))))"#;

    let (plain, stats) =
        rewrite_module_with_options(&dyn_fixture(false, rest), &[], PostlinkOptions::default())
            .unwrap();
    assert!(!stats.instrumented, "nothing here reaches fork by itself");
    assert_eq!(stats.fork_class, Some(ForkClass::CannotFork));
    assert_eq!(header_flags(&plain), Some(0));

    let rewritten = dyn_differential(rest, 1, MAY_FORK);
    assert_eq!(
        header_flags(&rewritten),
        Some(TargetHeader::FLAG_FORK_INSTRUMENTED | TargetHeader::FLAG_DYNCALL_MAY_FORK)
    );
}

/// `wasm-ld --dyncall-may-fork` sets the flag in the header it writes; a module that arrives
/// with it is rewritten as if the option had been given here.
#[test]
fn flag_set_by_the_linker_turns_the_option_on() {
    let rest = r#"(func $start
             (call $put (i64.const 0)
               (call_indirect $t (type $j_j) (i64.const 6) (call $dyn (i64.const 2)))))"#;
    let mut wasm = dyn_fixture(false, rest);
    let header = wasm
        .windows(5)
        .position(|w| w == b"smli\x02")
        .expect("target header");
    assert_eq!(wasm[header + 12], 0);
    wasm[header + 12] = u8::try_from(TargetHeader::FLAG_DYNCALL_MAY_FORK).unwrap();

    let (rewritten, stats) = rewrite_module(&wasm).unwrap();
    assert!(stats.instrumented);
    assert_eq!(
        header_flags(&rewritten),
        Some(TargetHeader::FLAG_FORK_INSTRUMENTED | TargetHeader::FLAG_DYNCALL_MAY_FORK)
    );
    // The report still compares the module with and without the flag.
    let report = dyncall_report(&wasm, &[]).unwrap();
    assert_eq!(report.without_flag.instrumented_functions, 0);
    assert_eq!(report.with_flag.instrumented_functions, 1);
}

/// RV64 code that calls back into a Wasm function that forks. The callback has a signature of
/// its own, so without the flag the call into the dynamic code is not a fork site.
const CALLBACK_FORKS: &str = r#"(elem (table $t) (i64.const 5) func $callback)
           (func $callback (type $jj_j)
             (call $log (local.get 1))
             (i64.add (i64.add (local.get 0) (local.get 1)) (call $fork)))
           (func $apply (param $f i64) (param $x i64) (result i64)
             (local $kept i64)
             (local.set $kept (i64.mul (local.get $x) (i64.const 3)))
             (i64.add
               (call_indirect $t (type $j_j) (local.get $x) (local.get $f))
               (local.get $kept)))
           (func $start
             (call $put (i64.const 0) (call $apply (call $dyn (i64.const 3)) (i64.const 6)))
             (call $put (i64.const 1) (call $apply (call $dyn (i64.const 3)) (i64.const 9))))"#;

#[test]
fn fork_in_a_callback_from_dynamic_code() {
    let (plain, stats) = rewrite_module_with_options(
        &dyn_fixture(false, CALLBACK_FORKS),
        &[],
        PostlinkOptions::default(),
    )
    .unwrap();
    // Only `$callback` can complete a fork. It is in the table, so dynamic code can reach
    // `fork`, and nothing above the gate could unwind: the fourth class.
    assert_eq!(stats.fork_reachable_functions, 1);
    assert_eq!(
        stats.fork_class,
        Some(ForkClass::FromDynamicCodeNotInstrumented)
    );
    assert_eq!(
        header_flags(&plain),
        Some(TargetHeader::FLAG_FORK_INSTRUMENTED | TargetHeader::FLAG_FORK_FROM_TABLE)
    );

    let (_, stats) =
        rewrite_module_with_options(&dyn_fixture(false, CALLBACK_FORKS), &[], MAY_FORK).unwrap();
    assert_eq!(stats.fork_reachable_functions, 3);
    assert_eq!(
        stats.fork_class,
        Some(ForkClass::FromDynamicCodeInstrumented)
    );
    let rewritten = dyn_differential(CALLBACK_FORKS, 2, MAY_FORK);
    assert_eq!(
        header_flags(&rewritten),
        Some(
            TargetHeader::FLAG_FORK_INSTRUMENTED
                | TargetHeader::FLAG_DYNCALL_MAY_FORK
                | TargetHeader::FLAG_FORK_FROM_TABLE
        )
    );
}

/// A module that forks, with no fork-reaching function in the table: the second class.
#[test]
fn fork_not_reachable_from_dynamic_code() {
    let wasm = fixture(
        "",
        r#"(type $j_j (func (param i64) (result i64)))
           (table $t i64 4 4 funcref)
           (elem (table $t) (i64.const 2) func $double)
           (func $double (type $j_j) (i64.mul (local.get 0) (i64.const 2)))
           (func $start
             (call $put (i64.const 0)
               (i64.add (call_indirect $t (type $j_j) (i64.const 4) (i64.const 2)) (call $fork))))"#,
    );
    let (rewritten, stats) = rewrite_module(&wasm).unwrap();
    assert_eq!(stats.fork_class, Some(ForkClass::NotFromDynamicCode));
    assert_eq!(
        header_flags(&rewritten),
        Some(TargetHeader::FLAG_FORK_INSTRUMENTED)
    );
    let _ = differential(&wasm, 1);
}

/// The report says what the flag would cost without the caller having to link twice.
#[test]
fn report_compares_the_module_with_and_without_the_flag() {
    let wasm = dyn_fixture(false, CALLBACK_FORKS);
    let report = dyncall_report(&wasm, &[]).unwrap();
    assert_eq!(report.class, ForkClass::FromDynamicCodeNotInstrumented);
    assert_eq!((report.gates, report.gated_calls), (1, 1));
    assert_eq!(report.without_flag.instrumented_functions, 1);
    assert_eq!(report.with_flag.instrumented_functions, 3);
    assert!(report.linked_code_bytes < report.without_flag.code_bytes);
    assert!(report.without_flag.code_bytes < report.with_flag.code_bytes);
    assert!(report.without_flag.module_bytes < report.with_flag.module_bytes);

    // An instrumented module can no longer be analysed, nor be given the flag afterwards.
    let (instrumented, _) = rewrite_module(&wasm).unwrap();
    assert!(matches!(
        dyncall_report(&instrumented, &[]),
        Err(PostlinkError::AlreadyInstrumented)
    ));
    assert!(matches!(
        rewrite_module_with_options(&instrumented, &[], MAY_FORK),
        Err(PostlinkError::AlreadyInstrumented)
    ));
}

// ---- the signal-poll import of position-independent modules ---------------------------------

fn func_import_types(
    wasm: &[u8],
) -> Vec<(
    String,
    String,
    Vec<wasmparser::ValType>,
    Vec<wasmparser::ValType>,
)> {
    let mut types = Vec::new();
    let mut out = Vec::new();
    for payload in Parser::new(0).parse_all(wasm) {
        match payload.unwrap() {
            Payload::TypeSection(reader) => {
                for ty in reader.into_iter_err_on_gc_types() {
                    types.push(ty.unwrap());
                }
            }
            Payload::ImportSection(reader) => {
                for import in reader.into_imports() {
                    let import = import.unwrap();
                    if let TypeRef::Func(idx) = import.ty {
                        let fty = &types[usize::try_from(idx).unwrap()];
                        out.push((
                            import.module.to_string(),
                            import.name.to_string(),
                            fty.params().to_vec(),
                            fty.results().to_vec(),
                        ));
                    }
                }
            }
            _ => {}
        }
    }
    out
}

fn has_poll_import(wasm: &[u8]) -> bool {
    func_import_types(wasm)
        .iter()
        .any(|(module, name, params, results)| {
            module == "env"
                && name == "__submilli_signal_poll"
                && params.is_empty()
                && results.is_empty()
        })
}

/// A shared library that never calls the poll gets the import the engine needs, with the type
/// it looks for, and still behaves the same.
#[test]
fn pic_module_gains_the_signal_poll_import() {
    let body = r#"(type $j_j (func (param i64) (result i64)))
           (table $t i64 4 4 funcref)
           (elem (table $t) (i64.const 2) func $double)
           (func $double (type $j_j) (i64.mul (local.get 0) (i64.const 2)))
           ;; `for (;;) {}`: no call, so no import of the poll either
           (func $spin (export "spin") (loop (br 0)))
           (func $start
             (call $log (i64.const 7))
             (call $put (i64.const 0)
               (call_indirect $t (type $j_j) (i64.const 21) (i64.const 2))))"#;
    let wasm = pic_fixture("", body);
    assert!(!has_poll_import(&wasm));
    let (rewritten, stats) = rewrite_module(&wasm).unwrap();
    assert!(stats.signal_poll_import_added);
    assert!(has_poll_import(&rewritten));
    assert_eq!(run(&rewritten, &[], false), run(&wasm, &[], false));

    // Running the tool again adds nothing.
    let (again, stats) = rewrite_module(&rewritten).unwrap();
    assert!(!stats.signal_poll_import_added);
    assert_eq!(again, rewritten);
}

/// The appended import shifts every defined function, gates and fork trampolines included;
/// a forking library still goes through the fork protocol correctly.
#[test]
fn pic_module_that_forks_through_a_pointer_gains_the_import() {
    let wasm = pic_fixture(
        "",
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
    );
    let rewritten = differential(&wasm, 1);
    assert!(has_poll_import(&rewritten));
}

/// Only position-independent modules that have no poll of their own get the import.
#[test]
fn modules_with_a_poll_or_without_dylink_are_left_alone() {
    let spin = r#"(func $spin (export "spin") (loop (br 0)))
                  (func $start (call $put (i64.const 0) (i64.const 1)))"#;

    // Statically linked: libc is inside, and defines the poll.
    let (out, stats) = rewrite_module(&fixture("", spin)).unwrap();
    assert!(!stats.signal_poll_import_added);
    assert!(!has_poll_import(&out));

    // libc.so: defines and exports the poll.
    let libc_like = pic_fixture(
        "",
        r#"(func $poll (export "__submilli_signal_poll"))
           (func $start (call $poll) (call $put (i64.const 0) (i64.const 1)))"#,
    );
    let (out, stats) = rewrite_module(&libc_like).unwrap();
    assert!(!stats.signal_poll_import_added);
    assert_eq!(out, libc_like);

    // A library that calls the poll already imports it.
    let importer = pic_fixture(
        r#"(import "env" "__submilli_signal_poll" (func $poll))"#,
        r#"(func $start (call $put (i64.const 0) (i64.const 1)))"#,
    );
    let (out, stats) = rewrite_module(&importer).unwrap();
    assert!(!stats.signal_poll_import_added);
    assert_eq!(out, importer);
}
