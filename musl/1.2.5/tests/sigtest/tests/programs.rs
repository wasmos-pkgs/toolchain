//! Compile each program in `programs/` against the libc under test, run it under the host in
//! `src/lib.rs`, and compare its output and exit status with `programs/NAME.expected`.
//!
//! Needs a compiler for the target:
//!
//! ```text
//! SIGTEST_CC=/path/to/wasm64-submilli-linux-musl-clang \
//! SIGTEST_CFLAGS="--sysroot=/path/to/sysroot" cargo test
//! ```

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

static COMPILE_SEQ: AtomicUsize = AtomicUsize::new(0);

fn compile(name: &str) -> Vec<u8> {
    let cc = std::env::var("SIGTEST_CC")
        .expect("set SIGTEST_CC to the wasm64-submilli-linux-musl C compiler");
    let cflags = std::env::var("SIGTEST_CFLAGS").unwrap_or_default();
    let programs = Path::new(env!("CARGO_MANIFEST_DIR")).join("programs");
    let seq = COMPILE_SEQ.fetch_add(1, Ordering::Relaxed);
    let out = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("{name}-{}-{seq}.wasm", std::process::id()));
    let status = Command::new(&cc)
        .args(cflags.split_whitespace())
        .args(["-static", "-O2", "-Wall", "-Werror", "-Wno-unused-function"])
        .arg(programs.join(format!("{name}.c")))
        .arg("-o")
        .arg(&out)
        .status()
        .expect("run the compiler");
    assert!(status.success(), "compiling {name}.c failed");
    let bytes = std::fs::read(&out).expect("read the compiled program");
    let _ = std::fs::remove_file(&out);
    bytes
}

fn check(name: &str, stdin: &[u8]) {
    let wasm = compile(name);
    let outcome = sigtest::run(&wasm, stdin).unwrap_or_else(|e| panic!("{name}: {e:?}"));
    let actual = format!("{}status {}\n", outcome.output, outcome.status);
    let expected_path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("programs")
        .join(format!("{name}.expected"));
    let expected = std::fs::read_to_string(&expected_path).expect("read the expected output");
    assert_eq!(actual, expected, "{name}: output differs from {}", expected_path.display());
}

#[test]
fn raise() {
    check("raise", b"");
}

#[test]
fn siginfo() {
    check("siginfo", b"");
}

#[test]
fn mask() {
    check("mask", b"");
}

#[test]
fn resethand() {
    check("resethand", b"");
}

#[test]
fn nested() {
    check("nested", b"");
}

#[test]
fn altstack() {
    check("altstack", b"");
}

#[test]
fn longjmp() {
    check("longjmp", b"");
}

#[test]
fn restart() {
    check("restart", b"xy");
}

#[test]
fn sigsuspend() {
    check("sigsuspend", b"");
}

#[test]
fn ucmask() {
    check("ucmask", b"");
}

#[test]
fn atomics() {
    check("atomics", b"");
}

#[test]
fn longdouble() {
    check("longdouble", b"");
}

#[test]
fn varargs_null_page() {
    check("varargs_null_page", b"");
}

#[test]
fn syscall_args() {
    check("syscall_args", b"");
}

#[test]
fn varargs_slots() {
    check("varargs_slots", b"");
}

#[test]
fn cancel_masked() {
    check("cancel_masked", b"");
}

#[test]
fn cancel_restart() {
    check("cancel_restart", b"x");
}

#[test]
fn cancel_disable() {
    check("cancel_disable", b"xy");
}

#[test]
fn target_header_is_abi_v2_2() {
    use wasmparser::{Parser, Payload};

    let wasm = compile("varargs_null_page");
    let mut header = None;
    for payload in Parser::new(0).parse_all(&wasm) {
        if let Payload::CustomSection(sec) = payload.expect("parse the program") {
            if sec.name() == "submilli.target" {
                header = Some(sec.data().to_vec());
            }
        }
    }
    let data = header.expect("missing submilli.target custom section");
    assert_eq!(data.len(), 16, "unexpected submilli.target length");
    assert_eq!(&data[0..4], b"smli");
    let major = u16::from_le_bytes([data[4], data[5]]);
    let minor = u16::from_le_bytes([data[6], data[7]]);
    assert_eq!((major, minor), (2, 2), "expected ABI v2.2 target header");
}

/// No call into the compiler runtime goes through a signature-mismatch stub.
///
/// wasm-ld replaces a call whose signature differs from the definition's with a stub that
/// traps, named `signature_mismatch:<function>`, and only warns. On wasm64, where `long` is 64
/// bits, compiler-rt's comparisons and generic atomics did not match the compiler's calls;
/// build.py patches both. Every program also has a harmless stub for `main`, which
/// `__main_void` declares with three parameters.
#[test]
fn runtime_calls_match_their_definitions() {
    use wasmparser::{KnownCustom, Name, Parser, Payload};

    for program in ["longdouble", "atomics"] {
        let wasm = compile(program);
        let mut stubs = Vec::new();
        for payload in Parser::new(0).parse_all(&wasm) {
            if let Payload::CustomSection(reader) = payload.expect("parse the program") {
                if let KnownCustom::Name(reader) = reader.as_known() {
                    for name in reader {
                        if let Name::Function(map) = name.expect("name subsection") {
                            for naming in map {
                                let name = naming.expect("function name").name;
                                if name.starts_with("signature_mismatch:")
                                    && name != "signature_mismatch:main"
                                {
                                    stubs.push(name.to_string());
                                }
                            }
                        }
                    }
                }
            }
        }
        assert!(stubs.is_empty(), "{program}: calls through a signature mismatch: {stubs:?}");
    }
}

/// libc's lock primitives are built from Wasm atomic instructions.
///
/// Until M0-06 the target's `a_cas` was a plain load, compare and store, which is only correct
/// while one thread runs at a time. Every function below is a lock primitive whose fast path
/// is an `a_cas`, `a_swap` or `a_fetch_add`; each must contain an atomic (0xFE-prefixed)
/// instruction. The compiler runtime's 16-byte routines must be linked in too, since Wasm
/// atomics stop at 8 bytes and the program uses `_Atomic __int128`.
#[test]
fn lock_primitives_are_atomic() {
    use std::collections::{HashMap, HashSet};
    use wasmparser::{KnownCustom, Name, Parser, Payload, TypeRef};

    // musl's own names: the public pthread_mutex_* and pthread_once are aliases of these.
    const LOCKS: &[&str] = &[
        "__lock",
        "__unlock",
        "__vm_lock",
        "__vm_unlock",
        "__pthread_mutex_lock",
        "__pthread_mutex_trylock",
        "__pthread_mutex_trylock_owner",
        "__pthread_mutex_unlock",
        "pthread_spin_trylock",
        "pthread_spin_unlock",
        "sem_trywait",
        "sem_post",
        "__pthread_once_full",
    ];
    const RUNTIME: &[&str] = &[
        "__atomic_load_16",
        "__atomic_store_16",
        "__atomic_compare_exchange_16",
        "__atomic_load",
        "__atomic_compare_exchange",
    ];

    let wasm = compile("atomics");
    let mut imported_funcs = 0_u32;
    let mut next_defined = 0_u32;
    let mut atomic_funcs = HashSet::new();
    let mut names = HashMap::new();
    for payload in Parser::new(0).parse_all(&wasm) {
        match payload.expect("parse the program") {
            Payload::ImportSection(reader) => {
                for import in reader.into_imports() {
                    if matches!(import.expect("import").ty, TypeRef::Func(_)) {
                        imported_funcs += 1;
                    }
                }
            }
            Payload::CodeSectionEntry(body) => {
                let func = imported_funcs + next_defined;
                next_defined += 1;
                let mut ops = body.get_operators_reader().expect("function body");
                while !ops.eof() {
                    // The atomic operators are the ones wasmparser names I32Atomic*,
                    // I64Atomic*, MemoryAtomic* and AtomicFence.
                    let op = format!("{:?}", ops.read().expect("operator"));
                    if op.starts_with("I32Atomic")
                        || op.starts_with("I64Atomic")
                        || op.starts_with("MemoryAtomic")
                        || op.starts_with("AtomicFence")
                    {
                        atomic_funcs.insert(func);
                        break;
                    }
                }
            }
            Payload::CustomSection(reader) => {
                if let KnownCustom::Name(reader) = reader.as_known() {
                    for name in reader {
                        if let Name::Function(map) = name.expect("name subsection") {
                            for naming in map {
                                let naming = naming.expect("function name");
                                names.insert(naming.name.to_string(), naming.index);
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }
    assert!(!names.is_empty(), "the program has no function names");
    let defined = |name: &str| {
        let index = *names
            .get(name)
            .unwrap_or_else(|| panic!("the program does not contain {name}"));
        assert!(index >= imported_funcs, "{name} is imported, not defined");
        index
    };
    let not_atomic: Vec<_> = LOCKS
        .iter()
        .filter(|name| !atomic_funcs.contains(&defined(name)))
        .collect();
    assert!(
        not_atomic.is_empty(),
        "lock primitives without an atomic instruction: {not_atomic:?}"
    );
    for name in RUNTIME {
        defined(name);
    }
}

/// The calls to signal handlers are made by `__submilli_signal_poll` and by no other function.
///
/// postlink leaves the poll out of fork analysis, by its export name (docs/abi.md section
/// 8.2). If the compiler inlines the poll's body into the syscall epilogue, the handler calls
/// land in a function that every syscall wrapper calls, and a program with one handler-shaped
/// function that forks gets nearly every function instrumented for fork. So: the one function
/// that asks the kernel for a signal to deliver must be the exported poll.
#[test]
fn handlers_are_called_only_from_the_poll() {
    use wasmparser::{ExternalKind, Operator, Parser, Payload, TypeRef};

    let wasm = compile("raise");
    let mut imported_funcs = 0_u32;
    let mut sigdeliver = None;
    let mut poll = None;
    let mut callers = Vec::new();
    let mut next_defined = 0_u32;
    for payload in Parser::new(0).parse_all(&wasm) {
        match payload.expect("parse the program") {
            Payload::ImportSection(reader) => {
                for import in reader.into_imports() {
                    let import = import.expect("import");
                    if matches!(import.ty, TypeRef::Func(_)) {
                        if import.module == "linux" && import.name == "SYS_sigdeliver" {
                            sigdeliver = Some(imported_funcs);
                        }
                        imported_funcs += 1;
                    }
                }
            }
            Payload::ExportSection(reader) => {
                for export in reader {
                    let export = export.expect("export");
                    if export.kind == ExternalKind::Func && export.name == "__submilli_signal_poll"
                    {
                        poll = Some(export.index);
                    }
                }
            }
            Payload::CodeSectionEntry(body) => {
                let func = imported_funcs + next_defined;
                next_defined += 1;
                let mut ops = body.get_operators_reader().expect("function body");
                while !ops.eof() {
                    if let Operator::Call { function_index } = ops.read().expect("operator") {
                        if Some(function_index) == sigdeliver && !callers.contains(&func) {
                            callers.push(func);
                        }
                    }
                }
            }
            _ => {}
        }
    }
    let poll = poll.expect("the program exports __submilli_signal_poll");
    assert!(sigdeliver.is_some(), "the program imports linux.SYS_sigdeliver");
    assert_eq!(
        callers,
        [poll],
        "SYS_sigdeliver is called outside __submilli_signal_poll (function {poll}): \
         the poll was inlined"
    );
}
