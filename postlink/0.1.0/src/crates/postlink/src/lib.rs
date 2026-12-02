//! The link-time rewriter of the `wasm64-submilli-linux-musl` target. It does two things.
//!
//! **Fork instrumentation.** Whole-program, call-graph-scoped unwind/rewind for
//! `linux.SYS_fork`. It preserves WebAssembly 3.0 structured control flow (`block`, `loop`,
//! `if`, `try_table` / `exnref`) and instruments *only* the functions that can transitively
//! reach a process-cloning `linux` import: `SYS_fork`, `SYS_clone`, `SYS_clone3`, and
//! `SYS__syscall`, whose number is only known at run time and can be `clone`'s.
//!
//! **Dynamic-call gates** (`docs/abi.md` section 12.1). A function pointer is either an index
//! into the function table or, at `DYN_BASE` and above, the address of RV64 machine code.
//! Every `call_indirect` on the function table becomes a call to a per-signature gate, which
//! tells the two apart and sends the second kind to the kernel through
//! `submilli.dyncall_<sig>`.
//!
//! **The signal-poll import** (`docs/abi.md` section 10.2). The engine reaches a signal
//! handler at its epoch safepoints by calling the module's `__submilli_signal_poll`. A
//! position-independent module other than libc does not define it, and has no import of it
//! unless it calls it; such a module gets the import `env.__submilli_signal_poll` appended.
//!
//! A module with nothing to change passes through unchanged.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;
use std::fs;
use std::path::PathBuf;
use std::rc::Rc;

use wasm_encoder::reencode::{self, Reencode};
use wasm_encoder::{
    BlockType as EncBlockType, Catch as EncCatch, CodeSection, CustomSection, EntityType,
    ExportKind, Function, FunctionSection, GlobalType as EncGlobalType, ImportSection, Instruction,
    MemArg, MemArgTarget, Module, NameMap, NameSection, TypeSection, ValType as EncValType,
};
use wasmos_abi::syscalls::{lookup_by_import_name, LINUX_MODULE};
use wasmos_abi::{
    kernel_block, TargetHeader, DYN_BASE, EXPORT_SIGNAL_POLL, SUBMILLI_DYNCALL_PREFIX,
    SUBMILLI_KERNEL_BLOCK_IMPORT, SUBMILLI_MODULE, TARGET_ABI_MAJOR, TARGET_ABI_MINOR,
    TARGET_PROFILE_WASM64_MUSL, TARGET_SECTION_NAME,
};
use wasmparser::{
    BinaryReader, BinaryReaderError, BlockType, Catch, CodeSectionReader, CompositeInnerType,
    CustomSectionReader, ElementItems, ExportSectionReader, ExternalKind, FuncType, FunctionBody,
    FunctionSectionReader, ImportSectionReader, Name, Operator, Parser, Payload, RefType, TypeRef,
    TypeSectionReader, ValType, Validator, WasmFeatures,
};

mod dwarf;

use crate::dwarf::{
    is_dwarf_section, rewrite_dwarf_sections, uleb128_len, CodeOffsetMap, FuncCodeMap,
};

pub const FORK_EXPORTS_SECTION_NAME: &str = "submilli.fork_exports";

/// Module of the signal-poll import added to position-independent modules
/// (`docs/abi.md` section 10.2).
pub const SIGNAL_POLL_IMPORT_MODULE: &str = "env";

#[derive(Debug)]
pub enum PostlinkError {
    Parse(BinaryReaderError),
    Reencode(String),
    InvalidTargetHeader,
    /// An instruction the ABI does not allow (`docs/abi.md` section 2.1), anywhere in the module.
    ForbiddenInstruction {
        func_idx: u32,
        name: &'static str,
    },
    /// `submilli.__kernel_block` is imported with a type other than an `i64` global.
    KernelBlockImportType,
    /// An import has to be appended but the module has no import section to append to.
    MissingImportSection,
    /// An indirect call goes through a function table with 32-bit indices
    /// (`docs/abi.md` section 2.1 requires 64-bit ones).
    FunctionTableIndexType,
    /// `--dyncall-may-fork` was given for a module that an earlier run instrumented without it.
    AlreadyInstrumented,
    InvalidIndex(&'static str),
    UnsupportedForkConstruct(String),
    Validation(BinaryReaderError),
}

impl fmt::Display for PostlinkError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Parse(e) => write!(f, "wasm parse error: {e}"),
            Self::Reencode(msg) => write!(f, "wasm reencode error: {msg}"),
            Self::InvalidTargetHeader => write!(f, "invalid submilli.target custom section"),
            Self::ForbiddenInstruction { func_idx, name } => write!(
                f,
                "function {func_idx} uses `{name}`, which is not part of the \
                 wasm64-submilli-linux-musl ABI"
            ),
            Self::KernelBlockImportType => write!(
                f,
                "`submilli.__kernel_block` must be imported as an `i64` global"
            ),
            Self::MissingImportSection => {
                write!(f, "module has no import section to append an import to")
            }
            Self::FunctionTableIndexType => write!(
                f,
                "indirect call through a function table with 32-bit indices; the \
                 wasm64-submilli-linux-musl ABI requires 64-bit ones"
            ),
            Self::AlreadyInstrumented => write!(
                f,
                "module was already instrumented without --dyncall-may-fork; relink it"
            ),
            Self::InvalidIndex(ctx) => write!(f, "out-of-bounds index in {ctx}"),
            Self::UnsupportedForkConstruct(msg) => {
                write!(
                    f,
                    "unsupported Wasm construct in fork-reachable function: {msg}"
                )
            }
            Self::Validation(e) => write!(f, "rewritten Wasm failed validation: {e}"),
        }
    }
}

impl From<BinaryReaderError> for PostlinkError {
    fn from(value: BinaryReaderError) -> Self {
        Self::Parse(value)
    }
}

/// Statistics returned by [`rewrite_module`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PostlinkStats {
    pub defined_functions: usize,
    pub fork_reachable_functions: usize,
    pub instrumented: bool,
    /// Gates added: one per distinct signature called through the function table.
    pub gates: usize,
    /// Indirect calls replaced by a call to a gate.
    pub gated_calls: usize,
    /// `None` when the module had been instrumented by an earlier run and was not analysed.
    pub fork_class: Option<ForkClass>,
    /// Whether the import `env.__submilli_signal_poll` was appended.
    pub signal_poll_import_added: bool,
}

/// Options of [`rewrite_module_with_options`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PostlinkOptions {
    /// Treat every gate as a `fork` call site and set `DYNCALL_MAY_FORK`
    /// (`docs/abi.md` section 12.6), so that `fork` works under RV64 frames.
    ///
    /// A module also asks for this itself: `wasm-ld --dyncall-may-fork` sets
    /// `DYNCALL_MAY_FORK` in the target header it writes, and a module that arrives with the
    /// flag set is treated as if this option were given. That is how
    /// `clang -Wl,--dyncall-may-fork` reaches this tool.
    pub dyncall_may_fork: bool,
}

/// Whether RV64 dynamic code can reach `fork` in a module, decided at link time
/// (`docs/arch.md` section 8.7). Dynamic code enters Wasm only by calling a function-table
/// entry, so what matters is whether a function that can reach `fork` is in the table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ForkClass {
    /// No call path reaches `fork`.
    CannotFork,
    /// The module can fork, but no function that reaches `fork` is in the function table.
    NotFromDynamicCode,
    /// A function that reaches `fork` is in the table, and the module was linked with
    /// `--dyncall-may-fork`.
    FromDynamicCodeInstrumented,
    /// A function that reaches `fork` is in the table, and the module was linked without
    /// `--dyncall-may-fork`: `fork` under RV64 frames returns `ENOSYS`.
    FromDynamicCodeNotInstrumented,
}

impl fmt::Display for ForkClass {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::CannotFork => "cannot fork",
            Self::NotFromDynamicCode => "fork not reachable from dynamic code",
            Self::FromDynamicCodeInstrumented => "fork reachable from dynamic code, instrumented",
            Self::FromDynamicCodeNotInstrumented => {
                "fork reachable from dynamic code, not instrumented"
            }
        })
    }
}

/// What one way of linking a module costs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RewriteCost {
    pub instrumented_functions: usize,
    /// Size of the code section.
    pub code_bytes: usize,
    pub module_bytes: usize,
}

/// What `--dyncall-may-fork` would cost a module, from [`dyncall_report`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DyncallReport {
    /// The class without the flag.
    pub class: ForkClass,
    pub defined_functions: usize,
    pub gates: usize,
    pub gated_calls: usize,
    /// Size of the code section as the linker wrote it.
    pub linked_code_bytes: usize,
    pub without_flag: RewriteCost,
    pub with_flag: RewriteCost,
}

/// A function import appended after the module's own function imports.
#[derive(Clone, Debug)]
struct AddedFuncImport {
    module: String,
    name: String,
    type_idx: u32,
}

/// A global import appended after the module's own global imports.
#[derive(Clone, Debug)]
struct AddedGlobalImport {
    module: String,
    name: String,
    ty: ValType,
    mutable: bool,
}

/// What a rewrite adds to the module's index spaces.
///
/// Imports come before definitions in every index space, so appending an import shifts the
/// index of every defined function (or global) by one. Appended types go to the end of the
/// type section and shift nothing. Everything in the rewriter works in the *original* index
/// space, including trampolines, which are numbered after the last original function; indices
/// are translated once, where they are written out, by [`IndexMap`].
#[derive(Clone, Debug, Default)]
struct IndexPlan {
    func_imports: Vec<AddedFuncImport>,
    global_imports: Vec<AddedGlobalImport>,
    types: Vec<FuncType>,
}

/// Translation from original to rewritten function and global indices.
#[derive(Clone, Copy, Debug, Default)]
struct IndexMap {
    orig_func_imports: u32,
    added_func_imports: u32,
    orig_global_imports: u32,
    added_global_imports: u32,
}

impl IndexMap {
    fn shift(idx: u32, imports: u32, added: u32) -> Result<u32, PostlinkError> {
        if idx < imports {
            Ok(idx)
        } else {
            idx.checked_add(added)
                .ok_or(PostlinkError::InvalidIndex("shifted index"))
        }
    }

    fn func(self, idx: u32) -> Result<u32, PostlinkError> {
        Self::shift(idx, self.orig_func_imports, self.added_func_imports)
    }

    fn global(self, idx: u32) -> Result<u32, PostlinkError> {
        Self::shift(idx, self.orig_global_imports, self.added_global_imports)
    }
}

#[derive(Clone, Debug)]
struct ImportedFunc {
    name: String,
    type_idx: u32,
    is_process_fork: bool,
    may_fork_cross_dso: bool,
    /// A `submilli.dyncall_<sig>` import, which only a gate calls.
    is_dyncall: bool,
}

#[derive(Default)]
struct ModuleInfo {
    types: Vec<Option<FuncType>>,
    imported_funcs: Vec<ImportedFunc>,
    defined_func_types: Vec<u32>,
    global_types: Vec<ValType>,
    num_imported_globals: u32,
    imported_kb_global: Option<u32>,
    has_import_section: bool,
    has_dylink: bool,
    has_imported_table: bool,
    has_defined_table: bool,
    defines_libc_start_main: bool,
    exported_funcs: Vec<(String, u32)>,
    dylink_needed: Vec<String>,
    target_header: Option<TargetHeader>,
    address_taken_by_sig: BTreeMap<FuncType, BTreeSet<u32>>,
    direct_callees: Vec<BTreeSet<u32>>,
    indirect_sig_calls: Vec<BTreeSet<FuncType>>,
    /// Whether table 0, the function table, has 64-bit indices. `None` when there is no table.
    table0_is_64: Option<bool>,
    /// Signatures called through the function table, each with the first type index that
    /// names it. One gate is made per entry.
    gate_sigs: BTreeMap<FuncType, u32>,
    /// Number of indirect calls on the function table, outside gates.
    gate_sites: usize,
}

impl ModuleInfo {
    fn num_imported_funcs(&self) -> u32 {
        u32::try_from(self.imported_funcs.len()).unwrap_or(u32::MAX)
    }

    fn func_type(&self, func_idx: u32) -> Result<&FuncType, PostlinkError> {
        let imp_len = self.imported_funcs.len();
        let idx_usize =
            usize::try_from(func_idx).map_err(|_| PostlinkError::InvalidIndex("func"))?;
        let type_idx = if let Some(imp) = self.imported_funcs.get(idx_usize) {
            imp.type_idx
        } else {
            let def_idx = idx_usize
                .checked_sub(imp_len)
                .ok_or(PostlinkError::InvalidIndex("defined func"))?;
            *self
                .defined_func_types
                .get(def_idx)
                .ok_or(PostlinkError::InvalidIndex("defined func type"))?
        };
        self.type_by_idx(type_idx)
    }

    fn type_by_idx(&self, type_idx: u32) -> Result<&FuncType, PostlinkError> {
        let idx = usize::try_from(type_idx).map_err(|_| PostlinkError::InvalidIndex("type"))?;
        self.types
            .get(idx)
            .and_then(Option::as_ref)
            .ok_or(PostlinkError::InvalidIndex("non-func type"))
    }
}

fn record_addr_taken(info: &mut ModuleInfo, func_idx: u32) -> Result<(), PostlinkError> {
    let sig = info.func_type(func_idx)?.clone();
    info.address_taken_by_sig
        .entry(sig)
        .or_default()
        .insert(func_idx);
    Ok(())
}

fn parse_dylink_needed(data: &[u8]) -> Vec<String> {
    const WASM_DYLINK_NEEDED: u32 = 2;
    let mut needed = Vec::new();
    let mut reader = BinaryReader::new(data, 0);
    while !reader.eof() {
        let Ok(sub_ty) = reader.read_var_u32() else {
            break;
        };
        let Ok(sub_len_u32) = reader.read_var_u32() else {
            break;
        };
        let Ok(sub_len) = usize::try_from(sub_len_u32) else {
            break;
        };
        let Ok(sub_bytes) = reader.read_bytes(sub_len) else {
            break;
        };
        if sub_ty == WASM_DYLINK_NEEDED {
            let mut sub_r = BinaryReader::new(sub_bytes, 0);
            let Ok(count) = sub_r.read_var_u32() else {
                break;
            };
            for _ in 0..count {
                let Ok(str_len_u32) = sub_r.read_var_u32() else {
                    break;
                };
                let Ok(str_len) = usize::try_from(str_len_u32) else {
                    break;
                };
                let Ok(raw) = sub_r.read_bytes(str_len) else {
                    break;
                };
                if let Ok(s) = std::str::from_utf8(raw) {
                    needed.push(s.to_string());
                }
            }
        }
    }
    needed
}

fn extract_exports_from_so(wasm: &[u8]) -> (Vec<String>, Vec<String>, Vec<String>) {
    let mut needed = Vec::new();
    let mut fork_exports = Vec::new();
    let mut all_func_exports = Vec::new();
    for payload in Parser::new(0).parse_all(wasm) {
        match payload {
            Ok(Payload::CustomSection(sec)) => {
                if sec.name() == "dylink.0" {
                    needed.extend(parse_dylink_needed(sec.data()));
                } else if sec.name() == FORK_EXPORTS_SECTION_NAME {
                    if let Ok(text) = std::str::from_utf8(sec.data()) {
                        for line in text.lines() {
                            let trimmed = line.trim();
                            if !trimmed.is_empty() {
                                fork_exports.push(trimmed.to_string());
                            }
                        }
                    }
                }
            }
            Ok(Payload::ExportSection(reader)) => {
                for export in reader.into_iter().flatten() {
                    if matches!(export.kind, ExternalKind::Func | ExternalKind::FuncExact) {
                        all_func_exports.push(export.name.to_string());
                    }
                }
            }
            _ => {}
        }
    }
    (needed, fork_exports, all_func_exports)
}

fn collect_external_fork_symbols(
    initial_needed: &[String],
    lib_dirs: &[PathBuf],
) -> (BTreeSet<String>, BTreeSet<String>) {
    // Imported functions that can reach `fork` even when the library that defines them is not
    // found (docs/abi.md section 8.2). `system`, `popen` and `posix_spawn` are not here: they
    // use `SYS_spawn` (section 9) and never fork. `syscall` is here because its number can be
    // `clone`'s: it reaches `linux.SYS__syscall`.
    let mut fork_syms: BTreeSet<String> = [
        "fork",
        "_Fork",
        "vfork",
        "syscall",
        "wordexp",
        "__libc_start_main",
        "__main_argc_argv",
        "__main_void",
        "main",
    ]
    .into_iter()
    .map(str::to_string)
    .collect();
    let mut known_so_exports = BTreeSet::new();

    let mut visited = BTreeSet::new();
    let mut queue: VecDeque<String> = initial_needed.iter().cloned().collect();

    // Also scan `.so` files directly in `lib_dirs` so `-shared` modules built with
    // `ImportDynamic` (e.g. Python C-extensions without explicit `-lpython3.13`)
    // discover `libpython3.13.so`'s fork-capable C-API exports automatically.
    for dir in lib_dirs {
        let Ok(entries) = fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            if let Some(s) = name.to_str() {
                if s.ends_with(".so") || s.contains(".so.") {
                    queue.push_back(s.to_string());
                }
            }
        }
    }

    while let Some(so_name) = queue.pop_front() {
        if !visited.insert(so_name.clone()) {
            continue;
        }
        for dir in lib_dirs {
            let cand = dir.join(&so_name);
            let Ok(bytes) = fs::read(&cand) else {
                continue;
            };
            if bytes.get(..4) != Some(b"\0asm") {
                continue;
            }
            let (more_needed, f_exports, func_exports) = extract_exports_from_so(&bytes);
            fork_syms.extend(f_exports);
            known_so_exports.extend(func_exports);
            for dep in more_needed {
                if !visited.contains(&dep) {
                    queue.push_back(dep);
                }
            }
            break;
        }
    }
    (fork_syms, known_so_exports)
}

fn peek_dylink_info(wasm: &[u8]) -> (bool, Vec<String>) {
    for payload in Parser::new(0).parse_all(wasm) {
        match payload {
            Ok(Payload::CustomSection(sec)) if sec.name() == "dylink.0" => {
                return (true, parse_dylink_needed(sec.data()));
            }
            Ok(Payload::TypeSection(_)) | Err(_) => break,
            _ => {}
        }
    }
    (false, Vec::new())
}

fn analyze_module(
    wasm: &[u8],
    has_dylink_hint: bool,
    external_fork_syms: &BTreeSet<String>,
    known_so_exports: &BTreeSet<String>,
) -> Result<ModuleInfo, PostlinkError> {
    let mut info = ModuleInfo::default();
    let mut elem_funcs: Vec<u32> = Vec::new();
    let mut code_bodies: Vec<FunctionBody<'_>> = Vec::new();

    for payload in Parser::new(0).parse_all(wasm) {
        match payload? {
            Payload::TypeSection(reader) => {
                for rec_group in reader {
                    let rec_group = rec_group?;
                    for sub_ty in rec_group.into_types() {
                        match sub_ty.composite_type.inner {
                            CompositeInnerType::Func(func_ty) => info.types.push(Some(func_ty)),
                            _ => info.types.push(None),
                        }
                    }
                }
            }
            Payload::ImportSection(reader) => {
                info.has_import_section = true;
                for import in reader.into_imports() {
                    let import = import?;
                    match import.ty {
                        TypeRef::Func(type_idx) | TypeRef::FuncExact(type_idx) => {
                            let is_process_fork = import.module == LINUX_MODULE
                                && lookup_by_import_name(import.name)
                                    .is_some_and(|spec| spec.is_process_fork);
                            // The signal poll never completes a fork: see
                            // `compute_fork_reachable`.
                            let may_fork_cross_dso = !is_process_fork
                                && import.module == "env"
                                && import.name != EXPORT_SIGNAL_POLL
                                && (external_fork_syms.contains(import.name)
                                    || (has_dylink_hint
                                        && !known_so_exports.contains(import.name)));
                            info.imported_funcs.push(ImportedFunc {
                                name: import.name.to_string(),
                                type_idx,
                                is_process_fork,
                                may_fork_cross_dso,
                                is_dyncall: import.module == SUBMILLI_MODULE
                                    && import.name.starts_with(SUBMILLI_DYNCALL_PREFIX),
                            });
                        }
                        TypeRef::Global(g) => {
                            let idx_u32 = u32::try_from(info.global_types.len())
                                .map_err(|_| PostlinkError::InvalidIndex("global import"))?;
                            if import.module == SUBMILLI_MODULE
                                && import.name == SUBMILLI_KERNEL_BLOCK_IMPORT
                            {
                                if g.content_type != ValType::I64 {
                                    return Err(PostlinkError::KernelBlockImportType);
                                }
                                info.imported_kb_global = Some(idx_u32);
                            }
                            info.global_types.push(g.content_type);
                            info.num_imported_globals = info
                                .num_imported_globals
                                .checked_add(1)
                                .ok_or(PostlinkError::InvalidIndex("global import count"))?;
                        }
                        TypeRef::Table(table) => {
                            info.has_imported_table = true;
                            info.table0_is_64.get_or_insert(table.table64);
                        }
                        _ => {}
                    }
                }
            }
            Payload::FunctionSection(reader) => {
                for ty in reader {
                    info.defined_func_types.push(ty?);
                }
            }
            Payload::TableSection(reader) => {
                if let Some(first) = reader.into_iter().next() {
                    info.has_defined_table = true;
                    info.table0_is_64.get_or_insert(first?.ty.table64);
                }
            }
            Payload::GlobalSection(reader) => {
                for global in reader {
                    let global = global?;
                    info.global_types.push(global.ty.content_type);
                    let mut ops = global.init_expr.get_operators_reader();
                    while !ops.eof() {
                        if let Operator::RefFunc { function_index } = ops.read()? {
                            elem_funcs.push(function_index);
                        }
                    }
                }
            }
            Payload::ExportSection(reader) => {
                process_exports(&mut info, reader)?;
            }
            Payload::ElementSection(reader) => {
                for elem in reader {
                    let elem = elem?;
                    match elem.items {
                        ElementItems::Functions(funcs) => {
                            for f in funcs {
                                elem_funcs.push(f?);
                            }
                        }
                        ElementItems::Expressions(_, exprs) => {
                            for expr in exprs {
                                let expr = expr?;
                                let mut ops = expr.get_operators_reader();
                                while !ops.eof() {
                                    if let Operator::RefFunc { function_index } = ops.read()? {
                                        elem_funcs.push(function_index);
                                    }
                                }
                            }
                        }
                    }
                }
            }
            Payload::CodeSectionEntry(body) => code_bodies.push(body),
            Payload::CustomSection(sec) if sec.name() == "dylink.0" => {
                info.has_dylink = true;
                info.dylink_needed = parse_dylink_needed(sec.data());
            }
            Payload::CustomSection(sec) if sec.name() == TARGET_SECTION_NAME => {
                let hdr = TargetHeader::decode(sec.data())
                    .map_err(|_| PostlinkError::InvalidTargetHeader)?;
                info.target_header = Some(hdr);
            }
            _ => {}
        }
    }

    for f in elem_funcs {
        record_addr_taken(&mut info, f)?;
    }

    for (def_idx, body) in code_bodies.iter().enumerate() {
        let func_idx = u32::try_from(def_idx)
            .ok()
            .and_then(|d| info.num_imported_funcs().checked_add(d))
            .ok_or(PostlinkError::InvalidIndex("func index"))?;
        // A gate from an earlier run keeps its own indirect call.
        let is_gate = is_gate_function(&info, func_idx, body)?;
        let mut callees = BTreeSet::new();
        let mut indirect_sigs = BTreeSet::new();
        let mut ops = body.get_operators_reader()?;
        while !ops.eof() {
            let op = ops.read()?;
            if let Some(name) = forbidden_instruction(&op) {
                return Err(PostlinkError::ForbiddenInstruction { func_idx, name });
            }
            match op {
                Operator::Call { function_index } | Operator::ReturnCall { function_index } => {
                    callees.insert(function_index);
                }
                Operator::CallIndirect {
                    type_index,
                    table_index,
                }
                | Operator::ReturnCallIndirect {
                    type_index,
                    table_index,
                } => {
                    let sig = info.type_by_idx(type_index)?.clone();
                    if table_index == 0 && !is_gate {
                        if info.table0_is_64 != Some(true) {
                            return Err(PostlinkError::FunctionTableIndexType);
                        }
                        info.gate_sigs.entry(sig.clone()).or_insert(type_index);
                        info.gate_sites = info.gate_sites.saturating_add(1);
                    }
                    indirect_sigs.insert(sig);
                }
                Operator::RefFunc { function_index } => {
                    record_addr_taken(&mut info, function_index)?;
                }
                _ => {}
            }
        }
        info.direct_callees.push(callees);
        info.indirect_sig_calls.push(indirect_sigs);
    }

    Ok(info)
}

/// Whether a defined function is a gate written by an earlier run of this tool, recognised by
/// the exact shape [`ForkRewriter::build_gate`] emits.
fn is_gate_function(
    info: &ModuleInfo,
    func_idx: u32,
    body: &FunctionBody<'_>,
) -> Result<bool, PostlinkError> {
    let params = info.func_type(func_idx)?.params();
    let Some(target) = params
        .len()
        .checked_sub(1)
        .and_then(|n| u32::try_from(n).ok())
    else {
        return Ok(false);
    };
    if params.last() != Some(&ValType::I64) {
        return Ok(false);
    }

    // Nearly every function fails on its first three instructions.
    let mut ops = body.get_operators_reader()?;
    let mut head = Vec::with_capacity(4);
    while head.len() < 4 && !ops.eof() {
        head.push(ops.read()?);
    }
    let is_head = matches!(
        head.as_slice(),
        [
            Operator::LocalGet { local_index },
            Operator::I64Const { value },
            Operator::I64GeU,
            Operator::If { blockty: BlockType::Empty },
        ] if *local_index == target && u64::from_ne_bytes(value.to_ne_bytes()) == DYN_BASE
    );
    if !is_head {
        return Ok(false);
    }
    let mut rest = Vec::new();
    while !ops.eof() {
        rest.push(ops.read()?);
    }

    // `local.get 0` to `local.get target`, at the start of `ops`.
    let all_params = |ops: &[Operator<'_>]| -> Option<usize> {
        let count = usize::try_from(target).ok()?.checked_add(1)?;
        let gets = ops.get(..count)?;
        let in_order = gets.iter().enumerate().all(|(i, op)| {
            matches!(op, Operator::LocalGet { local_index }
                if usize::try_from(*local_index).ok() == Some(i))
        });
        in_order.then_some(count)
    };
    // The dynamic branch: a tail call to the bridge, or a trap where there is none.
    let after_branch = match rest.first() {
        Some(Operator::Unreachable) => rest.get(1..),
        _ => all_params(&rest).and_then(|n| match rest.get(n) {
            Some(Operator::ReturnCall { function_index })
                if usize::try_from(*function_index)
                    .ok()
                    .and_then(|i| info.imported_funcs.get(i))
                    .is_some_and(|imp| imp.is_dyncall) =>
            {
                rest.get(n.checked_add(1)?..)
            }
            _ => None,
        }),
    };
    let Some([Operator::End, tail @ ..]) = after_branch else {
        return Ok(false);
    };
    Ok(all_params(tail).is_some_and(|n| {
        matches!(
            tail.get(n..),
            Some([
                Operator::ReturnCallIndirect { table_index: 0, .. },
                Operator::End
            ])
        )
    }))
}

/// The part of a signature's `dyncall_` import name after the prefix: the result letter, `_`,
/// and one letter per parameter (`docs/abi.md` section 12.1). `None` when the signature has
/// no bridge.
fn bridge_suffix(sig: &FuncType) -> Option<String> {
    fn letter(ty: ValType) -> Option<char> {
        match ty {
            ValType::I32 => Some('i'),
            ValType::I64 => Some('j'),
            ValType::F32 => Some('f'),
            ValType::F64 => Some('d'),
            ValType::V128 | ValType::Ref(_) => None,
        }
    }
    let mut name = String::new();
    match sig.results() {
        [] => name.push('v'),
        [one] => name.push(letter(*one)?),
        _ => return None,
    }
    name.push('_');
    if sig.params().is_empty() {
        name.push('v');
    }
    for &param in sig.params() {
        name.push(letter(param)?);
    }
    Some(name)
}

/// Instructions the ABI forbids in any function (`docs/abi.md` section 2.1): only the kernel
/// changes the address space, and blocking goes through `futex`.
fn forbidden_instruction(op: &Operator<'_>) -> Option<&'static str> {
    match op {
        Operator::MemoryGrow { .. } => Some("memory.grow"),
        Operator::MemoryAtomicWait32 { .. } => Some("memory.atomic.wait32"),
        Operator::MemoryAtomicWait64 { .. } => Some("memory.atomic.wait64"),
        Operator::MemoryAtomicNotify { .. } => Some("memory.atomic.notify"),
        _ => None,
    }
}

fn process_exports(
    info: &mut ModuleInfo,
    reader: ExportSectionReader<'_>,
) -> Result<(), PostlinkError> {
    for export in reader {
        let export = export?;
        match export.kind {
            ExternalKind::Func | ExternalKind::FuncExact => {
                if export.name == "__libc_start_main" {
                    info.defines_libc_start_main = true;
                }
                info.exported_funcs
                    .push((export.name.to_string(), export.index));
            }
            _ => {}
        }
    }
    Ok(())
}

/// Compute the set of all function indices (both imported fork syscalls and
/// defined functions) that can transitively invoke a process-forking import.
///
/// With `dyncall_may_fork`, every gate counts as a call that can fork, because the RV64 code
/// behind it may (`docs/abi.md` section 12.6).
fn compute_fork_reachable(
    info: &ModuleInfo,
    dyncall_may_fork: bool,
) -> Result<(BTreeSet<u32>, BTreeSet<FuncType>), PostlinkError> {
    let mut fork_funcs = BTreeSet::new();
    for (idx, imp) in info.imported_funcs.iter().enumerate() {
        if imp.is_process_fork || imp.may_fork_cross_dso {
            let idx_u32 = u32::try_from(idx).map_err(|_| PostlinkError::InvalidIndex("import"))?;
            fork_funcs.insert(idx_u32);
        }
    }

    let mut extra_indirect_sigs = BTreeSet::new();
    if info.has_dylink && info.defines_libc_start_main {
        // In `libc.so`, `libc_start_main_stage2` calls the PIE's `main(int, char**, char**)`
        // via function pointer; mark that indirect signature fork-capable so `libc_start_main`
        // unwinds cleanly whenever the PIE's `main` calls `fork()`.
        let main_sig = FuncType::new([ValType::I32, ValType::I64, ValType::I64], [ValType::I32]);
        extra_indirect_sigs.insert(main_sig);
    }
    if dyncall_may_fork {
        extra_indirect_sigs.extend(info.gate_sigs.keys().cloned());
    }

    if fork_funcs.is_empty() && extra_indirect_sigs.is_empty() {
        return Ok((fork_funcs, BTreeSet::new()));
    }

    // `__submilli_signal_poll` calls signal handlers through function pointers, and libc
    // calls it at the end of every syscall wrapper. By signature alone, one handler-shaped
    // function that forks would make the poll, every syscall wrapper and all their callers
    // fork-reachable. They are not: the kernel refuses `fork` while a handler is running
    // (`docs/abi.md` section 8.3), so no unwind ever passes through the poll. It is a barrier.
    let barrier: BTreeSet<u32> = info
        .exported_funcs
        .iter()
        .filter(|(name, _)| name == EXPORT_SIGNAL_POLL)
        .map(|&(_, idx)| idx)
        .collect();

    // Build reverse call graph among all functions.
    let imp_count = info.imported_funcs.len();
    let mut reverse_edges: BTreeMap<u32, BTreeSet<u32>> = BTreeMap::new();
    for (def_idx, callees) in info.direct_callees.iter().enumerate() {
        let caller = u32::try_from(
            imp_count
                .checked_add(def_idx)
                .ok_or(PostlinkError::InvalidIndex("caller"))?,
        )
        .map_err(|_| PostlinkError::InvalidIndex("caller u32"))?;

        for &callee in callees {
            reverse_edges.entry(callee).or_default().insert(caller);
        }
        if let Some(sigs) = info.indirect_sig_calls.get(def_idx) {
            for sig in sigs {
                if extra_indirect_sigs.contains(sig) && !barrier.contains(&caller) {
                    fork_funcs.insert(caller);
                }
                if let Some(targets) = info.address_taken_by_sig.get(sig) {
                    for &target in targets {
                        reverse_edges.entry(target).or_default().insert(caller);
                    }
                }
            }
        }
    }

    let mut queue: VecDeque<u32> = fork_funcs.iter().copied().collect();
    while let Some(callee) = queue.pop_front() {
        if let Some(callers) = reverse_edges.get(&callee) {
            for &caller in callers {
                if !barrier.contains(&caller) && fork_funcs.insert(caller) {
                    queue.push_back(caller);
                }
            }
        }
    }

    let mut fork_indirect_sigs = extra_indirect_sigs;
    for (sig, targets) in &info.address_taken_by_sig {
        if targets.iter().any(|f| fork_funcs.contains(f)) {
            fork_indirect_sigs.insert(sig.clone());
        }
    }

    Ok((fork_funcs, fork_indirect_sigs))
}

#[derive(Clone, Debug)]
enum AstNode<'a> {
    Instr {
        op: Operator<'a>,
        orig_off: Option<u64>,
        fork_site: Option<u32>,
        in_stack: Vec<ValType>,
        out_stack: Vec<ValType>,
        call_params: Vec<ValType>,
        call_results: Vec<ValType>,
        is_indirect: bool,
    },
    Block {
        blockty: BlockType,
        orig_off: u64,
        end_off: u64,
        body: Vec<AstNode<'a>>,
        fork_range: Option<(u32, u32)>,
        in_stack: Vec<ValType>,
        out_stack: Vec<ValType>,
        params: Vec<ValType>,
        results: Vec<ValType>,
        body_end_polymorphic: bool,
    },
    Loop {
        blockty: BlockType,
        orig_off: u64,
        end_off: u64,
        body: Vec<AstNode<'a>>,
        fork_range: Option<(u32, u32)>,
        in_stack: Vec<ValType>,
        out_stack: Vec<ValType>,
        params: Vec<ValType>,
        results: Vec<ValType>,
        body_end_polymorphic: bool,
    },
    If {
        blockty: BlockType,
        orig_off: u64,
        else_off: Option<u64>,
        end_off: u64,
        then_body: Vec<AstNode<'a>>,
        else_body: Vec<AstNode<'a>>,
        has_else: bool,
        then_range: Option<(u32, u32)>,
        else_range: Option<(u32, u32)>,
        fork_range: Option<(u32, u32)>,
        in_stack: Vec<ValType>,
        out_stack: Vec<ValType>,
        params: Vec<ValType>,
        results: Vec<ValType>,
        then_end_polymorphic: bool,
        else_end_polymorphic: bool,
    },
    TryTable {
        blockty: BlockType,
        orig_off: u64,
        end_off: u64,
        catches: Vec<Catch>,
        body: Vec<AstNode<'a>>,
        fork_range: Option<(u32, u32)>,
        in_stack: Vec<ValType>,
        out_stack: Vec<ValType>,
        params: Vec<ValType>,
        results: Vec<ValType>,
        body_end_polymorphic: bool,
    },
}

impl AstNode<'_> {
    fn fork_range(&self) -> Option<(u32, u32)> {
        match self {
            Self::Instr { fork_site, .. } => fork_site.map(|id| (id, id)),
            Self::Block { fork_range, .. }
            | Self::Loop { fork_range, .. }
            | Self::If { fork_range, .. }
            | Self::TryTable { fork_range, .. } => *fork_range,
        }
    }

    fn in_stack(&self) -> &[ValType] {
        match self {
            Self::Instr { in_stack, .. }
            | Self::Block { in_stack, .. }
            | Self::Loop { in_stack, .. }
            | Self::If { in_stack, .. }
            | Self::TryTable { in_stack, .. } => in_stack,
        }
    }

    fn out_stack(&self) -> &[ValType] {
        match self {
            Self::Instr { out_stack, .. }
            | Self::Block { out_stack, .. }
            | Self::Loop { out_stack, .. }
            | Self::If { out_stack, .. }
            | Self::TryTable { out_stack, .. } => out_stack,
        }
    }
}

fn merge_ranges(a: Option<(u32, u32)>, b: Option<(u32, u32)>) -> Option<(u32, u32)> {
    match (a, b) {
        (None, x) | (x, None) => x,
        (Some((l1, h1)), Some((l2, h2))) => Some((l1.min(l2), h1.max(h2))),
    }
}

fn list_fork_range(nodes: &[AstNode<'_>]) -> Option<(u32, u32)> {
    nodes
        .iter()
        .fold(None, |acc, n| merge_ranges(acc, n.fork_range()))
}

fn block_sig(
    info: &ModuleInfo,
    blockty: BlockType,
) -> Result<(Vec<ValType>, Vec<ValType>), PostlinkError> {
    match blockty {
        BlockType::Empty => Ok((Vec::new(), Vec::new())),
        BlockType::Type(t) => Ok((Vec::new(), vec![t])),
        BlockType::FuncType(idx) => {
            let fty = info.type_by_idx(idx)?;
            Ok((fty.params().to_vec(), fty.results().to_vec()))
        }
    }
}

fn is_savable_scalar(ty: ValType) -> bool {
    matches!(
        ty,
        ValType::I32 | ValType::I64 | ValType::F32 | ValType::F64 | ValType::V128
    )
}

fn scalar_slot_bytes(ty: ValType) -> Result<u64, PostlinkError> {
    match ty {
        ValType::I32 | ValType::I64 | ValType::F32 | ValType::F64 => Ok(8),
        ValType::V128 => Ok(16),
        ValType::Ref(_) => Err(PostlinkError::UnsupportedForkConstruct(
            "reference value live across fork call".into(),
        )),
    }
}

struct TypeTracker<'m> {
    info: &'m ModuleInfo,
    locals: Vec<ValType>,
    fork_callee_map: &'m BTreeMap<u32, u32>,
    fork_funcs: &'m BTreeSet<u32>,
    fork_indirect_sigs: &'m BTreeSet<FuncType>,
    next_site_id: u32,
}

#[derive(Clone)]
struct ScopeState {
    stack: Vec<ValType>,
    polymorphic: bool,
}

impl ScopeState {
    fn new(params: Vec<ValType>) -> Self {
        Self {
            stack: params,
            polymorphic: false,
        }
    }

    fn pop(&mut self) -> Result<Option<ValType>, PostlinkError> {
        if let Some(v) = self.stack.pop() {
            Ok(Some(v))
        } else if self.polymorphic {
            Ok(None)
        } else {
            Err(PostlinkError::UnsupportedForkConstruct(
                "operand stack underflow in fork-reachable function".into(),
            ))
        }
    }

    fn pop_n(&mut self, n: usize) -> Result<(), PostlinkError> {
        for _ in 0..n {
            let _ = self.pop()?;
        }
        Ok(())
    }

    fn push(&mut self, ty: ValType) {
        if !self.polymorphic {
            self.stack.push(ty);
        }
    }

    fn push_slice(&mut self, tys: &[ValType]) {
        if !self.polymorphic {
            self.stack.extend_from_slice(tys);
        }
    }
}

impl<'m> TypeTracker<'m> {
    fn parse_body(
        &mut self,
        ops: &[(u64, Operator<'m>)],
    ) -> Result<(Vec<AstNode<'m>>, bool, u64), PostlinkError> {
        let mut pos = 0_usize;
        let func_state = ScopeState::new(Vec::new());
        let (nodes, end_poly, next_pos, saw_else, end_off) =
            self.parse_seq(ops, &mut pos, func_state, false)?;
        if saw_else || next_pos != ops.len() {
            return Err(PostlinkError::UnsupportedForkConstruct(
                "unexpected trailing operators after function end".into(),
            ));
        }
        Ok((nodes, end_poly, end_off))
    }

    fn alloc_site(&mut self) -> Result<u32, PostlinkError> {
        let id = self.next_site_id;
        self.next_site_id = self
            .next_site_id
            .checked_add(1)
            .ok_or(PostlinkError::InvalidIndex("fork site id overflow"))?;
        Ok(id)
    }

    fn parse_seq(
        &mut self,
        ops: &[(u64, Operator<'m>)],
        pos: &mut usize,
        mut state: ScopeState,
        allow_else: bool,
    ) -> Result<(Vec<AstNode<'m>>, bool, usize, bool, u64), PostlinkError> {
        let mut out = Vec::new();
        while let Some((orig_off, op)) = ops.get(*pos) {
            let orig_off = *orig_off;
            *pos = pos
                .checked_add(1)
                .ok_or(PostlinkError::InvalidIndex("op cursor"))?;

            match op {
                Operator::End => {
                    return Ok((out, state.polymorphic, *pos, false, orig_off));
                }
                Operator::Else if allow_else => {
                    return Ok((out, state.polymorphic, *pos, true, orig_off));
                }
                Operator::Block { blockty } => {
                    let (params, results) = block_sig(self.info, *blockty)?;
                    let in_stack = state.stack.clone();
                    state.pop_n(params.len())?;
                    let inner_state = ScopeState::new(params.clone());
                    let (body, body_end_poly, _, _, end_off) =
                        self.parse_seq(ops, pos, inner_state, false)?;
                    let fork_range = list_fork_range(&body);
                    state.push_slice(&results);
                    let out_stack = state.stack.clone();
                    out.push(AstNode::Block {
                        blockty: *blockty,
                        orig_off,
                        end_off,
                        body,
                        fork_range,
                        in_stack,
                        out_stack,
                        params,
                        results,
                        body_end_polymorphic: body_end_poly,
                    });
                }
                Operator::Loop { blockty } => {
                    let (params, results) = block_sig(self.info, *blockty)?;
                    let in_stack = state.stack.clone();
                    state.pop_n(params.len())?;
                    let inner_state = ScopeState::new(params.clone());
                    let (body, body_end_poly, _, _, end_off) =
                        self.parse_seq(ops, pos, inner_state, false)?;
                    let fork_range = list_fork_range(&body);
                    state.push_slice(&results);
                    let out_stack = state.stack.clone();
                    out.push(AstNode::Loop {
                        blockty: *blockty,
                        orig_off,
                        end_off,
                        body,
                        fork_range,
                        in_stack,
                        out_stack,
                        params,
                        results,
                        body_end_polymorphic: body_end_poly,
                    });
                }
                Operator::If { blockty } => {
                    let (params, results) = block_sig(self.info, *blockty)?;
                    let in_stack = state.stack.clone();
                    let _ = state.pop()?; // condition i32
                    state.pop_n(params.len())?;
                    let then_init = ScopeState::new(params.clone());
                    let (then_body, then_end_poly, _, saw_else, then_term_off) =
                        self.parse_seq(ops, pos, then_init, true)?;
                    let (else_body, else_end_poly, has_else, else_off, end_off) = if saw_else {
                        let else_init = ScopeState::new(params.clone());
                        let (eb, ep, _, _, eo) = self.parse_seq(ops, pos, else_init, false)?;
                        (eb, ep, true, Some(then_term_off), eo)
                    } else {
                        (Vec::new(), false, false, None, then_term_off)
                    };
                    let then_range = list_fork_range(&then_body);
                    let else_range = list_fork_range(&else_body);
                    let fork_range = merge_ranges(then_range, else_range);
                    state.push_slice(&results);
                    let out_stack = state.stack.clone();
                    out.push(AstNode::If {
                        blockty: *blockty,
                        orig_off,
                        else_off,
                        end_off,
                        then_body,
                        else_body,
                        has_else,
                        then_range,
                        else_range,
                        fork_range,
                        in_stack,
                        out_stack,
                        params,
                        results,
                        then_end_polymorphic: then_end_poly,
                        else_end_polymorphic: else_end_poly,
                    });
                }
                Operator::TryTable { try_table } => {
                    let (params, results) = block_sig(self.info, try_table.ty)?;
                    let in_stack = state.stack.clone();
                    state.pop_n(params.len())?;
                    let inner_state = ScopeState::new(params.clone());
                    let (body, body_end_poly, _, _, end_off) =
                        self.parse_seq(ops, pos, inner_state, false)?;
                    let fork_range = list_fork_range(&body);
                    state.push_slice(&results);
                    let out_stack = state.stack.clone();
                    out.push(AstNode::TryTable {
                        blockty: try_table.ty,
                        orig_off,
                        end_off,
                        catches: try_table.catches.clone(),
                        body,
                        fork_range,
                        in_stack,
                        out_stack,
                        params,
                        results,
                        body_end_polymorphic: body_end_poly,
                    });
                }
                Operator::ReturnCall { function_index }
                    if !state.polymorphic && self.fork_funcs.contains(function_index) =>
                {
                    // Lower tail-call to fork-reachable function into Call + Return.
                    let mapped_callee = self
                        .fork_callee_map
                        .get(function_index)
                        .copied()
                        .unwrap_or(*function_index);
                    let fty = self.info.func_type(*function_index)?.clone();
                    let in_stack = state.stack.clone();
                    state.pop_n(fty.params().len())?;
                    state.push_slice(fty.results());
                    let out_stack = state.stack.clone();
                    let site = self.alloc_site()?;
                    out.push(AstNode::Instr {
                        op: Operator::Call {
                            function_index: mapped_callee,
                        },
                        orig_off: Some(orig_off),
                        fork_site: Some(site),
                        in_stack,
                        out_stack: out_stack.clone(),
                        call_params: fty.params().to_vec(),
                        call_results: fty.results().to_vec(),
                        is_indirect: false,
                    });
                    state.polymorphic = true;
                    state.stack.clear();
                    out.push(AstNode::Instr {
                        op: Operator::Return,
                        orig_off: None,
                        fork_site: None,
                        in_stack: out_stack,
                        out_stack: Vec::new(),
                        call_params: Vec::new(),
                        call_results: Vec::new(),
                        is_indirect: false,
                    });
                }
                Operator::ReturnCallIndirect {
                    type_index,
                    table_index,
                } if !state.polymorphic => {
                    let fty = self.info.type_by_idx(*type_index)?.clone();
                    if self.fork_indirect_sigs.contains(&fty) {
                        let in_stack = state.stack.clone();
                        let _ = state.pop()?; // table idx
                        state.pop_n(fty.params().len())?;
                        state.push_slice(fty.results());
                        let out_stack = state.stack.clone();
                        let site = self.alloc_site()?;
                        out.push(AstNode::Instr {
                            op: Operator::CallIndirect {
                                type_index: *type_index,
                                table_index: *table_index,
                            },
                            orig_off: Some(orig_off),
                            fork_site: Some(site),
                            in_stack,
                            out_stack: out_stack.clone(),
                            call_params: fty.params().to_vec(),
                            call_results: fty.results().to_vec(),
                            is_indirect: true,
                        });
                        state.polymorphic = true;
                        state.stack.clear();
                        out.push(AstNode::Instr {
                            op: Operator::Return,
                            orig_off: None,
                            fork_site: None,
                            in_stack: out_stack,
                            out_stack: Vec::new(),
                            call_params: Vec::new(),
                            call_results: Vec::new(),
                            is_indirect: false,
                        });
                    } else {
                        let in_stack = state.stack.clone();
                        state.polymorphic = true;
                        state.stack.clear();
                        out.push(AstNode::Instr {
                            op: op.clone(),
                            orig_off: Some(orig_off),
                            fork_site: None,
                            in_stack,
                            out_stack: Vec::new(),
                            call_params: Vec::new(),
                            call_results: Vec::new(),
                            is_indirect: false,
                        });
                    }
                }
                Operator::Call { function_index } => {
                    let in_stack = state.stack.clone();
                    let fty = self.info.func_type(*function_index)?.clone();
                    let is_fork = !state.polymorphic && self.fork_funcs.contains(function_index);
                    let mapped_callee = self
                        .fork_callee_map
                        .get(function_index)
                        .copied()
                        .unwrap_or(*function_index);
                    state.pop_n(fty.params().len())?;
                    state.push_slice(fty.results());
                    let out_stack = state.stack.clone();
                    let fork_site = if is_fork {
                        Some(self.alloc_site()?)
                    } else {
                        None
                    };
                    out.push(AstNode::Instr {
                        op: Operator::Call {
                            function_index: mapped_callee,
                        },
                        orig_off: Some(orig_off),
                        fork_site,
                        in_stack,
                        out_stack,
                        call_params: fty.params().to_vec(),
                        call_results: fty.results().to_vec(),
                        is_indirect: false,
                    });
                }
                Operator::CallIndirect {
                    type_index,
                    table_index,
                } => {
                    let in_stack = state.stack.clone();
                    let fty = self.info.type_by_idx(*type_index)?.clone();
                    let is_fork = !state.polymorphic && self.fork_indirect_sigs.contains(&fty);
                    let _ = state.pop()?; // table index (i32 or i64)
                    state.pop_n(fty.params().len())?;
                    state.push_slice(fty.results());
                    let out_stack = state.stack.clone();
                    let fork_site = if is_fork {
                        Some(self.alloc_site()?)
                    } else {
                        None
                    };
                    out.push(AstNode::Instr {
                        op: Operator::CallIndirect {
                            type_index: *type_index,
                            table_index: *table_index,
                        },
                        orig_off: Some(orig_off),
                        fork_site,
                        in_stack,
                        out_stack,
                        call_params: fty.params().to_vec(),
                        call_results: fty.results().to_vec(),
                        is_indirect: true,
                    });
                }
                other => {
                    let in_stack = state.stack.clone();
                    self.apply_simple_op(other, &mut state)?;
                    let out_stack = state.stack.clone();
                    out.push(AstNode::Instr {
                        op: other.clone(),
                        orig_off: Some(orig_off),
                        fork_site: None,
                        in_stack,
                        out_stack,
                        call_params: Vec::new(),
                        call_results: Vec::new(),
                        is_indirect: false,
                    });
                }
            }
        }
        Err(PostlinkError::UnsupportedForkConstruct(
            "unterminated block in fork-reachable function".into(),
        ))
    }

    #[allow(clippy::too_many_lines)]
    fn apply_simple_op(
        &self,
        op: &Operator<'_>,
        state: &mut ScopeState,
    ) -> Result<(), PostlinkError> {
        match op {
            Operator::Unreachable
            | Operator::Return
            | Operator::Br { .. }
            | Operator::BrTable { .. }
            | Operator::ReturnCall { .. }
            | Operator::ReturnCallIndirect { .. }
            | Operator::Throw { .. }
            | Operator::ThrowRef => {
                state.polymorphic = true;
                state.stack.clear();
            }
            Operator::Nop | Operator::DataDrop { .. } | Operator::ElemDrop { .. } => {}
            Operator::BrIf { .. } => {
                let _ = state.pop()?;
            }
            Operator::Drop => {
                let _ = state.pop()?;
            }
            Operator::Select => {
                let _ = state.pop()?; // cond i32
                let b = state.pop()?;
                let a = state.pop()?;
                if let Some(ty) = a.or(b) {
                    state.push(ty);
                }
            }
            Operator::TypedSelect { ty } => {
                state.pop_n(3)?;
                state.push(*ty);
            }
            Operator::LocalGet { local_index } => {
                let idx = usize::try_from(*local_index)
                    .map_err(|_| PostlinkError::InvalidIndex("local_get"))?;
                let ty = *self
                    .locals
                    .get(idx)
                    .ok_or(PostlinkError::InvalidIndex("local_get bounds"))?;
                state.push(ty);
            }
            Operator::LocalSet { .. } => {
                let _ = state.pop()?;
            }
            Operator::LocalTee { local_index } => {
                let _ = state.pop()?;
                let idx = usize::try_from(*local_index)
                    .map_err(|_| PostlinkError::InvalidIndex("local_tee"))?;
                let ty = *self
                    .locals
                    .get(idx)
                    .ok_or(PostlinkError::InvalidIndex("local_tee bounds"))?;
                state.push(ty);
            }
            Operator::GlobalGet { global_index } => {
                let idx = usize::try_from(*global_index)
                    .map_err(|_| PostlinkError::InvalidIndex("global_get"))?;
                let ty = *self
                    .info
                    .global_types
                    .get(idx)
                    .ok_or(PostlinkError::InvalidIndex("global_get bounds"))?;
                state.push(ty);
            }
            Operator::GlobalSet { .. } => {
                let _ = state.pop()?;
            }
            Operator::I32Const { .. } => state.push(ValType::I32),
            Operator::I64Const { .. } => state.push(ValType::I64),
            Operator::F32Const { .. } => state.push(ValType::F32),
            Operator::F64Const { .. } => state.push(ValType::F64),
            Operator::V128Const { .. } => state.push(ValType::V128),
            Operator::RefNull { hty } => {
                let rty = RefType::new(true, *hty)
                    .ok_or_else(|| PostlinkError::UnsupportedForkConstruct("RefNull".into()))?;
                state.push(ValType::Ref(rty));
            }
            Operator::RefFunc { .. } => state.push(ValType::Ref(RefType::FUNCREF)),
            Operator::RefIsNull => {
                let _ = state.pop()?;
                state.push(ValType::I32);
            }
            Operator::I32Load { .. }
            | Operator::I32Load8S { .. }
            | Operator::I32Load8U { .. }
            | Operator::I32Load16S { .. }
            | Operator::I32Load16U { .. } => {
                let _ = state.pop()?;
                state.push(ValType::I32);
            }
            Operator::I64Load { .. }
            | Operator::I64Load8S { .. }
            | Operator::I64Load8U { .. }
            | Operator::I64Load16S { .. }
            | Operator::I64Load16U { .. }
            | Operator::I64Load32S { .. }
            | Operator::I64Load32U { .. } => {
                let _ = state.pop()?;
                state.push(ValType::I64);
            }
            Operator::F32Load { .. } => {
                let _ = state.pop()?;
                state.push(ValType::F32);
            }
            Operator::F64Load { .. } => {
                let _ = state.pop()?;
                state.push(ValType::F64);
            }
            Operator::V128Load { .. }
            | Operator::V128Load8x8S { .. }
            | Operator::V128Load8x8U { .. }
            | Operator::V128Load16x4S { .. }
            | Operator::V128Load16x4U { .. }
            | Operator::V128Load32x2S { .. }
            | Operator::V128Load32x2U { .. }
            | Operator::V128Load8Splat { .. }
            | Operator::V128Load16Splat { .. }
            | Operator::V128Load32Splat { .. }
            | Operator::V128Load64Splat { .. }
            | Operator::V128Load32Zero { .. }
            | Operator::V128Load64Zero { .. } => {
                let _ = state.pop()?;
                state.push(ValType::V128);
            }
            Operator::V128Load8Lane { .. }
            | Operator::V128Load16Lane { .. }
            | Operator::V128Load32Lane { .. }
            | Operator::V128Load64Lane { .. } => {
                state.pop_n(2)?;
                state.push(ValType::V128);
            }
            Operator::I32Store { .. }
            | Operator::I32Store8 { .. }
            | Operator::I32Store16 { .. }
            | Operator::I64Store { .. }
            | Operator::I64Store8 { .. }
            | Operator::I64Store16 { .. }
            | Operator::I64Store32 { .. }
            | Operator::F32Store { .. }
            | Operator::F64Store { .. }
            | Operator::V128Store { .. }
            | Operator::V128Store8Lane { .. }
            | Operator::V128Store16Lane { .. }
            | Operator::V128Store32Lane { .. }
            | Operator::V128Store64Lane { .. } => {
                state.pop_n(2)?;
            }
            Operator::MemorySize { .. } => {
                // memory64 uses i64 page counts
                state.push(ValType::I64);
            }
            Operator::MemoryGrow { .. } => {
                let ptr_ty = state.pop()?.unwrap_or(ValType::I64);
                state.push(ptr_ty);
            }
            Operator::MemoryCopy { .. }
            | Operator::MemoryFill { .. }
            | Operator::MemoryInit { .. } => {
                state.pop_n(3)?;
            }
            Operator::TableGet { .. } => {
                let _ = state.pop()?;
                state.push(ValType::Ref(RefType::FUNCREF));
            }
            Operator::TableSet { .. } => {
                state.pop_n(2)?;
            }
            Operator::I32Eqz
            | Operator::I64Eqz
            | Operator::I32WrapI64
            | Operator::I32TruncF32S
            | Operator::I32TruncF32U
            | Operator::I32TruncF64S
            | Operator::I32TruncF64U
            | Operator::I32TruncSatF32S
            | Operator::I32TruncSatF32U
            | Operator::I32TruncSatF64S
            | Operator::I32TruncSatF64U
            | Operator::I32ReinterpretF32
            | Operator::I32Clz
            | Operator::I32Ctz
            | Operator::I32Popcnt
            | Operator::I32Extend8S
            | Operator::I32Extend16S => {
                let _ = state.pop()?;
                state.push(ValType::I32);
            }
            Operator::I64ExtendI32S
            | Operator::I64ExtendI32U
            | Operator::I64TruncF32S
            | Operator::I64TruncF32U
            | Operator::I64TruncF64S
            | Operator::I64TruncF64U
            | Operator::I64TruncSatF32S
            | Operator::I64TruncSatF32U
            | Operator::I64TruncSatF64S
            | Operator::I64TruncSatF64U
            | Operator::I64ReinterpretF64
            | Operator::I64Clz
            | Operator::I64Ctz
            | Operator::I64Popcnt
            | Operator::I64Extend8S
            | Operator::I64Extend16S
            | Operator::I64Extend32S => {
                let _ = state.pop()?;
                state.push(ValType::I64);
            }
            Operator::F32ConvertI32S
            | Operator::F32ConvertI32U
            | Operator::F32ConvertI64S
            | Operator::F32ConvertI64U
            | Operator::F32DemoteF64
            | Operator::F32ReinterpretI32
            | Operator::F32Abs
            | Operator::F32Neg
            | Operator::F32Ceil
            | Operator::F32Floor
            | Operator::F32Trunc
            | Operator::F32Nearest
            | Operator::F32Sqrt => {
                let _ = state.pop()?;
                state.push(ValType::F32);
            }
            Operator::F64ConvertI32S
            | Operator::F64ConvertI32U
            | Operator::F64ConvertI64S
            | Operator::F64ConvertI64U
            | Operator::F64PromoteF32
            | Operator::F64ReinterpretI64
            | Operator::F64Abs
            | Operator::F64Neg
            | Operator::F64Ceil
            | Operator::F64Floor
            | Operator::F64Trunc
            | Operator::F64Nearest
            | Operator::F64Sqrt => {
                let _ = state.pop()?;
                state.push(ValType::F64);
            }
            Operator::I32Eq
            | Operator::I32Ne
            | Operator::I32LtS
            | Operator::I32LtU
            | Operator::I32GtS
            | Operator::I32GtU
            | Operator::I32LeS
            | Operator::I32LeU
            | Operator::I32GeS
            | Operator::I32GeU
            | Operator::I64Eq
            | Operator::I64Ne
            | Operator::I64LtS
            | Operator::I64LtU
            | Operator::I64GtS
            | Operator::I64GtU
            | Operator::I64LeS
            | Operator::I64LeU
            | Operator::I64GeS
            | Operator::I64GeU
            | Operator::F32Eq
            | Operator::F32Ne
            | Operator::F32Lt
            | Operator::F32Gt
            | Operator::F32Le
            | Operator::F32Ge
            | Operator::F64Eq
            | Operator::F64Ne
            | Operator::F64Lt
            | Operator::F64Gt
            | Operator::F64Le
            | Operator::F64Ge
            | Operator::I32Add
            | Operator::I32Sub
            | Operator::I32Mul
            | Operator::I32DivS
            | Operator::I32DivU
            | Operator::I32RemS
            | Operator::I32RemU
            | Operator::I32And
            | Operator::I32Or
            | Operator::I32Xor
            | Operator::I32Shl
            | Operator::I32ShrS
            | Operator::I32ShrU
            | Operator::I32Rotl
            | Operator::I32Rotr => {
                state.pop_n(2)?;
                state.push(ValType::I32);
            }
            Operator::I64Add
            | Operator::I64Sub
            | Operator::I64Mul
            | Operator::I64DivS
            | Operator::I64DivU
            | Operator::I64RemS
            | Operator::I64RemU
            | Operator::I64And
            | Operator::I64Or
            | Operator::I64Xor
            | Operator::I64Shl
            | Operator::I64ShrS
            | Operator::I64ShrU
            | Operator::I64Rotl
            | Operator::I64Rotr => {
                state.pop_n(2)?;
                state.push(ValType::I64);
            }
            Operator::F32Add
            | Operator::F32Sub
            | Operator::F32Mul
            | Operator::F32Div
            | Operator::F32Min
            | Operator::F32Max
            | Operator::F32Copysign => {
                state.pop_n(2)?;
                state.push(ValType::F32);
            }
            Operator::F64Add
            | Operator::F64Sub
            | Operator::F64Mul
            | Operator::F64Div
            | Operator::F64Min
            | Operator::F64Max
            | Operator::F64Copysign => {
                state.pop_n(2)?;
                state.push(ValType::F64);
            }
            // Threads proposal, on the unshared memory. `memory.atomic.wait*` and `notify`
            // never get here: `analyze_module` rejects them for the whole module.
            Operator::AtomicFence { .. } => {}
            Operator::I32AtomicLoad { .. }
            | Operator::I32AtomicLoad8U { .. }
            | Operator::I32AtomicLoad16U { .. } => {
                let _ = state.pop()?;
                state.push(ValType::I32);
            }
            Operator::I64AtomicLoad { .. }
            | Operator::I64AtomicLoad8U { .. }
            | Operator::I64AtomicLoad16U { .. }
            | Operator::I64AtomicLoad32U { .. } => {
                let _ = state.pop()?;
                state.push(ValType::I64);
            }
            Operator::I32AtomicStore { .. }
            | Operator::I32AtomicStore8 { .. }
            | Operator::I32AtomicStore16 { .. }
            | Operator::I64AtomicStore { .. }
            | Operator::I64AtomicStore8 { .. }
            | Operator::I64AtomicStore16 { .. }
            | Operator::I64AtomicStore32 { .. } => {
                state.pop_n(2)?;
            }
            Operator::I32AtomicRmwAdd { .. }
            | Operator::I32AtomicRmw8AddU { .. }
            | Operator::I32AtomicRmw16AddU { .. }
            | Operator::I32AtomicRmwSub { .. }
            | Operator::I32AtomicRmw8SubU { .. }
            | Operator::I32AtomicRmw16SubU { .. }
            | Operator::I32AtomicRmwAnd { .. }
            | Operator::I32AtomicRmw8AndU { .. }
            | Operator::I32AtomicRmw16AndU { .. }
            | Operator::I32AtomicRmwOr { .. }
            | Operator::I32AtomicRmw8OrU { .. }
            | Operator::I32AtomicRmw16OrU { .. }
            | Operator::I32AtomicRmwXor { .. }
            | Operator::I32AtomicRmw8XorU { .. }
            | Operator::I32AtomicRmw16XorU { .. }
            | Operator::I32AtomicRmwXchg { .. }
            | Operator::I32AtomicRmw8XchgU { .. }
            | Operator::I32AtomicRmw16XchgU { .. } => {
                state.pop_n(2)?;
                state.push(ValType::I32);
            }
            Operator::I64AtomicRmwAdd { .. }
            | Operator::I64AtomicRmw8AddU { .. }
            | Operator::I64AtomicRmw16AddU { .. }
            | Operator::I64AtomicRmw32AddU { .. }
            | Operator::I64AtomicRmwSub { .. }
            | Operator::I64AtomicRmw8SubU { .. }
            | Operator::I64AtomicRmw16SubU { .. }
            | Operator::I64AtomicRmw32SubU { .. }
            | Operator::I64AtomicRmwAnd { .. }
            | Operator::I64AtomicRmw8AndU { .. }
            | Operator::I64AtomicRmw16AndU { .. }
            | Operator::I64AtomicRmw32AndU { .. }
            | Operator::I64AtomicRmwOr { .. }
            | Operator::I64AtomicRmw8OrU { .. }
            | Operator::I64AtomicRmw16OrU { .. }
            | Operator::I64AtomicRmw32OrU { .. }
            | Operator::I64AtomicRmwXor { .. }
            | Operator::I64AtomicRmw8XorU { .. }
            | Operator::I64AtomicRmw16XorU { .. }
            | Operator::I64AtomicRmw32XorU { .. }
            | Operator::I64AtomicRmwXchg { .. }
            | Operator::I64AtomicRmw8XchgU { .. }
            | Operator::I64AtomicRmw16XchgU { .. }
            | Operator::I64AtomicRmw32XchgU { .. } => {
                state.pop_n(2)?;
                state.push(ValType::I64);
            }
            Operator::I32AtomicRmwCmpxchg { .. }
            | Operator::I32AtomicRmw8CmpxchgU { .. }
            | Operator::I32AtomicRmw16CmpxchgU { .. } => {
                state.pop_n(3)?;
                state.push(ValType::I32);
            }
            Operator::I64AtomicRmwCmpxchg { .. }
            | Operator::I64AtomicRmw8CmpxchgU { .. }
            | Operator::I64AtomicRmw16CmpxchgU { .. }
            | Operator::I64AtomicRmw32CmpxchgU { .. } => {
                state.pop_n(3)?;
                state.push(ValType::I64);
            }
            simd => self.apply_simd_op(simd, state)?,
        }
        Ok(())
    }

    fn apply_simd_op(
        &self,
        op: &Operator<'_>,
        state: &mut ScopeState,
    ) -> Result<(), PostlinkError> {
        let name = format!("{op:?}");
        if name.starts_with("V128Bitselect") {
            state.pop_n(3)?;
            state.push(ValType::V128);
        } else if name.contains("Splat")
            || name.starts_with("V128Not")
            || name.contains("Abs")
            || name.contains("Neg")
            || name.contains("Sqrt")
            || name.contains("Ceil")
            || name.contains("Floor")
            || name.contains("Trunc")
            || name.contains("Nearest")
            || name.contains("ExtendLow")
            || name.contains("ExtendHigh")
            || name.contains("ExtAddPairwise")
            || name.contains("Convert")
            || name.contains("Demote")
            || name.contains("Promote")
            || name.contains("Popcnt")
        {
            let _ = state.pop()?;
            state.push(ValType::V128);
        } else if name.starts_with("V128AnyTrue")
            || name.contains("AllTrue")
            || name.contains("Bitmask")
            || name.starts_with("I8x16ExtractLane")
            || name.starts_with("I16x8ExtractLane")
            || name.starts_with("I32x4ExtractLane")
        {
            let _ = state.pop()?;
            state.push(ValType::I32);
        } else if name.starts_with("I64x2ExtractLane") {
            let _ = state.pop()?;
            state.push(ValType::I64);
        } else if name.starts_with("F32x4ExtractLane") {
            let _ = state.pop()?;
            state.push(ValType::F32);
        } else if name.starts_with("F64x2ExtractLane") {
            let _ = state.pop()?;
            state.push(ValType::F64);
        } else if name.contains("ReplaceLane")
            || name.contains("Shl")
            || name.contains("Shr")
            || name.starts_with("V128")
            || name.starts_with("I8x16")
            || name.starts_with("I16x8")
            || name.starts_with("I32x4")
            || name.starts_with("I64x2")
            || name.starts_with("F32x4")
            || name.starts_with("F64x2")
        {
            state.pop_n(2)?;
            state.push(ValType::V128);
        } else {
            return Err(PostlinkError::UnsupportedForkConstruct(format!(
                "unhandled operator in fork-reachable function: {name}"
            )));
        }
        Ok(())
    }
}

struct PassThroughReencoder;

impl Reencode for PassThroughReencoder {
    type Error = String;
}

/// Reencodes single instructions for a rewritten function body, translating function and
/// global indices from the original index space.
struct RemapReencoder<'g> {
    index_map: IndexMap,
    gates: &'g GateMap,
}

impl Reencode for RemapReencoder<'_> {
    type Error = PostlinkError;

    fn function_index(&mut self, func: u32) -> Result<u32, reencode::Error<Self::Error>> {
        self.index_map
            .func(func)
            .map_err(reencode::Error::UserError)
    }

    fn global_index(&mut self, global: u32) -> Result<u32, reencode::Error<Self::Error>> {
        self.index_map
            .global(global)
            .map_err(reencode::Error::UserError)
    }

    fn instruction<'a>(
        &mut self,
        arg: Operator<'a>,
    ) -> Result<Instruction<'a>, reencode::Error<Self::Error>> {
        match gate_call(self.gates, &arg) {
            Some(call) => Ok(call),
            None => reencode::utils::instruction(self, arg),
        }
    }
}

/// From a signature's type index to its gate, a function index in the rewritten module.
/// Every type index that names a gated signature has an entry.
type GateMap = BTreeMap<u32, u32>;

/// The call that replaces `op`, when `op` is an indirect call on the function table: the
/// operands are the same, the signature's parameters and then the target.
fn gate_call<'a>(gates: &GateMap, op: &Operator<'_>) -> Option<Instruction<'a>> {
    match *op {
        Operator::CallIndirect {
            type_index,
            table_index: 0,
        } => gates.get(&type_index).map(|&gate| Instruction::Call(gate)),
        Operator::ReturnCallIndirect {
            type_index,
            table_index: 0,
        } => gates
            .get(&type_index)
            .map(|&gate| Instruction::ReturnCall(gate)),
        _ => None,
    }
}

/// One dynamic-call gate (`docs/abi.md` section 12.1).
#[derive(Clone, Debug)]
struct Gate {
    /// A type index of the signature, for the gate's own indirect call.
    sig_type: u32,
    /// Type of the gate and of its import: the parameters, the target, then the results.
    gate_type: u32,
    /// Number of parameters of the signature. The target is the local after them.
    param_count: u32,
    /// The `submilli.dyncall_<sig>` import, in the rewritten index space. `None` when the
    /// signature has no bridge.
    import: Option<u32>,
    /// The gate, in the original index space: gates are numbered after the trampolines.
    func: u32,
    name: String,
}

fn reencode_error(e: reencode::Error<PostlinkError>) -> PostlinkError {
    match e {
        reencode::Error::UserError(ue) => ue,
        other => PostlinkError::Reencode(format!("{other:?}")),
    }
}

fn enc_valtype(ty: ValType) -> Result<EncValType, PostlinkError> {
    PassThroughReencoder
        .val_type(ty)
        .map_err(|e| PostlinkError::Reencode(format!("{e:?}")))
}

fn enc_blocktype(ty: BlockType) -> Result<EncBlockType, PostlinkError> {
    PassThroughReencoder
        .block_type(ty)
        .map_err(|e| PostlinkError::Reencode(format!("{e:?}")))
}

fn memarg_64(offset: u64, align: u32) -> MemArg {
    MemArg {
        offset,
        align,
        target: MemArgTarget::Memory(0),
        ordering: None,
    }
}

type SavedEntry = (u32, ValType, u64);
type EncodedFunc = (Function, Vec<(u64, u64)>);

#[derive(Clone, Copy, PartialEq, Eq)]
struct BorrowedLocal {
    idx: u32,
    ty: ValType,
    saved: bool,
}

fn local_indices(locs: &[BorrowedLocal]) -> Vec<u32> {
    locs.iter().map(|l| l.idx).collect()
}

/// Instruction buffer that records original code-section offsets alongside emitted instructions
/// so DWARF offset tables can be remapped accurately after fork instrumentation.
struct InstBuf<'m> {
    instrs: Vec<Instruction<'m>>,
    marks: Vec<(u64, usize)>,
}

impl<'m> InstBuf<'m> {
    fn new() -> Self {
        Self {
            instrs: Vec::new(),
            marks: Vec::new(),
        }
    }

    fn push(&mut self, inst: Instruction<'m>) {
        self.instrs.push(inst);
    }

    fn mark(&mut self, orig_off: u64) {
        self.marks.push((orig_off, self.instrs.len()));
    }

    fn encode_into(self, func: &mut Function) -> Vec<(u64, u64)> {
        let mut inst_map = Vec::with_capacity(self.marks.len());
        let mut mark_pos = 0_usize;
        for (idx, inst) in self.instrs.iter().enumerate() {
            let rel_off = u64::try_from(func.byte_len()).unwrap_or(u64::MAX);
            while let Some(&(orig_off, target_idx)) = self.marks.get(mark_pos) {
                if target_idx == idx {
                    inst_map.push((orig_off, rel_off));
                    mark_pos = mark_pos.saturating_add(1);
                } else {
                    break;
                }
            }
            func.instruction(inst);
        }
        let end_off = u64::try_from(func.byte_len()).unwrap_or(u64::MAX);
        while let Some(&(orig_off, _)) = self.marks.get(mark_pos) {
            inst_map.push((orig_off, end_off));
            mark_pos = mark_pos.saturating_add(1);
        }
        inst_map
    }
}

struct FuncEmitter<'m> {
    func_results: Vec<ValType>,
    /// Index of the `submilli.__kernel_block` global, already in the rewritten index space.
    kb_global: u32,
    index_map: IndexMap,
    gates: Rc<GateMap>,
    next_local: u32,
    added_locals: Vec<EncValType>,
    saved_locals: Vec<(u32, ValType)>,
    free_saved: Vec<(ValType, Vec<u32>)>,
    free_scratch: Vec<(ValType, Vec<u32>)>,
    rewind_site_local: u32,
    unwind_site_local: u32,
    kb_addr_local: u32,
    frame_ptr_local: u32,
    /// Stack of scopes: `true` = real original label, `false` = synthetic wrapper.
    label_stack: Vec<bool>,
    marker: std::marker::PhantomData<&'m ()>,
}

impl<'m> FuncEmitter<'m> {
    fn new(
        orig_locals: &[ValType],
        func_results: Vec<ValType>,
        kb_global: u32,
        index_map: IndexMap,
        gates: Rc<GateMap>,
    ) -> Result<Self, PostlinkError> {
        let next_local =
            u32::try_from(orig_locals.len()).map_err(|_| PostlinkError::InvalidIndex("locals"))?;
        let mut saved_locals = Vec::new();
        for (i, &ty) in orig_locals.iter().enumerate() {
            if is_savable_scalar(ty) {
                let idx =
                    u32::try_from(i).map_err(|_| PostlinkError::InvalidIndex("orig local"))?;
                saved_locals.push((idx, ty));
            }
        }
        let mut emitter = Self {
            func_results,
            kb_global,
            index_map,
            gates,
            next_local,
            added_locals: Vec::new(),
            saved_locals,
            free_saved: Vec::new(),
            free_scratch: Vec::new(),
            rewind_site_local: 0,
            unwind_site_local: 0,
            kb_addr_local: 0,
            frame_ptr_local: 0,
            label_stack: vec![true], // function body is outermost real label
            marker: std::marker::PhantomData,
        };
        emitter.rewind_site_local = emitter.alloc_temp_local(ValType::I32)?;
        emitter.unwind_site_local = emitter.alloc_temp_local(ValType::I32)?;
        emitter.kb_addr_local = emitter.alloc_temp_local(ValType::I64)?;
        emitter.frame_ptr_local = emitter.alloc_temp_local(ValType::I64)?;
        Ok(emitter)
    }

    fn alloc_temp_local(&mut self, ty: ValType) -> Result<u32, PostlinkError> {
        let idx = self.next_local;
        self.next_local = self
            .next_local
            .checked_add(1)
            .ok_or(PostlinkError::InvalidIndex("temp local"))?;
        self.added_locals.push(enc_valtype(ty)?);
        Ok(idx)
    }

    fn borrow_local(&mut self, ty: ValType, saved: bool) -> Result<BorrowedLocal, PostlinkError> {
        if saved && !is_savable_scalar(ty) {
            return Err(PostlinkError::UnsupportedForkConstruct(
                "non-scalar reference value live on operand stack across fork call".into(),
            ));
        }
        let pool = if saved {
            &mut self.free_saved
        } else {
            &mut self.free_scratch
        };
        for (entry_ty, free_list) in pool.iter_mut() {
            if *entry_ty == ty {
                if let Some(idx) = free_list.pop() {
                    return Ok(BorrowedLocal { idx, ty, saved });
                }
                break;
            }
        }
        let idx = self.alloc_temp_local(ty)?;
        if saved {
            self.saved_locals.push((idx, ty));
        }
        Ok(BorrowedLocal { idx, ty, saved })
    }

    fn borrow_locals(
        &mut self,
        tys: &[ValType],
        saved: bool,
    ) -> Result<Vec<BorrowedLocal>, PostlinkError> {
        let mut out = Vec::with_capacity(tys.len());
        for &ty in tys {
            out.push(self.borrow_local(ty, saved)?);
        }
        Ok(out)
    }

    fn release_local(&mut self, loc: BorrowedLocal) {
        let pool = if loc.saved {
            &mut self.free_saved
        } else {
            &mut self.free_scratch
        };
        for (entry_ty, free_list) in pool.iter_mut() {
            if *entry_ty == loc.ty {
                free_list.push(loc.idx);
                return;
            }
        }
        pool.push((loc.ty, vec![loc.idx]));
    }

    fn release_locals(&mut self, locs: &[BorrowedLocal]) {
        for &loc in locs.iter().rev() {
            self.release_local(loc);
        }
    }

    fn remap_depth(&self, orig_depth: u32) -> Result<u32, PostlinkError> {
        let mut seen_real = 0_u32;
        let len = self.label_stack.len();
        for (rev_pos, &is_real) in self.label_stack.iter().rev().enumerate() {
            if is_real {
                if seen_real == orig_depth {
                    return u32::try_from(rev_pos)
                        .map_err(|_| PostlinkError::InvalidIndex("branch depth"));
                }
                seen_real = seen_real
                    .checked_add(1)
                    .ok_or(PostlinkError::InvalidIndex("seen_real"))?;
            }
        }
        let _ = len;
        Err(PostlinkError::InvalidIndex("unmapped branch depth"))
    }

    fn frame_layout(&self) -> Result<(u64, Vec<SavedEntry>), PostlinkError> {
        let mut offset = 8_u64; // slot 0..8 holds call_site_id (u64)
        let mut entries = Vec::with_capacity(self.saved_locals.len());
        for &(local_idx, ty) in &self.saved_locals {
            let sz = scalar_slot_bytes(ty)?;
            if sz == 16 && (offset & 15) != 0 {
                offset = offset
                    .checked_add(8)
                    .ok_or(PostlinkError::InvalidIndex("frame align"))?;
            }
            entries.push((local_idx, ty, offset));
            offset = offset
                .checked_add(sz)
                .ok_or(PostlinkError::InvalidIndex("frame size"))?;
        }
        let rem = offset & 15;
        if rem != 0 {
            let pad = 16_u64.saturating_sub(rem);
            offset = offset
                .checked_add(pad)
                .ok_or(PostlinkError::InvalidIndex("frame pad"))?;
        }
        Ok((offset, entries))
    }

    fn emit_compute_kb_addr(&self, out: &mut InstBuf<'m>) {
        out.push(Instruction::GlobalGet(self.kb_global));
        out.push(Instruction::LocalTee(self.kb_addr_local));
    }

    fn emit_dummy_value(ty: ValType, out: &mut InstBuf<'m>) -> Result<(), PostlinkError> {
        match ty {
            ValType::I32 => out.push(Instruction::I32Const(0)),
            ValType::I64 => out.push(Instruction::I64Const(0)),
            ValType::F32 => out.push(Instruction::F32Const(0.0.into())),
            ValType::F64 => out.push(Instruction::F64Const(0.0.into())),
            ValType::V128 => out.push(Instruction::V128Const(0)),
            ValType::Ref(rty) => {
                if !rty.is_nullable() {
                    return Err(PostlinkError::UnsupportedForkConstruct(
                        "non-nullable reference return in fork-reachable function".into(),
                    ));
                }
                let enc_hty = PassThroughReencoder
                    .heap_type(rty.heap_type())
                    .map_err(|e| PostlinkError::Reencode(format!("{e:?}")))?;
                out.push(Instruction::RefNull(enc_hty));
            }
        }
        Ok(())
    }

    /// Per-callsite O(1) unwind check: records `site_id` in `unwind_site_local` and branches
    /// to the shared per-function `$unwind_exit` epilogue block (`O(S + L)` instead of `O(S * L)`).
    fn emit_unwind_branch(&self, site_id: u32, out: &mut InstBuf<'m>) -> Result<(), PostlinkError> {
        // if (i32.load(kb + STATE_OFFSET) == STATE_UNWINDING)
        self.emit_compute_kb_addr(out);
        out.push(Instruction::I32Load(memarg_64(
            kernel_block::STATE_OFFSET,
            2,
        )));
        out.push(Instruction::I32Const(
            i32::try_from(kernel_block::STATE_UNWINDING).unwrap_or(1),
        ));
        out.push(Instruction::I32Eq);
        out.push(Instruction::If(EncBlockType::Empty));
        out.push(Instruction::I32Const(
            i32::try_from(site_id).unwrap_or(i32::MAX),
        ));
        out.push(Instruction::LocalSet(self.unwind_site_local));
        // `self.label_stack[1]` is `$unwind_exit`; accounting for this `If` itself (+1),
        // its relative branch depth is `(self.label_stack.len() + 1) - 2 = self.label_stack.len() - 1`.
        let unwind_depth = u32::try_from(self.label_stack.len().saturating_sub(1))
            .map_err(|_| PostlinkError::InvalidIndex("unwind_depth"))?;
        out.push(Instruction::Br(unwind_depth));
        out.push(Instruction::End);
        Ok(())
    }

    /// Emitted once per instrumented function after `end $unwind_exit`.
    fn emit_unwind_epilogue(
        &self,
        frame_bytes: u64,
        entries: &[(u32, ValType, u64)],
        out: &mut InstBuf<'m>,
    ) -> Result<(), PostlinkError> {
        self.emit_compute_kb_addr(out);
        out.push(Instruction::I64Load(memarg_64(
            kernel_block::FRAME_BUF_TOP_OFFSET,
            3,
        )));
        out.push(Instruction::LocalTee(self.frame_ptr_local));

        // new_top = frame_ptr + frame_bytes; trap if new_top > FRAME_BUF_END
        let frame_bytes_i64 =
            i64::try_from(frame_bytes).map_err(|_| PostlinkError::InvalidIndex("frame_bytes"))?;
        out.push(Instruction::I64Const(frame_bytes_i64));
        out.push(Instruction::I64Add);
        out.push(Instruction::LocalGet(self.kb_addr_local));
        out.push(Instruction::I64Load(memarg_64(
            kernel_block::FRAME_BUF_END_OFFSET,
            3,
        )));
        out.push(Instruction::I64GtU);
        out.push(Instruction::If(EncBlockType::Empty));
        out.push(Instruction::Unreachable);
        out.push(Instruction::End);

        // Advance FRAME_BUF_TOP = frame_ptr + frame_bytes
        out.push(Instruction::LocalGet(self.kb_addr_local));
        out.push(Instruction::LocalGet(self.frame_ptr_local));
        out.push(Instruction::I64Const(frame_bytes_i64));
        out.push(Instruction::I64Add);
        out.push(Instruction::I64Store(memarg_64(
            kernel_block::FRAME_BUF_TOP_OFFSET,
            3,
        )));

        // Store i64.extend_i32_u(unwind_site_local) at frame_ptr + 0
        out.push(Instruction::LocalGet(self.frame_ptr_local));
        out.push(Instruction::LocalGet(self.unwind_site_local));
        out.push(Instruction::I64ExtendI32U);
        out.push(Instruction::I64Store(memarg_64(0, 3)));

        // Store all saved scalar locals once
        for &(local_idx, ty, off) in entries {
            out.push(Instruction::LocalGet(self.frame_ptr_local));
            out.push(Instruction::LocalGet(local_idx));
            match ty {
                ValType::I32 => out.push(Instruction::I32Store(memarg_64(off, 2))),
                ValType::I64 => out.push(Instruction::I64Store(memarg_64(off, 3))),
                ValType::F32 => out.push(Instruction::F32Store(memarg_64(off, 2))),
                ValType::F64 => out.push(Instruction::F64Store(memarg_64(off, 3))),
                ValType::V128 => out.push(Instruction::V128Store(memarg_64(off, 4))),
                ValType::Ref(_) => {}
            }
        }

        for &rty in &self.func_results {
            Self::emit_dummy_value(rty, out)?;
        }
        Ok(())
    }

    fn emit_rewind_prologue(
        &self,
        frame_bytes: u64,
        entries: &[(u32, ValType, u64)],
        out: &mut InstBuf<'m>,
    ) -> Result<(), PostlinkError> {
        let frame_bytes_i64 =
            i64::try_from(frame_bytes).map_err(|_| PostlinkError::InvalidIndex("frame_bytes"))?;

        // if (i32.load(kb + STATE_OFFSET) == STATE_REWINDING)
        self.emit_compute_kb_addr(out);
        out.push(Instruction::I32Load(memarg_64(
            kernel_block::STATE_OFFSET,
            2,
        )));
        out.push(Instruction::I32Const(
            i32::try_from(kernel_block::STATE_REWINDING).unwrap_or(2),
        ));
        out.push(Instruction::I32Eq);
        out.push(Instruction::If(EncBlockType::Empty));

        // frame_ptr = i64.load(kb + FRAME_BUF_TOP_OFFSET) - frame_bytes
        out.push(Instruction::LocalGet(self.kb_addr_local));
        out.push(Instruction::I64Load(memarg_64(
            kernel_block::FRAME_BUF_TOP_OFFSET,
            3,
        )));
        out.push(Instruction::I64Const(frame_bytes_i64));
        out.push(Instruction::I64Sub);
        out.push(Instruction::LocalTee(self.frame_ptr_local));

        // Bounds check: frame_ptr < FRAME_BUF_START => unreachable
        out.push(Instruction::LocalGet(self.kb_addr_local));
        out.push(Instruction::I64Load(memarg_64(
            kernel_block::FRAME_BUF_START_OFFSET,
            3,
        )));
        out.push(Instruction::I64LtU);
        out.push(Instruction::If(EncBlockType::Empty));
        out.push(Instruction::Unreachable);
        out.push(Instruction::End);

        // Write updated FRAME_BUF_TOP = frame_ptr
        out.push(Instruction::LocalGet(self.kb_addr_local));
        out.push(Instruction::LocalGet(self.frame_ptr_local));
        out.push(Instruction::I64Store(memarg_64(
            kernel_block::FRAME_BUF_TOP_OFFSET,
            3,
        )));

        // Load rewind_site_local = i32.wrap_i64(i64.load(frame_ptr + 0))
        out.push(Instruction::LocalGet(self.frame_ptr_local));
        out.push(Instruction::I64Load(memarg_64(0, 3)));
        out.push(Instruction::I32WrapI64);
        out.push(Instruction::LocalSet(self.rewind_site_local));

        // Restore all saved scalar locals
        for &(local_idx, ty, off) in entries {
            out.push(Instruction::LocalGet(self.frame_ptr_local));
            match ty {
                ValType::I32 => out.push(Instruction::I32Load(memarg_64(off, 2))),
                ValType::I64 => out.push(Instruction::I64Load(memarg_64(off, 3))),
                ValType::F32 => out.push(Instruction::F32Load(memarg_64(off, 2))),
                ValType::F64 => out.push(Instruction::F64Load(memarg_64(off, 3))),
                ValType::V128 => out.push(Instruction::V128Load(memarg_64(off, 4))),
                ValType::Ref(_) => {}
            }
            out.push(Instruction::LocalSet(local_idx));
        }

        out.push(Instruction::End);
        Ok(())
    }

    fn emit_plain_nodes(
        &mut self,
        nodes: &[AstNode<'m>],
        out: &mut InstBuf<'m>,
    ) -> Result<(), PostlinkError> {
        for node in nodes {
            match node {
                AstNode::Instr { op, orig_off, .. } => {
                    if let Some(off) = *orig_off {
                        out.mark(off);
                    }
                    self.emit_plain_op(op, out)?;
                }
                AstNode::Block {
                    blockty,
                    orig_off,
                    end_off,
                    body,
                    ..
                } => {
                    out.mark(*orig_off);
                    out.push(Instruction::Block(enc_blocktype(*blockty)?));
                    self.label_stack.push(true);
                    self.emit_plain_nodes(body, out)?;
                    let _ = self.label_stack.pop();
                    out.mark(*end_off);
                    out.push(Instruction::End);
                }
                AstNode::Loop {
                    blockty,
                    orig_off,
                    end_off,
                    body,
                    ..
                } => {
                    out.mark(*orig_off);
                    out.push(Instruction::Loop(enc_blocktype(*blockty)?));
                    self.label_stack.push(true);
                    self.emit_plain_nodes(body, out)?;
                    let _ = self.label_stack.pop();
                    out.mark(*end_off);
                    out.push(Instruction::End);
                }
                AstNode::If {
                    blockty,
                    orig_off,
                    else_off,
                    end_off,
                    then_body,
                    else_body,
                    has_else,
                    ..
                } => {
                    out.mark(*orig_off);
                    out.push(Instruction::If(enc_blocktype(*blockty)?));
                    self.label_stack.push(true);
                    self.emit_plain_nodes(then_body, out)?;
                    if *has_else {
                        if let Some(eo) = *else_off {
                            out.mark(eo);
                        }
                        out.push(Instruction::Else);
                        self.emit_plain_nodes(else_body, out)?;
                    }
                    let _ = self.label_stack.pop();
                    out.mark(*end_off);
                    out.push(Instruction::End);
                }
                AstNode::TryTable {
                    blockty,
                    orig_off,
                    end_off,
                    catches,
                    body,
                    ..
                } => {
                    let enc_catches = self.remap_catches(catches)?;
                    out.mark(*orig_off);
                    out.push(Instruction::TryTable(
                        enc_blocktype(*blockty)?,
                        enc_catches.into(),
                    ));
                    self.label_stack.push(true);
                    self.emit_plain_nodes(body, out)?;
                    let _ = self.label_stack.pop();
                    out.mark(*end_off);
                    out.push(Instruction::End);
                }
            }
        }
        Ok(())
    }

    fn remap_catches(&self, catches: &[Catch]) -> Result<Vec<EncCatch>, PostlinkError> {
        let mut out = Vec::with_capacity(catches.len());
        for c in catches {
            let mapped = match *c {
                Catch::One { tag, label } => EncCatch::One {
                    tag,
                    label: self.remap_depth(label)?,
                },
                Catch::OneRef { tag, label } => EncCatch::OneRef {
                    tag,
                    label: self.remap_depth(label)?,
                },
                Catch::All { label } => EncCatch::All {
                    label: self.remap_depth(label)?,
                },
                Catch::AllRef { label } => EncCatch::AllRef {
                    label: self.remap_depth(label)?,
                },
            };
            out.push(mapped);
        }
        Ok(out)
    }

    fn emit_plain_op(&self, op: &Operator<'m>, out: &mut InstBuf<'m>) -> Result<(), PostlinkError> {
        match op {
            Operator::Br { relative_depth } => {
                out.push(Instruction::Br(self.remap_depth(*relative_depth)?));
            }
            Operator::BrIf { relative_depth } => {
                out.push(Instruction::BrIf(self.remap_depth(*relative_depth)?));
            }
            Operator::BrTable { targets } => {
                let mut mapped = Vec::with_capacity(targets.len() as usize);
                for t in targets.targets() {
                    mapped.push(self.remap_depth(t?)?);
                }
                let default_t = self.remap_depth(targets.default())?;
                out.push(Instruction::BrTable(mapped.into(), default_t));
            }
            other => {
                let inst = RemapReencoder {
                    index_map: self.index_map,
                    gates: &self.gates,
                }
                .instruction(other.clone())
                .map_err(reencode_error)?;
                out.push(inst);
            }
        }
        Ok(())
    }

    fn emit_range_check(&self, lo: u32, hi: u32, out: &mut InstBuf<'m>) {
        let lo_i32 = i32::try_from(lo).unwrap_or(i32::MAX);
        let hi_i32 = i32::try_from(hi).unwrap_or(i32::MAX);
        if lo == hi {
            out.push(Instruction::LocalGet(self.rewind_site_local));
            out.push(Instruction::I32Const(lo_i32));
            out.push(Instruction::I32Eq);
        } else {
            out.push(Instruction::LocalGet(self.rewind_site_local));
            out.push(Instruction::I32Const(lo_i32));
            out.push(Instruction::I32GeU);
            out.push(Instruction::LocalGet(self.rewind_site_local));
            out.push(Instruction::I32Const(hi_i32));
            out.push(Instruction::I32LeU);
            out.push(Instruction::I32And);
        }
    }

    /// Two-pass emission: first pass allocates all stack-spill locals so `saved_locals`
    /// is finalized before computing `frame_layout()`; second pass emits final bytes.
    fn build_function(
        &mut self,
        nodes: &[AstNode<'m>],
        end_polymorphic: bool,
        func_end_off: u64,
    ) -> Result<EncodedFunc, PostlinkError> {
        let mut plan = self.plan_scope(nodes, &[], end_polymorphic)?;
        let (frame_bytes, entries) = self.frame_layout()?;

        let mut instrs = InstBuf::new();
        instrs.push(Instruction::Block(EncBlockType::Empty));
        self.label_stack.push(false); // index 1 = $unwind_exit
        self.emit_rewind_prologue(frame_bytes, &entries, &mut instrs)?;
        self.emit_planned_scope(&mut plan, &mut instrs)?;
        let _ = self.label_stack.pop();
        instrs.mark(func_end_off);
        instrs.push(Instruction::Return);
        instrs.push(Instruction::End); // end $unwind_exit
        self.emit_unwind_epilogue(frame_bytes, &entries, &mut instrs)?;
        instrs.push(Instruction::End); // end function

        let mut local_decls: Vec<(u32, EncValType)> = Vec::new();
        for &ty in &self.added_locals {
            if let Some((count, prev_ty)) = local_decls.last_mut() {
                if *prev_ty == ty {
                    *count = count
                        .checked_add(1)
                        .ok_or(PostlinkError::InvalidIndex("local decl count"))?;
                    continue;
                }
            }
            local_decls.push((1, ty));
        }
        let mut func = Function::new(local_decls);
        let inst_map = instrs.encode_into(&mut func);
        Ok((func, inst_map))
    }

    fn plan_scope(
        &mut self,
        nodes: &[AstNode<'m>],
        scope_params: &[ValType],
        scope_end_polymorphic: bool,
    ) -> Result<PlannedScope<'m>, PostlinkError> {
        let param_locals = self.borrow_locals(scope_params, false)?;
        let param_indices = local_indices(&param_locals);
        let mut segments = Vec::new();
        let mut cur_prefix = Vec::new();
        let mut cur_in_locals = param_locals;

        for node in nodes {
            if node.fork_range().is_some() {
                let prefix_in_indices = local_indices(&cur_in_locals);
                self.release_locals(&cur_in_locals);

                let before_tys = node.in_stack();
                let after_tys = node.out_stack();
                let (before_indices, fork_step, after_locals) =
                    self.plan_fork_node(node, before_tys, after_tys)?;
                let prefix_ends_poly = prefix_is_polymorphic(&cur_prefix);
                segments.push(PlannedStep::Prefix {
                    nodes: std::mem::take(&mut cur_prefix),
                    in_locals: prefix_in_indices,
                    out_locals: before_indices,
                    ends_polymorphic: prefix_ends_poly,
                });
                segments.push(fork_step);
                cur_in_locals = after_locals;
            } else {
                cur_prefix.push(node.clone());
            }
        }

        let suffix_in_indices = local_indices(&cur_in_locals);
        self.release_locals(&cur_in_locals);

        let _ = scope_end_polymorphic;
        Ok(PlannedScope {
            param_locals: param_indices,
            steps: segments,
            suffix: cur_prefix,
            suffix_in_locals: suffix_in_indices,
        })
    }

    #[allow(clippy::too_many_lines)]
    fn plan_fork_node(
        &mut self,
        node: &AstNode<'m>,
        before_tys: &[ValType],
        after_tys: &[ValType],
    ) -> Result<(Vec<u32>, PlannedStep<'m>, Vec<BorrowedLocal>), PostlinkError> {
        match node {
            AstNode::Instr {
                op,
                orig_off,
                fork_site: Some(site_id),
                call_params,
                call_results,
                is_indirect,
                ..
            } => {
                let extra_idx = usize::from(*is_indirect);
                let consumed = call_params
                    .len()
                    .checked_add(extra_idx)
                    .ok_or(PostlinkError::InvalidIndex("call consumed"))?;
                let below_len = before_tys
                    .len()
                    .checked_sub(consumed)
                    .ok_or(PostlinkError::InvalidIndex("call below_len"))?;
                let below_tys = before_tys
                    .get(..below_len)
                    .ok_or(PostlinkError::InvalidIndex("below slice"))?;
                let param_end = below_len
                    .checked_add(call_params.len())
                    .ok_or(PostlinkError::InvalidIndex("param end"))?;
                let param_tys = before_tys
                    .get(below_len..param_end)
                    .ok_or(PostlinkError::InvalidIndex("arg slice"))?;
                let table_idx_tys = before_tys
                    .get(param_end..)
                    .ok_or(PostlinkError::InvalidIndex("table idx slice"))?;

                // Values below the call survive across unwind/rewind; the call_indirect
                // table index must also survive so rewind dispatches to the same callee.
                // Direct/indirect call parameters are overwritten by the rewinding callee's
                // prologue (or ignored by the fork trampoline), so they use scratch locals.
                // A callee that is re-entered during rewind restores its scalar parameters
                // from its own frame. It cannot restore a reference, and the caller no longer
                // has one to pass, so such a call cannot be a fork site.
                if param_tys.iter().any(|&ty| !is_savable_scalar(ty)) {
                    return Err(PostlinkError::UnsupportedForkConstruct(
                        "reference-typed argument to a call that can reach fork".into(),
                    ));
                }
                let below_locals = self.borrow_locals(below_tys, true)?;
                let param_locals = self.borrow_locals(param_tys, false)?;
                let table_idx_locals = self.borrow_locals(table_idx_tys, true)?;

                let mut before_indices = local_indices(&below_locals);
                let mut arg_indices = local_indices(&param_locals);
                arg_indices.extend(local_indices(&table_idx_locals));
                before_indices.extend_from_slice(&arg_indices);

                self.release_locals(&table_idx_locals);
                self.release_locals(&param_locals);

                let ret_locals = self.borrow_locals(call_results, false)?;
                let ret_indices = local_indices(&ret_locals);
                let mut after_locals = below_locals;
                after_locals.extend(ret_locals);
                debug_assert_eq!(after_locals.len(), after_tys.len());
                Ok((
                    before_indices,
                    PlannedStep::ForkCall {
                        op: op.clone(),
                        orig_off: *orig_off,
                        site_id: *site_id,
                        arg_locals: arg_indices,
                        ret_locals: ret_indices,
                    },
                    after_locals,
                ))
            }
            AstNode::Block {
                blockty,
                orig_off,
                end_off,
                body,
                fork_range: Some((lo, hi)),
                params,
                results,
                body_end_polymorphic,
                ..
            } => {
                let below_len = before_tys
                    .len()
                    .checked_sub(params.len())
                    .ok_or(PostlinkError::InvalidIndex("block below"))?;
                let below_tys = before_tys
                    .get(..below_len)
                    .ok_or(PostlinkError::InvalidIndex("block below slice"))?;
                let block_in_tys = before_tys
                    .get(below_len..)
                    .ok_or(PostlinkError::InvalidIndex("block in slice"))?;
                let below_locals = self.borrow_locals(below_tys, true)?;
                let block_in_locals = self.borrow_locals(block_in_tys, false)?;
                let block_in_indices = local_indices(&block_in_locals);
                let mut before_indices = local_indices(&below_locals);
                before_indices.extend_from_slice(&block_in_indices);
                self.release_locals(&block_in_locals);

                let inner = self.plan_scope(body, params, *body_end_polymorphic)?;
                let res_locals = self.borrow_locals(results, false)?;
                let res_indices = local_indices(&res_locals);
                let mut after_locals = below_locals;
                after_locals.extend(res_locals);
                Ok((
                    before_indices,
                    PlannedStep::ForkBlock {
                        kind: CompositeKind::Block,
                        blockty: *blockty,
                        orig_off: *orig_off,
                        end_off: *end_off,
                        catches: Vec::new(),
                        lo: *lo,
                        hi: *hi,
                        params: params.clone(),
                        block_in_locals: block_in_indices,
                        res_locals: res_indices,
                        inner,
                    },
                    after_locals,
                ))
            }
            AstNode::Loop {
                blockty,
                orig_off,
                end_off,
                body,
                fork_range: Some((lo, hi)),
                params,
                results,
                body_end_polymorphic,
                ..
            } => {
                let below_len = before_tys
                    .len()
                    .checked_sub(params.len())
                    .ok_or(PostlinkError::InvalidIndex("loop below"))?;
                let below_tys = before_tys
                    .get(..below_len)
                    .ok_or(PostlinkError::InvalidIndex("loop below slice"))?;
                let block_in_tys = before_tys
                    .get(below_len..)
                    .ok_or(PostlinkError::InvalidIndex("loop in slice"))?;
                let below_locals = self.borrow_locals(below_tys, true)?;
                let block_in_locals = self.borrow_locals(block_in_tys, false)?;
                let block_in_indices = local_indices(&block_in_locals);
                let mut before_indices = local_indices(&below_locals);
                before_indices.extend_from_slice(&block_in_indices);
                self.release_locals(&block_in_locals);

                let inner = self.plan_scope(body, params, *body_end_polymorphic)?;
                let res_locals = self.borrow_locals(results, false)?;
                let res_indices = local_indices(&res_locals);
                let mut after_locals = below_locals;
                after_locals.extend(res_locals);
                Ok((
                    before_indices,
                    PlannedStep::ForkBlock {
                        kind: CompositeKind::Loop,
                        blockty: *blockty,
                        orig_off: *orig_off,
                        end_off: *end_off,
                        catches: Vec::new(),
                        lo: *lo,
                        hi: *hi,
                        params: params.clone(),
                        block_in_locals: block_in_indices,
                        res_locals: res_indices,
                        inner,
                    },
                    after_locals,
                ))
            }
            AstNode::TryTable {
                blockty,
                orig_off,
                end_off,
                catches,
                body,
                fork_range: Some((lo, hi)),
                params,
                results,
                body_end_polymorphic,
                ..
            } => {
                let below_len = before_tys
                    .len()
                    .checked_sub(params.len())
                    .ok_or(PostlinkError::InvalidIndex("try_table below"))?;
                let below_tys = before_tys
                    .get(..below_len)
                    .ok_or(PostlinkError::InvalidIndex("try_table below slice"))?;
                let block_in_tys = before_tys
                    .get(below_len..)
                    .ok_or(PostlinkError::InvalidIndex("try_table in slice"))?;
                let below_locals = self.borrow_locals(below_tys, true)?;
                let block_in_locals = self.borrow_locals(block_in_tys, false)?;
                let block_in_indices = local_indices(&block_in_locals);
                let mut before_indices = local_indices(&below_locals);
                before_indices.extend_from_slice(&block_in_indices);
                self.release_locals(&block_in_locals);

                let inner = self.plan_scope(body, params, *body_end_polymorphic)?;
                let res_locals = self.borrow_locals(results, false)?;
                let res_indices = local_indices(&res_locals);
                let mut after_locals = below_locals;
                after_locals.extend(res_locals);
                Ok((
                    before_indices,
                    PlannedStep::ForkBlock {
                        kind: CompositeKind::TryTable,
                        blockty: *blockty,
                        orig_off: *orig_off,
                        end_off: *end_off,
                        catches: catches.clone(),
                        lo: *lo,
                        hi: *hi,
                        params: params.clone(),
                        block_in_locals: block_in_indices,
                        res_locals: res_indices,
                        inner,
                    },
                    after_locals,
                ))
            }
            AstNode::If {
                blockty,
                orig_off,
                else_off,
                end_off,
                then_body,
                else_body,
                has_else,
                then_range,
                else_range,
                fork_range: Some((lo, hi)),
                params,
                results,
                then_end_polymorphic,
                else_end_polymorphic,
                ..
            } => {
                let consumed = params
                    .len()
                    .checked_add(1)
                    .ok_or(PostlinkError::InvalidIndex("if consumed"))?;
                let below_len = before_tys
                    .len()
                    .checked_sub(consumed)
                    .ok_or(PostlinkError::InvalidIndex("if below"))?;
                let cond_idx = before_tys
                    .len()
                    .checked_sub(1)
                    .ok_or(PostlinkError::InvalidIndex("if cond"))?;
                let below_tys = before_tys
                    .get(..below_len)
                    .ok_or(PostlinkError::InvalidIndex("if below slice"))?;
                let block_in_tys = before_tys
                    .get(below_len..cond_idx)
                    .ok_or(PostlinkError::InvalidIndex("if params slice"))?;
                let cond_ty = *before_tys
                    .get(cond_idx)
                    .ok_or(PostlinkError::InvalidIndex("if cond ty"))?;

                let below_locals = self.borrow_locals(below_tys, true)?;
                let block_in_locals = self.borrow_locals(block_in_tys, false)?;
                let cond_local = self.borrow_local(cond_ty, false)?;
                let block_in_indices = local_indices(&block_in_locals);
                let cond_index = cond_local.idx;
                let mut before_indices = local_indices(&below_locals);
                before_indices.extend_from_slice(&block_in_indices);
                before_indices.push(cond_index);
                self.release_local(cond_local);
                self.release_locals(&block_in_locals);

                let then_plan = if then_range.is_some() {
                    IfBranchPlan::Fork(self.plan_scope(then_body, params, *then_end_polymorphic)?)
                } else {
                    IfBranchPlan::Plain(then_body.clone())
                };
                let else_plan = if else_range.is_some() {
                    IfBranchPlan::Fork(self.plan_scope(else_body, params, *else_end_polymorphic)?)
                } else {
                    IfBranchPlan::Plain(else_body.clone())
                };

                let res_locals = self.borrow_locals(results, false)?;
                let res_indices = local_indices(&res_locals);
                let mut after_locals = below_locals;
                after_locals.extend(res_locals);
                Ok((
                    before_indices,
                    PlannedStep::ForkIf {
                        blockty: *blockty,
                        orig_off: *orig_off,
                        else_off: *else_off,
                        end_off: *end_off,
                        has_else: *has_else,
                        lo: *lo,
                        hi: *hi,
                        then_range: *then_range,
                        params: params.clone(),
                        block_in_locals: block_in_indices,
                        cond_local: cond_index,
                        res_locals: res_indices,
                        then_plan,
                        else_plan,
                    },
                    after_locals,
                ))
            }
            _ => Err(PostlinkError::UnsupportedForkConstruct(
                "unexpected non-fork node in plan_fork_node".into(),
            )),
        }
    }

    #[allow(clippy::too_many_lines)]
    fn emit_planned_scope(
        &mut self,
        plan: &mut PlannedScope<'m>,
        out: &mut InstBuf<'m>,
    ) -> Result<(), PostlinkError> {
        // Drain the scope's incoming parameters into their locals. During rewind they are
        // placeholder values and the locals are scratch, so storing them is harmless.
        for &loc in plan.param_locals.iter().rev() {
            out.push(Instruction::LocalSet(loc));
        }

        for step in &mut plan.steps {
            match step {
                PlannedStep::Prefix {
                    nodes,
                    in_locals,
                    out_locals,
                    ends_polymorphic,
                } => {
                    if nodes.is_empty() && in_locals == out_locals {
                        continue;
                    }
                    out.push(Instruction::LocalGet(self.rewind_site_local));
                    out.push(Instruction::I32Eqz);
                    out.push(Instruction::If(EncBlockType::Empty));
                    self.label_stack.push(false);
                    for &loc in in_locals.iter() {
                        out.push(Instruction::LocalGet(loc));
                    }
                    self.emit_plain_nodes(nodes, out)?;
                    if !*ends_polymorphic {
                        for &loc in out_locals.iter().rev() {
                            out.push(Instruction::LocalSet(loc));
                        }
                    }
                    let _ = self.label_stack.pop();
                    out.push(Instruction::End);
                }
                PlannedStep::ForkCall {
                    op,
                    orig_off,
                    site_id,
                    arg_locals,
                    ret_locals,
                } => {
                    // if ($rewind_site == 0 || $rewind_site == site_id)
                    out.push(Instruction::LocalGet(self.rewind_site_local));
                    out.push(Instruction::I32Eqz);
                    self.emit_range_check(*site_id, *site_id, out);
                    out.push(Instruction::I32Or);
                    out.push(Instruction::If(EncBlockType::Empty));
                    self.label_stack.push(false);

                    // Clear $rewind_site = 0 before entering callee so post-call runs normally.
                    out.push(Instruction::I32Const(0));
                    out.push(Instruction::LocalSet(self.rewind_site_local));

                    for &loc in arg_locals.iter() {
                        out.push(Instruction::LocalGet(loc));
                    }
                    if let Some(off) = *orig_off {
                        out.mark(off);
                    }
                    self.emit_plain_op(op, out)?;
                    for &loc in ret_locals.iter().rev() {
                        out.push(Instruction::LocalSet(loc));
                    }

                    self.emit_unwind_branch(*site_id, out)?;

                    let _ = self.label_stack.pop();
                    out.push(Instruction::End);
                }
                PlannedStep::ForkBlock {
                    kind,
                    blockty,
                    orig_off,
                    end_off,
                    catches,
                    lo,
                    hi,
                    params,
                    block_in_locals,
                    res_locals,
                    inner,
                } => {
                    out.push(Instruction::LocalGet(self.rewind_site_local));
                    out.push(Instruction::I32Eqz);
                    self.emit_range_check(*lo, *hi, out);
                    out.push(Instruction::I32Or);
                    out.push(Instruction::If(EncBlockType::Empty));
                    self.label_stack.push(false);

                    self.emit_push_block_params(params, block_in_locals, out)?;

                    out.mark(*orig_off);
                    match kind {
                        CompositeKind::Block => {
                            out.push(Instruction::Block(enc_blocktype(*blockty)?));
                        }
                        CompositeKind::Loop => {
                            out.push(Instruction::Loop(enc_blocktype(*blockty)?));
                        }
                        CompositeKind::TryTable => {
                            let enc_catches = self.remap_catches(catches)?;
                            out.push(Instruction::TryTable(
                                enc_blocktype(*blockty)?,
                                enc_catches.into(),
                            ));
                        }
                    }
                    self.label_stack.push(true);
                    self.emit_planned_scope(inner, out)?;
                    let _ = self.label_stack.pop();
                    out.mark(*end_off);
                    out.push(Instruction::End);

                    for &loc in res_locals.iter().rev() {
                        out.push(Instruction::LocalSet(loc));
                    }

                    let _ = self.label_stack.pop();
                    out.push(Instruction::End);
                }
                PlannedStep::ForkIf {
                    blockty,
                    orig_off,
                    else_off,
                    end_off,
                    has_else,
                    lo,
                    hi,
                    then_range,
                    params,
                    block_in_locals,
                    cond_local,
                    res_locals,
                    then_plan,
                    else_plan,
                } => {
                    out.push(Instruction::LocalGet(self.rewind_site_local));
                    out.push(Instruction::I32Eqz);
                    self.emit_range_check(*lo, *hi, out);
                    out.push(Instruction::I32Or);
                    out.push(Instruction::If(EncBlockType::Empty));
                    self.label_stack.push(false);

                    self.emit_push_block_params(params, block_in_locals, out)?;

                    // Select `if` condition: normal -> cond_local; rewinding -> whether target is in `then`.
                    out.push(Instruction::LocalGet(self.rewind_site_local));
                    out.push(Instruction::I32Eqz);
                    out.push(Instruction::If(EncBlockType::Result(EncValType::I32)));
                    out.push(Instruction::LocalGet(*cond_local));
                    out.push(Instruction::Else);
                    if let Some((t_lo, t_hi)) = *then_range {
                        self.emit_range_check(t_lo, t_hi, out);
                    } else {
                        out.push(Instruction::I32Const(0));
                    }
                    out.push(Instruction::End);

                    out.mark(*orig_off);
                    out.push(Instruction::If(enc_blocktype(*blockty)?));
                    self.label_stack.push(true);
                    match then_plan {
                        IfBranchPlan::Fork(inner) => {
                            self.emit_planned_scope(inner, out)?;
                        }
                        IfBranchPlan::Plain(plain_nodes) => {
                            self.emit_plain_nodes(plain_nodes, out)?;
                        }
                    }
                    if *has_else {
                        if let Some(eo) = *else_off {
                            out.mark(eo);
                        }
                        out.push(Instruction::Else);
                        match else_plan {
                            IfBranchPlan::Fork(inner) => {
                                self.emit_planned_scope(inner, out)?;
                            }
                            IfBranchPlan::Plain(plain_nodes) => {
                                self.emit_plain_nodes(plain_nodes, out)?;
                            }
                        }
                    }
                    let _ = self.label_stack.pop();
                    out.mark(*end_off);
                    out.push(Instruction::End);

                    for &loc in res_locals.iter().rev() {
                        out.push(Instruction::LocalSet(loc));
                    }

                    let _ = self.label_stack.pop();
                    out.push(Instruction::End);
                }
            }
        }

        // Suffix runs unconditionally with $rewind_site == 0!
        for &loc in &plan.suffix_in_locals {
            out.push(Instruction::LocalGet(loc));
        }
        self.emit_plain_nodes(&plan.suffix, out)?;
        Ok(())
    }

    fn emit_push_block_params(
        &self,
        params: &[ValType],
        block_in_locals: &[u32],
        out: &mut InstBuf<'m>,
    ) -> Result<(), PostlinkError> {
        if params.is_empty() {
            return Ok(());
        }
        for (&ty, &loc) in params.iter().zip(block_in_locals.iter()) {
            out.push(Instruction::LocalGet(self.rewind_site_local));
            out.push(Instruction::I32Eqz);
            out.push(Instruction::If(EncBlockType::Result(enc_valtype(ty)?)));
            out.push(Instruction::LocalGet(loc));
            out.push(Instruction::Else);
            Self::emit_dummy_value(ty, out)?;
            out.push(Instruction::End);
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
enum CompositeKind {
    Block,
    Loop,
    TryTable,
}

enum IfBranchPlan<'m> {
    Fork(PlannedScope<'m>),
    Plain(Vec<AstNode<'m>>),
}

struct PlannedScope<'m> {
    param_locals: Vec<u32>,
    steps: Vec<PlannedStep<'m>>,
    suffix: Vec<AstNode<'m>>,
    suffix_in_locals: Vec<u32>,
}

enum PlannedStep<'m> {
    Prefix {
        nodes: Vec<AstNode<'m>>,
        in_locals: Vec<u32>,
        out_locals: Vec<u32>,
        ends_polymorphic: bool,
    },
    ForkCall {
        op: Operator<'m>,
        orig_off: Option<u64>,
        site_id: u32,
        arg_locals: Vec<u32>,
        ret_locals: Vec<u32>,
    },
    ForkBlock {
        kind: CompositeKind,
        blockty: BlockType,
        orig_off: u64,
        end_off: u64,
        catches: Vec<Catch>,
        lo: u32,
        hi: u32,
        params: Vec<ValType>,
        block_in_locals: Vec<u32>,
        res_locals: Vec<u32>,
        inner: PlannedScope<'m>,
    },
    ForkIf {
        blockty: BlockType,
        orig_off: u64,
        else_off: Option<u64>,
        end_off: u64,
        has_else: bool,
        lo: u32,
        hi: u32,
        then_range: Option<(u32, u32)>,
        params: Vec<ValType>,
        block_in_locals: Vec<u32>,
        cond_local: u32,
        res_locals: Vec<u32>,
        then_plan: IfBranchPlan<'m>,
        else_plan: IfBranchPlan<'m>,
    },
}

fn prefix_is_polymorphic(nodes: &[AstNode<'_>]) -> bool {
    let Some(last) = nodes.last() else {
        return false;
    };
    matches!(
        last,
        AstNode::Instr {
            op: Operator::Unreachable
                | Operator::Return
                | Operator::Br { .. }
                | Operator::BrTable { .. }
                | Operator::ReturnCall { .. }
                | Operator::ReturnCallIndirect { .. }
                | Operator::Throw { .. }
                | Operator::ThrowRef,
            ..
        }
    )
}

struct ForkRewriter<'m> {
    info: &'m ModuleInfo,
    fork_funcs: &'m BTreeSet<u32>,
    fork_indirect_sigs: &'m BTreeSet<FuncType>,
    /// Map from imported fork syscall function index -> synthesized trampoline function index.
    trampolines: BTreeMap<u32, u32>,
    trampoline_list: Vec<(u32, u32)>, // (import_func_idx, type_idx)
    /// Index of `submilli.__kernel_block` in the rewritten index space. Only read when
    /// `instrument` is set.
    kb_global: u32,
    /// Whether fork instrumentation is being applied (and the target header flag set).
    instrument: bool,
    /// Target-header flags to set besides `FORK_INSTRUMENTED`.
    header_flags: u32,
    gates: Vec<Gate>,
    gate_map: Rc<GateMap>,
    plan: IndexPlan,
    index_map: IndexMap,
    code_map: CodeOffsetMap,
    raw_dwarf_sections: BTreeMap<String, Vec<u8>>,
}

impl<'m> Reencode for ForkRewriter<'m> {
    type Error = PostlinkError;

    fn function_index(&mut self, func: u32) -> Result<u32, reencode::Error<Self::Error>> {
        self.index_map
            .func(func)
            .map_err(reencode::Error::UserError)
    }

    fn global_index(&mut self, global: u32) -> Result<u32, reencode::Error<Self::Error>> {
        self.index_map
            .global(global)
            .map_err(reencode::Error::UserError)
    }

    // Functions that are not instrumented are re-encoded instruction by instruction through
    // here; instrumented ones go through `FuncEmitter::emit_plain_op`. Both gate.
    fn instruction<'a>(
        &mut self,
        arg: Operator<'a>,
    ) -> Result<Instruction<'a>, reencode::Error<Self::Error>> {
        match gate_call(&self.gate_map, &arg) {
            Some(call) => Ok(call),
            None => reencode::utils::instruction(self, arg),
        }
    }

    fn parse_type_section(
        &mut self,
        types: &mut TypeSection,
        section: TypeSectionReader<'_>,
    ) -> Result<(), reencode::Error<Self::Error>> {
        reencode::utils::parse_type_section(self, types, section)?;
        for fty in &self.plan.types {
            let mut params = Vec::with_capacity(fty.params().len());
            for &ty in fty.params() {
                params.push(enc_valtype(ty).map_err(reencode::Error::UserError)?);
            }
            let mut results = Vec::with_capacity(fty.results().len());
            for &ty in fty.results() {
                results.push(enc_valtype(ty).map_err(reencode::Error::UserError)?);
            }
            types.ty().function(params, results);
        }
        Ok(())
    }

    fn parse_import_section(
        &mut self,
        imports: &mut ImportSection,
        section: ImportSectionReader<'_>,
    ) -> Result<(), reencode::Error<Self::Error>> {
        reencode::utils::parse_import_section(self, imports, section)?;
        // Appended at the end of the section: each lands after every existing import of its
        // kind, which is what `IndexMap` assumes.
        for imp in &self.plan.func_imports {
            imports.import(&imp.module, &imp.name, EntityType::Function(imp.type_idx));
        }
        for imp in &self.plan.global_imports {
            imports.import(
                &imp.module,
                &imp.name,
                EntityType::Global(EncGlobalType {
                    val_type: enc_valtype(imp.ty).map_err(reencode::Error::UserError)?,
                    mutable: imp.mutable,
                    shared: false,
                }),
            );
        }
        Ok(())
    }

    fn parse_custom_name_subsection(
        &mut self,
        names: &mut NameSection,
        section: Name<'_>,
    ) -> Result<(), reencode::Error<Self::Error>> {
        match section {
            // Function and global names are kept, translated to the rewritten indices, and
            // extended with names for what the rewrite added. Entries stay in index order.
            Name::Function(map) => {
                let mut out = NameMap::new();
                let mut added_written = false;
                for naming in map {
                    let naming = naming?;
                    if !added_written && naming.index >= self.index_map.orig_func_imports {
                        self.name_added_func_imports(&mut out)?;
                        added_written = true;
                    }
                    out.append(self.function_index(naming.index)?, naming.name);
                }
                if !added_written {
                    self.name_added_func_imports(&mut out)?;
                }
                let first_trampoline = self
                    .info
                    .num_imported_funcs()
                    .checked_add(u32::try_from(self.info.defined_func_types.len()).map_err(
                        |_| reencode::Error::UserError(PostlinkError::InvalidIndex("def count")),
                    )?)
                    .ok_or(reencode::Error::UserError(PostlinkError::InvalidIndex(
                        "trampoline base",
                    )))?;
                for (k, &(import_idx, _)) in self.trampoline_list.clone().iter().enumerate() {
                    let orig_idx = u32::try_from(k)
                        .ok()
                        .and_then(|k| first_trampoline.checked_add(k))
                        .ok_or(reencode::Error::UserError(PostlinkError::InvalidIndex(
                            "trampoline name",
                        )))?;
                    let import_name = usize::try_from(import_idx)
                        .ok()
                        .and_then(|i| self.info.imported_funcs.get(i))
                        .map_or("fork", |imp| imp.name.as_str());
                    let name = format!("__postlink_fork_trampoline.{import_name}");
                    out.append(self.function_index(orig_idx)?, &name);
                }
                for gate in self.gates.clone() {
                    out.append(self.function_index(gate.func)?, &gate.name);
                }
                names.functions(&out);
                Ok(())
            }
            Name::Global(map) => {
                let mut out = NameMap::new();
                let mut added_written = false;
                for naming in map {
                    let naming = naming?;
                    if !added_written && naming.index >= self.index_map.orig_global_imports {
                        self.name_added_global_imports(&mut out)?;
                        added_written = true;
                    }
                    out.append(self.global_index(naming.index)?, naming.name);
                }
                if !added_written {
                    self.name_added_global_imports(&mut out)?;
                }
                names.globals(&out);
                Ok(())
            }
            other => reencode::utils::parse_custom_name_subsection(self, names, other),
        }
    }

    fn parse_function_section(
        &mut self,
        functions: &mut FunctionSection,
        section: FunctionSectionReader<'_>,
    ) -> Result<(), reencode::Error<Self::Error>> {
        reencode::utils::parse_function_section(self, functions, section)?;
        for (_, type_idx) in self.trampoline_list.clone() {
            functions.function(self.type_index(type_idx)?);
        }
        for gate in &self.gates {
            functions.function(gate.gate_type);
        }
        Ok(())
    }

    fn parse_code_section(
        &mut self,
        code: &mut CodeSection,
        section: CodeSectionReader<'_>,
    ) -> Result<(), reencode::Error<Self::Error>> {
        let imp_count = self.info.num_imported_funcs();
        let orig_code_start = section.range().start;
        let orig_count = u64::from(section.count());
        let tramp_count = u64::try_from(self.trampoline_list.len())
            .map_err(|_| reencode::Error::UserError(PostlinkError::InvalidIndex("tramp count")))?;
        let gate_count = u64::try_from(self.gates.len())
            .map_err(|_| reencode::Error::UserError(PostlinkError::InvalidIndex("gate count")))?;
        let total_funcs = orig_count
            .checked_add(tramp_count)
            .and_then(|n| n.checked_add(gate_count))
            .ok_or(reencode::Error::UserError(PostlinkError::InvalidIndex(
                "total code funcs",
            )))?;
        let mut new_cursor = uleb128_len(total_funcs);
        let mut func_maps = Vec::with_capacity(self.info.defined_func_types.len());

        for (idx, body) in section.into_iter().enumerate() {
            let body = body?;
            let def_idx = u32::try_from(idx)
                .map_err(|_| reencode::Error::UserError(PostlinkError::InvalidIndex("code idx")))?;
            let func_idx = imp_count
                .checked_add(def_idx)
                .ok_or(reencode::Error::UserError(PostlinkError::InvalidIndex(
                    "func_idx",
                )))?;

            let orig_range = body.range();
            let orig_start = orig_range.start.saturating_sub(orig_code_start);
            let orig_end = orig_range.end.saturating_sub(orig_code_start);

            let (func, rel_insts) = if !self.fork_funcs.contains(&func_idx) {
                self.reencode_untouched_function(body, orig_code_start)?
            } else {
                self.rewrite_defined_function(func_idx, body, orig_code_start)
                    .map_err(reencode::Error::UserError)?
            };

            let body_len = u64::try_from(func.byte_len())
                .map_err(|_| reencode::Error::UserError(PostlinkError::InvalidIndex("body_len")))?;
            let new_start =
                new_cursor
                    .checked_add(uleb128_len(body_len))
                    .ok_or(reencode::Error::UserError(PostlinkError::InvalidIndex(
                        "new_start",
                    )))?;
            let new_end = new_start
                .checked_add(body_len)
                .ok_or(reencode::Error::UserError(PostlinkError::InvalidIndex(
                    "new_end",
                )))?;
            new_cursor = new_end;

            let insts = rel_insts
                .into_iter()
                .map(|(orig_off, rel_off)| (orig_off, new_start.saturating_add(rel_off)))
                .collect();
            func_maps.push(FuncCodeMap {
                orig_start,
                orig_end,
                new_start,
                new_end,
                insts,
            });
            code.function(&func);
        }

        for &(import_func_idx, type_idx) in &self.trampoline_list {
            let tramp = self
                .build_fork_trampoline(import_func_idx, type_idx)
                .map_err(reencode::Error::UserError)?;
            code.function(&tramp);
        }
        for gate in &self.gates {
            code.function(&Self::build_gate(gate));
        }
        self.code_map = CodeOffsetMap::new(func_maps);
        Ok(())
    }

    fn parse_custom_section(
        &mut self,
        module: &mut Module,
        section: CustomSectionReader<'_>,
    ) -> Result<(), reencode::Error<Self::Error>> {
        // The `name` section falls through to the default handling, which re-emits it through
        // `parse_custom_name_subsection` above. `.debug_*` sections are buffered here and
        // rewritten after the `Code` section finishes so all DWARF code offsets match the
        // rewritten bodies.
        if section.name() == FORK_EXPORTS_SECTION_NAME {
            return Ok(());
        }
        if is_dwarf_section(section.name()) {
            self.raw_dwarf_sections
                .insert(section.name().to_string(), section.data().to_vec());
            return Ok(());
        }
        if section.name() == TARGET_SECTION_NAME {
            let mut hdr = self.info.target_header.unwrap_or(TargetHeader {
                major: TARGET_ABI_MAJOR,
                minor: TARGET_ABI_MINOR,
                profile: TARGET_PROFILE_WASM64_MUSL,
                flags: 0,
            });
            if self.instrument {
                hdr.flags |= TargetHeader::FLAG_FORK_INSTRUMENTED;
            }
            hdr.flags |= self.header_flags;
            let encoded = hdr.encode();
            module.section(&CustomSection {
                name: TARGET_SECTION_NAME.into(),
                data: encoded.as_slice().into(),
            });
            return Ok(());
        }
        reencode::utils::parse_custom_section(self, module, section)
    }

    fn parse_export_section(
        &mut self,
        exports: &mut wasm_encoder::ExportSection,
        section: ExportSectionReader<'_>,
    ) -> Result<(), reencode::Error<Self::Error>> {
        let mut has_table_export = false;
        for export in section {
            let export = export?;
            if export.name == "__indirect_function_table" {
                has_table_export = true;
            }
            let kind = self.export_kind(export.kind)?;
            let index = match export.kind {
                ExternalKind::Func => self.function_index(export.index)?,
                ExternalKind::Table => self.table_index(export.index)?,
                ExternalKind::Memory => self.memory_index(export.index)?,
                ExternalKind::Global => self.global_index(export.index)?,
                ExternalKind::Tag => self.tag_index(export.index)?,
                ExternalKind::FuncExact => self.function_index(export.index)?,
            };
            let _ = ExportKind::Func;
            exports.export(export.name, kind, index);
        }
        if !has_table_export && !self.info.has_imported_table && self.info.has_defined_table {
            exports.export("__indirect_function_table", ExportKind::Table, 0);
        }
        Ok(())
    }
}

impl<'m> ForkRewriter<'m> {
    fn name_added_func_imports(
        &self,
        out: &mut NameMap,
    ) -> Result<(), reencode::Error<PostlinkError>> {
        for (k, imp) in self.plan.func_imports.iter().enumerate() {
            let idx = u32::try_from(k)
                .ok()
                .and_then(|k| self.index_map.orig_func_imports.checked_add(k))
                .ok_or(reencode::Error::UserError(PostlinkError::InvalidIndex(
                    "added import name",
                )))?;
            out.append(idx, &imp.name);
        }
        Ok(())
    }

    fn name_added_global_imports(
        &self,
        out: &mut NameMap,
    ) -> Result<(), reencode::Error<PostlinkError>> {
        for (k, imp) in self.plan.global_imports.iter().enumerate() {
            let idx = u32::try_from(k)
                .ok()
                .and_then(|k| self.index_map.orig_global_imports.checked_add(k))
                .ok_or(reencode::Error::UserError(PostlinkError::InvalidIndex(
                    "added global name",
                )))?;
            out.append(idx, &imp.name);
        }
        Ok(())
    }

    fn reencode_untouched_function(
        &mut self,
        body: FunctionBody<'_>,
        orig_code_start: u64,
    ) -> Result<EncodedFunc, reencode::Error<PostlinkError>> {
        let mut locals = Vec::new();
        for decl in body.get_locals_reader()? {
            let (count, ty) = decl?;
            locals.push((count, self.val_type(ty)?));
        }
        let mut func = Function::new(locals);
        let mut insts = Vec::new();
        let mut ops = body.get_operators_reader()?;
        while !ops.eof() {
            let orig_off = ops.original_position().saturating_sub(orig_code_start);
            let op = ops.read()?;
            let new_rel = u64::try_from(func.byte_len()).map_err(|_| {
                reencode::Error::UserError(PostlinkError::InvalidIndex("func byte_len"))
            })?;
            insts.push((orig_off, new_rel));
            let inst = self.instruction(op)?;
            func.instruction(&inst);
        }
        Ok((func, insts))
    }

    fn rewrite_defined_function(
        &self,
        func_idx: u32,
        body: FunctionBody<'_>,
        orig_code_start: u64,
    ) -> Result<EncodedFunc, PostlinkError> {
        let fty = self.info.func_type(func_idx)?.clone();
        let mut all_locals: Vec<ValType> = fty.params().to_vec();
        let locals_reader = body.get_locals_reader()?;
        for decl in locals_reader {
            let (count, ty) = decl?;
            for _ in 0..count {
                all_locals.push(ty);
            }
        }

        let mut ops = Vec::new();
        let mut ops_reader = body.get_operators_reader()?;
        while !ops_reader.eof() {
            let orig_off = ops_reader
                .original_position()
                .saturating_sub(orig_code_start);
            ops.push((orig_off, ops_reader.read()?));
        }

        let mut tracker = TypeTracker {
            info: self.info,
            locals: all_locals.clone(),
            fork_callee_map: &self.trampolines,
            fork_funcs: self.fork_funcs,
            fork_indirect_sigs: self.fork_indirect_sigs,
            next_site_id: 1,
        };
        let (ast, end_poly, func_end_off) = tracker.parse_body(&ops)?;
        if list_fork_range(&ast).is_none() {
            // Unreachable dead call edge only; emit original body untouched via plain emitter.
            let mut emitter = FuncEmitter::new(
                &all_locals,
                fty.results().to_vec(),
                self.kb_global,
                self.index_map,
                Rc::clone(&self.gate_map),
            )?;
            emitter.added_locals.clear();
            let mut decls = Vec::new();
            for &ty in all_locals.get(fty.params().len()..).unwrap_or(&[]) {
                decls.push((1, enc_valtype(ty)?));
            }
            let mut func = Function::new(decls);
            let mut out = InstBuf::new();
            emitter.emit_plain_nodes(&ast, &mut out)?;
            out.mark(func_end_off);
            out.push(Instruction::End);
            let inst_map = out.encode_into(&mut func);
            return Ok((func, inst_map));
        }

        let orig_declared_len = all_locals
            .len()
            .checked_sub(fty.params().len())
            .ok_or(PostlinkError::InvalidIndex("declared locals"))?;
        let mut emitter = FuncEmitter::new(
            &all_locals,
            fty.results().to_vec(),
            self.kb_global,
            self.index_map,
            Rc::clone(&self.gate_map),
        )?;
        // Prepend original declared locals before synthetic locals in Function::new!
        let synth_locals = std::mem::take(&mut emitter.added_locals);
        for &ty in all_locals
            .get(fty.params().len()..)
            .ok_or(PostlinkError::InvalidIndex("orig declared slice"))?
        {
            emitter.added_locals.push(enc_valtype(ty)?);
        }
        debug_assert_eq!(emitter.added_locals.len(), orig_declared_len);
        emitter.added_locals.extend(synth_locals);

        emitter.build_function(&ast, end_poly, func_end_off)
    }

    /// The gate of one signature (`docs/abi.md` section 12.1):
    ///
    /// ```wat
    /// (func $gate (param ...) (param $target i64) (result ...)
    ///   local.get $target
    ///   i64.const 0x1000000          ;; DYN_BASE
    ///   i64.ge_u
    ///   if                           ;; RV64 code
    ///     local.get 0 ... local.get $target
    ///     return_call $dyncall       ;; or `unreachable` when the signature has no bridge
    ///   end
    ///   local.get 0 ... local.get $target
    ///   return_call_indirect (type $sig))
    /// ```
    ///
    /// Both branches are tail calls, so the gate leaves no frame: a site that was a tail call
    /// still runs in constant stack, and during a fork nothing of the gate has to be saved.
    /// It reads only the target, which is the one argument an instrumented caller passes
    /// again unchanged when it repeats the call during rewind.
    fn build_gate(gate: &Gate) -> Function {
        let target = gate.param_count;
        let mut func = Function::new(Vec::<(u32, EncValType)>::new());
        func.instruction(&Instruction::LocalGet(target))
            .instruction(&Instruction::I64Const(i64::from_ne_bytes(
                DYN_BASE.to_ne_bytes(),
            )))
            .instruction(&Instruction::I64GeU)
            .instruction(&Instruction::If(EncBlockType::Empty));
        if let Some(import) = gate.import {
            for local in 0..=target {
                func.instruction(&Instruction::LocalGet(local));
            }
            func.instruction(&Instruction::ReturnCall(import));
        } else {
            func.instruction(&Instruction::Unreachable);
        }
        func.instruction(&Instruction::End);
        for local in 0..=target {
            func.instruction(&Instruction::LocalGet(local));
        }
        func.instruction(&Instruction::ReturnCallIndirect {
            type_index: gate.sig_type,
            table_index: 0,
        })
        .instruction(&Instruction::End);
        func
    }

    fn build_fork_trampoline(
        &self,
        import_func_idx: u32,
        type_idx: u32,
    ) -> Result<Function, PostlinkError> {
        let fty = self.info.type_by_idx(type_idx)?;
        if fty.results() != [ValType::I64] {
            return Err(PostlinkError::UnsupportedForkConstruct(
                "fork import must return i64".into(),
            ));
        }
        let param_count =
            u32::try_from(fty.params().len()).map_err(|_| PostlinkError::InvalidIndex("params"))?;
        let kb_local = param_count;
        let mut func = Function::new([(1, EncValType::I64)]);

        func.instruction(&Instruction::GlobalGet(self.kb_global))
            .instruction(&Instruction::LocalTee(kb_local))
            .instruction(&Instruction::I32Load(memarg_64(
                kernel_block::STATE_OFFSET,
                2,
            )))
            .instruction(&Instruction::I32Const(
                i32::try_from(kernel_block::STATE_REWINDING).unwrap_or(2),
            ))
            .instruction(&Instruction::I32Eq)
            .instruction(&Instruction::If(EncBlockType::Result(EncValType::I64)))
            // Rewinding leaf: clear state = STATE_RUNNING (0) and return FORK_RESULT_OFFSET
            .instruction(&Instruction::LocalGet(kb_local))
            .instruction(&Instruction::I32Const(
                i32::try_from(kernel_block::STATE_RUNNING).unwrap_or(0),
            ))
            .instruction(&Instruction::I32Store(memarg_64(
                kernel_block::STATE_OFFSET,
                2,
            )))
            .instruction(&Instruction::LocalGet(kb_local))
            .instruction(&Instruction::I64Load(memarg_64(
                kernel_block::FORK_RESULT_OFFSET,
                3,
            )))
            .instruction(&Instruction::Else);

        for p in 0..param_count {
            func.instruction(&Instruction::LocalGet(p));
        }
        func.instruction(&Instruction::Call(self.index_map.func(import_func_idx)?))
            .instruction(&Instruction::End)
            .instruction(&Instruction::End);
        Ok(func)
    }
}

/// Rewrite a linked `wasm64-submilli-linux-musl` module: gates and fork instrumentation.
pub fn rewrite_module(wasm: &[u8]) -> Result<(Vec<u8>, PostlinkStats), PostlinkError> {
    rewrite_module_with_paths(wasm, &[])
}

/// Rewrite a linked static, PIE, or shared (`dylink.0`) module. `lib_dirs` are searched for
/// the libraries it names, to learn which of their exports can fork.
pub fn rewrite_module_with_paths(
    wasm: &[u8],
    lib_dirs: &[PathBuf],
) -> Result<(Vec<u8>, PostlinkStats), PostlinkError> {
    rewrite_module_with_options(wasm, lib_dirs, PostlinkOptions::default())
}

/// [`rewrite_module_with_paths`] with options.
pub fn rewrite_module_with_options(
    wasm: &[u8],
    lib_dirs: &[PathBuf],
    options: PostlinkOptions,
) -> Result<(Vec<u8>, PostlinkStats), PostlinkError> {
    rewrite(wasm, lib_dirs, options, true)
}

/// `honour_header`: whether `DYNCALL_MAY_FORK` in the incoming header turns the option on.
/// The report turns that off to see the module without the flag.
fn rewrite(
    wasm: &[u8],
    lib_dirs: &[PathBuf],
    mut options: PostlinkOptions,
    honour_header: bool,
) -> Result<(Vec<u8>, PostlinkStats), PostlinkError> {
    let (has_dylink, needed) = peek_dylink_info(wasm);
    let (external_fork_syms, known_so_exports) =
        if !has_dylink && lib_dirs.is_empty() && needed.is_empty() {
            (BTreeSet::new(), BTreeSet::new())
        } else {
            collect_external_fork_symbols(&needed, lib_dirs)
        };
    let info = analyze_module(wasm, has_dylink, &external_fork_syms, &known_so_exports)?;
    let defined_functions = info.defined_func_types.len();
    let unchanged = |fork_class| PostlinkStats {
        defined_functions,
        fork_reachable_functions: 0,
        instrumented: false,
        gates: 0,
        gated_calls: 0,
        fork_class,
        signal_poll_import_added: false,
    };

    // If already instrumented by an earlier postlink invocation, validate and return as-is.
    if let Some(flags) = info
        .target_header
        .map(|h| h.flags)
        .filter(|flags| (flags & TargetHeader::FLAG_FORK_INSTRUMENTED) != 0)
    {
        if options.dyncall_may_fork && (flags & TargetHeader::FLAG_DYNCALL_MAY_FORK) == 0 {
            return Err(PostlinkError::AlreadyInstrumented);
        }
        validate_wasm(wasm)?;
        return Ok((wasm.to_vec(), unchanged(None)));
    }
    if honour_header
        && info
            .target_header
            .is_some_and(|h| (h.flags & TargetHeader::FLAG_DYNCALL_MAY_FORK) != 0)
    {
        options.dyncall_may_fork = true;
    }

    // The class is about the calls that really reach `fork`, whatever the options say.
    let (reaching, reaching_sigs) = compute_fork_reachable(&info, false)?;
    let imp_count = info.num_imported_funcs();
    let fork_from_table = info
        .address_taken_by_sig
        .values()
        .any(|funcs| funcs.iter().any(|f| reaching.contains(f)));
    let fork_class = if fork_from_table {
        if options.dyncall_may_fork {
            ForkClass::FromDynamicCodeInstrumented
        } else {
            ForkClass::FromDynamicCodeNotInstrumented
        }
    } else if reaching.iter().any(|&f| f >= imp_count) {
        ForkClass::NotFromDynamicCode
    } else {
        ForkClass::CannotFork
    };

    let (fork_funcs, fork_indirect_sigs) = if options.dyncall_may_fork {
        compute_fork_reachable(&info, true)?
    } else {
        (reaching, reaching_sigs)
    };
    let fork_defined_count = fork_funcs.iter().filter(|&&f| f >= imp_count).count();

    let mut header_flags = 0;
    if options.dyncall_may_fork {
        header_flags |= TargetHeader::FLAG_DYNCALL_MAY_FORK;
    }
    if fork_from_table {
        header_flags |= TargetHeader::FLAG_FORK_FROM_TABLE;
    }
    let mode = RewriteMode {
        instrument: fork_defined_count > 0,
        gate: !info.gate_sigs.is_empty(),
        header_flags,
    };
    let sets_flags = header_flags != 0 && info.target_header.is_some();
    let mut plan = IndexPlan::default();
    let poll_import = plan_signal_poll_import(&info, &mut plan)?;
    if !mode.instrument && !mode.gate && !sets_flags && !poll_import {
        validate_wasm(wasm)?;
        return Ok((wasm.to_vec(), unchanged(Some(fork_class))));
    }

    let none = (BTreeSet::new(), BTreeSet::new());
    let (fork_funcs, fork_indirect_sigs) = if mode.instrument {
        (fork_funcs, fork_indirect_sigs)
    } else {
        none
    };
    let out_bytes = apply_rewrite(wasm, &info, &fork_funcs, &fork_indirect_sigs, plan, mode)?;

    Ok((
        out_bytes,
        PostlinkStats {
            defined_functions,
            fork_reachable_functions: fork_defined_count,
            instrumented: mode.instrument,
            gates: info.gate_sigs.len(),
            gated_calls: info.gate_sites,
            fork_class: Some(fork_class),
            signal_poll_import_added: poll_import,
        },
    ))
}

/// Add `env.__submilli_signal_poll` (`() -> ()`) to `plan` when `info` is a
/// position-independent module that neither defines nor imports a function by that name
/// (`docs/abi.md` section 10.2). Returns whether it was added.
///
/// The engine calls that function at its epoch safepoints when the kernel asks it to, so
/// that a signal handler can interrupt a loop that makes no calls. It finds the function by
/// name, as an export or as an import, and a library that never calls the poll has neither.
/// The kernel's dynamic linker binds the import to libc's exported poll.
///
/// A statically linked module always contains libc, and so defines the poll.
fn plan_signal_poll_import(info: &ModuleInfo, plan: &mut IndexPlan) -> Result<bool, PostlinkError> {
    let defines = info
        .exported_funcs
        .iter()
        .any(|(name, _)| name == EXPORT_SIGNAL_POLL);
    let imports = info
        .imported_funcs
        .iter()
        .any(|imp| imp.name == EXPORT_SIGNAL_POLL);
    if !info.has_dylink || defines || imports {
        return Ok(false);
    }
    let void = FuncType::new([], []);
    let type_idx = match info.types.iter().position(|ty| ty.as_ref() == Some(&void)) {
        Some(idx) => idx,
        None => {
            plan.types.push(void);
            info.types
                .len()
                .checked_add(plan.types.len())
                .and_then(|n| n.checked_sub(1))
                .ok_or(PostlinkError::InvalidIndex("signal poll type"))?
        }
    };
    plan.func_imports.push(AddedFuncImport {
        module: SIGNAL_POLL_IMPORT_MODULE.to_string(),
        name: EXPORT_SIGNAL_POLL.to_string(),
        type_idx: u32::try_from(type_idx)
            .map_err(|_| PostlinkError::InvalidIndex("signal poll type"))?,
    });
    Ok(true)
}

/// Size of a module's code section, 0 when it has none.
fn code_section_bytes(wasm: &[u8]) -> Result<usize, PostlinkError> {
    for payload in Parser::new(0).parse_all(wasm) {
        if let Payload::CodeSectionStart { size, .. } = payload? {
            return usize::try_from(size).map_err(|_| PostlinkError::InvalidIndex("code size"));
        }
    }
    Ok(0)
}

/// What `--dyncall-may-fork` would cost `wasm`: the module is rewritten both ways and the
/// results are measured. `wasm` must be as the linker wrote it.
pub fn dyncall_report(wasm: &[u8], lib_dirs: &[PathBuf]) -> Result<DyncallReport, PostlinkError> {
    let cost = |dyncall_may_fork| -> Result<(RewriteCost, PostlinkStats), PostlinkError> {
        let options = PostlinkOptions { dyncall_may_fork };
        let (out, stats) = rewrite(wasm, lib_dirs, options, false)?;
        let cost = RewriteCost {
            instrumented_functions: stats.fork_reachable_functions,
            code_bytes: code_section_bytes(&out)?,
            module_bytes: out.len(),
        };
        Ok((cost, stats))
    };
    let (without_flag, stats) = cost(false)?;
    let (with_flag, _) = cost(true)?;
    Ok(DyncallReport {
        // An instrumented module is not analysed, and then there is nothing to report.
        class: stats.fork_class.ok_or(PostlinkError::AlreadyInstrumented)?,
        defined_functions: stats.defined_functions,
        gates: stats.gates,
        gated_calls: stats.gated_calls,
        linked_code_bytes: code_section_bytes(wasm)?,
        without_flag,
        with_flag,
    })
}

/// What [`apply_rewrite`] does besides re-encoding the module.
#[derive(Clone, Copy, Debug, Default)]
struct RewriteMode {
    /// Apply fork instrumentation and set `FORK_INSTRUMENTED`.
    instrument: bool,
    /// Replace indirect calls on the function table with calls to gates.
    gate: bool,
    /// Further target-header flags to set.
    header_flags: u32,
}

/// Decide the gates of a module: their types, their imports and their function indices.
/// Types and imports that are missing are added to `plan`.
fn plan_gates(
    info: &ModuleInfo,
    plan: &mut IndexPlan,
    first_gate_func: u32,
) -> Result<Vec<Gate>, PostlinkError> {
    let mut gates = Vec::with_capacity(info.gate_sigs.len());
    let mut func = first_gate_func;
    for (sig, &sig_type) in &info.gate_sigs {
        let mut params = sig.params().to_vec();
        params.push(ValType::I64);
        let gate_sig = FuncType::new(params, sig.results().iter().copied());

        let existing = info
            .types
            .iter()
            .position(|ty| ty.as_ref() == Some(&gate_sig))
            .or_else(|| {
                let added = plan.types.iter().position(|ty| *ty == gate_sig)?;
                info.types.len().checked_add(added)
            });
        let gate_type = match existing {
            Some(idx) => idx,
            None => {
                plan.types.push(gate_sig);
                info.types
                    .len()
                    .checked_add(plan.types.len())
                    .and_then(|n| n.checked_sub(1))
                    .ok_or(PostlinkError::InvalidIndex("gate type"))?
            }
        };
        let gate_type =
            u32::try_from(gate_type).map_err(|_| PostlinkError::InvalidIndex("gate type"))?;

        let suffix = bridge_suffix(sig);
        let import = match &suffix {
            Some(suffix) => {
                let added = u32::try_from(plan.func_imports.len())
                    .map_err(|_| PostlinkError::InvalidIndex("gate import"))?;
                plan.func_imports.push(AddedFuncImport {
                    module: SUBMILLI_MODULE.to_string(),
                    name: format!("{SUBMILLI_DYNCALL_PREFIX}{suffix}"),
                    type_idx: gate_type,
                });
                Some(
                    info.num_imported_funcs()
                        .checked_add(added)
                        .ok_or(PostlinkError::InvalidIndex("gate import"))?,
                )
            }
            None => None,
        };
        gates.push(Gate {
            sig_type,
            gate_type,
            param_count: u32::try_from(sig.params().len())
                .map_err(|_| PostlinkError::InvalidIndex("gate params"))?,
            import,
            func,
            name: match suffix {
                Some(suffix) => format!("__postlink_gate.{suffix}"),
                None => format!("__postlink_gate.type{sig_type}"),
            },
        });
        func = func
            .checked_add(1)
            .ok_or(PostlinkError::InvalidIndex("gate func"))?;
    }
    Ok(gates)
}

/// Re-encode `wasm` with `plan`'s additions and with what `mode` asks for: fork
/// instrumentation of `fork_funcs`, gates, target-header flags.
///
/// With `mode.instrument` unset the fork sets must be empty. With nothing set, the module is
/// only re-encoded with the appended imports and types, every index translated.
fn apply_rewrite(
    wasm: &[u8],
    info: &ModuleInfo,
    fork_funcs: &BTreeSet<u32>,
    fork_indirect_sigs: &BTreeSet<FuncType>,
    mut plan: IndexPlan,
    mode: RewriteMode,
) -> Result<Vec<u8>, PostlinkError> {
    let instrument = mode.instrument;
    let imp_count = info.num_imported_funcs();
    let defined_functions = info.defined_func_types.len();

    // The kernel block is reached through the imported global `submilli.__kernel_block` in
    // every link mode (`docs/abi.md` section 6). A module that needs it and does not import
    // it gets the import appended.
    let mut kb_global = 0;
    if instrument {
        kb_global = if let Some(existing) = info.imported_kb_global {
            existing
        } else {
            let added_before = u32::try_from(plan.global_imports.len())
                .map_err(|_| PostlinkError::InvalidIndex("added globals"))?;
            plan.global_imports.push(AddedGlobalImport {
                module: SUBMILLI_MODULE.to_string(),
                name: SUBMILLI_KERNEL_BLOCK_IMPORT.to_string(),
                ty: ValType::I64,
                mutable: true,
            });
            info.num_imported_globals
                .checked_add(added_before)
                .ok_or(PostlinkError::InvalidIndex("kernel block global"))?
        };
    }
    // Trampolines and gates are numbered in the original index space, after the last original
    // function: first the trampolines, then the gates.
    let first_added_func = imp_count
        .checked_add(
            u32::try_from(defined_functions)
                .map_err(|_| PostlinkError::InvalidIndex("def count"))?,
        )
        .ok_or(PostlinkError::InvalidIndex("next_func_idx"))?;
    let trampoline_count = if instrument {
        info.imported_funcs
            .iter()
            .filter(|imp| imp.is_process_fork)
            .count()
    } else {
        0
    };
    let gates = if mode.gate {
        let first_gate_func = u32::try_from(trampoline_count)
            .ok()
            .and_then(|n| first_added_func.checked_add(n))
            .ok_or(PostlinkError::InvalidIndex("first gate"))?;
        plan_gates(info, &mut plan, first_gate_func)?
    } else {
        Vec::new()
    };

    if !info.has_import_section
        && (!plan.func_imports.is_empty() || !plan.global_imports.is_empty())
    {
        return Err(PostlinkError::MissingImportSection);
    }

    let index_map = IndexMap {
        orig_func_imports: imp_count,
        added_func_imports: u32::try_from(plan.func_imports.len())
            .map_err(|_| PostlinkError::InvalidIndex("added func imports"))?,
        orig_global_imports: info.num_imported_globals,
        added_global_imports: u32::try_from(plan.global_imports.len())
            .map_err(|_| PostlinkError::InvalidIndex("added global imports"))?,
    };

    // Every type index that names a gated signature leads to that signature's gate.
    let mut gate_map = GateMap::new();
    for gate in &gates {
        let gate_func = index_map.func(gate.func)?;
        let sig = info.type_by_idx(gate.sig_type)?;
        for (type_idx, ty) in info.types.iter().enumerate() {
            if ty.as_ref() == Some(sig) {
                let type_idx = u32::try_from(type_idx)
                    .map_err(|_| PostlinkError::InvalidIndex("gated type"))?;
                gate_map.insert(type_idx, gate_func);
            }
        }
    }

    let mut trampolines = BTreeMap::new();
    let mut trampoline_list = Vec::new();
    let mut next_func_idx = first_added_func;

    if instrument {
        for (idx, imp) in info.imported_funcs.iter().enumerate() {
            if imp.is_process_fork {
                let imp_u32 = u32::try_from(idx).map_err(|_| PostlinkError::InvalidIndex("imp"))?;
                trampolines.insert(imp_u32, next_func_idx);
                trampoline_list.push((imp_u32, imp.type_idx));
                next_func_idx = next_func_idx
                    .checked_add(1)
                    .ok_or(PostlinkError::InvalidIndex("trampoline idx"))?;
            }
        }
    }

    let mut rewriter = ForkRewriter {
        info,
        fork_funcs,
        fork_indirect_sigs,
        trampolines,
        trampoline_list,
        kb_global,
        instrument,
        header_flags: mode.header_flags,
        gates,
        gate_map: Rc::new(gate_map),
        plan,
        index_map,
        code_map: CodeOffsetMap::default(),
        raw_dwarf_sections: BTreeMap::new(),
    };

    let mut out_mod = Module::new();
    rewriter
        .parse_core_module(&mut out_mod, Parser::new(0), wasm)
        .map_err(reencode_error)?;

    if !rewriter.raw_dwarf_sections.is_empty() {
        let rewritten_dwarf =
            rewrite_dwarf_sections(&rewriter.raw_dwarf_sections, &rewriter.code_map)?;
        for (name, data) in rewritten_dwarf {
            out_mod.section(&CustomSection {
                name: name.as_str().into(),
                data: data.as_slice().into(),
            });
        }
    }

    if instrument && info.has_dylink {
        let mut fork_exports_payload = String::new();
        for (name, func_idx) in &info.exported_funcs {
            if fork_funcs.contains(func_idx) {
                fork_exports_payload.push_str(name);
                fork_exports_payload.push('\n');
            }
        }
        if !fork_exports_payload.is_empty() {
            out_mod.section(&CustomSection {
                name: FORK_EXPORTS_SECTION_NAME.into(),
                data: fork_exports_payload.as_bytes().into(),
            });
        }
    }

    let out_bytes = out_mod.finish();
    validate_wasm(&out_bytes)?;
    Ok(out_bytes)
}

pub fn validate_wasm(wasm: &[u8]) -> Result<(), PostlinkError> {
    let mut validator = Validator::new_with_features(WasmFeatures::all());
    validator
        .validate_all(wasm)
        .map(|_| ())
        .map_err(PostlinkError::Validation)
}

#[cfg(test)]
mod tests;
