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
