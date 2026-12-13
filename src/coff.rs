//! `export-all`: the module-definition file that exports every symbol of a Windows DLL, as CMake's
//! WINDOWS_EXPORT_ALL_SYMBOLS writes it (`cmake -E __create_def`, Source/bindexplib.cxx). It reads the symbol tables of
//! COFF objects (and `/bigobj` ones), of the objects in static libraries linked whole, and merges .def files listed
//! with the sources.

use anyhow::{bail, Context, Result};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

// Machines whose symbols differ: i386 decorates C names with `_`; ARM64EC objects carry thunks
const MACHINE_I386: u16 = 0x14c;
const MACHINE_ARM64EC: u16 = 0xa641;

// Symbol types and storage class (IMAGE_SYM_*)
const TYPE_FUNCTION: u16 = 0x20;
const CLASS_EXTERNAL: u8 = 2;

// Section characteristics (IMAGE_SCN_MEM_*)
const SECTION_EXECUTE: u32 = 0x2000_0000;
const SECTION_READ: u32 = 0x4000_0000;
const SECTION_WRITE: u32 = 0x8000_0000;

// The sizes of a section header, and of a COFF and a bigobj header
const SECTION_HEADER_SIZE: usize = 40;
const HEADER_SIZE: usize = 20;
const BIGOBJ_HEADER_SIZE: usize = 56;

// The class ID of a /bigobj object's ANON_OBJECT_HEADER_BIGOBJ ({D1BAA1C7-BAEE-4ba9-AF20-FAF66AA4DCB8})
const BIGOBJ_CLASS_ID: [u8; 16] = [
    0xc7, 0xa1, 0xba, 0xd1, 0xee, 0xba, 0xa9, 0x4b, 0xaf, 0x20, 0xfa, 0xf6, 0x6a, 0xa4, 0xdc, 0xb8,
];

/// What a DLL exports: functions (and vftables), and data symbols, which the .def marks DATA.
#[derive(Default, Debug)]
pub struct Exports {
    pub functions: BTreeSet<String>,
    pub data: BTreeSet<String>,
}

/// The layout of one object's symbol table.
struct Layout {
    machine: u16,
    sections: usize,
    section_headers: usize,
    symbols: usize,
    symbol_count: usize,
    symbol_size: usize,
}

/// Writes the .def file exporting every symbol of `inputs`: objects, static libraries and .def files.
pub fn write_definition_file(inputs: &[PathBuf], output: &Path) -> Result<()> {
    let mut exports = Exports::default();
    for input in inputs {
        exports.add_file(input)?;
    }

    std::fs::write(output, exports.text()).with_context(|| format!("writing {}", output.display()))
}

impl Exports {
    /// Adds what one input exports: a .def file's lines, a static library's objects, or an object's symbols.
    pub fn add_file(&mut self, file: &Path) -> Result<()> {
        let bytes = std::fs::read(file).with_context(|| format!("reading {}", file.display()))?;
        let is_definition = file.extension().is_some_and(|extension| extension.eq_ignore_ascii_case("def"));
        if is_definition {
            self.add_definitions(&String::from_utf8_lossy(&bytes));
            return Ok(());
        }

        // A static library: its objects, leaving out its symbol tables and import members
        if bytes.starts_with(b"!<arch>\n") {
            for (name, member) in crate::find_module::archive_members(&bytes) {
                if matches!(name.as_str(), "/" | "//" | "/SYM64/") {
                    continue;
                }
                self.add_object(member, true)
                    .with_context(|| format!("{}: member {name}", file.display()))?;
            }
            return Ok(());
        }

        self.add_object(&bytes, false).with_context(|| file.display().to_string())
    }

    /// Adds the lines of a module-definition file (its EXPORTS entries), as CMake merges .def sources.
    pub fn add_definitions(&mut self, text: &str) {
        for line in text.lines() {
            let line = line.trim();
            let heading = ["LIBRARY", "EXPORTS", "NAME"].iter().any(|word| line.starts_with(word));
            if line.is_empty() || line.starts_with(';') || heading {
                continue;
            }

            match line.strip_suffix("DATA").filter(|rest| rest.ends_with([' ', '\t'])) {
                Some(rest) => self.data.insert(rest.trim().to_string()),
                None => self.functions.insert(line.to_string()),
            };
        }
    }

    /// Adds the external symbols an object defines. In a static library, a member that is no COFF object (an import
    /// member, a resource) is skipped; alone, it is an error.
    pub fn add_object(&mut self, bytes: &[u8], in_library: bool) -> Result<()> {
        let layout = match layout(bytes)? {
            Some(layout) => layout,
            None if in_library => return Ok(()),
            None => bail!("not a COFF object, which export-all reads (an MSVC or clang-cl object)"),
        };

        // The string table follows the symbols
        let strings = layout.symbols + layout.symbol_count * layout.symbol_size;
        let mut index = 0;
        while index < layout.symbol_count {
            let at = layout.symbols + index * layout.symbol_size;
            let symbol = bytes
                .get(at..at + layout.symbol_size)
                .context("the symbol table runs past the end of the file")?;
            let auxiliary = symbol[layout.symbol_size - 1] as usize;
            index += 1 + auxiliary;

            // The section number is 16 bits wide in a COFF object, 32 in a bigobj one
            let (section, kind, class) = match layout.symbol_size {
                18 => (i16::from_le_bytes([symbol[12], symbol[13]]) as i32, u16_at(symbol, 14), symbol[16]),
                _ => (
                    i32::from_le_bytes([symbol[12], symbol[13], symbol[14], symbol[15]]),
                    u16_at(symbol, 16),
                    symbol[18],
                ),
            };
            if section <= 0 || section as usize > layout.sections || !(kind == TYPE_FUNCTION || kind == 0) || class != CLASS_EXTERNAL {
                continue;
            }

            let Some(name) = symbol_name(bytes, symbol, strings, layout.machine) else {
                continue;
            };
            if !exported(&name, layout.machine) {
                continue;
            }

            // Writable data is DATA; read-only constants are left out; code, functions and vftables are exported
            let header = layout.section_headers + (section as usize - 1) * SECTION_HEADER_SIZE;
            let characteristics = bytes.get(header + 36..header + 40).map_or(0, |field| u32_at(field, 0));
            if kind == 0 && characteristics & SECTION_WRITE != 0 {
                self.data.insert(name);
            } else if kind != 0 || characteristics & SECTION_READ == 0 || characteristics & SECTION_EXECUTE != 0 || name.starts_with("??_7") {
                self.functions.insert(name);
            }
        }

        Ok(())
    }

    /// The module-definition file, as CMake writes it: data symbols first.
    pub fn text(&self) -> String {
        let mut text = String::from("EXPORTS \n");
        for symbol in &self.data {
            text.push_str(&format!("\t{symbol} \t DATA\n"));
        }
        for symbol in &self.functions {
            text.push_str(&format!("\t{symbol}\n"));
        }

        text
    }
}

/// Where an object's sections and symbols are, or None for what is no COFF object (an import member). An LTO
/// object, whose code is not compiled yet, is an error: it has no symbol table to read.
fn layout(bytes: &[u8]) -> Result<Option<Layout>> {
    const LTO: &str = "an object compiled for link-time optimization (-flto, /GL) has no symbol table export-all can read: \
                       turn LTO off for this target, or export its API with __declspec(dllexport)";
    if bytes.starts_with(b"BC\xc0\xde") || bytes.starts_with(&[0xde, 0xc0, 0x17, 0x0b]) {
        bail!("{LTO}");
    }
    if bytes.len() < HEADER_SIZE {
        return Ok(None);
    }

    // An anonymous object: a bigobj one, an import member (version 0) or MSVC's /GL object
    let (first, second) = (u16_at(bytes, 0), u16_at(bytes, 2));
    if first == 0 && second == 0xffff {
        let version = u16_at(bytes, 4);
        if version == 0 {
            return Ok(None);
        }
        if version < 2 || bytes.len() < BIGOBJ_HEADER_SIZE || bytes[12..28] != BIGOBJ_CLASS_ID {
            bail!("{LTO}");
        }

        let layout = Layout {
            machine: u16_at(bytes, 6),
            sections: u32_at(bytes, 44) as usize,
            section_headers: BIGOBJ_HEADER_SIZE,
            symbols: u32_at(bytes, 48) as usize,
            symbol_count: u32_at(bytes, 52) as usize,
            symbol_size: 20,
        };
        return Ok(Some(layout));
    }

    // A COFF object: a known machine, and its symbol table inside the file
    let machine = first;
    let known = matches!(machine, MACHINE_I386 | MACHINE_ARM64EC | 0x8664 | 0xaa64 | 0x1c4 | 0x1c0);
    let layout = Layout {
        machine,
        sections: second as usize,
        section_headers: HEADER_SIZE + u16_at(bytes, 16) as usize,
        symbols: u32_at(bytes, 8) as usize,
        symbol_count: u32_at(bytes, 12) as usize,
        symbol_size: 18,
    };
    if !known || layout.symbols > bytes.len() {
        return Ok(None);
    }

    Ok(Some(layout))
}

/// A symbol's name as the .def gives it: its short name or one in the string table, without leading spaces, a cdecl
/// symbol's `@` suffix, or i386's leading `_`.
fn symbol_name(bytes: &[u8], symbol: &[u8], strings: usize, machine: u16) -> Option<String> {
    let raw = match u32_at(symbol, 0) {
        0 => {
            let start = strings + u32_at(symbol, 4) as usize;
            let rest = bytes.get(start..)?;
            &rest[..rest.iter().position(|byte| *byte == 0).unwrap_or(rest.len())]
        }
        _ => &symbol[..symbol[..8].iter().position(|byte| *byte == 0).unwrap_or(8)],
    };
    let mut name = String::from_utf8_lossy(raw).trim_start().to_string();

    if name.starts_with('_') {
        if let Some(at) = name.find('@') {
            name.truncate(at);
        }
    }
    if machine == MACHINE_I386 {
        if let Some(rest) = name.strip_prefix('_') {
            name = rest.to_string();
        }
    }

    Some(name)
}

/// Whether CMake exports a symbol of this name: not a deleting destructor (??_G, ??_E), a name with a dot, managed
/// code's, an operator-only name, or an ARM64EC thunk.
fn exported(name: &str, machine: u16) -> bool {
    let operator_only = name.chars().all(|character| "=<>+-*/%,?|~!^&[]()".contains(character));
    let deleting_destructor = name.starts_with("??_G") || name.starts_with("??_E");
    let managed = matches!(name, "__t2m" | "__m2mep" | "__mep") || name.contains("$$F") || name.contains("$$J");
    let thunk = machine == MACHINE_ARM64EC
        && ["$ientry_thunk", "$entry_thunk", "$iexit_thunk", "$exit_thunk"]
            .iter()
            .any(|thunk| name.contains(thunk));

    !name.is_empty() && !operator_only && !deleting_destructor && !name.contains('.') && !managed && !thunk
}

fn u16_at(bytes: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes([bytes[offset], bytes[offset + 1]])
}

fn u32_at(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes([bytes[offset], bytes[offset + 1], bytes[offset + 2], bytes[offset + 3]])
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A symbol: name, section (1-based, 0 undefined), type, storage class.
    type Symbol<'a> = (&'a str, i32, u16, u8);

    /// An object for `machine` with sections of these characteristics and these symbols; bigobj when asked.
    fn object(machine: u16, sections: &[u32], symbols: &[Symbol], bigobj: bool) -> Vec<u8> {
        let header_size = if bigobj { BIGOBJ_HEADER_SIZE } else { HEADER_SIZE };
        let symbol_size = if bigobj { 20 } else { 18 };
        let symbol_table = header_size + sections.len() * SECTION_HEADER_SIZE;

        // The header
        let mut bytes = vec![0u8; header_size];
        if bigobj {
            bytes[2..4].copy_from_slice(&0xffffu16.to_le_bytes());
            bytes[4..6].copy_from_slice(&2u16.to_le_bytes());
            bytes[6..8].copy_from_slice(&machine.to_le_bytes());
            bytes[12..28].copy_from_slice(&BIGOBJ_CLASS_ID);
            bytes[44..48].copy_from_slice(&(sections.len() as u32).to_le_bytes());
            bytes[48..52].copy_from_slice(&(symbol_table as u32).to_le_bytes());
            bytes[52..56].copy_from_slice(&(symbols.len() as u32).to_le_bytes());
        } else {
            bytes[0..2].copy_from_slice(&machine.to_le_bytes());
            bytes[2..4].copy_from_slice(&(sections.len() as u16).to_le_bytes());
            bytes[8..12].copy_from_slice(&(symbol_table as u32).to_le_bytes());
            bytes[12..16].copy_from_slice(&(symbols.len() as u32).to_le_bytes());
        }

        // The section headers
        for characteristics in sections {
            let mut header = vec![0u8; SECTION_HEADER_SIZE];
            header[36..40].copy_from_slice(&characteristics.to_le_bytes());
            bytes.extend(header);
        }

        // The symbols, long names in the string table
        let mut strings = vec![0u8; 4];
        for (name, section, kind, class) in symbols {
            let mut entry = vec![0u8; symbol_size];
            if name.len() <= 8 {
                entry[..name.len()].copy_from_slice(name.as_bytes());
            } else {
                entry[4..8].copy_from_slice(&(strings.len() as u32).to_le_bytes());
                strings.extend(name.as_bytes());
                strings.push(0);
            }
            if bigobj {
                entry[12..16].copy_from_slice(&section.to_le_bytes());
                entry[16..18].copy_from_slice(&kind.to_le_bytes());
                entry[18] = *class;
            } else {
                entry[12..14].copy_from_slice(&(*section as i16).to_le_bytes());
                entry[14..16].copy_from_slice(&kind.to_le_bytes());
                entry[16] = *class;
            }
            bytes.extend(entry);
        }
        let length = strings.len() as u32;
        strings[..4].copy_from_slice(&length.to_le_bytes());
        bytes.extend(strings);

        bytes
    }

    const CODE: u32 = SECTION_EXECUTE | SECTION_READ;
    const DATA: u32 = SECTION_READ | SECTION_WRITE;
    const CONSTANTS: u32 = SECTION_READ;

    fn symbols() -> Vec<Symbol<'static>> {
        vec![
            ("?area@Shape@@QEBAHXZ", 1, TYPE_FUNCTION, CLASS_EXTERNAL),
            ("plain_c", 1, TYPE_FUNCTION, CLASS_EXTERNAL),
            ("shape_count", 2, 0, CLASS_EXTERNAL),
            ("__real@3ff0000000000000", 3, 0, CLASS_EXTERNAL),
            ("??_7Shape@@6B@", 3, 0, CLASS_EXTERNAL),
            ("??_GShape@@UEAAPEAXI@Z", 1, TYPE_FUNCTION, CLASS_EXTERNAL),
            ("helper.cold", 1, TYPE_FUNCTION, CLASS_EXTERNAL),
            ("static_one", 1, TYPE_FUNCTION, 3),
            ("imported", 0, TYPE_FUNCTION, CLASS_EXTERNAL),
            ("__mep", 1, TYPE_FUNCTION, CLASS_EXTERNAL),
        ]
    }

    #[test]
    fn exports_functions_vftables_and_writable_data_as_cmake_does() {
        for bigobj in [false, true] {
            let mut exports = Exports::default();
            exports
                .add_object(&object(0x8664, &[CODE, DATA, CONSTANTS], &symbols(), bigobj), false)
                .unwrap();

            assert_eq!(
                exports.text(),
                "EXPORTS \n\tshape_count \t DATA\n\t??_7Shape@@6B@\n\t?area@Shape@@QEBAHXZ\n\tplain_c\n",
                "bigobj: {bigobj}"
            );
        }
    }

    #[test]
    fn i386_names_lose_their_decoration() {
        let symbols = [
            ("_cdecl_function", 1, TYPE_FUNCTION, CLASS_EXTERNAL),
            ("_stdcall_function@8", 1, TYPE_FUNCTION, CLASS_EXTERNAL),
        ];
        let mut exports = Exports::default();
        exports.add_object(&object(MACHINE_I386, &[CODE], &symbols, false), false).unwrap();

        let functions: Vec<&str> = exports.functions.iter().map(String::as_str).collect();
        assert_eq!(functions, ["cdecl_function", "stdcall_function"]);
    }

    #[test]
    fn arm64ec_thunks_are_left_out() {
        let symbols = [
            ("function", 1, TYPE_FUNCTION, CLASS_EXTERNAL),
            ("function$exit_thunk", 1, TYPE_FUNCTION, CLASS_EXTERNAL),
        ];
        let mut exports = Exports::default();
        exports.add_object(&object(MACHINE_ARM64EC, &[CODE], &symbols, false), false).unwrap();

        assert_eq!(exports.functions.iter().collect::<Vec<_>>(), ["function"]);
    }

    #[test]
    fn definition_files_merge_and_lto_objects_are_refused() {
        let mut exports = Exports::default();
        exports.add_definitions("LIBRARY shapes\nEXPORTS\n  ; a comment\n  legacy_entry @3\n  table_size DATA\n");
        assert_eq!(exports.text(), "EXPORTS \n\ttable_size \t DATA\n\tlegacy_entry @3\n");

        let error = exports.add_object(b"BC\xc0\xde\x35\x14\x00\x00", false).unwrap_err();
        assert!(format!("{error:#}").contains("link-time optimization"), "{error:#}");

        let error = exports.add_object(b"not an object at all", false).unwrap_err();
        assert!(format!("{error:#}").contains("not a COFF object"), "{error:#}");
    }

    #[test]
    fn library_members_that_are_no_objects_are_skipped() {
        let mut import_member = vec![0u8; 20];
        import_member[2..4].copy_from_slice(&0xffffu16.to_le_bytes());

        let mut exports = Exports::default();
        exports.add_object(&import_member, true).unwrap();
        exports.add_object(b"a resource, say", true).unwrap();
        assert!(exports.functions.is_empty() && exports.data.is_empty());
    }
}
