//! Tar archives (ustar, with pax records for names ustar cannot hold), gzip- or xz-compressed: the archives, and the
//! members of a deb.

use super::{tree, Body, Entry};
use anyhow::{bail, Result};
use std::io::Write;

const BLOCK: usize = 512;

// ustar's type flags
const TYPE_FILE: u8 = b'0';
const TYPE_LINK: u8 = b'2';
const TYPE_FOLDER: u8 = b'5';
const TYPE_PAX: u8 = b'x';

/// Who owns the entries, by name (ids are always 0), and whether shared libraries lose their executable bit.
pub struct Owner {
    pub name: &'static str,
    pub libraries_plain: bool,
}

impl Owner {
    /// An archive's: no owner names, so extracting gives the files to whoever extracts them.
    pub fn archive() -> Owner {
        Owner {
            name: "",
            libraries_plain: false,
        }
    }

    /// A deb's: root's, and libraries 0644 as Debian's policy has them.
    pub fn debian() -> Owner {
        Owner {
            name: "root",
            libraries_plain: true,
        }
    }
}

/// A tar of the entries under `root` (a prefix ending in `/`, or ""), with a folder entry for each folder, sorted.
pub fn write(entries: &[Entry], root: &str, epoch: u64, owner: &Owner) -> Result<Vec<u8>> {
    let mut archive = Vec::new();
    for (path, body) in tree(entries, root) {
        match body {
            None => append(&mut archive, &format!("{path}/"), TYPE_FOLDER, 0o755, &[], "", epoch, owner)?,
            Some(Body::File { bytes, kind }) => append(&mut archive, &path, TYPE_FILE, kind.mode(owner.libraries_plain), bytes, "", epoch, owner)?,
            Some(Body::Link(target)) => append(&mut archive, &path, TYPE_LINK, 0o777, &[], target, epoch, owner)?,
        }
    }
    archive.extend([0u8; BLOCK * 2]);

    Ok(archive)
}

/// One entry, after a pax record when its name or link does not fit ustar's fields.
#[allow(clippy::too_many_arguments)]
pub fn append(archive: &mut Vec<u8>, path: &str, kind: u8, mode: u32, bytes: &[u8], link: &str, epoch: u64, owner: &Owner) -> Result<()> {
    let split = split_name(path);
    if split.is_none() || link.len() > 100 {
        let mut records = String::new();
        if split.is_none() {
            records.push_str(&pax_record("path", path));
        }
        if link.len() > 100 {
            records.push_str(&pax_record("linkpath", link));
        }
        let base = path.trim_end_matches('/').rsplit('/').next().unwrap_or("entry");
        let pax_name: String = format!("PaxHeaders/{base}").chars().take(99).collect();
        append(archive, &pax_name, TYPE_PAX, 0o644, records.as_bytes(), "", epoch, owner)?;
    }
    let fallback = &path[(path.len().saturating_sub(99)..path.len())
        .find(|index| path.is_char_boundary(*index))
        .unwrap_or(0)..];
    let (prefix, name) = split.unwrap_or(("", fallback));

    // The header, its checksum over its bytes with the checksum field as spaces
    let mut header = [0u8; BLOCK];
    put(&mut header[0..100], name.as_bytes());
    put(&mut header[100..108], format!("{mode:07o}").as_bytes());
    put(&mut header[108..116], b"0000000");
    put(&mut header[116..124], b"0000000");
    put(&mut header[124..136], octal(bytes.len() as u64, 11)?.as_bytes());
    put(&mut header[136..148], octal(epoch, 11)?.as_bytes());
    header[148..156].copy_from_slice(b"        ");
    header[156] = kind;
    put(&mut header[157..257], &link.as_bytes()[..link.len().min(100)]);
    put(&mut header[257..263], b"ustar\0");
    put(&mut header[263..265], b"00");
    put(&mut header[265..297], owner.name.as_bytes());
    put(&mut header[297..329], owner.name.as_bytes());
    put(&mut header[329..337], b"0000000");
    put(&mut header[337..345], b"0000000");
    put(&mut header[345..500], prefix.as_bytes());
    let checksum: u32 = header.iter().map(|byte| *byte as u32).sum();
    put(&mut header[148..156], format!("{checksum:06o}\0 ").as_bytes());

    archive.extend(header);
    archive.extend(bytes);
    archive.resize(archive.len().div_ceil(BLOCK) * BLOCK, 0);

    Ok(())
}

/// gzip with no file name and time 0, so the same tar compresses to the same bytes.
pub fn gzip(bytes: &[u8]) -> Result<Vec<u8>> {
    let mut encoder = flate2::GzBuilder::new().mtime(0).write(Vec::new(), flate2::Compression::best());
    encoder.write_all(bytes)?;

    Ok(encoder.finish()?)
}

/// xz at preset 6 (xz's default), with a CRC-64 check.
pub fn xz(bytes: &[u8]) -> Result<Vec<u8>> {
    let options = lzma_rust2::XzOptions::with_preset(6);
    let mut encoder = lzma_rust2::XzWriter::new(Vec::new(), options)?;
    encoder.write_all(bytes)?;

    Ok(encoder.finish()?)
}

/// A name as ustar holds it: `(prefix, name)` split at a slash, the name at most 100 bytes and the prefix 155; None
/// when it cannot be.
fn split_name(path: &str) -> Option<(&str, &str)> {
    if path.len() <= 100 {
        return Some(("", path));
    }

    let trimmed = path.trim_end_matches('/');
    let candidates = trimmed.char_indices().filter(|(_, character)| *character == '/').map(|(index, _)| index);
    for index in candidates {
        let (prefix, name) = (&path[..index], &path[index + 1..]);
        if prefix.len() <= 155 && name.len() <= 100 && !name.is_empty() {
            return Some((prefix, name));
        }
    }

    None
}

/// `<length> <key>=<value>\n`, the length counting itself.
fn pax_record(key: &str, value: &str) -> String {
    let body = format!(" {key}={value}\n");
    let mut length = body.len() + 1;
    while format!("{length}{body}").len() != length {
        length += 1;
    }

    format!("{length}{body}")
}

/// A number as `width` octal digits.
fn octal(number: u64, width: usize) -> Result<String> {
    let text = format!("{number:0width$o}");
    if text.len() > width {
        bail!("a file of {number} bytes is too big for a tar archive");
    }

    Ok(text)
}

fn put(field: &mut [u8], bytes: &[u8]) {
    field[..bytes.len()].copy_from_slice(bytes);
}

#[cfg(test)]
pub mod tests {
    use super::super::FileKind;
    use super::*;

    /// A tar's entries: (path, type flag, mode, content, link), names from pax records too.
    pub fn read(archive: &[u8]) -> Vec<(String, u8, u32, Vec<u8>, String)> {
        let mut entries = Vec::new();
        let mut at = 0;
        let mut pax_path = None;
        while at + BLOCK <= archive.len() && archive[at] != 0 {
            let header = &archive[at..at + BLOCK];
            let field = |range: std::ops::Range<usize>| {
                let bytes = &header[range];
                let end = bytes.iter().position(|byte| *byte == 0).unwrap_or(bytes.len());
                String::from_utf8_lossy(&bytes[..end]).into_owned()
            };
            let size = u64::from_str_radix(field(124..136).trim(), 8).unwrap() as usize;
            let content = archive[at + BLOCK..at + BLOCK + size].to_vec();
            at += BLOCK + size.div_ceil(BLOCK) * BLOCK;

            let checksum: u32 = header
                .iter()
                .enumerate()
                .map(|(index, byte)| if (148..156).contains(&index) { 32 } else { *byte as u32 })
                .sum();
            assert_eq!(u32::from_str_radix(field(148..154).trim(), 8).unwrap(), checksum);
            if header[156] == TYPE_PAX {
                let text = String::from_utf8(content).unwrap();
                pax_path = text.lines().find_map(|line| line.split_once(" path=").map(|(_, path)| path.to_string()));
                continue;
            }
            let prefix = field(345..500);
            let name = match pax_path.take() {
                Some(path) => path,
                None if prefix.is_empty() => field(0..100),
                None => format!("{prefix}/{}", field(0..100)),
            };
            let mode = u32::from_str_radix(field(100..108).trim(), 8).unwrap();
            entries.push((name, header[156], mode, content, field(157..257)));
        }
        entries
    }

    #[test]
    fn archives_list_folders_files_and_links() {
        let long = format!("share/{}/readme.txt", "deep".repeat(40));
        let entries = vec![
            super::super::tests::file("bin/game", "program", FileKind::Program),
            super::super::tests::file(&long, "text", FileKind::Data),
            Entry {
                path: "lib/libcore.so".into(),
                body: Body::Link("libcore.so.1".into()),
            },
            super::super::tests::file("lib/libcore.so.1", "library", FileKind::Library),
        ];
        let archive = write(&entries, "game-1.0/", 1_700_000_000, &Owner::archive()).unwrap();
        let read = read(&archive);
        let names: Vec<&str> = read.iter().map(|entry| entry.0.as_str()).collect();
        assert_eq!(names[..3], ["game-1.0/", "game-1.0/bin/", "game-1.0/bin/game"]);
        assert!(names.contains(&format!("game-1.0/{long}").as_str()), "{names:?}");
        let game = read.iter().find(|entry| entry.0 == "game-1.0/bin/game").unwrap();
        assert_eq!((game.1, game.2, game.3.as_slice()), (TYPE_FILE, 0o755, &b"program"[..]));
        let link = read.iter().find(|entry| entry.0 == "game-1.0/lib/libcore.so").unwrap();
        assert_eq!((link.1, link.4.as_str()), (TYPE_LINK, "libcore.so.1"));

        // Debian's libraries are not executable; the same input gives the same bytes
        let debian = read_mode(&write(&entries, "./", 0, &Owner::debian()).unwrap(), "./lib/libcore.so.1");
        assert_eq!(debian, 0o644);
        assert_eq!(gzip(&archive).unwrap(), gzip(&archive).unwrap());
        assert_eq!(pax_record("path", "a"), "9 path=a\n");
        assert_eq!(pax_record("path", &"a".repeat(91)), format!("101 path={}\n", "a".repeat(91)));
    }

    fn read_mode(archive: &[u8], path: &str) -> u32 {
        read(archive).into_iter().find(|entry| entry.0 == path).unwrap().2
    }

    #[test]
    fn xz_reads_back() {
        use std::io::Read;
        let compressed = xz(b"hello hello hello").unwrap();
        let mut text = String::new();
        lzma_rust2::XzReader::new(compressed.as_slice(), false).read_to_string(&mut text).unwrap();
        assert_eq!(text, "hello hello hello");
    }
}
