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

fn compile(name: &str) -> Vec<u8> {
    let cc = std::env::var("SIGTEST_CC")
        .expect("set SIGTEST_CC to the wasm64-submilli-linux-musl C compiler");
    let cflags = std::env::var("SIGTEST_CFLAGS").unwrap_or_default();
    let programs = Path::new(env!("CARGO_MANIFEST_DIR")).join("programs");
    let out = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("{name}.wasm"));
    let status = Command::new(&cc)
        .args(cflags.split_whitespace())
        .args(["-static", "-O2", "-Wall", "-Werror", "-Wno-unused-function"])
        .arg(programs.join(format!("{name}.c")))
        .arg("-o")
        .arg(&out)
        .status()
        .expect("run the compiler");
    assert!(status.success(), "compiling {name}.c failed");
    std::fs::read(&out).expect("read the compiled program")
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
