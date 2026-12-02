//! Unit tests that need the crate's private API. Tests that run instrumented modules are in
//! `tests/protocol.rs`.

use super::{rewrite_module, PostlinkError};
use wasm_encoder::{
    CodeSection, CustomSection, EntityType, ExportKind, ExportSection, Function, FunctionSection,
    GlobalType, ImportSection, Instruction, MemoryType, Module, TypeSection, ValType,
};
use wasmos_abi::syscalls::LINUX_MODULE;
use wasmos_abi::{
    TargetHeader, SUBMILLI_KERNEL_BLOCK_IMPORT, SUBMILLI_MEMORY_IMPORT, SUBMILLI_MODULE,
    TARGET_ABI_MAJOR, TARGET_ABI_MINOR, TARGET_PROFILE_WASM64_MUSL, TARGET_SECTION_NAME,
};
use wasmparser::{Parser, Payload};

fn build_fork_module(import_module: &str, target_payload: [u8; 16]) -> Vec<u8> {
    let mut module = Module::new();

    let mut types = TypeSection::new();
    types.ty().function([], [ValType::I64]);
    types.ty().function([], []);
    module.section(&types);

    let mut imports = ImportSection::new();
    imports.import(
        SUBMILLI_MODULE,
        SUBMILLI_MEMORY_IMPORT,
        MemoryType {
            minimum: 1,
            maximum: None,
            memory64: true,
            shared: false,
            page_size_log2: None,
        },
    );
    imports.import(
        SUBMILLI_MODULE,
        SUBMILLI_KERNEL_BLOCK_IMPORT,
        GlobalType {
            val_type: ValType::I64,
            mutable: true,
            shared: false,
        },
    );
    imports.import(import_module, "SYS_fork", EntityType::Function(0));
    module.section(&imports);

    let mut funcs = FunctionSection::new();
    funcs.function(1);
    module.section(&funcs);

    let mut exports = ExportSection::new();
    exports.export("_start", ExportKind::Func, 1);
    module.section(&exports);

    let mut code = CodeSection::new();
    let mut start = Function::new([]);
    start.instruction(&Instruction::Call(0));
    start.instruction(&Instruction::Drop);
    start.instruction(&Instruction::End);
    code.function(&start);
    module.section(&code);

    module.section(&CustomSection {
        name: TARGET_SECTION_NAME.into(),
        data: target_payload.as_slice().into(),
    });

    module.finish()
}

fn extract_target_header(wasm: &[u8]) -> Option<Vec<u8>> {
    for payload in Parser::new(0).parse_all(wasm) {
        if let Ok(Payload::CustomSection(sec)) = payload {
            if sec.name() == TARGET_SECTION_NAME {
                return Some(sec.data().to_vec());
            }
        }
    }
    None
}

#[test]
fn rewrites_linux_fork_and_sets_v2_target_header_flag() -> Result<(), PostlinkError> {
    let v2_header = TargetHeader {
        major: TARGET_ABI_MAJOR,
        minor: TARGET_ABI_MINOR,
        profile: TARGET_PROFILE_WASM64_MUSL,
        flags: 0,
    };
    let wasm = build_fork_module(LINUX_MODULE, v2_header.encode());
    let (rewritten, stats) = rewrite_module(&wasm)?;
    assert!(stats.instrumented);
    assert_eq!(stats.fork_reachable_functions, 1);

    let raw = extract_target_header(&rewritten).ok_or(PostlinkError::InvalidTargetHeader)?;
    let decoded = TargetHeader::decode(&raw).map_err(|_| PostlinkError::InvalidTargetHeader)?;
    assert_eq!(decoded.major, TARGET_ABI_MAJOR);
    assert_eq!(decoded.minor, TARGET_ABI_MINOR);
    assert_eq!(decoded.profile, 0);
    assert_eq!(decoded.flags, TargetHeader::FLAG_FORK_INSTRUMENTED);
    // Verify v2 flags live at bytes 12..16 (reserved 9..12 stay zero).
    assert_eq!(raw.get(9..12), Some(&[0_u8; 3][..]));
    assert_eq!(
        raw.get(12..16),
        Some(&TargetHeader::FLAG_FORK_INSTRUMENTED.to_le_bytes()[..])
    );
    Ok(())
}

#[test]
fn rejects_v1_target_header() {
    let mut v1_payload = [0_u8; 16];
    if let Some(prefix) = v1_payload.get_mut(0..6) {
        prefix.copy_from_slice(b"smli\x01\x00");
    }
    let wasm = build_fork_module(LINUX_MODULE, v1_payload);
    assert!(matches!(
        rewrite_module(&wasm),
        Err(PostlinkError::InvalidTargetHeader)
    ));
}

#[test]
fn ignores_legacy_wali_fork_import() -> Result<(), PostlinkError> {
    let v2_header = TargetHeader {
        major: TARGET_ABI_MAJOR,
        minor: TARGET_ABI_MINOR,
        profile: TARGET_PROFILE_WASM64_MUSL,
        flags: 0,
    };
    let wasm = build_fork_module("wali", v2_header.encode());
    let (_out, stats) = rewrite_module(&wasm)?;
    assert!(!stats.instrumented);
    assert_eq!(stats.fork_reachable_functions, 0);
    Ok(())
}

// ---- appended imports and types ---------------------------------------------------------

use super::{
    analyze_module, apply_rewrite, AddedFuncImport, AddedGlobalImport, IndexPlan, RewriteMode,
};
use std::collections::BTreeSet;
use wasmparser::{BinaryReader, FuncType, Name, NameSectionReader, ValType as ParserValType};

/// A module that uses function and global indices in every place they can appear: calls,
/// `ref.func` in code, in a global initialiser and in an element segment, an export, the
/// start function, and the name section.
const INDEX_FIXTURE: &str = r#"(module
  (type $ret (func (result i64)))
  (import "submilli" "memory" (memory i64 1))
  (import "env" "a" (func $a (type $ret)))
  (import "env" "base" (global $base i64))
  (global $acc (mut i64) (i64.const 0))
  (global $fref funcref (ref.func $three))
  (table $t i64 4 4 funcref)
  (elem (table $t) (i64.const 1) func $two $three)
  (func $two (type $ret) (i64.const 2))
  (func $three (type $ret) (i64.const 3))
  (func $init (global.set $acc (i64.add (global.get $base) (call $a))))
  (func $run (export "run") (result i64)
    (table.set $t (i64.const 3) (global.get $fref))
    (table.set $t (i64.const 0) (ref.func $two))
    (i64.add
      (i64.add (global.get $acc) (call_indirect $t (type $ret) (i64.const 1)))
      (i64.add
        (i64.mul (call_indirect $t (type $ret) (i64.const 3)) (i64.const 100))
        (i64.mul (call_indirect $t (type $ret) (i64.const 0)) (i64.const 10000)))))
  (start $init)
)"#;

fn run_index_fixture(wasm: &[u8]) -> Result<i64, Box<dyn std::error::Error>> {
    use wasmtime::{
        Config, Engine, Global, GlobalType as WtGlobalType, Linker, Memory,
        MemoryType as WtMemoryType, Module as WtModule, Mutability, Store, Val,
        ValType as WtValType,
    };
    let mut cfg = Config::new();
    cfg.wasm_memory64(true);
    cfg.wasm_function_references(true);
    cfg.wasm_gc(true);
    let engine = Engine::new(&cfg)?;
    let module = WtModule::new(&engine, wasm)?;
    let mut store = Store::new(&engine, ());
    let memory = Memory::new(&mut store, WtMemoryType::new64(1, None))?;
    let base = Global::new(
        &mut store,
        WtGlobalType::new(WtValType::I64, Mutability::Const),
        Val::I64(100),
    )?;
    let extra_global = Global::new(
        &mut store,
        WtGlobalType::new(WtValType::I64, Mutability::Const),
        Val::I64(-1),
    )?;
    let mut linker: Linker<()> = Linker::new(&engine);
    linker.define(&store, "submilli", "memory", memory)?;
    linker.define(&store, "env", "base", base)?;
    linker.define(&store, "env", "extra_global", extra_global)?;
    linker.func_wrap("env", "a", || -> i64 { 10 })?;
    linker.func_wrap("env", "extra", || -> i64 { -1 })?;
    let instance = linker.instantiate(&mut store, &module)?;
    let run = instance.get_typed_func::<(), i64>(&mut store, "run")?;
    Ok(run.call(&mut store, ())?)
}

type NameList = Vec<(u32, String)>;

fn names(wasm: &[u8]) -> (NameList, NameList) {
    let mut funcs = Vec::new();
    let mut globals = Vec::new();
    for payload in Parser::new(0).parse_all(wasm).flatten() {
        let Payload::CustomSection(sec) = payload else {
            continue;
        };
        if sec.name() != "name" {
            continue;
        }
        let reader = NameSectionReader::new(BinaryReader::new(sec.data(), sec.data_offset()));
        for sub in reader.into_iter().flatten() {
            match sub {
                Name::Function(map) => {
                    funcs.extend(
                        map.into_iter()
                            .flatten()
                            .map(|n| (n.index, n.name.to_string())),
                    );
                }
                Name::Global(map) => {
                    globals.extend(
                        map.into_iter()
                            .flatten()
                            .map(|n| (n.index, n.name.to_string())),
                    );
                }
                _ => {}
            }
        }
    }
    (funcs, globals)
}

/// What a name list becomes when one import named `added` is appended after `imports`
/// existing imports.
fn shifted(list: &[(u32, String)], imports: u32, added: &str) -> NameList {
    let mut out: NameList = list
        .iter()
        .map(|(i, n)| {
            let moved = if *i < imports {
                *i
            } else {
                i.saturating_add(1)
            };
            (moved, n.clone())
        })
        .collect();
    out.push((imports, added.to_string()));
    out.sort();
    out
}

#[test]
fn appended_imports_and_types_shift_every_index() -> Result<(), Box<dyn std::error::Error>> {
    let wasm = wat::parse_str(INDEX_FIXTURE)?;
    let expected = run_index_fixture(&wasm)?;
    // base 100 + a() 10, then two = 2, three through the global = 3, two through ref.func = 2.
    assert_eq!(expected, 110 + 2 + 300 + 20_000);

    let info = analyze_module(&wasm, false, &BTreeSet::new(), &BTreeSet::new())
        .map_err(|e| e.to_string())?;
    let plan = IndexPlan {
        func_imports: vec![AddedFuncImport {
            module: "env".into(),
            name: "extra".into(),
            type_idx: 0,
        }],
        global_imports: vec![AddedGlobalImport {
            module: "env".into(),
            name: "extra_global".into(),
            ty: ParserValType::I64,
            mutable: false,
        }],
        types: vec![FuncType::new(
            [ParserValType::I64, ParserValType::I64],
            [ParserValType::I32],
        )],
    };
    let rewritten = apply_rewrite(
        &wasm,
        &info,
        &BTreeSet::new(),
        &BTreeSet::new(),
        plan,
        RewriteMode::default(),
    )
    .map_err(|e| e.to_string())?;

    // Same behaviour with every defined function and global moved up by one.
    assert_eq!(run_index_fixture(&rewritten)?, expected);

    let (before_funcs, before_globals) = names(&wasm);
    let (after_funcs, after_globals) = names(&rewritten);
    assert!(before_funcs.iter().any(|(_, n)| n == "run"));
    assert_eq!(after_funcs, shifted(&before_funcs, 1, "extra"));
    assert_eq!(after_globals, shifted(&before_globals, 1, "extra_global"));

    // The appended type is the last one.
    let mut type_count = 0_u32;
    for payload in Parser::new(0).parse_all(&rewritten).flatten() {
        if let Payload::TypeSection(reader) = payload {
            type_count = reader.count();
        }
    }
    assert_eq!(
        u32::try_from(info.types.len())?.saturating_add(1),
        type_count
    );
    Ok(())
}

#[test]
fn rewrite_without_additions_preserves_behaviour() -> Result<(), Box<dyn std::error::Error>> {
    let wasm = wat::parse_str(INDEX_FIXTURE)?;
    let info = analyze_module(&wasm, false, &BTreeSet::new(), &BTreeSet::new())
        .map_err(|e| e.to_string())?;
    let rewritten = apply_rewrite(
        &wasm,
        &info,
        &BTreeSet::new(),
        &BTreeSet::new(),
        IndexPlan::default(),
        RewriteMode::default(),
    )
    .map_err(|e| e.to_string())?;
    assert_eq!(run_index_fixture(&rewritten)?, run_index_fixture(&wasm)?);
    assert_eq!(names(&rewritten), names(&wasm));
    Ok(())
}

/// Re-encode a real linked module with one function import and one global import appended,
/// and check that the result still validates. Not run by default: it needs a module from a
/// built toolchain.
///
/// ```text
/// POSTLINK_REAL_MODULE=/path/to/busybox cargo test real_module -- --ignored
/// ```
#[test]
#[ignore = "needs POSTLINK_REAL_MODULE to point at a linked module"]
fn real_module_survives_appended_imports() -> Result<(), Box<dyn std::error::Error>> {
    let path = std::env::var("POSTLINK_REAL_MODULE")?;
    let mut wasm = std::fs::read(&path)?;

    // Accept a module built for ABI v1: give it a v2 header with no flags, so the analysis
    // does not reject it. Only the re-encoding is under test here.
    let marker = b"submilli.targetsmli";
    if let Some(pos) = wasm.windows(marker.len()).position(|w| w == marker) {
        let start = pos.saturating_add(TARGET_SECTION_NAME.len());
        let header = TargetHeader {
            major: TARGET_ABI_MAJOR,
            minor: TARGET_ABI_MINOR,
            profile: TARGET_PROFILE_WASM64_MUSL,
            flags: 0,
        }
        .encode();
        if let Some(slot) = wasm.get_mut(start..start.saturating_add(header.len())) {
            slot.copy_from_slice(&header);
        }
    }

    let info = analyze_module(&wasm, false, &BTreeSet::new(), &BTreeSet::new())
        .map_err(|e| e.to_string())?;
    let void_type = info
        .types
        .iter()
        .position(|ty| {
            ty.as_ref()
                .is_some_and(|f| f.params().is_empty() && f.results().is_empty())
        })
        .ok_or("module has no () -> () type")?;
    let plan = IndexPlan {
        func_imports: vec![AddedFuncImport {
            module: "env".into(),
            name: "__postlink_test_import".into(),
            type_idx: u32::try_from(void_type)?,
        }],
        global_imports: vec![AddedGlobalImport {
            module: "env".into(),
            name: "__postlink_test_global".into(),
            ty: ParserValType::I64,
            mutable: true,
        }],
        types: Vec::new(),
    };
    // `apply_rewrite` validates its output.
    let rewritten = apply_rewrite(
        &wasm,
        &info,
        &BTreeSet::new(),
        &BTreeSet::new(),
        plan,
        RewriteMode::default(),
    )
    .map_err(|e| e.to_string())?;
    let (before_funcs, _) = names(&wasm);
    let (after_funcs, _) = names(&rewritten);
    if !before_funcs.is_empty() {
        assert_eq!(
            after_funcs.len(),
            before_funcs.len().saturating_add(1),
            "function names lost in {path}"
        );
    }
    Ok(())
}
