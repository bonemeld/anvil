//! Zip archives: deflated entries, Unix modes in the external attributes (so unzip restores programs as executable),
//! ZIP64 records once a size or offset passes what 32 bits hold. Zip has no portable symbolic link, so a link is
//! stored as a copy of its file.

use super::{link_target, tree, Body, Entry, ZIP_EPOCH};
use crate::ui;
use anyhow::{bail, Result};
use std::io::Write;

// Record signatures
const LOCAL_HEADER: u32 = 0x0403_4b50;
const CENTRAL_HEADER: u32 = 0x0201_4b50;
const END_OF_CENTRAL: u32 = 0x0605_4b50;
const ZIP64_END_OF_CENTRAL: u32 = 0x0606_4b50;
const ZIP64_LOCATOR: u32 = 0x0706_4b50;
const ZIP64_EXTRA: u16 = 0x0001;

// Made by Unix (so the external attributes hold a mode), version 4.5 (ZIP64); 2.0 is enough to extract the rest
const MADE_BY: u16 = (3 << 8) | 45;
const VERSION_DEFLATE: u16 = 20;
const VERSION_ZIP64: u16 = 45;
const METHOD_STORE: u16 = 0;
const METHOD_DEFLATE: u16 = 8;
const FLAG_UTF8: u16 = 1 << 11;
const DOS_FOLDER: u32 = 0x10;
const UNIX_FILE: u32 = 0o100000;
const UNIX_FOLDER: u32 = 0o040000;

/// One entry as the central directory lists it.
struct Record {
    name: Vec<u8>,
    method: u16,
    crc: u32,
    compressed: u64,
    size: u64,
    offset: u64,
    attributes: u32,
}

/// A zip of the entries under `root` (a prefix ending in `/`, or ""), each stamped `epoch` (from 1980 on).
pub fn write(entries: &[Entry], root: &str, epoch: u64) -> Result<Vec<u8>> {
    let (time, date) = dos_time(epoch.max(ZIP_EPOCH));
    let mut archive = Vec::new();
    let mut records = Vec::new();
    let mut copied_links = Vec::new();

    for (path, body) in tree(entries, root) {
        // What the entry holds: nothing for a folder, a link's file for a link
        let (name, bytes, attributes) = match body {
            None => (format!("{path}/"), &[][..], ((UNIX_FOLDER | 0o755) << 16) | DOS_FOLDER),
            Some(Body::File { bytes, kind }) => (path.clone(), bytes.as_slice(), (UNIX_FILE | kind.mode(false)) << 16),
            Some(Body::Link(target)) => {
                let relative = path.strip_prefix(root).unwrap_or(&path);
                let Some(bytes) = link_target(entries, relative, target) else {
                    bail!("zip: {relative} links to {target}, which the package does not hold");
                };
                copied_links.push(relative.to_string());
                (path.clone(), bytes, (UNIX_FILE | 0o755) << 16)
            }
        };

        // Deflated, unless that is no smaller
        let mut crc = flate2::Crc::new();
        crc.update(bytes);
        let mut encoder = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::best());
        encoder.write_all(bytes)?;
        let deflated = encoder.finish()?;
        let (method, stored) = match deflated.len() < bytes.len() {
            true => (METHOD_DEFLATE, deflated.as_slice()),
            false => (METHOD_STORE, bytes),
        };
        let record = Record {
            name: name.into_bytes(),
            method,
            crc: crc.sum(),
            compressed: stored.len() as u64,
            size: bytes.len() as u64,
            offset: archive.len() as u64,
            attributes,
        };

        // The local header: sizes in a ZIP64 extra field when they do not fit
        let zip64 = record.size >= u32::MAX as u64 || record.compressed >= u32::MAX as u64;
        let mut extra = Vec::new();
        if zip64 {
            put16(&mut extra, ZIP64_EXTRA);
            put16(&mut extra, 16);
            put64(&mut extra, record.size);
            put64(&mut extra, record.compressed);
        }
        put32(&mut archive, LOCAL_HEADER);
        put16(&mut archive, if zip64 { VERSION_ZIP64 } else { VERSION_DEFLATE });
        put16(&mut archive, flags(&record.name));
        put16(&mut archive, record.method);
        put16(&mut archive, time);
        put16(&mut archive, date);
        put32(&mut archive, record.crc);
        put32(&mut archive, if zip64 { u32::MAX } else { record.compressed as u32 });
        put32(&mut archive, if zip64 { u32::MAX } else { record.size as u32 });
        put16(&mut archive, record.name.len() as u16);
        put16(&mut archive, extra.len() as u16);
        archive.extend(&record.name);
        archive.extend(&extra);
        archive.extend(stored);
        records.push(record);
    }

    // The central directory, then its end records
    let central_offset = archive.len() as u64;
    for record in &records {
        let mut extra = Vec::new();
        let big_size = record.size >= u32::MAX as u64 || record.compressed >= u32::MAX as u64;
        let big_offset = record.offset >= u32::MAX as u64;
        if big_size || big_offset {
            let mut fields = Vec::new();
            if big_size {
                put64(&mut fields, record.size);
                put64(&mut fields, record.compressed);
            }
            if big_offset {
                put64(&mut fields, record.offset);
            }
            put16(&mut extra, ZIP64_EXTRA);
            put16(&mut extra, fields.len() as u16);
            extra.extend(fields);
        }
        put32(&mut archive, CENTRAL_HEADER);
        put16(&mut archive, MADE_BY);
        put16(&mut archive, if extra.is_empty() { VERSION_DEFLATE } else { VERSION_ZIP64 });
        put16(&mut archive, flags(&record.name));
        put16(&mut archive, record.method);
        put16(&mut archive, time);
        put16(&mut archive, date);
        put32(&mut archive, record.crc);
        put32(&mut archive, if big_size { u32::MAX } else { record.compressed as u32 });
        put32(&mut archive, if big_size { u32::MAX } else { record.size as u32 });
        put16(&mut archive, record.name.len() as u16);
        put16(&mut archive, extra.len() as u16);
        put16(&mut archive, 0);
        put16(&mut archive, 0);
        put16(&mut archive, 0);
        put32(&mut archive, record.attributes);
        put32(&mut archive, if big_offset { u32::MAX } else { record.offset as u32 });
        archive.extend(&record.name);
        archive.extend(&extra);
    }
    let central_size = archive.len() as u64 - central_offset;
    let count = records.len() as u64;
    let zip64 = count >= u16::MAX as u64 || central_offset >= u32::MAX as u64 || central_size >= u32::MAX as u64;
    if zip64 {
        let record_offset = archive.len() as u64;
        put32(&mut archive, ZIP64_END_OF_CENTRAL);
        put64(&mut archive, 44);
        put16(&mut archive, MADE_BY);
        put16(&mut archive, VERSION_ZIP64);
        put32(&mut archive, 0);
        put32(&mut archive, 0);
        put64(&mut archive, count);
        put64(&mut archive, count);
        put64(&mut archive, central_size);
        put64(&mut archive, central_offset);
        put32(&mut archive, ZIP64_LOCATOR);
        put32(&mut archive, 0);
        put64(&mut archive, record_offset);
        put32(&mut archive, 1);
    }
    put32(&mut archive, END_OF_CENTRAL);
    put16(&mut archive, 0);
    put16(&mut archive, 0);
    put16(&mut archive, count.min(u16::MAX as u64) as u16);
    put16(&mut archive, count.min(u16::MAX as u64) as u16);
    put32(&mut archive, central_size.min(u32::MAX as u64) as u32);
    put32(&mut archive, central_offset.min(u32::MAX as u64) as u32);
    put16(&mut archive, 0);

    if !copied_links.is_empty() {
        ui::note(&format!(
            "zip has no portable symbolic links: {} stored as copies of the files they link to",
            copied_links.join(", ")
        ));
    }

    Ok(archive)
}

/// UTF-8 names are flagged as such.
fn flags(name: &[u8]) -> u16 {
    if name.is_ascii() {
        0
    } else {
        FLAG_UTF8
    }
}

/// Seconds since 1970 as DOS's time and date fields (UTC).
fn dos_time(epoch: u64) -> (u16, u16) {
    let days = (epoch / 86_400) as i64;
    let seconds = epoch % 86_400;

    // Days to a civil date (Howard Hinnant's algorithm)
    let shifted = days + 719_468;
    let era = shifted.div_euclid(146_097);
    let day_of_era = shifted - era * 146_097;
    let year_of_era = (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_index + 2) / 5 + 1;
    let month = if month_index < 10 { month_index + 3 } else { month_index - 9 };
    let year = year_of_era + era * 400 + if month <= 2 { 1 } else { 0 };

    let time = ((seconds / 3600) << 11) | (((seconds % 3600) / 60) << 5) | ((seconds % 60) / 2);
    let date = (((year - 1980).clamp(0, 127) as u64) << 9) | ((month as u64) << 5) | day as u64;
    (time as u16, date as u16)
}

fn put16(bytes: &mut Vec<u8>, value: u16) {
    bytes.extend(value.to_le_bytes());
}

fn put32(bytes: &mut Vec<u8>, value: u32) {
    bytes.extend(value.to_le_bytes());
}

fn put64(bytes: &mut Vec<u8>, value: u64) {
    bytes.extend(value.to_le_bytes());
}

#[cfg(test)]
mod tests {
    use super::super::tests::file;
    use super::super::FileKind;
    use super::*;
    use std::io::Read;

    /// A zip's entries from its central directory: (name, Unix mode, content).
    fn read(archive: &[u8]) -> Vec<(String, u32, Vec<u8>)> {
        let u16_at = |at: usize| u16::from_le_bytes(archive[at..at + 2].try_into().unwrap()) as usize;
        let u32_at = |at: usize| u32::from_le_bytes(archive[at..at + 4].try_into().unwrap()) as usize;
        let end = archive.len() - 22;
        assert_eq!(u32_at(end) as u32, END_OF_CENTRAL);
        let (count, mut at) = (u16_at(end + 10), u32_at(end + 16));

        let mut entries = Vec::new();
        for _ in 0..count {
            assert_eq!(u32_at(at) as u32, CENTRAL_HEADER);
            let method = u16_at(at + 10) as u16;
            let compressed = u32_at(at + 20);
            let (name_length, extra_length, comment_length) = (u16_at(at + 28), u16_at(at + 30), u16_at(at + 32));
            let mode = (u32_at(at + 38) >> 16) as u32 & 0o7777;
            let offset = u32_at(at + 42);
            let name = String::from_utf8(archive[at + 46..at + 46 + name_length].to_vec()).unwrap();

            // The content, after the local header
            let data = offset + 30 + u16_at(offset + 26) + u16_at(offset + 28);
            let stored = &archive[data..data + compressed];
            let mut content = Vec::new();
            match method {
                METHOD_DEFLATE => drop(flate2::read::DeflateDecoder::new(stored).read_to_end(&mut content).unwrap()),
                _ => content.extend(stored),
            }
            let mut crc = flate2::Crc::new();
            crc.update(&content);
            assert_eq!(crc.sum() as usize, u32_at(at + 16), "{name}");

            entries.push((name, mode, content));
            at += 46 + name_length + extra_length + comment_length;
        }
        entries
    }

    #[test]
    fn zips_hold_modes_folders_and_links_as_copies() {
        let entries = vec![
            file("bin/game", &"program ".repeat(50), FileKind::Program),
            file("lib/libcore.so.1", "library", FileKind::Library),
            Entry {
                path: "lib/libcore.so".into(),
                body: Body::Link("libcore.so.1".into()),
            },
            file("share/ünïcode.txt", "text", FileKind::Data),
        ];
        let archive = write(&entries, "game/", 1_700_000_000).unwrap();
        let read = read(&archive);
        let names: Vec<&str> = read.iter().map(|entry| entry.0.as_str()).collect();
        assert_eq!(
            names,
            [
                "game/",
                "game/bin/",
                "game/bin/game",
                "game/lib/",
                "game/lib/libcore.so",
                "game/lib/libcore.so.1",
                "game/share/",
                "game/share/ünïcode.txt"
            ]
        );
        assert_eq!(read[2].1, 0o755);
        assert_eq!(read[2].2, "program ".repeat(50).into_bytes());
        assert_eq!(read[4].2, b"library");
        assert_eq!(read[7].1, 0o644);
        assert_eq!(archive, write(&entries, "game/", 1_700_000_000).unwrap());
    }

    #[test]
    fn dos_times() {
        // 2023-11-14 22:13:20 UTC
        let (time, date) = dos_time(1_700_000_000);
        assert_eq!((date >> 9, (date >> 5) & 15, date & 31), (43, 11, 14));
        assert_eq!((time >> 11, (time >> 5) & 63, (time & 31) * 2), (22, 13, 20));
        assert_eq!(dos_time(ZIP_EPOCH), (0, (1 << 5) | 1));
    }
}
