//! Measure what a dynamic-call gate costs per indirect call.
//!
//! ```text
//! cargo run --release --example gate_cost -- <plain|gated|gated-call> <calls>
//! ```
//!
//! Runs a loop of `<calls>` calls through a function pointer to a function that adds one:
//!
//! - `plain`: the module as a linker would write it, with `call_indirect`;
//! - `gated`: the same module after this crate rewrote it;
//! - `gated-call`: for comparison, a hand-written gate whose table branch is a plain call
//!   and not a tail call.
//!
//! The process does nothing else, so its instruction count for two different numbers of
//! calls gives the cost of one call, and the difference between variants gives the cost of
//! the gate. `tests/gate-cost.sh` does that arithmetic.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects
)]

use wasmtime::{Config, Engine, Linker, Memory, MemoryType, Module, Store};

/// The benchmark module. `call` is how `run` calls through the pointer; `extra` is spliced in
/// after the imports.
fn module(call: &str, extra: &str) -> Vec<u8> {
    let text = format!(
        r#"(module
  (type $j_j (func (param i64) (result i64)))
  (type $jj_j (func (param i64 i64) (result i64)))
  (import "submilli" "memory" (memory i64 1))
  {extra}
  (table $t i64 4 4 funcref)
  (elem (table $t) (i64.const 2) func $inc)
  (func $inc (type $j_j) (i64.add (local.get 0) (i64.const 1)))
  ;; The pointer comes from memory, as a C function pointer would.
  (func (export "run") (param $n i64) (result i64)
    (local $acc i64)
    (i64.store (i64.const 64) (i64.const 2))
    (block $done
      (loop $next
        (br_if $done (i64.eqz (local.get $n)))
        (local.set $acc ({call} (local.get $acc) (i64.load (i64.const 64))))
        (local.set $n (i64.sub (local.get $n) (i64.const 1)))
        (br $next)))
    (local.get $acc))
  (@custom "submilli.target" "smli\02\00\00\00\00\00\00\00\00\00\00\00")
)"#
    );
    wat::parse_str(&text).unwrap()
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let (variant, calls) = match args.as_slice() {
        [_, variant, calls] => (variant.as_str(), calls.parse::<i64>().unwrap()),
        _ => panic!("usage: gate_cost <plain|gated|gated-call> <calls>"),
    };

    let plain = module("call_indirect $t (type $j_j)", "");
    let wasm = match variant {
        "plain" => plain,
        "gated" => wasmos_postlink::rewrite_module(&plain).unwrap().0,
        "gated-call" => module(
            "call $gate",
            r#"(import "submilli" "dyncall_j_j" (func $dyncall (type $jj_j)))
  (func $gate (type $jj_j)
    (if (result i64) (i64.lt_u (local.get 1) (i64.const 0x1000000))
      (then (call_indirect $t (type $j_j) (local.get 0) (local.get 1)))
      (else (return_call $dyncall (local.get 0) (local.get 1)))))"#,
        ),
        other => panic!("unknown variant {other}"),
    };

    let mut config = Config::new();
    config.wasm_memory64(true);
    config.wasm_tail_call(true);
    let engine = Engine::new(&config).unwrap();
    let module = Module::new(&engine, &wasm).unwrap();
    let mut store = Store::new(&engine, ());
    let memory = Memory::new(&mut store, MemoryType::new64(1, None)).unwrap();
    let mut linker: Linker<()> = Linker::new(&engine);
    linker.define(&store, "submilli", "memory", memory).unwrap();
    linker
        .func_wrap("submilli", "dyncall_j_j", |_: i64, _: i64| -> i64 {
            panic!("no dynamic code in this benchmark")
        })
        .unwrap();
    let instance = linker.instantiate(&mut store, &module).unwrap();
    let run = instance
        .get_typed_func::<i64, i64>(&mut store, "run")
        .unwrap();
    let result = run.call(&mut store, calls).unwrap();
    assert_eq!(result, calls);
    println!("{variant}: {calls} calls");
}
