//! A shared library rewritten by postlink can be interrupted at an engine safepoint
//! (`docs/abi.md` section 10.2, plan issue M0-22).
//!
//! The kernel runs guests on a patched Wasmtime. When the kernel asks for a signal poll, the
//! engine's epoch check calls the module's `__submilli_signal_poll`, found by name as an
//! export or an import. A shared library with a loop that makes no calls has neither, unless
//! postlink adds the import. These tests run on that patched engine (`../run-safepoint.sh`
//! vendors it), with the poll played by the host.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use wasmtime::{Config, Engine, Linker, Memory, MemoryType, Module, Store, UpdateDeadline};

/// A position-independent module, as the linker writes it for a shared library: a `dylink.0`
/// section, the memory imported, and `for (;;) {}` with no call and no load.
fn shared_library() -> Vec<u8> {
    let mut wasm = wat::parse_str(
        r#"(module
             (import "env" "memory" (memory i64 1))
             (func (export "spin") (loop (br 0))))"#,
    )
    .expect("parse the library");
    // An empty `dylink.0` custom section, right after the header.
    let name = b"dylink.0";
    let mut section = vec![0_u8, (name.len() + 1) as u8, name.len() as u8];
    section.extend_from_slice(name);
    wasm.splice(8..8, section);
    wasm
}

struct Run {
    /// Calls the engine made to `__submilli_signal_poll`.
    polls: usize,
    /// Calls the engine made to the deadline callback.
    deadlines: usize,
    error: String,
}

/// Call `spin` with a signal poll requested, as the kernel does before stepping a thread that
/// has a handled signal pending. The poll, when the engine calls it, ends the call with an
/// error. If the engine never calls it, the deadline callback gives up after a few epochs.
fn spin_with_a_poll_requested(wasm: &[u8]) -> Run {
    let mut config = Config::new();
    config.epoch_interruption(true);
    config.wasm_memory64(true);
    let engine = Engine::new(&config).expect("engine");
    let module = Module::new(&engine, wasm).expect("compile");

    let polls = Arc::new(AtomicUsize::new(0));
    let deadlines = Arc::new(AtomicUsize::new(0));
    let mut store = Store::new(&engine, ());
    let memory = Memory::new(&mut store, MemoryType::new64(1, None)).expect("memory");
    let mut linker: Linker<()> = Linker::new(&engine);
    linker
        .define(&store, "env", "memory", memory)
        .expect("memory");
    let polled = Arc::clone(&polls);
    if module
        .imports()
        .any(|import| import.module() == "env" && import.name() == "__submilli_signal_poll")
    {
        linker
            .func_wrap(
                "env",
                "__submilli_signal_poll",
                move || -> wasmtime::Result<()> {
                    polled.fetch_add(1, Ordering::SeqCst);
                    Err(wasmtime::Error::msg("interrupted by the signal poll"))
                },
            )
            .expect("poll");
    }
    let counted = Arc::clone(&deadlines);
    store.epoch_deadline_callback(move |_| {
        if counted.fetch_add(1, Ordering::SeqCst) >= 20 {
            return Err(wasmtime::Error::msg("no signal poll after 20 epochs"));
        }
        Ok(UpdateDeadline::Continue(1))
    });
    let instance = linker
        .instantiate(&mut store, &module)
        .expect("instantiate");
    let spin = instance
        .get_typed_func::<(), ()>(&mut store, "spin")
        .expect("spin");

    // The epoch advances in the background, as the kernel's timer makes it.
    let stop = Arc::new(AtomicBool::new(false));
    let ticker = {
        let (engine, stop) = (engine.clone(), Arc::clone(&stop));
        thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                thread::sleep(Duration::from_millis(1));
                engine.increment_epoch();
            }
        })
    };
    // A loop the engine can no longer preempt would hang the test run; end it instead.
    let watchdog = {
        let stop = Arc::clone(&stop);
        thread::spawn(move || {
            for _ in 0..600 {
                if stop.load(Ordering::Relaxed) {
                    return;
                }
                thread::sleep(Duration::from_millis(100));
            }
            eprintln!("spin was not interrupted within 60 s: the engine stopped preempting it");
            std::process::exit(1);
        })
    };
    store.request_signal_poll();
    let result = spin.call(&mut store, ());
    stop.store(true, Ordering::Relaxed);
    ticker.join().expect("ticker");
    watchdog.join().expect("watchdog");

    Run {
        polls: polls.load(Ordering::SeqCst),
        deadlines: deadlines.load(Ordering::SeqCst),
        error: format!("{:?}", result.expect_err("spin never returns by itself")),
    }
}

#[test]
fn rewritten_library_is_interrupted_at_a_safepoint() {
    let (rewritten, stats) = wasmos_postlink::rewrite_module(&shared_library()).expect("postlink");
    assert!(stats.signal_poll_import_added);

    let run = spin_with_a_poll_requested(&rewritten);
    assert_eq!(run.polls, 1, "the engine called the poll once");
    assert!(
        run.error.contains("interrupted by the signal poll"),
        "{}",
        run.error
    );
}

/// The control: the same library as the linker wrote it has no poll the engine can call, so
/// a requested poll never happens and the loop runs until the deadline callback gives up.
///
/// It also checks that the loop stays preemptible after a poll was requested and could not be
/// made. Before wasmos `980fc2f`, the engine kept the request bit in the deadline it cached, and
/// this loop never reached a deadline again.
#[test]
fn library_without_the_import_is_not_interrupted() {
    let run = spin_with_a_poll_requested(&shared_library());
    assert_eq!(run.polls, 0);
    assert!(
        run.deadlines > 20,
        "deadline callback ran {} times",
        run.deadlines
    );
    assert!(
        run.error.contains("no signal poll after 20 epochs"),
        "{}",
        run.error
    );
}
