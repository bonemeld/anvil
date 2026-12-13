//! A small ELF reader: what packaging needs of a Linux program or shared library (whether it is one, its word size,
//! the shared libraries it loads and the name it is loaded by), read from the section headers.

// The file's identification and the values read from it
const MAGIC: &[u8; 4] = b"\x7fELF";
const CLASS_64: u8 = 2;
const DATA_BIG_ENDIAN: u8 = 2;
const TYPE_RELOCATABLE: u16 = 1;
const TYPE_EXECUTABLE: u16 = 2;
const TYPE_SHARED: u16 = 3;
const PROGRAM_INTERPRETER: u32 = 3;
const SECTION_DYNAMIC: u32 = 6;
const DYNAMIC_NEEDED: u64 = 1;
const DYNAMIC_SONAME: u64 = 14;

/// What an ELF file is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ElfKind {
    /// A program: an executable, or a position-independent one (a shared object with an interpreter).
    Program,
    SharedLibrary,
    /// An object file or anything else: not stripped, not a dependency.
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Elf {
    pub kind: ElfKind,
    pub is_64_bit: bool,
    /// DT_NEEDED: the shared libraries it loads, by soname.
    pub needed: Vec<String>,
    /// DT_SONAME: the name its users load it by.
    pub soname: Option<String>,
}

/// One ELF file, or None for anything else (or a file too damaged to read).
pub fn read(bytes: &[u8]) -> Option<Elf> {
    if bytes.len() < 64 || &bytes[..4] != MAGIC {
        return None;
    }
    let reader = Reader {
        bytes,
        is_64_bit: bytes[4] == CLASS_64,
        big_endian: bytes[5] == DATA_BIG_ENDIAN,
    };

    // The header: type, then the program and section header tables
    let file_type = reader.u16(16)?;
    let (program_offset, section_offset) = match reader.is_64_bit {
        true => (reader.u64(32)?, reader.u64(40)?),
        false => (reader.u32(28)? as u64, reader.u32(32)? as u64),
    };
    let header_sizes = if reader.is_64_bit { 54 } else { 42 };
    let program_entry_size = reader.u16(header_sizes)? as u64;
    let program_count = reader.u16(header_sizes + 2)? as u64;
    let section_entry_size = reader.u16(header_sizes + 4)? as u64;
    let section_count = reader.u16(header_sizes + 6)? as u64;

    // An interpreter makes a shared object a program (a PIE)
    let has_interpreter =
        (0..program_count).any(|index| reader.u32((program_offset + index * program_entry_size) as usize) == Some(PROGRAM_INTERPRETER));
    let kind = match file_type {
        TYPE_EXECUTABLE => ElfKind::Program,
        TYPE_SHARED if has_interpreter => ElfKind::Program,
        TYPE_SHARED => ElfKind::SharedLibrary,
        TYPE_RELOCATABLE => ElfKind::Other,
        _ => ElfKind::Other,
    };

    // The dynamic section's entries, their strings in the section it links to
    let mut elf = Elf {
        kind,
        is_64_bit: reader.is_64_bit,
        needed: Vec::new(),
        soname: None,
    };
    for index in 0..section_count {
        let section = reader.section((section_offset + index * section_entry_size) as usize)?;
        if section.kind != SECTION_DYNAMIC {
            continue;
        }
        let strings = reader.section((section_offset + section.link as u64 * section_entry_size) as usize)?;
        let entry_size = if reader.is_64_bit { 16 } else { 8 };
        for entry in 0..section.size / entry_size {
            let at = (section.offset + entry * entry_size) as usize;
            let (tag, value) = match reader.is_64_bit {
                true => (reader.u64(at)?, reader.u64(at + 8)?),
                false => (reader.u32(at)? as u64, reader.u32(at + 4)? as u64),
            };
            match tag {
                0 => break,
                DYNAMIC_NEEDED => elf.needed.push(reader.string((strings.offset + value) as usize)?),
                DYNAMIC_SONAME => elf.soname = Some(reader.string((strings.offset + value) as usize)?),
                _ => {}
            }
        }
    }

    Some(elf)
}

/// A section header's fields packaging reads.
struct Section {
    kind: u32,
    offset: u64,
    size: u64,
    link: u32,
}

struct Reader<'a> {
    bytes: &'a [u8],
    is_64_bit: bool,
    big_endian: bool,
}

impl Reader<'_> {
    fn section(&self, at: usize) -> Option<Section> {
        match self.is_64_bit {
            true => Some(Section {
                kind: self.u32(at + 4)?,
                offset: self.u64(at + 24)?,
                size: self.u64(at + 32)?,
                link: self.u32(at + 40)?,
            }),
            false => Some(Section {
                kind: self.u32(at + 4)?,
                offset: self.u32(at + 16)? as u64,
                size: self.u32(at + 20)? as u64,
                link: self.u32(at + 24)?,
            }),
        }
    }

    fn u16(&self, at: usize) -> Option<u16> {
        let bytes: [u8; 2] = self.bytes.get(at..at + 2)?.try_into().ok()?;
        Some(if self.big_endian {
            u16::from_be_bytes(bytes)
        } else {
            u16::from_le_bytes(bytes)
        })
    }

    fn u32(&self, at: usize) -> Option<u32> {
        let bytes: [u8; 4] = self.bytes.get(at..at + 4)?.try_into().ok()?;
        Some(if self.big_endian {
            u32::from_be_bytes(bytes)
        } else {
            u32::from_le_bytes(bytes)
        })
    }

    fn u64(&self, at: usize) -> Option<u64> {
        let bytes: [u8; 8] = self.bytes.get(at..at + 8)?.try_into().ok()?;
        Some(if self.big_endian {
            u64::from_be_bytes(bytes)
        } else {
            u64::from_le_bytes(bytes)
        })
    }

    fn string(&self, at: usize) -> Option<String> {
        let rest = self.bytes.get(at..)?;
        let end = rest.iter().position(|byte| *byte == 0)?;
        Some(String::from_utf8_lossy(&rest[..end]).into_owned())
    }
}

/// Made-up ELF files for the tests of what reads them.
#[cfg(test)]
pub mod tests_support {
    use super::*;

    /// A 64-bit little-endian shared library (with `interpreter`, a program): its header, one program header, a
    /// dynamic section and its strings.
    pub fn shared_library(needed: &[&str], soname: Option<&str>, interpreter: bool) -> Vec<u8> {
        let mut strings = vec![0u8];
        let mut dynamic = Vec::new();
        for name in needed {
            dynamic.extend((DYNAMIC_NEEDED).to_le_bytes());
            dynamic.extend((strings.len() as u64).to_le_bytes());
            strings.extend(name.as_bytes());
            strings.push(0);
        }
        if let Some(name) = soname {
            dynamic.extend((DYNAMIC_SONAME).to_le_bytes());
            dynamic.extend((strings.len() as u64).to_le_bytes());
            strings.extend(name.as_bytes());
            strings.push(0);
        }
        dynamic.extend([0u8; 16]);

        // Header (64 bytes), a program header (56), the dynamic entries, the strings, then three section headers
        let program_offset = 64u64;
        let dynamic_offset = program_offset + 56;
        let strings_offset = dynamic_offset + dynamic.len() as u64;
        let section_offset = strings_offset + strings.len() as u64;
        let mut bytes = vec![0u8; 64];
        bytes[..4].copy_from_slice(MAGIC);
        bytes[4] = CLASS_64;
        bytes[5] = 1;
        bytes[16..18].copy_from_slice(&TYPE_SHARED.to_le_bytes());
        bytes[32..40].copy_from_slice(&program_offset.to_le_bytes());
        bytes[40..48].copy_from_slice(&section_offset.to_le_bytes());
        bytes[54..56].copy_from_slice(&56u16.to_le_bytes());
        bytes[56..58].copy_from_slice(&1u16.to_le_bytes());
        bytes[58..60].copy_from_slice(&64u16.to_le_bytes());
        bytes[60..62].copy_from_slice(&3u16.to_le_bytes());

        let mut program = vec![0u8; 56];
        let program_type: u32 = if interpreter { PROGRAM_INTERPRETER } else { 1 };
        program[..4].copy_from_slice(&program_type.to_le_bytes());
        bytes.extend(program);
        bytes.extend(&dynamic);
        bytes.extend(&strings);

        // A null section, the dynamic section linking to the strings section
        bytes.extend([0u8; 64]);
        let mut section = vec![0u8; 64];
        section[4..8].copy_from_slice(&SECTION_DYNAMIC.to_le_bytes());
        section[24..32].copy_from_slice(&dynamic_offset.to_le_bytes());
        section[32..40].copy_from_slice(&(dynamic.len() as u64).to_le_bytes());
        section[40..44].copy_from_slice(&2u32.to_le_bytes());
        bytes.extend(section);
        let mut section = vec![0u8; 64];
        section[4..8].copy_from_slice(&3u32.to_le_bytes());
        section[24..32].copy_from_slice(&strings_offset.to_le_bytes());
        section[32..40].copy_from_slice(&(strings.len() as u64).to_le_bytes());
        bytes.extend(section);

        bytes
    }
}

#[cfg(test)]
mod tests {
    use super::tests_support::shared_library;
    use super::*;

    #[test]
    fn reads_needed_libraries_and_the_soname() {
        let library = read(&shared_library(&["libSDL3.so.0", "libc.so.6"], Some("libcore.so.1"), false)).unwrap();
        assert_eq!(library.kind, ElfKind::SharedLibrary);
        assert!(library.is_64_bit);
        assert_eq!(library.needed, ["libSDL3.so.0", "libc.so.6"]);
        assert_eq!(library.soname.as_deref(), Some("libcore.so.1"));

        let program = read(&shared_library(&["libcore.so.1"], None, true)).unwrap();
        assert_eq!(program.kind, ElfKind::Program);
        assert_eq!(program.soname, None);

        assert_eq!(read(b"#!/bin/sh\necho hello, this is no ELF file at all, just text long enough"), None);
        assert_eq!(read(&shared_library(&[], None, false)[..70]), None);
    }
}
