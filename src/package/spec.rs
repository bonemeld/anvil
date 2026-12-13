//! `[package]`: its checks, made when the project loads (so `anvil targets` and the language server say them too) and
//! again for a format `--format` asks for, and the versions each format writes.

use super::Format;
use crate::bail_at;
use crate::located::{Part, Place};
use crate::manifest::{IconSpec, Manifest, PackageSpec};
use crate::project::Model;
use crate::targets::Kind;
use crate::util;
use anyhow::Result;

// The closed values of [package.msi]
pub const MSI_SCOPES: &[&str] = &["machine", "user"];
pub const MSI_UIS: &[&str] = &["install-dir", "minimal", "none"];

// What `file-name` fills in
pub const FILE_NAME_PLACEHOLDERS: &[&str] = &["name", "version", "platform", "profile"];

/// The checks of the root manifest's `[package]` that need no build: closed values, icon files by platform, and what
/// each format in `formats` needs (a version it can write, a maintainer, a license, a vendor).
pub fn check(manifest: &Manifest) -> Result<()> {
    let Some(spec) = &manifest.package else { return Ok(()) };

    // Formats
    let mut formats = Vec::new();
    for (index, written) in spec.formats.iter().flatten().enumerate() {
        let place = || Place::absolute(vec![key("package"), key("formats"), Part::Index(index)]).value(written);
        let Some(format) = Format::parse(written) else {
            let hint = util::did_you_mean(written, Format::ALL.iter().map(|format| format.name()));
            bail_at!(
                place(),
                "invalid-value",
                "[package] formats: `{written}`{hint} is not a format; Anvil builds {}",
                Format::ALL.map(|format| format.name()).join(", ")
            );
        };
        if formats.contains(&format) {
            bail_at!(place(), "invalid-value", "[package] formats lists `{written}` twice");
        }
        formats.push(format);
    }

    // Closed values and names
    let msi = spec.msi.clone().unwrap_or_default();
    for (key_name, value, values) in [("scope", &msi.scope, MSI_SCOPES), ("ui", &msi.ui, MSI_UIS)] {
        if let Some(value) = value.as_deref().filter(|value| !values.contains(value)) {
            let hint = util::did_you_mean(value, values.iter().copied());
            bail_at!(
                Place::keys(&["package", "msi", key_name]).value(value),
                "invalid-value",
                "[package.msi] {key_name} = \"{value}\"{hint}: expected {}",
                quoted(values)
            );
        }
    }
    for (name, _) in &msi.properties {
        if !is_identifier(name) {
            bail_at!(
                Place::keys(&["package", "msi", "properties", name]),
                "invalid-value",
                "[package.msi] properties: `{name}` cannot name an MSI property (letters, digits, `_` and `.`, not first a digit)"
            );
        }
    }
    for (index, association) in msi.association.iter().enumerate() {
        let extension = &association.extension;
        if extension.is_empty() || extension.contains(['.', ' ', '/', '\\', '*']) {
            bail_at!(
                Place::absolute(vec![key("package"), key("msi"), key("association"), Part::Index(index), key("extension")]).value(extension),
                "invalid-value",
                "[[package.msi.association]] extension = \"{extension}\": write the extension without its dot, such as \"forge\""
            );
        }
    }
    check_file_name(spec)?;
    check_icon(spec)?;
    check_linux_prefix(spec)?;
    if let Some(command) = spec.sign.as_ref().and_then(|sign| sign.windows.as_ref()) {
        super::sign::check(&command.to_command())
            .map_err(|message| located(Place::keys(&["package", "sign", "windows"]), message))?;
    }

    // What the listed formats need
    for format in formats {
        check_format(manifest, format)?;
    }

    Ok(())
}

/// What one format needs of the manifest, before anything builds.
pub fn check_format(manifest: &Manifest, format: Format) -> Result<()> {
    let spec = manifest.package.clone().unwrap_or_default();
    let project = manifest.project.clone().unwrap_or_default();
    let version = spec.version.as_deref().or(project.version.as_deref());
    let version_place = || match spec.version.is_some() {
        true => Place::keys(&["package", "version"]),
        false => Place::keys(&["project", "version"]),
    };
    let format_name = format.name();

    // A version for the installers
    if matches!(format, Format::Deb | Format::Rpm | Format::Msi) && version.is_none() {
        bail_at!(
            Place::keys(&["project"]),
            "missing-key",
            "{format_name} needs a version: set [project] version (or [package] version)"
        );
    }

    match format {
        Format::Deb => {
            let name = package_name(manifest);
            if !is_debian_name(&name) {
                let suggestion = name.to_ascii_lowercase().replace(['_', ' '], "-");
                let place = match spec.name.is_some() {
                    true => Place::keys(&["package", "name"]).value(&name),
                    false => Place::keys(&["project", "name"]).value(&name),
                };
                bail_at!(
                    place,
                    "invalid-value",
                    "deb: the package's name `{name}` is not a Debian package name (lower-case letters, digits, `+`, `-` and `.`, at least two); set [package] name = \"{suggestion}\""
                );
            }
            debian_version(version.unwrap_or_default(), None).map_err(|message| located(version_place(), message))?;
            if let Some(revision) = spec.deb.as_ref().and_then(|deb| deb.revision.as_deref()) {
                if revision.is_empty()
                    || !revision
                        .chars()
                        .all(|character| character.is_ascii_alphanumeric() || "+.~".contains(character))
                {
                    bail_at!(
                        Place::keys(&["package", "deb", "revision"]).value(revision),
                        "invalid-value",
                        "[package.deb] revision = \"{revision}\": letters, digits, `+`, `.` and `~` only (\"1\")"
                    );
                }
            }
            if spec.maintainer.is_none() && project.authors.as_ref().is_none_or(|authors| authors.is_empty()) {
                bail_at!(
                    Place::keys(&["package"]),
                    "missing-key",
                    "deb needs a maintainer: set [package] maintainer = \"Name <mail@example.com>\" (or [project] authors)"
                );
            }
        }
        Format::Rpm => {
            rpm_version(version.unwrap_or_default()).map_err(|message| located(version_place(), message))?;
            if let Some(release) = spec.rpm.as_ref().and_then(|rpm| rpm.release.as_deref()) {
                if release.is_empty() || release.contains(['-', ' ']) {
                    bail_at!(
                        Place::keys(&["package", "rpm", "release"]).value(release),
                        "invalid-value",
                        "[package.rpm] release = \"{release}\": a release has no `-` or spaces (\"1\")"
                    );
                }
            }
            if project.license.is_none() {
                bail_at!(
                    Place::keys(&["project"]),
                    "missing-key",
                    "rpm needs a license: set [project] license (an SPDX expression such as \"MIT\")"
                );
            }
        }
        Format::Msi => {
            let msi = spec.msi.clone().unwrap_or_default();
            let (written, place) = match &msi.version {
                Some(own) => (own.as_str(), Place::keys(&["package", "msi", "version"]).value(own)),
                None => (version.unwrap_or_default(), version_place().value(version.unwrap_or_default())),
            };
            if let Err(message) = msi_version(written) {
                let suggestion = match msi.version {
                    Some(_) => String::new(),
                    None => format!("; set [package.msi] version = \"{}\"", numeric_prefix(written)),
                };
                bail_at!(place, "invalid-version", "{message}{suggestion}");
            }
            if spec.vendor.is_none() {
                bail_at!(
                    Place::keys(&["package"]),
                    "missing-key",
                    "msi needs a vendor (its Manufacturer, and the folder under Program Files): set [package] vendor"
                );
            }
            if let Some(code) = &msi.upgrade_code {
                if looks_like_guid(code) && parse_guid(code).is_none() {
                    bail_at!(
                        Place::keys(&["package", "msi", "upgrade-code"]).value(code),
                        "invalid-value",
                        "[package.msi] upgrade-code = \"{code}\" is not a GUID (\"12345678-1234-1234-1234-123456789abc\"); a name such as \"Acme.Game\" works too"
                    );
                }
            }
            let ui = msi
                .ui
                .as_deref()
                .unwrap_or(if spec.license_file.is_some() { "install-dir" } else { "none" });
            if ui != "none" && spec.license_file.is_none() {
                bail_at!(
                    Place::keys(&["package", "msi", "ui"]).value(ui),
                    "missing-key",
                    "[package.msi] ui = \"{ui}\" shows a license: set [package] license-file, or ui = \"none\""
                );
            }
            for key_name in ["banner", "dialog"] {
                let given = if key_name == "banner" { &msi.banner } else { &msi.dialog };
                if given.is_some() && ui == "none" {
                    bail_at!(
                        Place::keys(&["package", "msi", key_name]),
                        "invalid-value",
                        "[package.msi] {key_name}: the installer has no dialogs to show it in (ui = \"none\"); set [package] license-file, or leave {key_name} out"
                    );
                }
            }
        }
        _ => {}
    }

    Ok(())
}

/// The model's checks: the targets `[package]` names are the project's, shortcuts and associations name programs.
pub fn check_targets(model: &Model) -> Result<()> {
    let Some(spec) = &model.packages[0].manifest.package else {
        return Ok(());
    };

    for (index, name) in spec.targets.iter().flatten().enumerate() {
        let place = || Place::absolute(vec![key("package"), key("targets"), Part::Index(index)]).value(name);
        model
            .find_target(name)
            .map_err(|error| located(place(), format!("[package] targets: {error:#}")))?;
    }

    let shortcuts = spec.shortcut.iter().enumerate().map(|(index, shortcut)| {
        ("[[package.shortcut]]", vec![key("shortcut"), Part::Index(index)], &shortcut.target)
    });
    let associations = spec.msi.iter().flat_map(|msi| msi.association.iter().enumerate()).map(|(index, association)| {
        ("[[package.msi.association]]", vec![key("msi"), key("association"), Part::Index(index)], &association.target)
    });
    for (table, path, name) in shortcuts.chain(associations) {
        let mut path = [vec![key("package")], path].concat();
        path.push(key("target"));
        let place = Place::absolute(path).value(name);

        let programs = model
            .targets
            .iter()
            .filter(|target| target.kind == Kind::Exe && model.packages[target.package].member);
        let program_names: Vec<&str> = programs.map(|target| target.name.as_str()).collect();
        if !program_names.contains(&name.as_str()) {
            let hint = util::did_you_mean(name, program_names.iter().copied());
            bail_at!(
                place,
                "unknown-target",
                "{table} target = \"{name}\"{hint}: not a program of the project ({})",
                if program_names.is_empty() {
                    "it has none".to_string()
                } else {
                    program_names.join(", ")
                }
            );
        }
    }

    Ok(())
}

/// The packages' name: [package] name, else the project's.
pub fn package_name(manifest: &Manifest) -> String {
    let spec_name = manifest.package.as_ref().and_then(|spec| spec.name.clone());
    let project_name = manifest.project.as_ref().and_then(|project| project.name.clone());
    spec_name.or(project_name).unwrap_or_else(|| "app".to_string())
}

/// A deb's Version: a pre-release (`1.4.0-beta.2`) sorts before its release as `1.4.0~beta.2`, a leading `v` goes,
/// and the revision follows a `-`.
pub fn debian_version(version: &str, revision: Option<&str>) -> std::result::Result<String, String> {
    let mapped = map_prerelease(version);
    let allowed = |character: char| character.is_ascii_alphanumeric() || ".+~".contains(character);
    if !mapped.starts_with(|character: char| character.is_ascii_digit()) || !mapped.chars().all(allowed) {
        return Err(format!(
            "deb: version \"{version}\" cannot be a Debian version (digits first, then letters, digits, `.`, `+` and `~`; a `-` starts a pre-release)"
        ));
    }

    Ok(match revision {
        Some(revision) => format!("{mapped}-{revision}"),
        None => mapped,
    })
}

/// An rpm's Version: as a deb's, without the revision (rpm's release is apart).
pub fn rpm_version(version: &str) -> std::result::Result<String, String> {
    let mapped = map_prerelease(version);
    let allowed = |character: char| character.is_ascii_alphanumeric() || "._+~^".contains(character);
    if !mapped.starts_with(|character: char| character.is_ascii_digit()) || !mapped.chars().all(allowed) {
        return Err(format!(
            "rpm: version \"{version}\" cannot be an rpm version (digits first, then letters, digits, `.`, `_`, `+` and `~`; a `-` starts a pre-release)"
        ));
    }

    Ok(mapped)
}

/// An MSI's ProductVersion: two to four numbers, the first two up to 255, the third up to 65535.
pub fn msi_version(version: &str) -> std::result::Result<String, String> {
    let parts: Vec<&str> = version.split('.').collect();
    let numbers: Vec<Option<u32>> = parts.iter().map(|part| part.parse().ok()).collect();
    let limits = [255, 255, 65535, 65535];
    let fits = (2..=4).contains(&parts.len())
        && numbers
            .iter()
            .zip(limits)
            .all(|(number, limit)| number.is_some_and(|number| number <= limit));
    if !fits {
        return Err(format!(
            "msi: version \"{version}\" is not an MSI version: major.minor.build, numbers only, major and minor up to 255, build up to 65535 (Windows ignores a fourth part)"
        ));
    }

    Ok(version.to_string())
}

/// A GUID's 16 bytes, in the order its text writes them: `12345678-1234-...` with or without braces.
pub fn parse_guid(text: &str) -> Option<[u8; 16]> {
    let hex: String = text
        .trim_start_matches('{')
        .trim_end_matches('}')
        .chars()
        .filter(|character| *character != '-')
        .collect();
    let groups: Vec<usize> = text.trim_start_matches('{').trim_end_matches('}').split('-').map(str::len).collect();
    if hex.len() != 32 || groups != [8, 4, 4, 4, 12] {
        return None;
    }

    let mut bytes = [0u8; 16];
    for (index, byte) in bytes.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&hex[index * 2..index * 2 + 2], 16).ok()?;
    }
    Some(bytes)
}

/// Text that is meant as a GUID (hex digits in its groups), right or not.
fn looks_like_guid(text: &str) -> bool {
    let inner = text.trim_start_matches('{').trim_end_matches('}');
    inner.contains('-') && inner.chars().all(|character| character.is_ascii_hexdigit() || character == '-')
}

/// `1.4.0-beta.2` as `1.4.0~beta.2`; a leading `v` before a digit goes.
fn map_prerelease(version: &str) -> String {
    let version = match version.strip_prefix(['v', 'V']) {
        Some(rest) if rest.starts_with(|character: char| character.is_ascii_digit()) => rest,
        _ => version,
    };

    version.replacen('-', "~", 1)
}

/// The leading numbers of a version (`1.4.0` of `1.4.0-beta.2`), for a suggestion.
fn numeric_prefix(version: &str) -> String {
    let version = version.trim_start_matches(['v', 'V']);
    let parts: Vec<&str> = version
        .split(['-', '+', '~'])
        .next()
        .unwrap_or_default()
        .split('.')
        .take_while(|part| !part.is_empty() && part.chars().all(|character| character.is_ascii_digit()))
        .collect();

    match parts.len() {
        0 => "1.0.0".to_string(),
        1 => format!("{}.0.0", parts[0]),
        _ => parts.join("."),
    }
}

fn is_debian_name(name: &str) -> bool {
    let mut characters = name.chars();
    let first = characters
        .next()
        .is_some_and(|character| character.is_ascii_lowercase() || character.is_ascii_digit());
    first && name.len() >= 2 && characters.all(|character| character.is_ascii_lowercase() || character.is_ascii_digit() || "+-.".contains(character))
}

fn is_identifier(name: &str) -> bool {
    name.starts_with(|character: char| character.is_ascii_alphabetic() || character == '_')
        && name
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || "_.".contains(character))
}

/// `file-name` takes only its placeholders (and `{env:...}`), and no folder.
fn check_file_name(spec: &PackageSpec) -> Result<()> {
    let Some(file_name) = &spec.file_name else { return Ok(()) };
    let place = || Place::keys(&["package", "file-name"]).value(file_name);

    if file_name.contains(['/', '\\']) || file_name.trim().is_empty() {
        bail_at!(
            place(),
            "invalid-value",
            "[package] file-name = \"{file_name}\": a file name, without a folder (`--out` picks the folder)"
        );
    }
    let pattern = regex::Regex::new(r"\{([^}]*)\}").unwrap();
    for captures in pattern.captures_iter(file_name) {
        let name = &captures[1];
        if !FILE_NAME_PLACEHOLDERS.contains(&name) && !name.starts_with("env:") {
            let hint = util::did_you_mean(name, FILE_NAME_PLACEHOLDERS.iter().copied());
            bail_at!(
                place(),
                "invalid-value",
                "[package] file-name: `{{{name}}}`{hint} is not a placeholder; it takes {{name}}, {{version}}, {{platform}}, {{profile}} and {{env:NAME}}"
            );
        }
    }

    Ok(())
}

/// `[package.linux] prefix` is an absolute folder below the root: `/usr`, `/opt/forge`.
fn check_linux_prefix(spec: &PackageSpec) -> Result<()> {
    let Some(prefix) = spec.linux.as_ref().and_then(|linux| linux.prefix.as_deref()) else {
        return Ok(());
    };

    let parts: Vec<&str> = prefix.split('/').filter(|part| !part.is_empty()).collect();
    let fits = prefix.starts_with('/') && !parts.is_empty() && !prefix.contains('\\') && parts.iter().all(|part| *part != "." && *part != "..");
    if !fits {
        bail_at!(
            Place::keys(&["package", "linux", "prefix"]).value(prefix),
            "invalid-value",
            "[package.linux] prefix = \"{prefix}\": an absolute folder below `/`, written with `/`, such as \"/usr\" or \"/opt/forge\""
        );
    }

    Ok(())
}

/// Each platform's icon is of its kind: .ico for Windows, .png for Linux.
fn check_icon(spec: &PackageSpec) -> Result<()> {
    let Some(icon) = &spec.icon else { return Ok(()) };

    let (windows, linux, path) = match icon {
        IconSpec::Path(path) => {
            let extension = extension(path);
            if extension != "ico" && extension != "png" {
                bail_at!(
                    Place::keys(&["package", "icon"]).value(path),
                    "invalid-value",
                    "[package] icon = \"{path}\": an .ico file (Windows) or a .png file (Linux); give each with icon = {{ windows = \"game.ico\", linux = \"game.png\" }}"
                );
            }
            return Ok(());
        }
        IconSpec::Platforms { windows, linux } => (windows, linux, vec![key("package"), key("icon")]),
    };
    for (platform, file, wanted) in [("windows", windows, "ico"), ("linux", linux, "png")] {
        let Some(file) = file else { continue };
        if extension(file) != wanted {
            let mut place = path.clone();
            place.push(key(platform));
            bail_at!(
                Place::absolute(place).value(file),
                "invalid-value",
                "[package] icon.{platform} = \"{file}\": {platform} takes a .{wanted} file"
            );
        }
    }

    Ok(())
}

fn extension(path: &str) -> String {
    std::path::Path::new(path)
        .extension()
        .map(|extension| extension.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default()
}

fn quoted(values: &[&str]) -> String {
    let quoted: Vec<String> = values.iter().map(|value| format!("\"{value}\"")).collect();
    match quoted.split_last() {
        Some((last, rest)) if !rest.is_empty() => format!("{} or {last}", rest.join(", ")),
        _ => quoted.join(""),
    }
}

fn key(name: &str) -> Part {
    Part::Key(name.to_string())
}

fn located(place: Place, message: String) -> anyhow::Error {
    crate::located::Located::new(place, "invalid-value", message).into()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn error(text: &str) -> String {
        let manifest = crate::manifest::parse_str(text).unwrap();
        check(&manifest).map(|_| String::new()).unwrap_or_else(|error| error.to_string())
    }

    #[test]
    fn versions_by_format() {
        assert_eq!(debian_version("1.4.0-beta.2", None).unwrap(), "1.4.0~beta.2");
        assert_eq!(debian_version("v2.0", Some("1")).unwrap(), "2.0-1");
        assert!(debian_version("beta", None).is_err());
        assert_eq!(rpm_version("1.4.0-rc1").unwrap(), "1.4.0~rc1");
        assert!(rpm_version("1.4/0").is_err());
        assert!(msi_version("1.4.0").is_ok());
        assert!(msi_version("1.4.0.9").is_ok());
        assert!(msi_version("256.0.0").is_err());
        assert!(msi_version("1.4.0-beta.2").is_err());
        assert_eq!(numeric_prefix("v1.4.0-beta.2"), "1.4.0");
    }

    #[test]
    fn guids() {
        let bytes = parse_guid("{12345678-9abc-def0-1234-56789abcdef0}").unwrap();
        assert_eq!(bytes[0], 0x12);
        assert_eq!(bytes[15], 0xf0);
        assert!(parse_guid("12345678-9abc-def0-1234-56789abcdef").is_none());
        assert!(looks_like_guid("12345678-9abc-def0-1234-56789abcdef"));
        assert!(!looks_like_guid("Acme.Game"));
    }

    #[test]
    fn checks_name_what_to_set() {
        let base = "[project]\nname = \"Forge_Game\"\nversion = \"1.4.0-beta.2\"\nlicense = \"MIT\"\n";
        assert!(error(&format!("{base}[package]\nformats = [\"zip\", \"tar.gz\"]\n")).is_empty());
        assert!(error(&format!("{base}[package]\nformats = [\"tgz\"]\n")).contains("`tgz` is not a format"));
        assert!(error(&format!("{base}[package]\nformats = [\"tar.xs\"]\n")).contains("did you mean `tar.xz`"));
        assert!(error(&format!("{base}[package]\nformats = [\"deb\"]\n")).contains("[package] name = \"forge-game\""));
        assert!(error(&format!("{base}[package]\nname = \"forge\"\nformats = [\"deb\"]\n")).contains("deb needs a maintainer"));
        assert!(error(&format!("{base}[package]\nformats = [\"msi\"]\nvendor = \"Acme\"\n")).contains("[package.msi] version = \"1.4.0\""));
        assert!(error(&format!("{base}[package]\nformats = [\"msi\"]\n[package.msi]\nversion = \"1.4.0\"\n")).contains("msi needs a vendor"));
        assert!(error(&format!("{base}[package.msi]\nscope = \"users\"\n")).contains("did you mean `user`"));
        assert!(error(&format!("{base}[package]\nicon = \"game.icns\"\n")).contains("an .ico file"));
        assert!(error(&format!("{base}[package]\nicon = {{ linux = \"game.ico\" }}\n")).contains("linux takes a .png"));
        assert!(error(&format!("{base}[package]\nfile-name = \"{{name}}-{{arch}}\"\n")).contains("`{arch}` is not a placeholder"));
        assert!(error("[package]\nformats = [\"rpm\"]\n").contains("rpm needs a version"));
        assert!(error("[package.linux]\nprefix = \"opt/forge\"\n").contains("an absolute folder"));
        assert!(error("[package.linux]\nprefix = \"/\"\n").contains("an absolute folder"));
        assert!(error("[package.linux]\nprefix = \"/opt/forge\"\n").is_empty());
        assert!(error("[package.sign]\nwindows = \"signtool sign /a\"\n").contains("names no {file}"));
    }
}
