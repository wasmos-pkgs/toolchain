//! DWARF debug-information rewriting after code-section transformation (`M0-21`).
//!
//! WebAssembly DWARF stores code addresses as byte offsets relative to the start of the
//! `Code` section payload. When `postlink` re-encodes the `Code` section (shrinking padded
//! LEB128 immediates, inserting dynamic-call gates, or adding fork unwind/rewind
//! instrumentation), both function boundaries and intra-function instruction offsets shift.
//!
//! During code emission, `postlink` records a [`CodeOffsetMap`] mapping every original
//! function's `[orig_start, orig_end)` and every original operator's code-section offset to
//! its new code-section offset. This module uses `gimli::read` and `gimli::write` to rewrite
//! all DWARF v2–v5 sections (`.debug_info`, `.debug_abbrev`, `.debug_line`, `.debug_line_str`,
//! `.debug_str`, `.debug_str_offsets`, `.debug_addr`, `.debug_ranges`, `.debug_rnglists`,
//! `.debug_loc`, `.debug_loclists`) so `llvm-symbolizer` and debuggers resolve addresses in
//! both untouched and fork-instrumented functions to the exact source file and line.

use std::collections::BTreeMap;

use gimli::constants;
use gimli::read::{self, EndianSlice, Reader};
use gimli::write::{
    self, Address, AttributeValue, ConvertLineSequenceEnd, ConvertUnit, ConvertUnitEntry,
    EndianVec, Location, LocationList, Range, RangeList, Sections,
};
use gimli::{LittleEndian, SectionId};

use crate::PostlinkError;

/// Mapping from original to rewritten code-section offsets for a single defined function.
#[derive(Clone, Debug)]
pub(crate) struct FuncCodeMap {
    pub orig_start: u64,
    pub orig_end: u64,
    pub new_start: u64,
    pub new_end: u64,
    /// Sorted `(orig_code_off, new_code_off)` pairs for original operators in this function.
    pub insts: Vec<(u64, u64)>,
}

/// Whole-module mapping from original to rewritten code-section-relative byte offsets.
#[derive(Clone, Debug, Default)]
pub(crate) struct CodeOffsetMap {
    /// Sorted by `orig_start` (disjoint original function body ranges).
    funcs: Vec<FuncCodeMap>,
}

impl CodeOffsetMap {
    pub(crate) fn new(mut funcs: Vec<FuncCodeMap>) -> Self {
        funcs.sort_by_key(|f| f.orig_start);
        for f in &mut funcs {
            f.insts.sort_by_key(|&(orig, _)| orig);
        }
        Self { funcs }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.funcs.is_empty()
    }

    /// Returns `true` if `addr` lies within an original defined function body.
    pub(crate) fn contains_pc(&self, addr: u64) -> bool {
        self.find_func(addr).is_some()
    }

    /// Find the original function whose `[orig_start, orig_end]` range contains `addr`.
    fn find_func(&self, addr: u64) -> Option<&FuncCodeMap> {
        let idx = self.funcs.partition_point(|f| f.orig_start <= addr);
        let prev = idx.checked_sub(1)?;
        let f = self.funcs.get(prev)?;
        if addr <= f.orig_end {
            Some(f)
        } else {
            None
        }
    }

    /// Map a start or instruction code-section offset to its rewritten offset.
    ///
    /// Out-of-range values (such as DWARF tombstones `0` or `u64::MAX`) are returned unchanged.
    pub(crate) fn map_pc(&self, addr: u64) -> u64 {
        let Some(f) = self.find_func(addr) else {
            return addr;
        };
        if addr == f.orig_start {
            return f.new_start;
        }
        if addr == f.orig_end {
            return f.new_end;
        }
        let pos = f.insts.partition_point(|&(orig, _)| orig <= addr);
        let mapped = match pos.checked_sub(1).and_then(|i| f.insts.get(i)) {
            Some(&(_, new_off)) => new_off,
            None => f.new_start,
        };
        mapped.clamp(f.new_start, f.new_end)
    }

    /// Map an exclusive range end address `[orig_start, orig_end)` to its rewritten end offset.
    pub(crate) fn map_end_pc(&self, orig_start: u64, orig_end: u64) -> u64 {
        // Tombstone / dead-code ranges (e.g. `orig_start == 0` or `u64::MAX`) are left untouched.
        if !self.contains_pc(orig_start) {
            return orig_end;
        }
        let new_start = self.map_pc(orig_start);
        if let Some(f) = self.find_func(orig_end) {
            if orig_end >= f.orig_end {
                return f.new_end.max(new_start);
            }
            // First original operator at or after `orig_end` gives the rewritten exclusive end.
            let pos = f.insts.partition_point(|&(orig, _)| orig < orig_end);
            let mapped = match f.insts.get(pos) {
                Some(&(_, new_off)) => new_off,
                None => f.new_end,
            };
            return mapped.clamp(new_start, f.new_end);
        }
        let idx = self.funcs.partition_point(|f| f.orig_start <= orig_end);
        if let Some(f) = idx.checked_sub(1).and_then(|i| self.funcs.get(i)) {
            return f.new_end.max(new_start);
        }
        orig_end
    }
}

/// Number of bytes required to encode `value` as an unsigned LEB128 integer.
pub(crate) fn uleb128_len(mut value: u64) -> u64 {
    let mut len = 1_u64;
    while value >= 0x80 {
        value >>= 7;
        len = len.saturating_add(1);
    }
    len
}

/// Returns `true` if `name` is a DWARF custom section managed by `postlink`.
pub(crate) fn is_dwarf_section(name: &str) -> bool {
    name.starts_with(".debug_")
}

/// Sections that `gimli::write::Dwarf::write` regenerates from scratch (plus `.debug_aranges`,
/// which is dropped if stale because symbolizers fall back to `.debug_info` / `.debug_ranges`).
fn is_managed_dwarf_section(name: &str) -> bool {
    matches!(
        name,
        ".debug_abbrev"
            | ".debug_addr"
            | ".debug_aranges"
            | ".debug_info"
            | ".debug_line"
            | ".debug_line_str"
            | ".debug_loc"
            | ".debug_loclists"
            | ".debug_ranges"
            | ".debug_rnglists"
            | ".debug_str"
            | ".debug_str_offsets"
    )
}

/// Rewrite all DWARF custom sections in `orig_sections` using `code_map`.
///
/// If there is no `.debug_info` section or `code_map` is empty, returns the original sections
/// unchanged.
pub(crate) fn rewrite_dwarf_sections(
    orig_sections: &BTreeMap<String, Vec<u8>>,
    code_map: &CodeOffsetMap,
) -> Result<Vec<(String, Vec<u8>)>, PostlinkError> {
    if orig_sections.is_empty() {
        return Ok(Vec::new());
    }
    if code_map.is_empty() || !orig_sections.contains_key(".debug_info") {
        return Ok(orig_sections
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect());
    }

    let read_dwarf = read::Dwarf::load(|id: SectionId| -> Result<_, gimli::Error> {
        let bytes = orig_sections.get(id.name()).map_or(&[][..], Vec::as_slice);
        Ok(EndianSlice::new(bytes, LittleEndian))
    })
    .map_err(|e| PostlinkError::Reencode(format!("DWARF load failed: {e}")))?;

    let mut write_dwarf = write::Dwarf::new();
    let mut convert = write_dwarf
        .convert(&read_dwarf)
        .map_err(|e| PostlinkError::Reencode(format!("DWARF convert init failed: {e}")))?;

    while let Some((mut unit, root_entry)) = convert
        .read_unit()
        .map_err(|e| PostlinkError::Reencode(format!("DWARF read_unit failed: {e}")))?
    {
        if let Some(mut convert_program) = unit
            .read_line_program(None, None)
            .map_err(|e| PostlinkError::Reencode(format!("DWARF read_line_program failed: {e}")))?
        {
            while let Some(seq) = convert_program
                .read_sequence()
                .map_err(|e| PostlinkError::Reencode(format!("DWARF read_sequence failed: {e}")))?
            {
                let orig_start = seq.start.unwrap_or(0);
                let live = code_map.contains_pc(orig_start);
                let new_start = if live {
                    code_map.map_pc(orig_start)
                } else {
                    orig_start
                };
                convert_program.begin_sequence(seq.start.map(|_| Address::Constant(new_start)));

                let mut prev_offset = 0_u64;
                for mut row in seq.rows {
                    if live {
                        let orig_pc = orig_start.saturating_add(row.address_offset);
                        let new_pc = code_map.map_pc(orig_pc);
                        let new_off = new_pc.saturating_sub(new_start).max(prev_offset);
                        row.address_offset = new_off;
                        prev_offset = new_off;
                    }
                    convert_program.generate_row(row);
                }

                match seq.end {
                    ConvertLineSequenceEnd::Length(len) => {
                        let end_off = if live {
                            let orig_end = orig_start.saturating_add(len);
                            let new_end = code_map.map_end_pc(orig_start, orig_end);
                            new_end.saturating_sub(new_start).max(prev_offset)
                        } else {
                            len
                        };
                        convert_program.end_sequence(end_off);
                    }
                    ConvertLineSequenceEnd::Address(_) => {}
                }
            }
            let (program, files) = convert_program.program();
            unit.set_line_program(program, files);
        }

        let root_id = unit.unit.root();
        convert_die_attributes(&mut unit, root_id, &root_entry, code_map)?;

        let mut entry = root_entry;
        while let Some(parent_id) = unit
            .read_entry(&mut entry)
            .map_err(|e| PostlinkError::Reencode(format!("DWARF read_entry failed: {e}")))?
        {
            if parent_id.is_none() {
                continue;
            }
            let id = unit.add_entry(parent_id, &entry);
            convert_die_attributes(&mut unit, id, &entry, code_map)?;
        }
    }

    let mut out_sections = Sections::new(EndianVec::new(LittleEndian));
    write_dwarf
        .write(&mut out_sections)
        .map_err(|e| PostlinkError::Reencode(format!("DWARF write failed: {e}")))?;

    let mut result: Vec<(String, Vec<u8>)> = Vec::new();
    let _: Result<(), ()> = out_sections.for_each(|id, data| {
        let bytes = data.slice();
        if !bytes.is_empty() {
            result.push((id.name().to_string(), bytes.to_vec()));
        }
        Ok(())
    });

    // Preserve any unmanaged `.debug_*` sections (e.g. `.debug_frame`, `.debug_pubnames`).
    for (name, bytes) in orig_sections {
        if !is_managed_dwarf_section(name) {
            result.push((name.clone(), bytes.clone()));
        }
    }

    Ok(result)
}

fn identity_address(addr: u64) -> Option<Address> {
    Some(Address::Constant(addr))
}

fn resolve_attr_addr<R: Reader<Offset = usize>>(
    read_unit: read::UnitRef<'_, R>,
    attr: &read::Attribute<R>,
) -> Result<Option<u64>, PostlinkError> {
    match attr.value() {
        read::AttributeValue::Addr(v) => Ok(Some(v)),
        read::AttributeValue::DebugAddrIndex(idx) => {
            let v = read_unit
                .address(idx)
                .map_err(|e| PostlinkError::Reencode(format!("DWARF address index failed: {e}")))?;
            Ok(Some(v))
        }
        _ => Ok(None),
    }
}

fn convert_die_attributes<R: Reader<Offset = usize>>(
    unit: &mut ConvertUnit<'_, R>,
    id: write::UnitEntryId,
    entry: &ConvertUnitEntry<'_, R>,
    code_map: &CodeOffsetMap,
) -> Result<(), PostlinkError> {
    // Capture `DW_AT_low_pc` up front so `DW_AT_high_pc` offset forms can resolve their
    // original `[low_pc, low_pc + len)` span regardless of attribute order.
    let mut orig_low_pc: Option<u64> = None;
    for attr in &entry.attrs {
        if attr.name() == constants::DW_AT_low_pc {
            orig_low_pc = resolve_attr_addr(entry.read_unit, attr)?;
            break;
        }
    }

    for attr in &entry.attrs {
        let name = attr.name();
        if name == constants::DW_AT_GNU_locviews {
            continue;
        }

        let value = match name {
            constants::DW_AT_low_pc
            | constants::DW_AT_entry_pc
            | constants::DW_AT_call_pc
            | constants::DW_AT_call_return_pc => {
                if let Some(addr) = resolve_attr_addr(entry.read_unit, attr)? {
                    AttributeValue::Address(Address::Constant(code_map.map_pc(addr)))
                } else {
                    unit.convert_attribute_value(entry.read_unit, attr, &identity_address)
                        .map_err(|e| {
                            PostlinkError::Reencode(format!("DWARF attr {name} failed: {e}"))
                        })?
                }
            }
            constants::DW_AT_high_pc => {
                if let Some(hi_addr) = resolve_attr_addr(entry.read_unit, attr)? {
                    let start = orig_low_pc.unwrap_or(hi_addr);
                    let new_hi = code_map.map_end_pc(start, hi_addr);
                    AttributeValue::Address(Address::Constant(new_hi))
                } else if let (Some(lo), Some(len)) = (orig_low_pc, attr.udata_value()) {
                    let new_lo = code_map.map_pc(lo);
                    let new_hi = code_map.map_end_pc(lo, lo.saturating_add(len));
                    AttributeValue::Udata(new_hi.saturating_sub(new_lo))
                } else {
                    unit.convert_attribute_value(entry.read_unit, attr, &identity_address)
                        .map_err(|e| {
                            PostlinkError::Reencode(format!("DWARF attr {name} failed: {e}"))
                        })?
                }
            }
            _ => match attr.value() {
                read::AttributeValue::RangeListsRef(raw_offset) => {
                    let offset = entry.read_unit.ranges_offset_from_raw(raw_offset);
                    let rl = remap_range_list(entry.read_unit, offset, code_map)?;
                    AttributeValue::RangeListRef(unit.unit.ranges.add(rl))
                }
                read::AttributeValue::DebugRngListsIndex(index) => {
                    let offset = entry.read_unit.ranges_offset(index).map_err(|e| {
                        PostlinkError::Reencode(format!("DWARF rnglists index failed: {e}"))
                    })?;
                    let rl = remap_range_list(entry.read_unit, offset, code_map)?;
                    AttributeValue::RangeListRef(unit.unit.ranges.add(rl))
                }
                read::AttributeValue::LocationListsRef(offset) => {
                    let ll = remap_location_list(unit, entry.read_unit, offset, code_map)?;
                    AttributeValue::LocationListRef(unit.unit.locations.add(ll))
                }
                read::AttributeValue::DebugLocListsIndex(index) => {
                    let offset = entry.read_unit.locations_offset(index).map_err(|e| {
                        PostlinkError::Reencode(format!("DWARF loclists index failed: {e}"))
                    })?;
                    let ll = remap_location_list(unit, entry.read_unit, offset, code_map)?;
                    AttributeValue::LocationListRef(unit.unit.locations.add(ll))
                }
                _ => unit
                    .convert_attribute_value(entry.read_unit, attr, &identity_address)
                    .map_err(|e| {
                        PostlinkError::Reencode(format!("DWARF attr {name} failed: {e}"))
                    })?,
            },
        };

        unit.unit.get_mut(id).set(name, value);
    }

    Ok(())
}

fn remap_range_list<R: Reader<Offset = usize>>(
    read_unit: read::UnitRef<'_, R>,
    offset: gimli::RangeListsOffset<usize>,
    code_map: &CodeOffsetMap,
) -> Result<RangeList, PostlinkError> {
    let mut iter = read_unit
        .ranges(offset)
        .map_err(|e| PostlinkError::Reencode(format!("DWARF ranges failed: {e}")))?;
    let mut out = Vec::new();
    while let Some(r) = iter
        .next()
        .map_err(|e| PostlinkError::Reencode(format!("DWARF range next failed: {e}")))?
    {
        let new_begin = code_map.map_pc(r.begin);
        let new_end = code_map.map_end_pc(r.begin, r.end);
        let length = new_end.saturating_sub(new_begin);
        if length > 0 || r.begin == r.end {
            out.push(Range::StartLength {
                begin: Address::Constant(new_begin),
                length,
            });
        }
    }
    Ok(RangeList(out))
}

fn remap_location_list<R: Reader<Offset = usize>>(
    unit: &ConvertUnit<'_, R>,
    read_unit: read::UnitRef<'_, R>,
    offset: gimli::LocationListsOffset<usize>,
    code_map: &CodeOffsetMap,
) -> Result<LocationList, PostlinkError> {
    let mut iter = read_unit
        .locations(offset)
        .map_err(|e| PostlinkError::Reencode(format!("DWARF locations failed: {e}")))?;
    let mut out = Vec::new();
    while let Some(loc) = iter
        .next()
        .map_err(|e| PostlinkError::Reencode(format!("DWARF location next failed: {e}")))?
    {
        let new_begin = code_map.map_pc(loc.range.begin);
        let new_end = code_map.map_end_pc(loc.range.begin, loc.range.end);
        let length = new_end.saturating_sub(new_begin);
        let data = unit
            .convert_expression(read_unit, loc.data, &identity_address)
            .map_err(|e| PostlinkError::Reencode(format!("DWARF loc expr failed: {e}")))?;
        out.push(Location::StartLength {
            begin: Address::Constant(new_begin),
            length,
            data,
        });
    }
    Ok(LocationList(out))
}

#[cfg(test)]
mod tests {
    use super::{uleb128_len, CodeOffsetMap, FuncCodeMap};

    #[test]
    fn uleb128_lengths() {
        assert_eq!(uleb128_len(0), 1);
        assert_eq!(uleb128_len(127), 1);
        assert_eq!(uleb128_len(128), 2);
        assert_eq!(uleb128_len(16_383), 2);
        assert_eq!(uleb128_len(16_384), 3);
    }

    #[test]
    fn code_offset_map_handles_functions_instructions_and_tombstones() {
        let map = CodeOffsetMap::new(vec![
            FuncCodeMap {
                orig_start: 0x10,
                orig_end: 0x30,
                new_start: 0x100,
                new_end: 0x200,
                insts: vec![(0x12, 0x120), (0x18, 0x150), (0x24, 0x1c0)],
            },
            FuncCodeMap {
                orig_start: 0x32,
                orig_end: 0x50,
                new_start: 0x202,
                new_end: 0x218,
                insts: vec![(0x34, 0x204), (0x40, 0x210)],
            },
        ]);

        // Function boundaries and intra-function instruction lookups.
        assert_eq!(map.map_pc(0x10), 0x100);
        assert_eq!(map.map_pc(0x12), 0x120);
        assert_eq!(map.map_pc(0x15), 0x120); // mid-instruction maps to containing operator
        assert_eq!(map.map_pc(0x18), 0x150);
        assert_eq!(map.map_pc(0x30), 0x200);
        assert_eq!(map.map_pc(0x32), 0x202);
        assert_eq!(map.map_pc(0x40), 0x210);
        assert_eq!(map.map_pc(0x50), 0x218);

        // Exclusive range ends.
        assert_eq!(map.map_end_pc(0x10, 0x30), 0x200);
        assert_eq!(map.map_end_pc(0x12, 0x18), 0x150);
        assert_eq!(map.map_end_pc(0x12, 0x20), 0x1c0);
        assert_eq!(map.map_end_pc(0x10, 0x50), 0x218);

        // Tombstones / out-of-range PCs are preserved unchanged.
        assert!(!map.contains_pc(0));
        assert!(!map.contains_pc(u64::MAX));
        assert_eq!(map.map_pc(0), 0);
        assert_eq!(map.map_end_pc(0, 0x20), 0x20);
        assert_eq!(map.map_pc(u64::MAX), u64::MAX);
    }
}
