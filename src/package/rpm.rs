//! rpm packages, written directly (the format of rpm 4): the lead, a signature header holding the digests, the main
//! header (name, version, dependencies and one entry per file, as rpmbuild writes them) and a gzip-compressed cpio
//! payload. Dependencies on shared libraries come from the ELF files, as rpmbuild's find-requires finds them.

use super::{cpu_names, Body, Context, Entry};
use crate::util::{self, slash};
use anyhow::{bail, Context as _, Result};
use sha2::Digest;
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::Path;

// Header structure: magic, the immutable region's tags and size, the value types
const HEADER_MAGIC: [u8; 8] = [0x8e, 0xad, 0xe8, 0x01, 0, 0, 0, 0];
const LEAD_MAGIC: [u8; 4] = [0xed, 0xab, 0xee, 0xdb];
const REGION_TAG_COUNT: u32 = 16;
const TYPE_INT16: u32 = 3;
const TYPE_INT32: u32 = 4;
const TYPE_STRING: u32 = 6;
const TYPE_BIN: u32 = 7;
const TYPE_STRING_ARRAY: u32 = 8;
const TYPE_I18NSTRING: u32 = 9;

// Signature tags
const SIGNATURE_REGION: u32 = 62;
const SIGNATURE_SHA1: u32 = 269;
const SIGNATURE_SHA256: u32 = 273;
const SIGNATURE_SIZE: u32 = 1000;
const SIGNATURE_MD5: u32 = 1004;
const SIGNATURE_PAYLOAD_SIZE: u32 = 1007;

// Main header tags
const TAG_REGION: u32 = 63;
const TAG_I18N_TABLE: u32 = 100;
const TAG_NAME: u32 = 1000;
const TAG_VERSION: u32 = 1001;
const TAG_RELEASE: u32 = 1002;
const TAG_SUMMARY: u32 = 1004;
const TAG_DESCRIPTION: u32 = 1005;
const TAG_BUILD_TIME: u32 = 1006;
const TAG_BUILD_HOST: u32 = 1007;
const TAG_SIZE: u32 = 1009;
const TAG_VENDOR: u32 = 1011;
const TAG_LICENSE: u32 = 1014;
const TAG_PACKAGER: u32 = 1015;
const TAG_GROUP: u32 = 1016;
const TAG_URL: u32 = 1020;
const TAG_OS: u32 = 1021;
const TAG_ARCH: u32 = 1022;
const TAG_PRE_INSTALL: u32 = 1023;
const TAG_FILE_SIZES: u32 = 1028;
const TAG_FILE_MODES: u32 = 1030;
const TAG_FILE_RDEVS: u32 = 1033;
const TAG_FILE_MTIMES: u32 = 1034;
const TAG_FILE_DIGESTS: u32 = 1035;
const TAG_FILE_LINK_TOS: u32 = 1036;
const TAG_FILE_FLAGS: u32 = 1037;
const TAG_FILE_USER_NAME: u32 = 1039;
const TAG_FILE_GROUP_NAME: u32 = 1040;
const TAG_SOURCE_RPM: u32 = 1044;
const TAG_PROVIDE_NAME: u32 = 1047;
const TAG_REQUIRE_FLAGS: u32 = 1048;
const TAG_REQUIRE_NAME: u32 = 1049;
const TAG_REQUIRE_VERSION: u32 = 1050;
const TAG_RPM_VERSION: u32 = 1064;
const TAG_PRE_INSTALL_PROGRAM: u32 = 1085;
const TAG_FILE_DEVICES: u32 = 1095;
const TAG_FILE_INODES: u32 = 1096;
const TAG_FILE_LANGS: u32 = 1097;
const TAG_PROVIDE_FLAGS: u32 = 1112;
const TAG_PROVIDE_VERSION: u32 = 1113;
const TAG_DIR_INDEXES: u32 = 1116;
const TAG_BASE_NAMES: u32 = 1117;
const TAG_DIR_NAMES: u32 = 1118;
const TAG_PAYLOAD_FORMAT: u32 = 1124;
const TAG_PAYLOAD_COMPRESSOR: u32 = 1125;
const TAG_PAYLOAD_FLAGS: u32 = 1126;
const TAG_FILE_DIGEST_ALGORITHM: u32 = 5011;
const TAG_PAYLOAD_DIGEST: u32 = 5092;
const TAG_PAYLOAD_DIGEST_ALGORITHM: u32 = 5093;

// Dependency flags
const SENSE_LESS: u32 = 1 << 1;
const SENSE_GREATER: u32 = 1 << 2;
const SENSE_EQUAL: u32 = 1 << 3;
const SENSE_INTERPRETER: u32 = 1 << 8;
const SENSE_SCRIPT_PRE: u32 = 1 << 9;
const SENSE_FIND_REQUIRES: u32 = 1 << 14;
const SENSE_FIND_PROVIDES: u32 = 1 << 15;
const SENSE_RPMLIB: u32 = 1 << 24;

// File flags, and the digest algorithm (SHA-256)
const FILE_CONFIG: u32 = 1;
const FILE_NO_REPLACE: u32 = 1 << 4;
const FILE_LICENSE: u32 = 1 << 7;
const DIGEST_SHA256: u32 = 8;

// What a system prefix's standard folders are: other packages own them, so this one does not
const SHARED_FOLDERS: &[&str] = &[
    "",
    "bin",
    "sbin",
    "lib",
    "lib64",
    "libexec",
    "include",
    "etc",
    "share",
    "share/doc",
    "share/licenses",
    "share/applications",
    "share/icons",
    "share/icons/hicolor",
    "share/icons/hicolor/256x256",
    "share/icons/hicolor/256x256/apps",
    "share/man",
    "share/pkgconfig",
    "lib/cmake",
    "lib/pkgconfig",
    "lib64/cmake",
    "lib64/pkgconfig",
];

/// One file, folder or link of the package, as the header and the payload list it.
struct RpmFile<'a> {
    /// Absolute: `/usr/bin/game`.
    path: String,
    mode: u32,
    bytes: &'a [u8],
    link: String,
    flags: u32,
}

/// A header's entries by tag: type, count, data.
#[derive(Default)]
struct Header {
    entries: BTreeMap<u32, (u32, u32, Vec<u8>)>,
}

/// `name-version-release.arch.rpm`, as rpmbuild names packages.
pub fn file_name(context: &Context) -> String {
    format!("{}-{}-{}.{}.rpm", context.name, version(context), release(context), architecture(context))
}

/// The rpm's bytes.
pub fn write(context: &Context) -> Result<Vec<u8>> {
    let prefix = context.linux_prefix();
    let entries = context.linux_entries(&prefix)?;
    let files = files(context, &entries, &prefix);
    let (version, release, architecture) = (version(context), release(context), architecture(context));

    // The payload: cpio, gzip-compressed
    let cpio = cpio(&files, context.epoch)?;
    let mut encoder = flate2::GzBuilder::new().mtime(0).write(Vec::new(), flate2::Compression::best());
    encoder.write_all(&cpio)?;
    let payload = encoder.finish()?;

    // The main header
    let mut header = Header::default();
    let rpm = context.spec.rpm.clone().unwrap_or_default();
    header.strings(TAG_I18N_TABLE, &["C".to_string()]);
    header.string(TAG_NAME, &context.name);
    header.string(TAG_VERSION, &version);
    header.string(TAG_RELEASE, &release);
    header.i18n(TAG_SUMMARY, context.summary.lines().next().unwrap_or_default());
    header.i18n(TAG_DESCRIPTION, context.description.as_deref().map(str::trim).unwrap_or(&context.summary));
    header.int32(TAG_BUILD_TIME, &[context.epoch as u32]);
    header.string(TAG_BUILD_HOST, "localhost");
    header.int32(TAG_SIZE, &[files.iter().map(|file| file.size()).sum::<u64>().min(u32::MAX as u64) as u32]);
    if let Some(vendor) = &context.vendor {
        header.string(TAG_VENDOR, vendor);
    }
    header.string(TAG_LICENSE, context.license.as_deref().unwrap_or_default());
    if let Some(maintainer) = &context.maintainer {
        header.string(TAG_PACKAGER, maintainer);
    }
    header.i18n(TAG_GROUP, rpm.group.as_deref().unwrap_or("Unspecified"));
    if let Some(homepage) = &context.homepage {
        header.string(TAG_URL, homepage);
    }
    header.string(TAG_OS, "linux");
    header.string(TAG_ARCH, &architecture);
    header.string(TAG_SOURCE_RPM, &format!("{}-{version}-{release}.src.rpm", context.name));
    header.string(TAG_RPM_VERSION, "4.16.0");
    header.string(TAG_PAYLOAD_FORMAT, "cpio");
    header.string(TAG_PAYLOAD_COMPRESSOR, "gzip");
    header.string(TAG_PAYLOAD_FLAGS, "9");
    header.strings(TAG_PAYLOAD_DIGEST, &[hex(&sha2::Sha256::digest(&payload))]);
    header.int32(TAG_PAYLOAD_DIGEST_ALGORITHM, &[DIGEST_SHA256]);

    // The scripts, each run by /bin/sh
    let mut requires = requires(context, &entries, &version)?;
    for (index, file) in scripts(context).into_iter().enumerate() {
        let Some(file) = file else { continue };
        let path = util::absolute(&context.model.packages[0].root, Path::new(&util::expand_env_placeholders(&file)?));
        let text = std::fs::read_to_string(&path).with_context(|| format!("[package.rpm] scripts: reading {}", slash(&path)))?;
        header.string(TAG_PRE_INSTALL + index as u32, &text);
        header.strings(TAG_PRE_INSTALL_PROGRAM + index as u32, &["/bin/sh".to_string()]);
        requires.insert(("/bin/sh".to_string(), SENSE_INTERPRETER | (SENSE_SCRIPT_PRE << index), String::new()));
    }

    // Dependencies
    let provides = provides(context, &entries, &format!("{version}-{release}"), &architecture);
    header.strings(TAG_PROVIDE_NAME, &provides.iter().map(|(name, _, _)| name.clone()).collect::<Vec<_>>());
    header.int32(TAG_PROVIDE_FLAGS, &provides.iter().map(|(_, flags, _)| *flags).collect::<Vec<_>>());
    header.strings(
        TAG_PROVIDE_VERSION,
        &provides.iter().map(|(_, _, version)| version.clone()).collect::<Vec<_>>(),
    );
    header.int32(TAG_REQUIRE_FLAGS, &requires.iter().map(|(_, flags, _)| *flags).collect::<Vec<_>>());
    header.strings(TAG_REQUIRE_NAME, &requires.iter().map(|(name, _, _)| name.clone()).collect::<Vec<_>>());
    header.strings(
        TAG_REQUIRE_VERSION,
        &requires.iter().map(|(_, _, version)| version.clone()).collect::<Vec<_>>(),
    );

    // The files: folders and base names apart, then one value per file in each list
    let mut folders: Vec<String> = Vec::new();
    let mut folder_indexes = Vec::new();
    let mut base_names = Vec::new();
    for file in &files {
        let (folder, base) = file.path.rsplit_once('/').unwrap();
        let folder = format!("{folder}/");
        let index = match folders.iter().position(|known| *known == folder) {
            Some(index) => index,
            None => {
                folders.push(folder);
                folders.len() - 1
            }
        };
        folder_indexes.push(index as u32);
        base_names.push(base.to_string());
    }
    let count = files.len();
    header.int32(TAG_FILE_SIZES, &files.iter().map(|file| file.size() as u32).collect::<Vec<_>>());
    header.int16(TAG_FILE_MODES, &files.iter().map(|file| file.mode as u16).collect::<Vec<_>>());
    header.int16(TAG_FILE_RDEVS, &vec![0; count]);
    header.int32(TAG_FILE_MTIMES, &vec![context.epoch as u32; count]);
    header.strings(TAG_FILE_DIGESTS, &files.iter().map(RpmFile::digest).collect::<Vec<_>>());
    header.strings(TAG_FILE_LINK_TOS, &files.iter().map(|file| file.link.clone()).collect::<Vec<_>>());
    header.int32(TAG_FILE_FLAGS, &files.iter().map(|file| file.flags).collect::<Vec<_>>());
    header.strings(TAG_FILE_USER_NAME, &vec!["root".to_string(); count]);
    header.strings(TAG_FILE_GROUP_NAME, &vec!["root".to_string(); count]);
    header.int32(TAG_FILE_DEVICES, &vec![1; count]);
    header.int32(TAG_FILE_INODES, &(1..=count as u32).collect::<Vec<_>>());
    header.strings(TAG_FILE_LANGS, &vec![String::new(); count]);
    header.int32(TAG_DIR_INDEXES, &folder_indexes);
    header.strings(TAG_BASE_NAMES, &base_names);
    header.strings(TAG_DIR_NAMES, &folders);
    header.int32(TAG_FILE_DIGEST_ALGORITHM, &[DIGEST_SHA256]);
    let header = header.bytes(TAG_REGION);

    // The signature header: digests of the main header and of it with the payload
    let mut signature = Header::default();
    let mut header_and_payload = <md5::Md5 as md5::Digest>::new();
    md5::Digest::update(&mut header_and_payload, &header);
    md5::Digest::update(&mut header_and_payload, &payload);
    signature.string(SIGNATURE_SHA1, &hex(&<sha1::Sha1 as sha1::Digest>::digest(&header)));
    signature.string(SIGNATURE_SHA256, &hex(&sha2::Sha256::digest(&header)));
    signature.int32(SIGNATURE_SIZE, &[(header.len() + payload.len()) as u32]);
    signature.bin(SIGNATURE_MD5, &md5::Digest::finalize(header_and_payload));
    signature.int32(SIGNATURE_PAYLOAD_SIZE, &[cpio.len() as u32]);
    let mut signature = signature.bytes(SIGNATURE_REGION);
    signature.resize(signature.len().div_ceil(8) * 8, 0);

    // The lead, then the rest
    let mut rpm = Vec::new();
    rpm.extend(LEAD_MAGIC);
    rpm.extend([3, 0]);
    rpm.extend(0u16.to_be_bytes());
    rpm.extend(architecture_number(&architecture).to_be_bytes());
    let mut lead_name = format!("{}-{version}-{release}", context.name).into_bytes();
    lead_name.resize(66, 0);
    lead_name[65] = 0;
    rpm.extend(lead_name);
    rpm.extend(1u16.to_be_bytes());
    rpm.extend(5u16.to_be_bytes());
    rpm.extend([0u8; 16]);
    rpm.extend(signature);
    rpm.extend(header);
    rpm.extend(payload);

    Ok(rpm)
}

/// The package's files, with the folders it owns: under a system prefix (/usr, /usr/local) those no other package
/// has (/usr/include/geo, not /usr/include), elsewhere (/opt/game) the prefix and everything under it.
fn files<'a>(context: &Context, entries: &'a [Entry], prefix: &str) -> Vec<RpmFile<'a>> {
    let system_prefix = prefix == "/usr" || prefix == "/usr/local";
    let license = context
        .license_file
        .as_ref()
        .map(|license| format!("share/doc/{}/{}", context.name, license.file_name().unwrap().to_string_lossy()));

    let mut files = Vec::new();
    let mut folders = BTreeSet::new();
    for entry in entries {
        let mut end = 0;
        while let Some(position) = entry.path[end..].find('/') {
            end += position;
            folders.insert(entry.path[..end].to_string());
            end += 1;
        }

        let path = format!("{prefix}/{}", entry.path);
        let mut flags = if license.as_deref() == Some(entry.path.as_str()) {
            FILE_LICENSE
        } else {
            0
        };
        if path.starts_with("/etc/") {
            flags |= FILE_CONFIG | FILE_NO_REPLACE;
        }
        files.push(match &entry.body {
            Body::File { bytes, kind } => RpmFile {
                path,
                mode: 0o100000 | kind.mode(false),
                bytes,
                link: String::new(),
                flags,
            },
            Body::Link(target) => RpmFile {
                path,
                mode: 0o120777,
                bytes: target.as_bytes(),
                link: target.clone(),
                flags,
            },
        });
    }
    if !system_prefix {
        folders.insert(String::new());
    }
    for folder in folders
        .into_iter()
        .filter(|folder| !system_prefix || !SHARED_FOLDERS.contains(&folder.as_str()))
    {
        files.push(RpmFile {
            path: match folder.is_empty() {
                true => prefix.to_string(),
                false => format!("{prefix}/{folder}"),
            },
            mode: 0o040755,
            bytes: &[],
            link: String::new(),
            flags: 0,
        });
    }
    files.sort_by(|left, right| left.path.cmp(&right.path));

    files
}

/// The payload: a cpio archive (newc), its names `./usr/...`.
fn cpio(files: &[RpmFile], epoch: u64) -> Result<Vec<u8>> {
    let mut archive = Vec::new();
    let mut append = |name: &str, inode: usize, mode: u32, bytes: &[u8]| {
        let links = if mode & 0o170000 == 0o040000 { 2 } else { 1 };
        archive.extend(
            format!(
                "070701{inode:08x}{mode:08x}{:08x}{:08x}{links:08x}{epoch:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}",
                0,
                0,
                bytes.len(),
                0,
                1,
                0,
                0,
                name.len() + 1,
                0
            )
            .as_bytes(),
        );
        archive.extend(name.as_bytes());
        archive.push(0);
        archive.resize(archive.len().div_ceil(4) * 4, 0);
        archive.extend(bytes);
        archive.resize(archive.len().div_ceil(4) * 4, 0);
    };

    for (index, file) in files.iter().enumerate() {
        if file.bytes.len() as u64 >= u32::MAX as u64 {
            bail!("rpm: {} is 4 GiB or more, which rpm's cpio payload cannot hold", file.path);
        }
        let content = if file.mode & 0o170000 == 0o040000 { &[][..] } else { file.bytes };
        append(&format!(".{}", file.path), index + 1, file.mode, content);
    }
    append("TRAILER!!!", 0, 0, &[]);

    Ok(archive)
}

/// What the package needs: rpm's own features its format uses, `[package.rpm] requires`, and (with `autoreq`, the
/// default) the shared libraries its ELF files load that it does not ship: (name, flags, version), sorted.
fn requires(context: &Context, entries: &[Entry], version: &str) -> Result<BTreeSet<(String, u32, String)>> {
    let mut requires = BTreeSet::new();
    let rpmlib = SENSE_RPMLIB | SENSE_LESS | SENSE_EQUAL;
    requires.insert(("rpmlib(CompressedFileNames)".to_string(), rpmlib, "3.0.4-1".to_string()));
    requires.insert(("rpmlib(FileDigests)".to_string(), rpmlib, "4.6.0-1".to_string()));
    requires.insert(("rpmlib(PayloadFilesHavePrefix)".to_string(), rpmlib, "4.0-1".to_string()));
    if version.contains('~') {
        requires.insert(("rpmlib(TildeInVersions)".to_string(), rpmlib, "4.10.0-1".to_string()));
    }

    let rpm = context.spec.rpm.clone().unwrap_or_default();
    for written in &rpm.requires {
        requires.insert(dependency(written)?);
    }
    if rpm.autoreq.unwrap_or(true) {
        let (needed, _) = super::linux_libraries(entries);
        for (library, is_64_bit) in needed {
            requires.insert((library_capability(&library, is_64_bit), SENSE_FIND_REQUIRES, String::new()));
        }
    }

    Ok(requires)
}

/// What the package provides: itself (also for this processor, as rpmbuild adds), its shared libraries, and
/// `[package.rpm] provides`.
fn provides(context: &Context, entries: &[Entry], full_version: &str, architecture: &str) -> BTreeSet<(String, u32, String)> {
    let mut provides = BTreeSet::new();
    provides.insert((context.name.clone(), SENSE_EQUAL, full_version.to_string()));
    provides.insert((
        format!("{}({})", context.name, isa_name(architecture)),
        SENSE_EQUAL,
        full_version.to_string(),
    ));

    let rpm = context.spec.rpm.clone().unwrap_or_default();
    for written in &rpm.provides {
        if let Ok(provide) = dependency(written) {
            provides.insert(provide);
        }
    }
    if rpm.autoreq.unwrap_or(true) {
        let (_, provided) = super::linux_libraries(entries);
        for (library, is_64_bit) in provided {
            provides.insert((library_capability(&library, is_64_bit), SENSE_FIND_PROVIDES, String::new()));
        }
    }

    provides
}

/// `SDL3 >= 3.2` as (name, flags, version).
fn dependency(written: &str) -> Result<(String, u32, String)> {
    let words: Vec<&str> = written.split_whitespace().collect();
    match words[..] {
        [name] => Ok((name.to_string(), 0, String::new())),
        [name, operator, version] => {
            let flags = match operator {
                "<" => SENSE_LESS,
                "<=" => SENSE_LESS | SENSE_EQUAL,
                "=" | "==" => SENSE_EQUAL,
                ">=" => SENSE_GREATER | SENSE_EQUAL,
                ">" => SENSE_GREATER,
                _ => bail!("[package.rpm]: \"{written}\": the comparison is one of <, <=, =, >=, >"),
            };
            Ok((name.to_string(), flags, version.to_string()))
        }
        _ => bail!("[package.rpm]: \"{written}\": write a name, or a name, a comparison and a version (\"SDL3 >= 3.2\")"),
    }
}

/// A shared library's capability as rpmbuild names it: `libSDL3.so.0()(64bit)`, or the soname on 32-bit.
fn library_capability(soname: &str, is_64_bit: bool) -> String {
    match is_64_bit {
        true => format!("{soname}()(64bit)"),
        false => soname.to_string(),
    }
}

/// rpm's name of the processor in `name(x86-64)`.
fn isa_name(architecture: &str) -> &'static str {
    match architecture {
        "x86_64" => "x86-64",
        "aarch64" => "aarch-64",
        "i686" | "i386" => "x86-32",
        _ => "arm-32",
    }
}

/// The lead's architecture number (rpmrc's arch_canon).
fn architecture_number(architecture: &str) -> u16 {
    match architecture {
        "aarch64" => 19,
        "armv7hl" => 12,
        _ => 1,
    }
}

/// %pre, %post, %preun, %postun, in the order of their tags.
fn scripts(context: &Context) -> [Option<String>; 4] {
    let scripts = context.spec.rpm.as_ref().and_then(|rpm| rpm.scripts.clone()).unwrap_or_default();
    [scripts.pre, scripts.post, scripts.preun, scripts.postun]
}

fn version(context: &Context) -> String {
    super::spec::rpm_version(context.version.as_deref().unwrap_or_default()).unwrap_or_default()
}

fn release(context: &Context) -> String {
    context
        .spec
        .rpm
        .as_ref()
        .and_then(|rpm| rpm.release.clone())
        .unwrap_or_else(|| "1".to_string())
}

fn architecture(context: &Context) -> String {
    let given = context.spec.rpm.as_ref().and_then(|rpm| rpm.architecture.clone());
    given.unwrap_or_else(|| cpu_names(context.model.toolchain.platform.cpu).1.to_string())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

impl RpmFile<'_> {
    fn size(&self) -> u64 {
        match self.mode & 0o170000 {
            0o040000 => 4096,
            _ => self.bytes.len() as u64,
        }
    }

    /// A regular file's SHA-256; nothing for folders and links.
    fn digest(&self) -> String {
        match self.mode & 0o170000 {
            0o100000 => hex(&sha2::Sha256::digest(self.bytes)),
            _ => String::new(),
        }
    }
}

impl Header {
    fn string(&mut self, tag: u32, value: &str) {
        self.entries.insert(tag, (TYPE_STRING, 1, terminated(&[value])));
    }

    fn strings(&mut self, tag: u32, values: &[String]) {
        let texts: Vec<&str> = values.iter().map(String::as_str).collect();
        self.entries.insert(tag, (TYPE_STRING_ARRAY, values.len() as u32, terminated(&texts)));
    }

    fn i18n(&mut self, tag: u32, value: &str) {
        self.entries.insert(tag, (TYPE_I18NSTRING, 1, terminated(&[value])));
    }

    fn int16(&mut self, tag: u32, values: &[u16]) {
        let data = values.iter().flat_map(|value| value.to_be_bytes()).collect();
        self.entries.insert(tag, (TYPE_INT16, values.len() as u32, data));
    }

    fn int32(&mut self, tag: u32, values: &[u32]) {
        let data = values.iter().flat_map(|value| value.to_be_bytes()).collect();
        self.entries.insert(tag, (TYPE_INT32, values.len() as u32, data));
    }

    fn bin(&mut self, tag: u32, value: &[u8]) {
        self.entries.insert(tag, (TYPE_BIN, value.len() as u32, value.to_vec()));
    }

    /// The header's bytes: the region tag first, then the entries by tag, their data in the same order (each aligned
    /// to its type), and the region's trailer at the end of the data.
    fn bytes(&self, region_tag: u32) -> Vec<u8> {
        let count = self.entries.len() as u32 + 1;
        let mut index = Vec::new();
        let mut data = Vec::new();
        for (tag, (kind, items, value)) in &self.entries {
            let alignment = match *kind {
                TYPE_INT16 => 2,
                TYPE_INT32 => 4,
                _ => 1,
            };
            data.resize(data.len().div_ceil(alignment) * alignment, 0);
            index.extend(entry(*tag, *kind, data.len() as u32, *items));
            data.extend(value);
        }

        // The region: its trailer says how many entries it covers
        let trailer_offset = data.len() as u32;
        data.extend(entry(region_tag, TYPE_BIN, (-(count as i32 * 16)) as u32, REGION_TAG_COUNT));
        let mut bytes = HEADER_MAGIC.to_vec();
        bytes.extend(count.to_be_bytes());
        bytes.extend((data.len() as u32).to_be_bytes());
        bytes.extend(entry(region_tag, TYPE_BIN, trailer_offset, REGION_TAG_COUNT));
        bytes.extend(index);
        bytes.extend(data);

        bytes
    }
}

/// One index entry: tag, type, offset, count.
fn entry(tag: u32, kind: u32, offset: u32, count: u32) -> Vec<u8> {
    [tag, kind, offset, count].iter().flat_map(|value| value.to_be_bytes()).collect()
}

/// Strings each ending in a NUL.
fn terminated(values: &[&str]) -> Vec<u8> {
    let mut data = Vec::new();
    for value in values {
        data.extend(value.as_bytes());
        data.push(0);
    }

    data
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A header's entries read back: tag to (type, count, data), and the region's trailer checked as rpm checks it.
    fn read_header(bytes: &[u8]) -> (BTreeMap<u32, (u32, u32, Vec<u8>)>, usize) {
        assert_eq!(bytes[..8], HEADER_MAGIC);
        let number = |at: usize| u32::from_be_bytes(bytes[at..at + 4].try_into().unwrap());
        let (count, size) = (number(8) as usize, number(12) as usize);
        let data = 16 + count * 16;

        let mut entries = BTreeMap::new();
        let mut previous_end = 0;
        for index in 0..count {
            let at = 16 + index * 16;
            let (tag, kind, offset, items) = (number(at), number(at + 4), number(at + 8) as usize, number(at + 12));
            if index == 0 {
                let trailer = &bytes[data + offset..data + offset + 16];
                let trailer_offset = i32::from_be_bytes(trailer[8..12].try_into().unwrap());
                assert_eq!(trailer_offset, -(count as i32 * 16));
                assert_eq!(offset + 16, size, "the trailer ends the data");
                continue;
            }
            assert!(offset >= previous_end, "tag {tag}: data out of order");
            let end = match kind {
                TYPE_INT16 => offset + items as usize * 2,
                TYPE_INT32 => offset + items as usize * 4,
                TYPE_BIN => offset + items as usize,
                _ => {
                    let mut end = offset;
                    for _ in 0..items {
                        end += bytes[data + end..].iter().position(|byte| *byte == 0).unwrap() + 1;
                    }
                    end
                }
            };
            entries.insert(tag, (kind, items, bytes[data + offset..data + end].to_vec()));
            previous_end = end;
        }
        (entries, data + size)
    }

    #[test]
    fn headers_read_back_with_their_region() {
        let mut header = Header::default();
        header.string(TAG_NAME, "geo");
        header.int16(TAG_FILE_MODES, &[0o100755, 0o040755]);
        header.int32(TAG_FILE_SIZES, &[12, 4096]);
        header.strings(TAG_BASE_NAMES, &["game".to_string(), "geo".to_string()]);
        header.i18n(TAG_SUMMARY, "A game");
        let bytes = header.bytes(TAG_REGION);
        let (entries, end) = read_header(&bytes);
        assert_eq!(end, bytes.len());
        assert_eq!(entries[&TAG_NAME].2, b"geo\0");
        assert_eq!(entries[&TAG_FILE_SIZES].2, [0, 0, 0, 12, 0, 0, 16, 0]);
        assert_eq!(entries[&TAG_BASE_NAMES], (TYPE_STRING_ARRAY, 2, b"game\0geo\0".to_vec()));
    }

    #[test]
    fn dependencies_and_capabilities() {
        assert_eq!(
            dependency("SDL3 >= 3.2").unwrap(),
            ("SDL3".to_string(), SENSE_GREATER | SENSE_EQUAL, "3.2".to_string())
        );
        assert_eq!(dependency("zlib").unwrap().1, 0);
        assert!(dependency("zlib ~> 1").is_err());
        assert_eq!(library_capability("libSDL3.so.0", true), "libSDL3.so.0()(64bit)");
        assert_eq!(library_capability("libSDL3.so.0", false), "libSDL3.so.0");
    }

    #[test]
    fn payloads_are_newc_cpio() {
        let files = [
            RpmFile {
                path: "/usr/bin/game".into(),
                mode: 0o100755,
                bytes: b"program",
                link: String::new(),
                flags: 0,
            },
            RpmFile {
                path: "/usr/lib/libgeo.so".into(),
                mode: 0o120777,
                bytes: b"libgeo.so.1",
                link: "libgeo.so.1".into(),
                flags: 0,
            },
        ];
        let archive = cpio(&files, 1_700_000_000).unwrap();
        let text = String::from_utf8_lossy(&archive);
        assert!(text.starts_with("070701"));
        assert!(text.contains("./usr/bin/game\0"));
        assert!(text.contains("TRAILER!!!\0"));
        assert_eq!(archive.len() % 4, 0);
        assert_eq!(&archive[6..14], b"00000001");
        assert_eq!(&archive[14..22], b"000081ed");
        assert_eq!(files[0].digest().len(), 64);
        assert_eq!(files[1].digest(), "");
    }
}
