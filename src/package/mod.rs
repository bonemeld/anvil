//! `anvil package`: builds (release unless `-p` names another profile), takes the files `anvil install` would install,
//! and writes one package per format: zip and tar archives, deb and rpm for Linux, msi (through WiX) for Windows.
//! Programs and shared libraries are stripped and signed on copies, so the build's own files stay as they are.

mod deb;
mod msi;
mod rpm;
mod sign;
pub mod spec;
mod tar;
mod zip;

use crate::commands;
use crate::install::{self, Content};
use crate::manifest::{IconSpec, PackageSpec};
use crate::platform::{Cpu, Os, Platform};
use crate::project::Model;
use crate::ui;
use crate::util::{self, slash};
use crate::BuildArgs;
use anyhow::{bail, Context as _, Result};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

// Zip's DOS times start in 1980
const ZIP_EPOCH: u64 = 315_532_800;

// Mach-O's magic numbers (thin 32- and 64-bit, either byte order) and the file types of programs and libraries
const MACH_O_MAGICS: [[u8; 4]; 4] = [
    [0xfe, 0xed, 0xfa, 0xce],
    [0xfe, 0xed, 0xfa, 0xcf],
    [0xce, 0xfa, 0xed, 0xfe],
    [0xcf, 0xfa, 0xed, 0xfe],
];
const MACH_O_EXECUTE: u32 = 2;
const MACH_O_DYLIB: u32 = 6;
const MACH_O_BUNDLE: u32 = 8;

/// A package format.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Zip,
    TarGz,
    TarXz,
    Deb,
    Rpm,
    Msi,
    Dmg,
    Pkg,
}

/// What a file of the layout is: its mode in the packages, and whether it is stripped and signed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileKind {
    Program,
    Library,
    Data,
}

/// One file or link of a package, at its path under the package's root (forward slashes).
pub struct Entry {
    pub path: String,
    pub body: Body,
}

pub enum Body {
    File {
        bytes: Vec<u8>,
        kind: FileKind,
    },
    /// A symbolic link to a file of the same folder, by its name.
    Link(String),
}

/// What every format's writer reads: the project, `[package]`, the files, and the time stamp they all get.
pub struct Context<'a> {
    pub model: &'a Model,
    pub spec: PackageSpec,
    pub name: String,
    pub version: Option<String>,
    pub summary: String,
    /// The long description: `description-file`'s text.
    pub description: Option<String>,
    pub vendor: Option<String>,
    pub maintainer: Option<String>,
    pub homepage: Option<String>,
    /// [project] license, an SPDX expression.
    pub license: Option<String>,
    pub license_file: Option<PathBuf>,
    /// The layout `anvil install` would write, with `[package] files` and the license.
    pub entries: Vec<Entry>,
    /// Seconds since 1970 every entry and package is stamped with.
    pub epoch: u64,
    /// Anvil's folder for packaging (out/<profile>/package).
    pub staging: PathBuf,
    /// The packaged programs' paths in the layout, by target: what shortcuts start.
    pub programs: Vec<(String, String)>,
}

/// `anvil package [targets] [--format F]... [--out DIR]`.
pub fn package(start_dir: &Path, build: &BuildArgs, names: &[String], requested: &[String], out: Option<&Path>) -> Result<()> {
    let mut build = build.clone();
    if !build.release && build.profile.is_none() {
        build.release = true;
    }

    // The formats, each checked before anything builds
    let model = commands::load_model_naming(start_dir, &build, names)?;
    let manifest = &model.packages[0].manifest;
    let spec = manifest.package.clone().unwrap_or_default();
    let formats = choose_formats(&model, &spec, requested)?;
    for format in &formats {
        spec::check_format(manifest, *format).with_context(|| format!("{}", slash(&model.root.join(crate::project::MANIFEST_NAME))))?;
    }
    if formats.contains(&Format::Msi) {
        msi::tools(&spec)?;
    }

    // The targets: those named, else [package] targets, else what `anvil install` installs
    let names = match (names.is_empty(), &spec.targets) {
        (true, Some(targets)) => targets.clone(),
        _ => names.to_vec(),
    };
    let packaged = install::packaged_targets(&model, &names)?;
    if model.profile.debug_runtime {
        ui::warn(&format!(
            "profile `{}` uses the debug C runtime, which other machines lack: its files go under debug/ as `anvil install` lays them out; package a release profile for users",
            model.profile.name
        ));
    }
    let out_folder = match out {
        Some(out) => util::absolute(&std::env::current_dir()?, out),
        None => model.out_root.join("dist"),
    };
    commands::mark_output(&model.out_root, Some(&out_folder))?;

    // Build, then lay the files out
    let (model, plan) = commands::build_roots(model, &build, &packaged)?;
    let staging = model.out_dir.join("package");
    let files = install::collect(&model, &plan, staging.join("prefix"), &packaged)?;
    let mut context = Context::new(&model, spec, staging)?;
    context.lay_out(files)?;
    context.check_shortcuts(&packaged)?;
    context.strip_and_sign()?;

    // One package per format
    std::fs::create_dir_all(&out_folder).with_context(|| format!("creating {}", slash(&out_folder)))?;
    for format in formats {
        let path = context.write(format, &out_folder)?;
        let size = std::fs::metadata(&path).map(|metadata| metadata.len()).unwrap_or_default();
        let shown = util::rel(&path, &std::env::current_dir()?);
        ui::status("Packaged", &format!("{shown} ({})", human_size(size)));
    }

    Ok(())
}

impl Format {
    pub const ALL: [Format; 8] = [
        Format::Zip,
        Format::TarGz,
        Format::TarXz,
        Format::Deb,
        Format::Rpm,
        Format::Msi,
        Format::Dmg,
        Format::Pkg,
    ];

    pub fn parse(text: &str) -> Option<Format> {
        Format::ALL.into_iter().find(|format| format.name() == text)
    }

    pub fn name(self) -> &'static str {
        match self {
            Format::Zip => "zip",
            Format::TarGz => "tar.gz",
            Format::TarXz => "tar.xz",
            Format::Deb => "deb",
            Format::Rpm => "rpm",
            Format::Msi => "msi",
            Format::Dmg => "dmg",
            Format::Pkg => "pkg",
        }
    }

    /// The system whose programs it installs (None: an archive, for any).
    fn system(self) -> Option<Os> {
        match self {
            Format::Zip | Format::TarGz | Format::TarXz => None,
            Format::Deb | Format::Rpm => Some(Os::Linux),
            Format::Msi => Some(Os::Windows),
            Format::Dmg | Format::Pkg => Some(Os::Macos),
        }
    }

    /// Why it cannot be built for this build here, or None.
    fn unavailable(self, target: Os) -> Option<String> {
        let host = Platform::host().os;
        match self.system() {
            Some(system) if system != target => Some(format!(
                "{}: packages {} programs; this build is for {}",
                self.name(),
                system_name(system),
                system_name(target).to_ascii_lowercase()
            )),
            Some(Os::Windows) if host != Os::Windows => Some(format!("{}: WiX builds MSI packages on Windows only", self.name())),
            _ => None,
        }
    }
}

/// The formats to build: those asked for (each must be buildable here), else `[package] formats` that package this
/// build's system (naming those left out), else zip for Windows programs and tar.gz for the others.
fn choose_formats(model: &Model, spec: &PackageSpec, requested: &[String]) -> Result<Vec<Format>> {
    let target = model.toolchain.platform.os;

    // `--format`: exactly those
    if !requested.is_empty() {
        let mut formats = Vec::new();
        for name in requested {
            let Some(format) = Format::parse(name) else {
                let hint = util::did_you_mean(name, Format::ALL.iter().map(|format| format.name()));
                bail!(
                    "--format {name}{hint}: Anvil builds {}",
                    Format::ALL.map(|format| format.name()).join(", ")
                );
            };
            if let Some(reason) = format.unavailable(target) {
                bail!("--format {name}: {reason}");
            }
            check_supported(format)?;
            if !formats.contains(&format) {
                formats.push(format);
            }
        }
        return Ok(formats);
    }

    // [package] formats, less those for other systems
    let Some(listed) = &spec.formats else {
        return Ok(vec![if target == Os::Windows { Format::Zip } else { Format::TarGz }]);
    };
    let mut formats = Vec::new();
    for format in listed.iter().filter_map(|name| Format::parse(name)) {
        match format.unavailable(target) {
            Some(reason) => ui::note(&format!("skipping {reason}")),
            None => {
                check_supported(format)?;
                formats.push(format);
            }
        }
    }
    if formats.is_empty() {
        bail!(
            "[package] formats lists none for {} programs ({}); add one (zip, tar.gz, tar.xz{}), or pass --format",
            system_name(target),
            listed.join(", "),
            match target {
                Os::Windows => ", msi",
                Os::Linux => ", deb, rpm",
                Os::Macos => "",
            }
        );
    }

    Ok(formats)
}

/// dmg and pkg come later: an error rather than an archive the user did not ask for.
fn check_supported(format: Format) -> Result<()> {
    if matches!(format, Format::Dmg | Format::Pkg) {
        bail!(
            "{}: Anvil does not build macOS installers yet; package macOS programs as tar.gz or zip (`--format tar.gz`), and take {} out of [package] formats until then",
            format.name(),
            format.name()
        );
    }

    Ok(())
}

impl<'a> Context<'a> {
    /// `[package]` with its defaults, and `{env:NAME}` filled in.
    fn new(model: &'a Model, spec: PackageSpec, staging: PathBuf) -> Result<Context<'a>> {
        let manifest = &model.packages[0].manifest;
        let project = manifest.project.clone().unwrap_or_default();
        let root = &model.packages[0].root;
        let text = |value: Option<&String>| value.map(|value| util::expand_env_placeholders(value)).transpose();
        let path = |value: Option<&String>| -> Result<Option<PathBuf>> {
            let Some(value) = text(value)? else { return Ok(None) };
            let path = util::absolute(root, Path::new(&value));
            if !path.is_file() {
                bail!("[package]: {} does not exist", slash(&path));
            }
            Ok(Some(path))
        };

        let description_file = path(spec.description_file.as_ref())?;
        let description = match &description_file {
            Some(file) => Some(std::fs::read_to_string(file).with_context(|| format!("reading {}", slash(file)))?),
            None => None,
        };
        let name = util::expand_env_placeholders(&spec::package_name(manifest))?;
        let summary = text(spec.summary.as_ref().or(project.description.as_ref()))?.unwrap_or_else(|| name.clone());

        Ok(Context {
            model,
            name,
            version: text(spec.version.as_ref().or(project.version.as_ref()))?,
            summary,
            description,
            vendor: text(spec.vendor.as_ref())?,
            maintainer: text(spec.maintainer.as_ref().or(project.authors.iter().flatten().next()))?,
            homepage: text(spec.homepage.as_ref())?,
            license: project.license.clone(),
            license_file: path(spec.license_file.as_ref())?,
            entries: Vec::new(),
            epoch: 0,
            staging,
            programs: Vec::new(),
            spec,
        })
    }

    /// The install's files (less the install manifest, which is install bookkeeping), `[package] files` and the
    /// license; then the time stamp from them.
    fn lay_out(&mut self, files: Vec<install::InstallFile>) -> Result<()> {
        let mut sources = Vec::new();
        for file in files {
            let body = match file.content {
                Content::Copy(source) => {
                    let bytes = std::fs::read(&source).with_context(|| format!("reading {}", slash(&source)))?;
                    let kind = file_kind(&file.destination, &bytes, &source);
                    sources.push(source);

                    // A target's program, which shortcuts start
                    let target = file.owner.strip_prefix("target `").and_then(|rest| rest.strip_suffix('`'));
                    if let Some(target) = target.filter(|_| kind == FileKind::Program) {
                        if !self.programs.iter().any(|(name, _)| name == target) {
                            self.programs.push((target.to_string(), file.destination.clone()));
                        }
                    }
                    Body::File { bytes, kind }
                }
                Content::Text(text) => Body::File {
                    bytes: text.into_bytes(),
                    kind: FileKind::Data,
                },
                Content::Link(name) => Body::Link(name),
            };
            self.entries.push(Entry {
                path: file.destination,
                body,
            });
        }

        // [package] files: each glob's matches at their path under its fixed part
        let root = self.model.packages[0].root.clone();
        for (index, rule) in self.spec.files.clone().iter().enumerate() {
            let to = util::expand_env_placeholders(&rule.to)?;
            let to = to.trim_matches('/').to_string();
            check_layout_path(&to).with_context(|| format!("[[package.files]] #{}: to = \"{}\"", index + 1, rule.to))?;
            let mut found = false;
            for pattern in rule.from.to_vec() {
                let pattern = util::expand_env_placeholders(&pattern)?;
                for (source, relative) in matching_files(&root, &pattern, &self.model.out_root)? {
                    let destination = if to.is_empty() { relative } else { format!("{to}/{relative}") };
                    self.add_file(&destination, &source, "[package] files")?;
                    sources.push(source);
                    found = true;
                }
            }
            if !found {
                bail!(
                    "[[package.files]] #{}: from = {:?} matches no file under {}",
                    index + 1,
                    rule.from.to_vec(),
                    slash(&root)
                );
            }
        }

        // The license, where each system keeps it
        if let Some(license) = self.license_file.clone() {
            let destination = format!("share/doc/{}/{}", self.name, license.file_name().unwrap().to_string_lossy());
            self.add_file(&destination, &license, "[package] license-file")?;
            sources.push(license);
        }
        self.entries.sort_by(|left, right| left.path.cmp(&right.path));

        self.epoch = source_date_epoch(self.model, &sources)?;
        Ok(())
    }

    /// Shortcuts and associations start programs the packages hold.
    fn check_shortcuts(&self, packaged: &[usize]) -> Result<()> {
        let associations = self
            .spec
            .msi
            .iter()
            .flat_map(|msi| &msi.association)
            .map(|association| &association.target);
        for name in self.spec.shortcut.iter().map(|shortcut| &shortcut.target).chain(associations) {
            let index = self.model.find_target(name)?;
            if !packaged.contains(&index) {
                bail!("[package]: a shortcut or association starts `{name}`, which is not packaged; add it to [package] targets");
            }
        }

        Ok(())
    }

    /// Strips ELF and Mach-O programs and libraries (`[package] strip`, default true), and signs Windows ones
    /// (`[package.sign] windows`), on copies in the staging folder.
    fn strip_and_sign(&mut self) -> Result<()> {
        let platform = self.model.toolchain.platform.clone();
        let stage = self.staging.join("stage");
        let _ = std::fs::remove_dir_all(&stage);

        // Stripping: ELF and Mach-O only (a Windows program's debug information is its PDB)
        let strip = self.spec.strip.unwrap_or(true) && platform.os != Os::Windows;
        let strip_program = match strip {
            true => strip_program(self.model),
            false => None,
        };
        if strip && strip_program.is_none() && self.entries.iter().any(|entry| entry.is_binary()) {
            ui::warn(&format!(
                "no strip program found for {} binaries (looked for {}): the packages hold them unstripped; install binutils or LLVM, or set [package] strip = false",
                system_name(platform.os),
                if platform.os == Os::Macos { "strip" } else { "llvm-strip and strip" }
            ));
        }

        // Signing: Windows programs and DLLs
        let signer = match (&self.spec.sign, platform.os) {
            (Some(sign), Os::Windows) => sign.windows.as_ref().map(|command| command.to_command()),
            _ => None,
        };

        for entry in &mut self.entries {
            let Body::File { bytes, kind } = &mut entry.body else { continue };
            let binary = *kind != FileKind::Data;
            let stripped = binary && strip_program.is_some() && !is_pe(bytes);
            let signed = binary && signer.is_some() && is_pe(bytes);
            if !stripped && !signed {
                continue;
            }

            // A copy to change
            let copy = stage.join(&entry.path);
            std::fs::create_dir_all(copy.parent().unwrap())?;
            std::fs::write(&copy, &*bytes).with_context(|| format!("writing {}", slash(&copy)))?;
            if stripped {
                let (program, args) = strip_program.as_ref().unwrap();
                run_tool(program, args, &copy)?;
                if platform.os == Os::Macos {
                    // Stripping drops the ad-hoc signature arm64 programs need to start
                    run_tool(Path::new("codesign"), &["--force".into(), "--sign".into(), "-".into()], &copy)?;
                }
            }
            if signed {
                sign::sign(signer.as_ref().unwrap(), &copy)?;
            }
            *bytes = std::fs::read(&copy).with_context(|| format!("reading {}", slash(&copy)))?;
        }

        Ok(())
    }

    /// Writes one format's package into `folder`; returns its path.
    fn write(&self, format: Format, folder: &Path) -> Result<PathBuf> {
        let path = folder.join(self.file_name(format));
        let bytes = match format {
            Format::Zip => zip::write(&self.entries, &self.archive_root(), self.epoch)?,
            Format::TarGz => tar::gzip(&tar::write(&self.entries, &self.archive_root(), self.epoch, &tar::Owner::archive())?)?,
            Format::TarXz => tar::xz(&tar::write(&self.entries, &self.archive_root(), self.epoch, &tar::Owner::archive())?)?,
            Format::Deb => deb::write(self)?,
            Format::Rpm => rpm::write(self)?,
            Format::Msi => {
                msi::write(self, &path)?;
                return Ok(path);
            }
            Format::Dmg | Format::Pkg => unreachable!("checked before building"),
        };
        std::fs::write(&path, bytes).with_context(|| format!("writing {}", slash(&path)))?;

        Ok(path)
    }

    /// `{name}-{version}-{platform}.{ext}` (or `[package] file-name`); deb and rpm name theirs as their systems do.
    fn file_name(&self, format: Format) -> String {
        match format {
            Format::Deb => deb::file_name(self),
            Format::Rpm => rpm::file_name(self),
            _ => format!("{}.{}", self.base_name(), format.name()),
        }
    }

    /// The archive and msi file name without its extension.
    fn base_name(&self) -> String {
        let template = self.spec.file_name.clone().unwrap_or_else(|| "{name}-{version}-{platform}".to_string());
        let template = match &self.version {
            Some(_) => template,
            None => template.replace("-{version}", "").replace("{version}", ""),
        };

        let filled = template
            .replace("{name}", &self.name)
            .replace("{version}", self.version.as_deref().unwrap_or_default())
            .replace("{platform}", &platform_name(&self.model.toolchain.platform))
            .replace("{profile}", &self.model.profile.name);
        util::expand_env_placeholders(&filled).unwrap_or(filled)
    }

    /// The top folder of archives (`name-version-platform/`), or "" with `top-folder = false`.
    fn archive_root(&self) -> String {
        match self.spec.top_folder.unwrap_or(true) {
            true => format!("{}/", self.base_name()),
            false => String::new(),
        }
    }

    /// The icon for `os`: `icon`'s, or the one path when its extension is that system's.
    pub fn icon(&self, os: Os) -> Option<PathBuf> {
        let wanted = match os {
            Os::Windows => "ico",
            _ => "png",
        };
        let written = match self.spec.icon.as_ref()? {
            IconSpec::Path(path) => Some(path.clone()).filter(|path| path.to_ascii_lowercase().ends_with(&format!(".{wanted}"))),
            IconSpec::Platforms { windows, linux } => match os {
                Os::Windows => windows.clone(),
                _ => linux.clone(),
            },
        }?;

        let expanded = util::expand_env_placeholders(&written).ok()?;
        Some(util::absolute(&self.model.packages[0].root, Path::new(&expanded)))
    }

    /// The entries with Linux's desktop files: one per shortcut, and the icon they show.
    pub fn linux_entries(&self, prefix: &str) -> Result<Vec<Entry>> {
        let mut entries: Vec<Entry> = self.entries.iter().map(Entry::clone).collect();
        let icon = self.icon(Os::Linux);
        if let (Some(icon), false) = (&icon, self.spec.shortcut.is_empty()) {
            let bytes = std::fs::read(icon).with_context(|| format!("reading {}", slash(icon)))?;
            entries.push(Entry {
                path: format!("share/icons/hicolor/256x256/apps/{}.png", self.name),
                body: Body::File { bytes, kind: FileKind::Data },
            });
        }
        for shortcut in &self.spec.shortcut {
            let program = self.program_path(&shortcut.target)?;
            let name = shortcut.name.clone().unwrap_or_else(|| shortcut.target.clone());
            let mut exec = format!("{prefix}/{program}");
            for arg in &shortcut.args {
                exec.push(' ');
                exec.push_str(&desktop_quote(arg));
            }
            let mut text = format!("[Desktop Entry]\nType=Application\nName={name}\nExec={exec}\nTerminal=false\n");
            if !self.summary.is_empty() {
                text.push_str(&format!("Comment={}\n", self.summary));
            }
            if icon.is_some() {
                text.push_str(&format!("Icon={}\n", self.name));
            }
            if !shortcut.categories.is_empty() {
                text.push_str(&format!("Categories={};\n", shortcut.categories.join(";")));
            }
            entries.push(Entry {
                path: format!("share/applications/{}.desktop", shortcut.target),
                body: Body::File {
                    bytes: text.into_bytes(),
                    kind: FileKind::Data,
                },
            });
        }
        entries.sort_by(|left, right| left.path.cmp(&right.path));

        Ok(entries)
    }

    /// Where deb and rpm packages install: `[package.linux] prefix` (default /usr), without a trailing slash.
    pub fn linux_prefix(&self) -> String {
        let prefix = self
            .spec
            .linux
            .as_ref()
            .and_then(|linux| linux.prefix.clone())
            .unwrap_or_else(|| "/usr".to_string());
        prefix.trim_end_matches('/').to_string()
    }

    /// A packaged program's path in the layout: `bin/game`.
    pub fn program_path(&self, target: &str) -> Result<String> {
        match self.programs.iter().find(|(name, _)| name == target) {
            Some((_, path)) => Ok(path.clone()),
            None => bail!("[package]: a shortcut or association starts `{target}`, which is not packaged; add it to [package] targets"),
        }
    }

    /// Adds a file the project has; two files for one path are an error.
    fn add_file(&mut self, destination: &str, source: &Path, owner: &str) -> Result<()> {
        if let Some(existing) = self
            .entries
            .iter()
            .find(|entry| util::path_key(Path::new(&entry.path)) == util::path_key(Path::new(destination)))
        {
            bail!(
                "{owner} would put {} at {destination}, where the package already has {}; choose another `to`",
                slash(source),
                existing.path
            );
        }

        let bytes = std::fs::read(source).with_context(|| format!("reading {}", slash(source)))?;
        let kind = file_kind(destination, &bytes, source);
        self.entries.push(Entry {
            path: destination.to_string(),
            body: Body::File { bytes, kind },
        });

        Ok(())
    }
}

impl Entry {
    /// A program or library made by a compiler (what strip takes).
    fn is_binary(&self) -> bool {
        matches!(&self.body, Body::File { kind, .. } if *kind != FileKind::Data)
    }

    fn clone(&self) -> Entry {
        Entry {
            path: self.path.clone(),
            body: match &self.body {
                Body::File { bytes, kind } => Body::File {
                    bytes: bytes.clone(),
                    kind: *kind,
                },
                Body::Link(name) => Body::Link(name.clone()),
            },
        }
    }
}

impl FileKind {
    /// Its permissions: programs (and, unless `libraries_plain`, libraries) executable.
    pub fn mode(self, libraries_plain: bool) -> u32 {
        match self {
            FileKind::Program => 0o755,
            FileKind::Library if !libraries_plain => 0o755,
            _ => 0o644,
        }
    }
}

/// The folders the entries need under `root` (each once, parents first) and the entries, sorted by path: what
/// archives list. A folder's path has no trailing slash; `root` is a prefix ending in `/`, or "".
pub fn tree<'a>(entries: &'a [Entry], root: &str) -> Vec<(String, Option<&'a Body>)> {
    let mut items: Vec<(String, Option<&Body>)> = Vec::new();
    let mut folders = std::collections::BTreeSet::new();
    for entry in entries {
        let full = format!("{root}{}", entry.path);
        let mut end = 0;
        while let Some(position) = full[end..].find('/') {
            end += position;
            folders.insert(full[..end].to_string());
            end += 1;
        }
        items.push((full, Some(&entry.body)));
    }
    items.extend(folders.into_iter().map(|folder| (folder, None)));
    items.sort_by(|left, right| left.0.cmp(&right.0));

    items
}

/// A link's file in the same list, following links: what zip stores in its place.
pub fn link_target<'a>(entries: &'a [Entry], link_path: &str, name: &str) -> Option<&'a [u8]> {
    let folder = link_path.rsplit_once('/').map(|(folder, _)| format!("{folder}/")).unwrap_or_default();
    let target = format!("{folder}{name}");
    let entry = entries.iter().find(|entry| entry.path == target)?;
    match &entry.body {
        Body::File { bytes, .. } => Some(bytes),
        Body::Link(next) if next != name => link_target(entries, &target, next),
        Body::Link(_) => None,
    }
}

/// The shared libraries the ELF files load that the package does not ship, and those it ships: by soname, each with
/// whether it is 64-bit (rpm's `()(64bit)`).
pub fn linux_libraries(entries: &[Entry]) -> (BTreeSet<(String, bool)>, BTreeSet<(String, bool)>) {
    let mut needed = BTreeSet::new();
    let mut provided = BTreeSet::new();
    for entry in entries {
        let Body::File { bytes, .. } = &entry.body else { continue };
        let Some(elf) = crate::elf::read(bytes) else { continue };
        for library in &elf.needed {
            needed.insert((library.clone(), elf.is_64_bit));
        }
        if elf.kind == crate::elf::ElfKind::SharedLibrary {
            let file_name = entry.path.rsplit('/').next().unwrap_or_default().to_string();
            provided.insert((elf.soname.clone().unwrap_or(file_name), elf.is_64_bit));
        }
    }
    let needed = needed
        .into_iter()
        .filter(|(library, _)| !provided.iter().any(|(own, _)| own == library))
        .collect();

    (needed, provided)
}

/// `windows-x64`, `linux-arm64`, `macos-arm64`.
pub fn platform_name(platform: &Platform) -> String {
    let system = match platform.os {
        Os::Windows => "windows",
        Os::Linux => "linux",
        Os::Macos => "macos",
    };
    format!("{system}-{}", platform.cpu.name())
}

fn system_name(os: Os) -> &'static str {
    match os {
        Os::Windows => "Windows",
        Os::Linux => "Linux",
        Os::Macos => "macOS",
    }
}

/// `processor` as Debian and rpm name it.
pub fn cpu_names(cpu: Cpu) -> (&'static str, &'static str) {
    match cpu {
        Cpu::X64 => ("amd64", "x86_64"),
        Cpu::X86 => ("i386", "i686"),
        Cpu::Arm64 => ("arm64", "aarch64"),
        Cpu::Arm => ("armhf", "armv7hl"),
    }
}

/// What a file is, by its first bytes: an ELF, Mach-O or PE program or library, a script marked executable, or data.
fn file_kind(destination: &str, bytes: &[u8], source: &Path) -> FileKind {
    if let Some(elf) = crate::elf::read(bytes) {
        return match elf.kind {
            crate::elf::ElfKind::Program => FileKind::Program,
            crate::elf::ElfKind::SharedLibrary => FileKind::Library,
            crate::elf::ElfKind::Other => FileKind::Data,
        };
    }
    if bytes.len() >= 16 && MACH_O_MAGICS.iter().any(|magic| bytes[..4] == *magic) {
        let little_endian = bytes[0] == 0xce || bytes[0] == 0xcf;
        let field: [u8; 4] = bytes[12..16].try_into().unwrap();
        let file_type = if little_endian {
            u32::from_le_bytes(field)
        } else {
            u32::from_be_bytes(field)
        };
        return match file_type {
            MACH_O_EXECUTE => FileKind::Program,
            MACH_O_DYLIB | MACH_O_BUNDLE => FileKind::Library,
            _ => FileKind::Data,
        };
    }
    if is_pe(bytes) {
        return match destination.to_ascii_lowercase().ends_with(".exe") {
            true => FileKind::Program,
            false => FileKind::Library,
        };
    }
    if bytes.starts_with(b"#!") && is_executable(source) {
        return FileKind::Program;
    }

    FileKind::Data
}

fn is_pe(bytes: &[u8]) -> bool {
    bytes.starts_with(b"MZ")
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).is_ok_and(|metadata| metadata.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable(_path: &Path) -> bool {
    false
}

/// The program that strips this build's binaries, with its arguments: the toolchain's own (binutils' strip beside
/// gcc, a cross prefix's, llvm-strip beside clang), else one on PATH; `strip -x` for Mach-O.
fn strip_program(model: &Model) -> Option<(PathBuf, Vec<String>)> {
    let toolchain = &model.toolchain;
    if toolchain.platform.os == Os::Macos {
        return util::which("strip").map(|strip| (strip, vec!["-x".to_string()]));
    }

    let folder = toolchain.cxx.parent().map(Path::to_path_buf).unwrap_or_default();
    let exe = if cfg!(windows) { ".exe" } else { "" };
    let mut candidates = Vec::new();
    if toolchain.platform.triple.is_some() {
        candidates.push(folder.join(format!("{}strip{exe}", toolchain.platform.gnu_prefix())));
    }
    candidates.push(folder.join(format!("llvm-strip{exe}")));
    if Platform::host().os == Os::Linux && !toolchain.platform.is_cross() {
        candidates.push(folder.join(format!("strip{exe}")));
    }
    let found = candidates
        .into_iter()
        .find(|candidate| candidate.is_file())
        .or_else(|| util::which("llvm-strip"))
        .or_else(|| {
            (Platform::host().os == Os::Linux && !toolchain.platform.is_cross())
                .then(|| util::which("strip"))
                .flatten()
        });

    found.map(|program| (program, vec!["--strip-unneeded".to_string()]))
}

/// Runs a tool over one file, failing with its output.
fn run_tool(program: &Path, args: &[String], file: &Path) -> Result<()> {
    let output = std::process::Command::new(program)
        .args(args)
        .arg(file)
        .output()
        .with_context(|| format!("running {}", slash(program)))?;
    if !output.status.success() {
        bail!(
            "{} {} {} failed: {}",
            slash(program),
            args.join(" "),
            slash(file),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }

    Ok(())
}

/// `SOURCE_DATE_EPOCH`, else the newest of the inputs: the packaged files the project has, the sources of its
/// targets, its manifest. Same inputs, same packages.
fn source_date_epoch(model: &Model, sources: &[PathBuf]) -> Result<u64> {
    if let Ok(text) = std::env::var("SOURCE_DATE_EPOCH") {
        return text
            .trim()
            .parse()
            .map_err(|_| anyhow::anyhow!("SOURCE_DATE_EPOCH = \"{text}\": expected seconds since 1970 (`git log -1 --format=%ct`)"));
    }

    let project_files = sources.iter().filter(|source| util::strip_prefix_ci(source, &model.out_root).is_none());
    let target_sources = model
        .targets
        .iter()
        .filter(|target| model.packages[target.package].member)
        .flat_map(|target| &target.sources);
    let manifests = model.packages.iter().filter_map(|package| package.manifest.file.as_ref());
    let newest = project_files
        .chain(target_sources)
        .chain(manifests)
        .filter_map(|path| std::fs::metadata(path).and_then(|metadata| metadata.modified()).ok())
        .filter_map(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|duration| duration.as_secs())
        .max();

    Ok(newest.unwrap_or(ZIP_EPOCH).max(ZIP_EPOCH))
}

/// The files a `[package] files` pattern matches under the root, each with its path under the pattern's fixed part.
fn matching_files(root: &Path, pattern: &str, out_root: &Path) -> Result<Vec<(PathBuf, String)>> {
    let (base, glob) = crate::targets::split_pattern(root, pattern);
    let Some(glob) = glob else {
        if base.is_file() {
            return Ok(vec![(base.clone(), base.file_name().unwrap().to_string_lossy().into_owned())]);
        }
        if base.is_dir() {
            return matching_files(root, &format!("{}/**", pattern.trim_end_matches('/')), out_root);
        }
        return Ok(Vec::new());
    };

    let matcher = crate::targets::compile_glob(&glob)
        .with_context(|| format!("[package] files: bad pattern \"{pattern}\""))?
        .compile_matcher();
    let mut found = Vec::new();
    let walker = walkdir::WalkDir::new(&base)
        .sort_by_file_name()
        .into_iter()
        .filter_entry(|entry| !crate::targets::is_skipped_dir(entry, out_root));
    for entry in walker.flatten().filter(|entry| entry.file_type().is_file()) {
        let Ok(relative) = entry.path().strip_prefix(&base) else { continue };
        let relative = slash(relative);
        if matcher.is_match(&relative) {
            found.push((entry.path().to_path_buf(), relative));
        }
    }

    Ok(found)
}

/// A folder in the layout: relative, without `..`.
fn check_layout_path(path: &str) -> Result<()> {
    if Path::new(path).is_absolute() || path.split('/').any(|part| part == ".." || part == ".") || path.contains('\\') {
        bail!("a folder of the package, relative to its root, with `/` (\"share/doc/game\")");
    }

    Ok(())
}

/// An argument of a desktop file's Exec line.
fn desktop_quote(arg: &str) -> String {
    if !arg.contains([' ', '"', '\'', '\\', '$', '`']) {
        return arg.to_string();
    }
    let escaped = arg.replace('\\', "\\\\\\\\").replace('"', "\\\"").replace('$', "\\$").replace('`', "\\`");
    format!("\"{escaped}\"")
}

/// "12.3 MiB".
fn human_size(bytes: u64) -> String {
    match bytes {
        bytes if bytes >= 1 << 30 => format!("{:.1} GiB", bytes as f64 / (1u64 << 30) as f64),
        bytes if bytes >= 1 << 20 => format!("{:.1} MiB", bytes as f64 / (1u64 << 20) as f64),
        bytes if bytes >= 1 << 10 => format!("{:.1} KiB", bytes as f64 / 1024.0),
        bytes => format!("{bytes} B"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    pub fn file(path: &str, text: &str, kind: FileKind) -> Entry {
        Entry {
            path: path.to_string(),
            body: Body::File {
                bytes: text.as_bytes().to_vec(),
                kind,
            },
        }
    }

    #[test]
    fn trees_list_folders_before_their_files() {
        let entries = [
            file("bin/game", "x", FileKind::Program),
            file("lib/libcore.so.1.0", "y", FileKind::Library),
            Entry {
                path: "lib/libcore.so.1".into(),
                body: Body::Link("libcore.so.1.0".into()),
            },
        ];
        let paths: Vec<(String, bool)> = tree(&entries, "game-1.0/")
            .into_iter()
            .map(|(path, body)| (path, body.is_none()))
            .collect();
        assert_eq!(
            paths,
            [
                ("game-1.0".to_string(), true),
                ("game-1.0/bin".to_string(), true),
                ("game-1.0/bin/game".to_string(), false),
                ("game-1.0/lib".to_string(), true),
                ("game-1.0/lib/libcore.so.1".to_string(), false),
                ("game-1.0/lib/libcore.so.1.0".to_string(), false),
            ]
        );
        assert_eq!(tree(&entries, "./usr/")[0].0, ".");
        assert_eq!(link_target(&entries, "lib/libcore.so.1", "libcore.so.1.0"), Some(&b"y"[..]));
    }

    #[test]
    fn formats_and_names() {
        assert_eq!(Format::parse("tar.xz"), Some(Format::TarXz));
        assert_eq!(Format::parse("txz"), None);
        let reason = Format::Msi.unavailable(Os::Linux).unwrap();
        assert_eq!(reason, "msi: packages Windows programs; this build is for linux");
        assert!(Format::Zip.unavailable(Os::Macos).is_none());
        let linux = Platform::parse("aarch64-linux-gnu").unwrap();
        assert_eq!(platform_name(&linux), "linux-arm64");
        assert_eq!(human_size(12_900_000), "12.3 MiB");
        assert_eq!(desktop_quote("--level two"), "\"--level two\"");
        assert!(check_layout_path("share/doc/game").is_ok());
        assert!(check_layout_path("../x").is_err());
        assert!(check_supported(Format::Dmg).unwrap_err().to_string().contains("--format tar.gz"));
    }

    #[test]
    fn kinds_by_content() {
        let library = crate::elf::tests_support::shared_library(&[], Some("libcore.so.1"), false);
        assert_eq!(file_kind("lib/libcore.so.1", &library, Path::new("x")), FileKind::Library);
        assert_eq!(file_kind("bin/game.exe", b"MZ\x90\0", Path::new("x")), FileKind::Program);
        assert_eq!(file_kind("bin/core.dll", b"MZ\x90\0", Path::new("x")), FileKind::Library);
        let mut mach_o = vec![0xcf, 0xfa, 0xed, 0xfe, 0, 0, 0, 0, 0, 0, 0, 0];
        mach_o.extend(MACH_O_EXECUTE.to_le_bytes());
        assert_eq!(file_kind("bin/game", &mach_o, Path::new("x")), FileKind::Program);
        assert_eq!(file_kind("share/readme.txt", b"hello", Path::new("x")), FileKind::Data);
    }
}
