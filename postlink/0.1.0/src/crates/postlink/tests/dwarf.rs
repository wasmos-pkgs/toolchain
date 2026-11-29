//! End-to-end tests for DWARF v4 and v5 rewriting after `postlink` transforms the `Code` section.

use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::process::Command;

use gimli::constants;
use gimli::read::{self, EndianSlice};
use gimli::write::{
    Address, AttributeValue, Dwarf, EndianVec, Expression, LineProgram, LineString, Location,
    LocationList, Range, RangeList, Sections, Unit,
};
use gimli::{Encoding, Format, LineEncoding, LittleEndian, SectionId};
use wasm_encoder::{
    CodeSection, CustomSection, EntityType, ExportKind, ExportSection, Function, FunctionSection,
    GlobalType, ImportSection, Instruction, MemoryType, Module, NameMap, NameSection, TypeSection,
    ValType,
};
use wasmos_abi::syscalls::LINUX_MODULE;
use wasmos_abi::{
    TargetHeader, SUBMILLI_KERNEL_BLOCK_IMPORT, SUBMILLI_MEMORY_IMPORT, SUBMILLI_MODULE,
    TARGET_ABI_MAJOR, TARGET_ABI_MINOR, TARGET_PROFILE_WASM64_MUSL, TARGET_SECTION_NAME,
};
use wasmos_postlink::rewrite_module;
use wasmparser::{Operator, Parser, Payload};

const GLOBAL_DATA_ADDR: u64 = 0x11_0050;
const DEAD_TOMBSTONE_LEN: u64 = 0x14;

struct ParsedFunc {
    start: u64,
    end: u64,
    ops: Vec<(u64, String)>,
}

fn parse_code_offsets(wasm: &[u8]) -> Result<Vec<ParsedFunc>, Box<dyn std::error::Error>> {
    let mut code_start = 0_u64;
    let mut out = Vec::new();
    for payload in Parser::new(0).parse_all(wasm) {
        match payload? {
            Payload::CodeSectionStart {
                unchecked_range, ..
            } => {
                code_start = unchecked_range.start;
            }
            Payload::CodeSectionEntry(body) => {
                let range = body.range();
                let start = range.start.saturating_sub(code_start);
                let end = range.end.saturating_sub(code_start);
                let mut ops = Vec::new();
                let mut reader = body.get_operators_reader()?;
                while !reader.eof() {
                    let off = reader.original_position().saturating_sub(code_start);
                    let op = reader.read()?;
                    let tag = match op {
                        Operator::I32Const { value } => format!("i32.const {value}"),
                        Operator::I32Add => "i32.add".into(),
                        Operator::Call { .. } => "call".into(),
                        Operator::End => "end".into(),
                        other => format!("{other:?}"),
                    };
                    ops.push((off, tag));
                }
                out.push(ParsedFunc { start, end, ops });
            }
            _ => {}
        }
    }
    Ok(out)
}

fn find_op(func: &ParsedFunc, needle: &str) -> Result<u64, Box<dyn std::error::Error>> {
    func.ops
        .iter()
        .find(|(_, tag)| tag == needle)
        .map(|&(off, _)| off)
        .ok_or_else(|| format!("missing op `{needle}`").into())
}

fn build_base_module() -> Vec<u8> {
    let mut module = Module::new();

    let mut types = TypeSection::new();
    types.ty().function([], [ValType::I64]); // 0: SYS_fork
    types.ty().function([ValType::I32], [ValType::I32]); // 1: forking_fn / untouched_fn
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
    imports.import(LINUX_MODULE, "SYS_fork", EntityType::Function(0));
    module.section(&imports);

    let mut funcs = FunctionSection::new();
    funcs.function(1); // defined 0 (func 1): forking_fn (will be fork-instrumented)
    funcs.function(1); // defined 1 (func 2): untouched_fn (untouched, shifted after forking_fn)
    module.section(&funcs);

    let mut exports = ExportSection::new();
    exports.export("forking_fn", ExportKind::Func, 1);
    exports.export("untouched_fn", ExportKind::Func, 2);
    module.section(&exports);

    let mut code = CodeSection::new();

    // Function 1 (forking_fn): pre-fork arithmetic, fork call, post-fork arithmetic.
    let mut forking = Function::new([]);
    forking.instruction(&Instruction::LocalGet(0));
    forking.instruction(&Instruction::I32Const(111));
    forking.instruction(&Instruction::I32Add);
    forking.instruction(&Instruction::Call(0)); // SYS_fork
    forking.instruction(&Instruction::I32WrapI64);
    forking.instruction(&Instruction::I32Add);
    forking.instruction(&Instruction::I32Const(222));
    forking.instruction(&Instruction::I32Add);
    forking.instruction(&Instruction::End);
    code.function(&forking);

    // Function 2 (untouched_fn): no fork reachability; shifts because forking_fn grew.
    let mut untouched = Function::new([]);
    untouched.instruction(&Instruction::LocalGet(0));
    untouched.instruction(&Instruction::I32Const(333));
    untouched.instruction(&Instruction::I32Add);
    untouched.instruction(&Instruction::I32Const(444));
    untouched.instruction(&Instruction::I32Add);
    untouched.instruction(&Instruction::End);
    code.function(&untouched);

    module.section(&code);

    let mut names = NameSection::new();
    let mut func_names = NameMap::new();
    func_names.append(0, "SYS_fork");
    func_names.append(1, "forking_fn");
    func_names.append(2, "untouched_fn");
    names.functions(&func_names);
    module.section(&names);

    let hdr = TargetHeader {
        major: TARGET_ABI_MAJOR,
        minor: TARGET_ABI_MINOR,
        profile: TARGET_PROFILE_WASM64_MUSL,
        flags: 0,
    };
    module.section(&CustomSection {
        name: TARGET_SECTION_NAME.into(),
        data: hdr.encode().as_slice().into(),
    });

    module.finish()
}

fn attach_dwarf(base_wasm: &[u8], version: u16) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    let funcs = parse_code_offsets(base_wasm)?;
    let forking = funcs.first().ok_or("missing forking_fn")?;
    let untouched = funcs.get(1).ok_or("missing untouched_fn")?;

    let fork_pre = find_op(forking, "i32.const 111")?;
    let fork_call = find_op(forking, "call")?;
    let fork_post = find_op(forking, "i32.const 222")?;

    let unt_a = find_op(untouched, "i32.const 333")?;
    let unt_b = find_op(untouched, "i32.const 444")?;

    let encoding = Encoding {
        format: Format::Dwarf32,
        version,
        address_size: 8,
    };

    let mut dwarf = Dwarf::new();
    let mut line_program = LineProgram::new(
        encoding,
        LineEncoding::default(),
        LineString::new("/src", encoding, &mut dwarf.line_strings),
        None,
        LineString::new("sample.c", encoding, &mut dwarf.line_strings),
        None,
    );
    let dir_id = line_program.default_directory();
    let file_id = line_program.add_file(
        LineString::new("sample.c", encoding, &mut dwarf.line_strings),
        dir_id,
        None,
    );

    // Line sequence 1: forking_fn (lines 20, 21, 22, 23).
    line_program.begin_sequence(Some(Address::Constant(forking.start)));
    line_program.row().file = file_id;
    line_program.row().line = 20;
    line_program.row().address_offset = 0;
    line_program.generate_row();
    line_program.row().line = 21;
    line_program.row().address_offset = fork_pre.saturating_sub(forking.start);
    line_program.generate_row();
    line_program.row().line = 22;
    line_program.row().address_offset = fork_call.saturating_sub(forking.start);
    line_program.generate_row();
    line_program.row().line = 23;
    line_program.row().address_offset = fork_post.saturating_sub(forking.start);
    line_program.generate_row();
    line_program.end_sequence(forking.end.saturating_sub(forking.start));

    // Line sequence 2: untouched_fn (lines 10, 11, 12).
    line_program.begin_sequence(Some(Address::Constant(untouched.start)));
    line_program.row().file = file_id;
    line_program.row().line = 10;
    line_program.row().address_offset = 0;
    line_program.generate_row();
    line_program.row().line = 11;
    line_program.row().address_offset = unt_a.saturating_sub(untouched.start);
    line_program.generate_row();
    line_program.row().line = 12;
    line_program.row().address_offset = unt_b.saturating_sub(untouched.start);
    line_program.generate_row();
    line_program.end_sequence(untouched.end.saturating_sub(untouched.start));

    let unit_id = dwarf.units.add(Unit::new(encoding, line_program));
    let unit = dwarf.units.get_mut(unit_id);
    let root = unit.root();
    let cu_ranges = unit.ranges.add(RangeList(vec![
        Range::StartLength {
            begin: Address::Constant(forking.start),
            length: forking.end.saturating_sub(forking.start),
        },
        Range::StartLength {
            begin: Address::Constant(untouched.start),
            length: untouched.end.saturating_sub(untouched.start),
        },
    ]));
    {
        let root_die = unit.get_mut(root);
        root_die.set(
            constants::DW_AT_name,
            AttributeValue::String(b"sample.c".to_vec()),
        );
        root_die.set(
            constants::DW_AT_comp_dir,
            AttributeValue::String(b"/src".to_vec()),
        );
        root_die.set(
            constants::DW_AT_low_pc,
            AttributeValue::Address(Address::Constant(0)),
        );
        root_die.set(
            constants::DW_AT_ranges,
            AttributeValue::RangeListRef(cu_ranges),
        );
    }

    // Global variable with linear-memory DW_OP_addr (must not be altered by code offset mapping).
    let var_id = unit.add(root, constants::DW_TAG_variable);
    let mut addr_expr = Expression::new();
    addr_expr.op_addr(Address::Constant(GLOBAL_DATA_ADDR));
    {
        let die = unit.get_mut(var_id);
        die.set(
            constants::DW_AT_name,
            AttributeValue::String(b"global_var".to_vec()),
        );
        die.set(
            constants::DW_AT_location,
            AttributeValue::Exprloc(addr_expr),
        );
    }

    // Dead-code tombstone subprogram (low_pc = 0 must remain untouched).
    let dead_id = unit.add(root, constants::DW_TAG_subprogram);
    {
        let die = unit.get_mut(dead_id);
        die.set(
            constants::DW_AT_name,
            AttributeValue::String(b"dead_fn".to_vec()),
        );
        die.set(
            constants::DW_AT_low_pc,
            AttributeValue::Address(Address::Constant(0)),
        );
        die.set(
            constants::DW_AT_high_pc,
            AttributeValue::Udata(DEAD_TOMBSTONE_LEN),
        );
    }

    // Subprogram 1: forking_fn with a location list spanning [fork_pre, fork_post).
    let loc_list = unit.locations.add(LocationList(vec![Location::StartLength {
        begin: Address::Constant(fork_pre),
        length: fork_post.saturating_sub(fork_pre),
        data: Expression::new(),
    }]));
    let f1 = unit.add(root, constants::DW_TAG_subprogram);
    {
        let die = unit.get_mut(f1);
        die.set(
            constants::DW_AT_name,
            AttributeValue::String(b"forking_fn".to_vec()),
        );
        die.set(
            constants::DW_AT_low_pc,
            AttributeValue::Address(Address::Constant(forking.start)),
        );
        die.set(
            constants::DW_AT_high_pc,
            AttributeValue::Udata(forking.end.saturating_sub(forking.start)),
        );
    }
    let param_id = unit.add(f1, constants::DW_TAG_formal_parameter);
    {
        let die = unit.get_mut(param_id);
        die.set(constants::DW_AT_name, AttributeValue::String(b"x".to_vec()));
        die.set(
            constants::DW_AT_location,
            AttributeValue::LocationListRef(loc_list),
        );
    }

    // Subprogram 2: untouched_fn (uses address-form DW_AT_high_pc).
    let f2 = unit.add(root, constants::DW_TAG_subprogram);
    {
        let die = unit.get_mut(f2);
        die.set(
            constants::DW_AT_name,
            AttributeValue::String(b"untouched_fn".to_vec()),
        );
        die.set(
            constants::DW_AT_low_pc,
            AttributeValue::Address(Address::Constant(untouched.start)),
        );
        die.set(
            constants::DW_AT_high_pc,
            AttributeValue::Address(Address::Constant(untouched.end)),
        );
    }

    let mut sections = Sections::new(EndianVec::new(LittleEndian));
    dwarf.write(&mut sections)?;

    // Append custom DWARF sections directly to the raw Wasm binary.
    let mut out = base_wasm.to_vec();
    let _: Result<(), ()> = sections.for_each(|id, data| {
        let bytes = data.slice();
        if !bytes.is_empty() {
            let sec = CustomSection {
                name: id.name().into(),
                data: bytes.into(),
            };
            let mut m = Module::new();
            m.section(&sec);
            let encoded = m.finish();
            if let Some(sec_bytes) = encoded.get(8..) {
                out.extend_from_slice(sec_bytes);
            }
        }
        Ok(())
    });
    Ok(out)
}

fn extract_dwarf_sections(wasm: &[u8]) -> BTreeMap<String, Vec<u8>> {
    let mut map = BTreeMap::new();
    for payload in Parser::new(0).parse_all(wasm).flatten() {
        if let Payload::CustomSection(sec) = payload {
            if sec.name().starts_with(".debug_") {
                map.insert(sec.name().to_string(), sec.data().to_vec());
            }
        }
    }
    map
}

fn lookup_line(
    dwarf: &read::Dwarf<EndianSlice<'_, LittleEndian>>,
    unit: &read::Unit<EndianSlice<'_, LittleEndian>>,
    pc: u64,
) -> Result<Option<u64>, Box<dyn std::error::Error>> {
    let Some(program) = unit.line_program.clone() else {
        return Ok(None);
    };
    let mut rows = program.rows();
    let mut matched: Option<u64> = None;
    let mut prev: Option<(u64, u64)> = None;
    while let Some((_, row)) = rows.next_row()? {
        if row.end_sequence() {
            if let Some((start, line)) = prev {
                if pc >= start && pc < row.address() {
                    matched = Some(line);
                }
            }
            prev = None;
        } else {
            if let Some((start, line)) = prev {
                if pc >= start && pc < row.address() {
                    matched = Some(line);
                }
            }
            prev = Some((
                row.address(),
                row.line().map_or(0, std::num::NonZeroU64::get),
            ));
        }
    }
    let _ = dwarf;
    Ok(matched)
}

fn verify_dwarf_version(version: u16) -> Result<(), Box<dyn std::error::Error>> {
    let base = build_base_module();
    let with_dwarf = attach_dwarf(&base, version)?;
    let (rewritten, stats) = rewrite_module(&with_dwarf).map_err(|e| e.to_string())?;
    assert!(stats.instrumented);
    assert_eq!(stats.fork_reachable_functions, 1);

    let orig_funcs = parse_code_offsets(&with_dwarf)?;
    let new_funcs = parse_code_offsets(&rewritten)?;
    let orig_unt = orig_funcs.get(1).ok_or("orig untouched")?;
    let new_fork = new_funcs.first().ok_or("new forking")?;
    let new_unt = new_funcs.get(1).ok_or("new untouched")?;

    // Fork instrumentation must grow forking_fn and push untouched_fn to a higher offset.
    assert!(new_fork.end.saturating_sub(new_fork.start) > 40);
    assert!(new_unt.start > orig_unt.start);

    let fork_pre = find_op(new_fork, "i32.const 111")?;
    let fork_call = find_op(new_fork, "call")?;
    let fork_post = find_op(new_fork, "i32.const 222")?;
    let unt_a = find_op(new_unt, "i32.const 333")?;
    let unt_b = find_op(new_unt, "i32.const 444")?;

    let secs = extract_dwarf_sections(&rewritten);
    let dwarf = read::Dwarf::load(|id: SectionId| -> Result<_, gimli::Error> {
        let bytes = secs.get(id.name()).map_or(&[][..], Vec::as_slice);
        Ok(EndianSlice::new(bytes, LittleEndian))
    })?;

    let mut units = dwarf.units();
    let header = units.next()?.ok_or("missing CU")?;
    let unit = dwarf.unit(header)?;
    assert_eq!(unit.header.version(), version);

    // Check line table resolutions for both instrumented and untouched functions.
    assert_eq!(lookup_line(&dwarf, &unit, fork_pre)?, Some(21));
    assert_eq!(lookup_line(&dwarf, &unit, fork_call)?, Some(22));
    assert_eq!(lookup_line(&dwarf, &unit, fork_post)?, Some(23));
    assert_eq!(lookup_line(&dwarf, &unit, unt_a)?, Some(11));
    assert_eq!(lookup_line(&dwarf, &unit, unt_b)?, Some(12));

    // Check DIE attributes: subprogram bounds, CU ranges, dead tombstone, DW_OP_addr, loc list.
    let mut entries = unit.entries();
    let mut saw_forking = false;
    let mut saw_untouched = false;
    let mut saw_dead = false;
    let mut saw_global_addr = false;
    let mut saw_param_loc = false;
    let mut saw_cu_ranges = false;

    while let Some(entry) = entries.next_dfs()? {
        match entry.tag() {
            constants::DW_TAG_compile_unit => {
                let mut iter = dwarf.die_ranges(&unit, entry)?;
                let mut ranges = Vec::new();
                while let Some(r) = iter.next()? {
                    ranges.push((r.begin, r.end));
                }
                assert_eq!(
                    ranges,
                    vec![(new_fork.start, new_fork.end), (new_unt.start, new_unt.end)]
                );
                saw_cu_ranges = true;
            }
            constants::DW_TAG_subprogram => {
                let name = entry
                    .attr_value(constants::DW_AT_name)
                    .and_then(|v| dwarf.attr_string(&unit, v).ok())
                    .and_then(|s| s.to_string().ok().map(str::to_string));
                let low = entry
                    .attr_value(constants::DW_AT_low_pc)
                    .and_then(|v| dwarf.attr_address(&unit, v).ok().flatten());
                let high = match entry.attr_value(constants::DW_AT_high_pc) {
                    Some(v) => {
                        if let Some(addr) = dwarf.attr_address(&unit, v)? {
                            Some(addr)
                        } else if let (Some(lo), Some(len)) = (low, v.udata_value()) {
                            Some(lo.saturating_add(len))
                        } else {
                            None
                        }
                    }
                    None => None,
                };
                match name.as_deref() {
                    Some("forking_fn") => {
                        assert_eq!(low, Some(new_fork.start));
                        assert_eq!(high, Some(new_fork.end));
                        saw_forking = true;
                    }
                    Some("untouched_fn") => {
                        assert_eq!(low, Some(new_unt.start));
                        assert_eq!(high, Some(new_unt.end));
                        saw_untouched = true;
                    }
                    Some("dead_fn") => {
                        assert_eq!(low, Some(0));
                        assert_eq!(high, Some(DEAD_TOMBSTONE_LEN));
                        saw_dead = true;
                    }
                    _ => {}
                }
            }
            constants::DW_TAG_variable => {
                if let Some(read::AttributeValue::Exprloc(expr)) =
                    entry.attr_value(constants::DW_AT_location)
                {
                    let mut ops = expr.operations(unit.encoding());
                    if let Some(read::Operation::Address { address }) = ops.next()? {
                        assert_eq!(address, GLOBAL_DATA_ADDR);
                        saw_global_addr = true;
                    }
                }
            }
            constants::DW_TAG_formal_parameter => {
                if let Some(attr) = entry.attr(constants::DW_AT_location) {
                    let offset = match attr.value() {
                        read::AttributeValue::LocationListsRef(off) => Some(off),
                        read::AttributeValue::DebugLocListsIndex(idx) => {
                            Some(dwarf.locations_offset(&unit, idx)?)
                        }
                        _ => None,
                    };
                    if let Some(off) = offset {
                        let mut locs = dwarf.locations(&unit, off)?;
                        let loc = locs.next()?.ok_or("missing loc entry")?;
                        assert_eq!(loc.range.begin, fork_pre);
                        assert_eq!(loc.range.end, fork_post);
                        saw_param_loc = true;
                    }
                }
            }
            _ => {}
        }
    }

    assert!(saw_cu_ranges);
    assert!(saw_forking);
    assert!(saw_untouched);
    assert!(saw_dead);
    assert!(saw_global_addr);
    assert!(saw_param_loc);

    // Optional external verification with `llvm-symbolizer` when present in the environment.
    if let Some(sym_bin) = find_llvm_symbolizer() {
        let tmp_path = env::temp_dir().join(format!(
            "postlink_dwarf_v{version}_{}.wasm",
            std::process::id()
        ));
        fs::write(&tmp_path, &rewritten)?;
        let out = Command::new(&sym_bin)
            .arg("-e")
            .arg(&tmp_path)
            .arg(format!("{fork_pre:#x}"))
            .arg(format!("{fork_post:#x}"))
            .arg(format!("{unt_a:#x}"))
            .arg(format!("{unt_b:#x}"))
            .output()?;
        let _ = fs::remove_file(&tmp_path);
        assert!(
            out.status.success(),
            "llvm-symbolizer failed ({:?}): {}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(text.contains("sample.c:21"), "symbolizer output:\n{text}");
        assert!(text.contains("sample.c:23"), "symbolizer output:\n{text}");
        assert!(text.contains("sample.c:11"), "symbolizer output:\n{text}");
        assert!(text.contains("sample.c:12"), "symbolizer output:\n{text}");
    }

    Ok(())
}

fn find_llvm_symbolizer() -> Option<String> {
    if let Ok(path) = env::var("LLVM_SYMBOLIZER") {
        if !path.is_empty() {
            return Some(path);
        }
    }
    Command::new("llvm-symbolizer")
        .arg("--version")
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|_| "llvm-symbolizer".to_string())
}

#[test]
fn rewrites_dwarf_v4_for_instrumented_and_untouched_functions(
) -> Result<(), Box<dyn std::error::Error>> {
    verify_dwarf_version(4)
}

#[test]
fn rewrites_dwarf_v5_for_instrumented_and_untouched_functions(
) -> Result<(), Box<dyn std::error::Error>> {
    verify_dwarf_version(5)
}
