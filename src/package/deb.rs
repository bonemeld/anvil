//! Debian packages, written directly: an `ar` archive of `debian-binary`, `control.tar.gz` (control, md5sums, the
//! maintainer scripts, conffiles) and `data.tar.xz` (the files under the prefix, `/usr` by default).

use super::tar::{self, Owner};
use super::{cpu_names, Body, Context, Entry};
use crate::ui;
use crate::util::{self, slash};
use anyhow::{bail, Context as _, Result};
use std::path::Path;

// The libraries every Linux system has, which need no Depends of their own
const BASE_LIBRARIES: &[&str] = &["libc.so", "libm.so", "libpthread.so", "libdl.so", "librt.so", "ld-linux", "libutil.so"];

// The C++ runtime's, which `static-runtime` builds do without
const CXX_RUNTIME_LIBRARIES: &[&str] = &["libstdc++.so", "libgcc_s.so"];

/// `name_version[-revision]_architecture.deb`, as Debian names packages.
pub fn file_name(context: &Context) -> String {
    format!("{}_{}_{}.deb", context.name, version(context), architecture(context))
}

/// The deb's bytes.
pub fn write(context: &Context) -> Result<Vec<u8>> {
    let prefix = context.linux_prefix();
    let entries = entries(context, &prefix)?;
    let data_root = format!(".{prefix}/");

    // The data, and what control says of it
    let data = tar::write(&entries, &data_root, context.epoch, &Owner::debian())?;
    let installed_size: u64 = entries
        .iter()
        .map(|entry| match &entry.body {
            Body::File { bytes, .. } => (bytes.len() as u64).div_ceil(1024),
            Body::Link(_) => 1,
        })
        .sum();
    let mut md5sums = String::new();
    let mut conffiles = String::new();
    for entry in &entries {
        let Body::File { bytes, .. } = &entry.body else { continue };
        let path = format!("{}/{}", &prefix[1..], entry.path);
        md5sums.push_str(&format!("{}  {path}\n", hex(&<md5::Md5 as md5::Digest>::digest(bytes))));
        if path.starts_with("etc/") {
            conffiles.push_str(&format!("/{path}\n"));
        }
    }
    let depends = depends(context, &entries, &prefix)?;
    let control = control_text(context, &depends, installed_size);

    // control.tar.gz: the control file, the checksums, the scripts
    let owner = Owner::debian();
    let mut control_tar = Vec::new();
    tar::append(&mut control_tar, "./", b'5', 0o755, &[], "", context.epoch, &owner)?;
    tar::append(&mut control_tar, "./control", b'0', 0o644, control.as_bytes(), "", context.epoch, &owner)?;
    if !conffiles.is_empty() {
        tar::append(
            &mut control_tar,
            "./conffiles",
            b'0',
            0o644,
            conffiles.as_bytes(),
            "",
            context.epoch,
            &owner,
        )?;
    }
    tar::append(&mut control_tar, "./md5sums", b'0', 0o644, md5sums.as_bytes(), "", context.epoch, &owner)?;
    for (name, file) in scripts(context) {
        let path = util::absolute(&context.model.packages[0].root, Path::new(&util::expand_env_placeholders(&file)?));
        let text = std::fs::read(&path).with_context(|| format!("[package.deb] scripts.{name}: reading {}", slash(&path)))?;
        tar::append(&mut control_tar, &format!("./{name}"), b'0', 0o755, &text, "", context.epoch, &owner)?;
    }
    control_tar.extend([0u8; 1024]);

    // The ar archive, its members in the order dpkg reads them
    let mut deb = b"!<arch>\n".to_vec();
    ar_member(&mut deb, "debian-binary", b"2.0\n", context.epoch);
    ar_member(&mut deb, "control.tar.gz", &tar::gzip(&control_tar)?, context.epoch);
    ar_member(&mut deb, "data.tar.xz", &tar::xz(&data)?, context.epoch);

    Ok(deb)
}

/// The layout with the desktop files, the license as Debian's `copyright` file.
fn entries(context: &Context, prefix: &str) -> Result<Vec<Entry>> {
    let mut entries = context.linux_entries(prefix)?;
    if let Some(license) = &context.license_file {
        let installed = format!("share/doc/{}/{}", context.name, license.file_name().unwrap().to_string_lossy());
        let copyright = format!("share/doc/{}/copyright", context.name);
        if !entries.iter().any(|entry| entry.path == copyright) {
            for entry in entries.iter_mut().filter(|entry| entry.path == installed) {
                entry.path = copyright.clone();
            }
        }
        entries.sort_by(|left, right| left.path.cmp(&right.path));
    }

    Ok(entries)
}

/// The control file.
fn control_text(context: &Context, depends: &[String], installed_size: u64) -> String {
    let deb = context.spec.deb.clone().unwrap_or_default();
    let mut text = format!(
        "Package: {}\nVersion: {}\nArchitecture: {}\nMaintainer: {}\nInstalled-Size: {installed_size}\n",
        context.name,
        version(context),
        architecture(context),
        context.maintainer.as_deref().unwrap_or_default()
    );
    for (field, values) in [
        ("Depends", depends),
        ("Recommends", &deb.recommends[..]),
        ("Suggests", &deb.suggests[..]),
        ("Conflicts", &deb.conflicts[..]),
        ("Replaces", &deb.replaces[..]),
        ("Provides", &deb.provides[..]),
    ] {
        if !values.is_empty() {
            text.push_str(&format!("{field}: {}\n", values.join(", ")));
        }
    }
    text.push_str(&format!(
        "Section: {}\nPriority: {}\n",
        deb.section.as_deref().unwrap_or("misc"),
        deb.priority.as_deref().unwrap_or("optional")
    ));
    if let Some(homepage) = &context.homepage {
        text.push_str(&format!("Homepage: {homepage}\n"));
    }

    // The summary, then the long description: each line indented, `.` for an empty one
    text.push_str(&format!("Description: {}\n", context.summary.lines().next().unwrap_or_default()));
    for line in context.description.as_deref().unwrap_or_default().trim().lines() {
        match line.trim_end() {
            "" => text.push_str(" .\n"),
            line => text.push_str(&format!(" {line}\n")),
        }
    }

    text
}

/// Depends: `[package.deb] depends`, with what dpkg-shlibdeps finds (where it runs); else a warning for each library
/// the programs load that no Depends names.
fn depends(context: &Context, entries: &[Entry], prefix: &str) -> Result<Vec<String>> {
    let deb = context.spec.deb.clone().unwrap_or_default();
    let mut depends = deb.depends.clone();
    let shlibdeps = util::which("dpkg-shlibdeps");
    let (needed, _) = super::linux_libraries(entries);

    match deb.shlibdeps {
        Some(true) if shlibdeps.is_none() => bail!(
            "[package.deb] shlibdeps = true, but dpkg-shlibdeps is not on PATH (it comes with dpkg-dev on Debian and Ubuntu); install it, or set shlibdeps = false"
        ),
        Some(false) => {}
        None if shlibdeps.is_none() => {}
        _ => {
            for found in run_shlibdeps(context, entries, prefix, shlibdeps.as_deref().unwrap())? {
                if !depends.contains(&found) {
                    depends.push(found);
                }
            }
            return Ok(depends);
        }
    }

    // Without dpkg's database: name what Depends seems to lack
    let static_runtime = context.model.profile.static_runtime;
    let mentioned = |soname: &str| {
        let stem = soname
            .trim_start_matches("lib")
            .split(".so")
            .next()
            .unwrap_or_default()
            .to_ascii_lowercase();
        let stem = stem.trim_end_matches(|character: char| character.is_ascii_digit() || character == '-');
        depends
            .iter()
            .any(|depend| depend.to_ascii_lowercase().replace('-', "").contains(&stem.replace('-', "")))
    };
    for (soname, _) in needed {
        let base = BASE_LIBRARIES.iter().any(|base| soname.starts_with(base));
        let runtime = CXX_RUNTIME_LIBRARIES.iter().any(|runtime| soname.starts_with(runtime));
        if base || (runtime && static_runtime) || mentioned(&soname) {
            continue;
        }
        let package = soname.split(".so").next().unwrap_or(&soname).to_ascii_lowercase();
        let suggestion = match soname.starts_with("libstdc++") {
            true => "libstdc++6".to_string(),
            false => format!(
                "{package}{}",
                soname
                    .rsplit(".so.")
                    .next()
                    .filter(|_| soname.contains(".so."))
                    .map(|version| format!("-{version}"))
                    .unwrap_or_default()
            ),
        };
        ui::warn(&format!(
            "deb: the programs load {soname}, and [package.deb] depends names nothing that provides it; add the package that does (on Debian and Ubuntu, likely \"{suggestion}\"), or build on Debian or Ubuntu, where dpkg-shlibdeps finds them"
        ));
    }

    Ok(depends)
}

/// dpkg-shlibdeps over the package's ELF files, laid out as a Debian source tree would hold them: its
/// `${shlibs:Depends}`.
fn run_shlibdeps(context: &Context, entries: &[Entry], prefix: &str, program: &Path) -> Result<Vec<String>> {
    let scratch = context.staging.join("deb");
    let _ = std::fs::remove_dir_all(&scratch);
    let tree = scratch.join("debian").join(&context.name);
    std::fs::create_dir_all(&tree)?;
    std::fs::write(
        scratch.join("debian/control"),
        format!("Source: {name}\n\nPackage: {name}\nArchitecture: any\n", name = context.name),
    )?;

    // The files, the links between them, and which are ELF
    let mut elf_files = Vec::new();
    for entry in entries {
        let path = tree.join(&prefix[1..]).join(&entry.path);
        std::fs::create_dir_all(path.parent().unwrap())?;
        match &entry.body {
            Body::File { bytes, kind } => {
                std::fs::write(&path, bytes)?;
                if *kind != super::FileKind::Data && crate::elf::read(bytes).is_some() {
                    elf_files.push(path);
                }
            }
            Body::Link(name) => {
                #[cfg(unix)]
                std::os::unix::fs::symlink(name, &path)?;
                #[cfg(not(unix))]
                let _ = name;
            }
        }
    }
    if elf_files.is_empty() {
        return Ok(Vec::new());
    }

    let mut command = std::process::Command::new(program);
    command
        .current_dir(&scratch)
        .arg("-O")
        .arg("--ignore-missing-info")
        .arg(format!("-x{}", context.name));
    for file in &elf_files {
        command.arg(format!("-e{}", slash(file.strip_prefix(&scratch).unwrap_or(file))));
    }
    let output = command.output().with_context(|| format!("running {}", slash(program)))?;
    if !output.status.success() {
        bail!(
            "dpkg-shlibdeps failed (set [package.deb] shlibdeps = false and list depends yourself to do without it):\n{}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }

    let text = String::from_utf8_lossy(&output.stdout);
    let found = text
        .lines()
        .filter_map(|line| line.strip_prefix("shlibs:Depends="))
        .flat_map(|list| list.split(','))
        .map(|depend| depend.trim().to_string())
        .filter(|depend| !depend.is_empty())
        .collect();

    Ok(found)
}

/// The maintainer scripts, by the names dpkg runs them by.
fn scripts(context: &Context) -> Vec<(&'static str, String)> {
    let Some(scripts) = context.spec.deb.as_ref().and_then(|deb| deb.scripts.clone()) else {
        return Vec::new();
    };

    [
        ("preinst", scripts.preinst),
        ("postinst", scripts.postinst),
        ("prerm", scripts.prerm),
        ("postrm", scripts.postrm),
    ]
    .into_iter()
    .filter_map(|(name, file)| file.map(|file| (name, file)))
    .collect()
}

/// The Version field: the project's version as Debian compares versions, with the revision.
fn version(context: &Context) -> String {
    let revision = context.spec.deb.as_ref().and_then(|deb| deb.revision.as_deref());
    super::spec::debian_version(context.version.as_deref().unwrap_or_default(), revision).unwrap_or_default()
}

fn architecture(context: &Context) -> String {
    let given = context.spec.deb.as_ref().and_then(|deb| deb.architecture.clone());
    given.unwrap_or_else(|| cpu_names(context.model.toolchain.platform.cpu).0.to_string())
}

/// One member of an `ar` archive: its 60-byte header, its bytes, a newline to an even size.
fn ar_member(archive: &mut Vec<u8>, name: &str, bytes: &[u8], epoch: u64) {
    archive.extend(format!("{name:<16}{epoch:<12}{:<6}{:<6}{:<8}{:<10}`\n", 0, 0, "100644", bytes.len()).as_bytes());
    archive.extend(bytes);
    if bytes.len() % 2 == 1 {
        archive.push(b'\n');
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An ar archive's members: (name, content).
    fn read_ar(archive: &[u8]) -> Vec<(String, Vec<u8>)> {
        assert!(archive.starts_with(b"!<arch>\n"));
        let mut members = Vec::new();
        let mut at = 8;
        while at < archive.len() {
            let header = std::str::from_utf8(&archive[at..at + 60]).unwrap();
            assert!(header.ends_with("`\n"));
            let size: usize = header[48..58].trim().parse().unwrap();
            members.push((header[..16].trim().to_string(), archive[at + 60..at + 60 + size].to_vec()));
            at += 60 + size + size % 2;
        }
        members
    }

    #[test]
    fn ar_members_are_padded_to_even_sizes() {
        let mut archive = b"!<arch>\n".to_vec();
        ar_member(&mut archive, "debian-binary", b"2.0\n", 0);
        ar_member(&mut archive, "odd", b"abc", 1_700_000_000);
        ar_member(&mut archive, "last", b"x", 0);
        let members = read_ar(&archive);
        assert_eq!(
            members,
            [
                ("debian-binary".to_string(), b"2.0\n".to_vec()),
                ("odd".to_string(), b"abc".to_vec()),
                ("last".to_string(), b"x".to_vec())
            ]
        );
        assert_eq!(archive.len() % 2, 0);
    }
}
