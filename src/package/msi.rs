//! Windows Installer packages through WiX (v5 or newer): Anvil writes `package.wxs` (one component per file, the
//! shortcuts, file associations, PATH and the installer's dialogs) and the files' tree into its staging folder, then
//! runs `wix build`, which also validates the package.

use super::spec::{msi_version, parse_guid};
use super::{link_target, Body, Context, Entry};
use crate::manifest::{AssociationSpec, PackageSpec};
use crate::platform::{Cpu, Os};
use crate::ui;
use crate::util::{self, slash};
use anyhow::{bail, Context as _, Result};
use std::path::{Path, PathBuf};

// The namespace the upgrade and product codes Anvil makes are UUIDv5s in
const CODE_NAMESPACE: [u8; 16] = [
    0x6f, 0x2c, 0x7b, 0x9e, 0x3a, 0x41, 0x5d, 0x8e, 0x9c, 0x12, 0x4b, 0x7e, 0x8a, 0x0d, 0x5f, 0x31,
];

// The oldest WiX with the v4 schema and the default install folder Anvil writes for
const OLDEST_WIX: u32 = 5;
const UI_EXTENSION: &str = "WixToolset.UI.wixext";

/// How the package installs: for every user (Program Files, needs an administrator) or for one (no rights needed).
struct Scope {
    per_user: bool,
    /// The registry key per-user components and shortcuts keep their key paths in.
    registry_key: String,
}

/// WiX and the extension the dialogs need, found before anything builds; returns wix and the dialogs (`ui`).
pub fn tools(spec: &PackageSpec) -> Result<(PathBuf, String)> {
    let wix = find_wix()?;
    let version = wix_version(&wix)?;
    let msi = spec.msi.clone().unwrap_or_default();
    let ui = msi
        .ui
        .unwrap_or_else(|| if spec.license_file.is_some() { "install-dir" } else { "none" }.to_string());
    if ui != "none" {
        check_ui_extension(&wix, &version)?;
    }

    Ok((wix, ui))
}

/// Builds the msi at `output`.
pub fn write(context: &Context, output: &Path) -> Result<()> {
    let (wix, ui) = tools(&context.spec)?;
    let msi = context.spec.msi.clone().unwrap_or_default();

    // The files' tree, which `wix build` reads through the `root` bind path
    let folder = context.staging.join("msi");
    let root = folder.join("root");
    let _ = std::fs::remove_dir_all(&folder);
    let entries = entries(context)?;
    for entry in &entries {
        let path = root.join(&entry.path);
        std::fs::create_dir_all(path.parent().unwrap())?;
        let bytes = match &entry.body {
            Body::File { bytes, .. } => bytes.as_slice(),
            Body::Link(name) => link_target(&entries, &entry.path, name).unwrap_or_default(),
        };
        std::fs::write(&path, bytes).with_context(|| format!("writing {}", slash(&path)))?;
    }

    // The license as RTF, for the dialog
    let license = match &context.license_file {
        Some(license) if license.extension().is_some_and(|extension| extension.eq_ignore_ascii_case("rtf")) => Some(license.clone()),
        Some(license) => {
            let text = std::fs::read_to_string(license).with_context(|| format!("reading {}", slash(license)))?;
            let rtf = folder.join("license.rtf");
            std::fs::write(&rtf, rtf_from_text(&text))?;
            Some(rtf)
        }
        None => None,
    };

    // package.wxs
    let wxs = folder.join("package.wxs");
    let text = wxs_text(context, &entries, &ui, license.as_deref())?;
    util::write_if_changed(&wxs, text.as_bytes())?;

    // wix build
    let architecture = match context.model.toolchain.platform.cpu {
        Cpu::X64 => "x64",
        Cpu::X86 => "x86",
        Cpu::Arm64 => "arm64",
        Cpu::Arm => bail!("msi: Windows Installer has no packages for 32-bit ARM; build for arm64 or x64"),
    };
    let mut command = std::process::Command::new(&wix);
    command
        .arg("build")
        .args(["-arch", architecture])
        .arg("-bindpath")
        .arg(format!("root={}", root.display()));
    if ui != "none" {
        command.args(["-ext", UI_EXTENSION]);
    }
    command.arg("-pdb").arg(folder.join("package.wixpdb")).arg("-o").arg(output).arg(&wxs);
    for source in &msi.extra_sources {
        command.arg(util::absolute(
            &context.model.packages[0].root,
            Path::new(&util::expand_env_placeholders(source)?),
        ));
    }
    let result = command.output().with_context(|| format!("running {}", slash(&wix)))?;
    if !result.status.success() {
        let text = format!("{}{}", String::from_utf8_lossy(&result.stdout), String::from_utf8_lossy(&result.stderr));
        let eula = match text.to_ascii_lowercase().contains("eula") {
            true => "\nnote: this WiX asks you to accept its license (the OSMF EULA) once, which Anvil never does for you: run `wix eula accept` as WiX's message says",
            false => "",
        };
        bail!("wix build failed ({}):\n{}{eula}", slash(&wxs), text.trim());
    }

    // ICE validation, which `wix build` leaves out: its errors fail, its warnings are shown. ICE91 warns of every file
    // of a per-user package, as WiX's documentation says it does, so it is left out of those
    let mut command = std::process::Command::new(&wix);
    command.args(["msi", "validate"]);
    if msi.scope.as_deref() == Some("user") {
        command.args(["-sice", "ICE91"]);
    }
    let result = command.arg(output).output().with_context(|| format!("running {}", slash(&wix)))?;
    let text = format!("{}{}", String::from_utf8_lossy(&result.stdout), String::from_utf8_lossy(&result.stderr));
    if !result.status.success() {
        bail!("wix msi validate failed ({}):\n{}", slash(output), text.trim());
    }
    let warning = regex::Regex::new(r"warning WIX\d+: (.*)").unwrap();
    for captures in text.lines().filter_map(|line| warning.captures(line)) {
        ui::warn(&format!("msi: {}", captures[1].trim()));
    }

    // The msi signed too
    if let Some(command) = context.spec.sign.as_ref().and_then(|sign| sign.windows.as_ref()) {
        super::sign::sign(&command.to_command(), output)?;
    }

    Ok(())
}

/// The files, with the association icons beside their programs (a non-advertised association shows an installed
/// file's icon).
fn entries(context: &Context) -> Result<Vec<Entry>> {
    let mut entries: Vec<Entry> = context.entries.iter().map(Entry::clone).collect();
    let associations = context.spec.msi.iter().flat_map(|msi| &msi.association);
    for association in associations {
        let Some(icon) = &association.icon else { continue };
        let source = util::absolute(&context.model.packages[0].root, Path::new(&util::expand_env_placeholders(icon)?));
        let path = icon_path(context, association)?;
        if entries.iter().any(|entry| entry.path == path) {
            continue;
        }
        let bytes = std::fs::read(&source).with_context(|| format!("[[package.msi.association]] icon: reading {}", slash(&source)))?;
        entries.push(Entry {
            path,
            body: Body::File {
                bytes,
                kind: super::FileKind::Data,
            },
        });
    }
    entries.sort_by(|left, right| left.path.cmp(&right.path));

    Ok(entries)
}

/// package.wxs.
fn wxs_text(context: &Context, entries: &[Entry], ui: &str, license: Option<&Path>) -> Result<String> {
    let msi = context.spec.msi.clone().unwrap_or_default();
    let vendor = context.vendor.clone().unwrap_or_default();
    let name = &context.name;
    let scope = Scope {
        per_user: msi.scope.as_deref() == Some("user"),
        registry_key: format!("Software\\{vendor}\\{name}"),
    };

    // The codes: the upgrade code as given or made from vendor and name, the product code from it and the version
    let version = msi_version(msi.version.as_deref().or(context.version.as_deref()).unwrap_or_default()).map_err(anyhow::Error::msg)?;
    let upgrade_code = match &msi.upgrade_code {
        Some(code) => parse_guid(code).unwrap_or_else(|| uuid_v5(&CODE_NAMESPACE, code.as_bytes())),
        None => {
            let code = uuid_v5(&CODE_NAMESPACE, format!("{vendor}/{name}").as_bytes());
            ui::note(&format!(
                "msi: the upgrade code {} is made from the vendor and name, so renaming either makes a product that does not upgrade this one; pin it with [package.msi] upgrade-code = \"{}\"",
                guid_text(&code),
                guid_text(&code)
            ));
            code
        }
    };
    let product_code = uuid_v5(&upgrade_code, version.as_bytes());

    // The package and what Add/Remove Programs shows
    let mut text =
        String::from("<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<!-- Written by `anvil package` from anvil.toml, again on every run. -->\n");
    text.push_str("<Wix xmlns=\"http://wixtoolset.org/schemas/v4/wxs\" xmlns:ui=\"http://wixtoolset.org/schemas/v4/wxs/ui\">\n");
    text.push_str(&format!(
        "  <Package Name=\"{}\" Manufacturer=\"{}\" Version=\"{version}\" UpgradeCode=\"{}\" ProductCode=\"{}\" Scope=\"{}\" Language=\"1033\" Compressed=\"yes\">\n",
        xml(name),
        xml(&vendor),
        guid_text(&upgrade_code),
        guid_text(&product_code),
        if scope.per_user { "perUser" } else { "perMachine" }
    ));
    text.push_str(&format!("    <SummaryInformation Description=\"{}\" />\n", xml(&context.summary)));
    text.push_str("    <MajorUpgrade DowngradeErrorMessage=\"A newer version of [ProductName] is already installed.\" />\n");
    text.push_str("    <MediaTemplate EmbedCab=\"yes\" />\n");
    let comments = context
        .description
        .as_deref()
        .and_then(|description| description.lines().find(|line| !line.trim().is_empty()));
    text.push_str(&format!(
        "    <Property Id=\"ARPCOMMENTS\" Value=\"{}\" />\n",
        xml(comments.unwrap_or(&context.summary).trim())
    ));
    if let Some(homepage) = &context.homepage {
        text.push_str(&format!("    <Property Id=\"ARPURLINFOABOUT\" Value=\"{}\" />\n", xml(homepage)));
    }
    let icon = context.icon(Os::Windows);
    if let Some(icon) = &icon {
        text.push_str(&format!(
            "    <Icon Id=\"ProductIcon.ico\" SourceFile=\"{}\" />\n",
            xml(&icon.display().to_string())
        ));
        text.push_str("    <Property Id=\"ARPPRODUCTICON\" Value=\"ProductIcon.ico\" />\n");
    }
    for (property, value) in &msi.properties {
        text.push_str(&format!(
            "    <Property Id=\"{property}\" Value=\"{}\" />\n",
            xml(&util::expand_env_placeholders(value)?)
        ));
    }

    // The folders: the install folder under Program Files or the user's programs, the layout's below it
    let folders = folders(entries);
    let install_path = msi.folder.clone().unwrap_or_else(|| match scope.per_user {
        true => name.clone(),
        false => format!("{vendor}\\{name}"),
    });
    let install_parts: Vec<&str> = install_path.split(['\\', '/']).filter(|part| !part.is_empty()).collect();
    let (standard, mut outer) = match scope.per_user {
        true => ("LocalAppDataFolder", vec![("ProgramsFolder".to_string(), "Programs".to_string())]),
        false => ("ProgramFiles6432Folder", Vec::new()),
    };
    for (index, part) in install_parts.iter().enumerate() {
        let id = if index + 1 == install_parts.len() {
            "INSTALLFOLDER".to_string()
        } else {
            format!("InstallParent{index}")
        };
        outer.push((id, part.to_string()));
    }
    text.push_str(&format!("    <StandardDirectory Id=\"{standard}\">\n"));
    for (depth, (id, part)) in outer.iter().enumerate() {
        text.push_str(&format!("{}<Directory Id=\"{id}\" Name=\"{}\">\n", indent(3 + depth), xml(part)));
    }
    folder_elements(&mut text, &folders, "", 3 + outer.len());
    for depth in (0..outer.len()).rev() {
        text.push_str(&format!("{}</Directory>\n", indent(3 + depth)));
    }
    text.push_str("    </StandardDirectory>\n");

    // The files: one component each. Its GUID is made from the upgrade code and its id (the file's path), so it stays
    // the same from version to version, as Windows Installer needs; WiX cannot make one for a per-user component
    let guid = |id: &str| guid_text(&uuid_v5(&upgrade_code, format!("component/{id}").as_bytes()));
    let mut components = Vec::new();
    let program_ids: Vec<(String, String)> = context.programs.iter().map(|(target, path)| (target.clone(), file_id(path))).collect();
    let mut icons_placed = Vec::new();
    let association_icons: Vec<String> = msi.association.iter().filter(|association| association.icon.is_some()).map(|association| icon_path(context, association)).collect::<Result<_>>()?;
    for entry in entries.iter().filter(|entry| !association_icons.contains(&entry.path)) {
        let (folder, _) = entry.path.rsplit_once('/').unwrap_or(("", &entry.path));
        let id = file_id(&entry.path);
        let mut component = format!(
            "      <Component Id=\"c{}\" Guid=\"{}\" Directory=\"{}\">\n        <File Id=\"{id}\" Source=\"{}\" KeyPath=\"{}\" />\n",
            &id[1..],
            guid(&format!("c{}", &id[1..])),
            folder_id(folder),
            xml(&bound_source(&entry.path)),
            if scope.per_user { "no" } else { "yes" }
        );
        if scope.per_user {
            component.push_str(&registry_key_path(&scope, &id, 4));
        }

        // The associations that open files with this program, their icons in its component (ICE69)
        for association in msi.association.iter() {
            let Some((_, program)) = program_ids.iter().find(|(target, _)| *target == association.target) else {
                bail!("[[package.msi.association]] target = \"{}\" is not packaged", association.target);
            };
            if *program != id {
                continue;
            }
            let icon_id = match &association.icon {
                Some(_) => {
                    let path = icon_path(context, association)?;
                    let icon_id = file_id(&path);
                    if !icons_placed.contains(&path) {
                        component.push_str(&format!("        <File Id=\"{icon_id}\" Source=\"{}\" KeyPath=\"no\" />\n", xml(&bound_source(&path))));
                        icons_placed.push(path);
                    }
                    icon_id
                }
                None => id.clone(),
            };
            let prog_id = format!("{}.{}.{}", identifier(&vendor), identifier(name), identifier(&association.extension));
            let description = association.description.clone().unwrap_or_else(|| format!("{} file", association.extension));

            // Per user, the classes go in HKCU: ProgId writes HKCR, which is the machine's (ICE57)
            if scope.per_user {
                let classes = "Software\\Classes";
                for (key, value) in [
                    (format!(".{}", association.extension), prog_id.clone()),
                    (prog_id.clone(), description),
                    (format!("{prog_id}\\DefaultIcon"), format!("[#{icon_id}],0")),
                    (format!("{prog_id}\\shell\\open\\command"), format!("\"[#{id}]\" \"%1\"")),
                ] {
                    component.push_str(&format!(
                        "        <RegistryValue Root=\"HKCU\" Key=\"{classes}\\{}\" Type=\"string\" Value=\"{}\" />\n",
                        xml(&key),
                        xml(&value)
                    ));
                }
                continue;
            }
            component.push_str(&format!(
                "        <ProgId Id=\"{prog_id}\" Description=\"{}\" Icon=\"{icon_id}\" IconIndex=\"0\">\n          <Extension Id=\"{}\">\n            <Verb Id=\"open\" TargetFile=\"{id}\" Argument=\"&quot;%1&quot;\" />\n          </Extension>\n        </ProgId>\n",
                xml(&description),
                xml(&association.extension)
            ));
        }
        component.push_str("      </Component>\n");
        components.push(component);
    }

    // Per-user: each folder is removed on uninstall (ICE64)
    if scope.per_user {
        let mut removed: Vec<String> = outer.iter().map(|(id, _)| id.clone()).collect();
        removed.extend(folders.iter().map(|folder| folder_id(folder)));
        for id in removed {
            components.push(format!(
                "      <Component Id=\"r{id}\" Guid=\"{}\" Directory=\"{id}\">\n        <RemoveFolder Id=\"x{id}\" On=\"uninstall\" />\n{}      </Component>\n",
                guid(&format!("r{id}")),
                registry_key_path(&scope, &format!("r{id}"), 4)
            ));
        }
    }

    // Shortcuts: in the Start menu (or its folder), and on the desktop when asked
    let has_desktop = context.spec.shortcut.iter().any(|shortcut| shortcut.desktop);
    if !context.spec.shortcut.is_empty() {
        let menu = match &msi.menu_folder {
            Some(menu) => {
                text.push_str(&format!(
                    "    <StandardDirectory Id=\"ProgramMenuFolder\">\n      <Directory Id=\"MenuFolder\" Name=\"{}\" />\n    </StandardDirectory>\n",
                    xml(menu)
                ));
                "MenuFolder"
            }
            None => "ProgramMenuFolder",
        };
        if has_desktop {
            text.push_str("    <StandardDirectory Id=\"DesktopFolder\" />\n");
        }
        let mut component = format!("      <Component Id=\"Shortcuts\" Guid=\"{}\" Directory=\"{menu}\">\n", guid("Shortcuts"));
        for (index, shortcut) in context.spec.shortcut.iter().enumerate() {
            let program = context.program_path(&shortcut.target)?;
            let (program_folder, program_name) = program.rsplit_once('/').unwrap_or(("", &program));
            let label = shortcut.name.clone().unwrap_or_else(|| shortcut.target.clone());
            let arguments = shortcut.args.iter().map(|arg| windows_quote(arg)).collect::<Vec<_>>().join(" ");
            // The program by its folder: naming its file, of another component, is ICE69's warning
            let mut attributes = format!(
                "Name=\"{}\" Target=\"[{}]{}\" WorkingDirectory=\"{}\" Description=\"{}\"",
                xml(&label),
                folder_id(program_folder),
                xml(program_name),
                folder_id(program_folder),
                xml(&context.summary)
            );
            if !arguments.is_empty() {
                attributes.push_str(&format!(" Arguments=\"{}\"", xml(&arguments)));
            }
            if icon.is_some() {
                attributes.push_str(" Icon=\"ProductIcon.ico\"");
            }
            component.push_str(&format!("        <Shortcut Id=\"Shortcut{index}\" {attributes} />\n"));
            if shortcut.desktop {
                component.push_str(&format!(
                    "        <Shortcut Id=\"DesktopShortcut{index}\" Directory=\"DesktopFolder\" {attributes} />\n"
                ));
            }
        }
        if menu == "MenuFolder" {
            component.push_str("        <RemoveFolder Id=\"RemoveMenuFolder\" Directory=\"MenuFolder\" On=\"uninstall\" />\n");
        }
        component.push_str(&registry_key_path(&scope, "Shortcuts", 4));
        component.push_str("      </Component>\n");
        components.push(component);
    }

    // INSTALLFOLDER's bin on PATH: the system's, or the user's
    if msi.add_to_path.unwrap_or(false) {
        let bin = if context.model.profile.debug_runtime { "debug\\bin" } else { "bin" };
        let key_path = match scope.per_user {
            true => registry_key_path(&scope, "Path", 4),
            false => "        <CreateFolder />\n".to_string(),
        };
        components.push(format!(
            "      <Component Id=\"Path\" Guid=\"{}\" Directory=\"INSTALLFOLDER\">\n        <Environment Id=\"PATH\" Name=\"PATH\" Value=\"[INSTALLFOLDER]{bin}\" Permanent=\"no\" Part=\"last\" Action=\"set\" System=\"{}\" />\n{key_path}      </Component>\n",
            guid("Path"),
            if scope.per_user { "no" } else { "yes" }
        ));
    }

    // The feature: every component, and each extra source's component groups
    text.push_str(&format!("    <Feature Id=\"Main\" Title=\"{}\" Level=\"1\">\n", xml(name)));
    text.push_str("      <ComponentGroupRef Id=\"AnvilFiles\" />\n");
    for source in &msi.extra_sources {
        let path = util::absolute(&context.model.packages[0].root, Path::new(&util::expand_env_placeholders(source)?));
        let groups = component_groups(&path)?;
        if groups.is_empty() {
            bail!(
                "[package.msi] extra-sources: {} defines no <ComponentGroup Id=\"...\">; Anvil adds each one it defines to the package's feature",
                slash(&path)
            );
        }
        for group in groups {
            text.push_str(&format!("      <ComponentGroupRef Id=\"{group}\" />\n"));
        }
    }
    text.push_str("    </Feature>\n    <ComponentGroup Id=\"AnvilFiles\">\n");
    for component in components {
        text.push_str(&component);
    }
    text.push_str("    </ComponentGroup>\n");

    // The dialogs
    match ui {
        "install-dir" => text.push_str("    <ui:WixUI Id=\"WixUI_InstallDir\" InstallDirectory=\"INSTALLFOLDER\" />\n"),
        "minimal" => text.push_str("    <ui:WixUI Id=\"WixUI_Minimal\" />\n"),
        _ => {}
    }
    if ui != "none" {
        if let Some(license) = license {
            text.push_str(&format!(
                "    <WixVariable Id=\"WixUILicenseRtf\" Value=\"{}\" />\n",
                xml(&license.display().to_string())
            ));
        }
        for (variable, file) in [("WixUIBannerBmp", &msi.banner), ("WixUIDialogBmp", &msi.dialog)] {
            if let Some(file) = file {
                let path = util::absolute(&context.model.packages[0].root, Path::new(&util::expand_env_placeholders(file)?));
                text.push_str(&format!(
                    "    <WixVariable Id=\"{variable}\" Value=\"{}\" />\n",
                    xml(&path.display().to_string())
                ));
            }
        }
    }
    text.push_str("  </Package>\n</Wix>\n");

    Ok(text)
}

/// Every folder of the layout (not the root), sorted, parents first.
fn folders(entries: &[Entry]) -> Vec<String> {
    let mut folders = std::collections::BTreeSet::new();
    for entry in entries {
        let mut end = 0;
        while let Some(position) = entry.path[end..].find('/') {
            end += position;
            folders.insert(entry.path[..end].to_string());
            end += 1;
        }
    }

    folders.into_iter().collect()
}

/// The `<Directory>` elements of the folders under `parent` ("" for the root), nested.
fn folder_elements(text: &mut String, folders: &[String], parent: &str, depth: usize) {
    for folder in folders {
        let (folder_parent, name) = folder.rsplit_once('/').unwrap_or(("", folder));
        if folder_parent != parent {
            continue;
        }
        let children = folders.iter().any(|other| other.starts_with(&format!("{folder}/")));
        match children {
            true => {
                text.push_str(&format!(
                    "{}<Directory Id=\"{}\" Name=\"{}\">\n",
                    indent(depth),
                    folder_id(folder),
                    xml(name)
                ));
                folder_elements(text, folders, folder, depth + 1);
                text.push_str(&format!("{}</Directory>\n", indent(depth)));
            }
            false => text.push_str(&format!(
                "{}<Directory Id=\"{}\" Name=\"{}\" />\n",
                indent(depth),
                folder_id(folder),
                xml(name)
            )),
        }
    }
}

/// A per-user component's key path: a value under the product's HKCU key.
fn registry_key_path(scope: &Scope, name: &str, depth: usize) -> String {
    format!(
        "{}<RegistryValue Root=\"HKCU\" Key=\"{}\" Name=\"{name}\" Type=\"integer\" Value=\"1\" KeyPath=\"yes\" />\n",
        indent(depth),
        xml(&scope.registry_key)
    )
}

/// Where an association's icon goes: beside its program, in its component, since a non-advertised association names
/// the file (ICE69).
fn icon_path(context: &Context, association: &AssociationSpec) -> Result<String> {
    let icon = util::expand_env_placeholders(association.icon.as_deref().unwrap_or_default())?;
    let program = context.program_path(&association.target)?;
    let file_name = Path::new(&icon).file_name().unwrap_or_default().to_string_lossy().into_owned();

    Ok(match program.rsplit_once('/') {
        Some((folder, _)) => format!("{folder}/{file_name}"),
        None => file_name,
    })
}

/// A file of the layout as `wix build` finds it, through the `root` bind path.
fn bound_source(path: &str) -> String {
    format!("!(bindpath.root)\\{}", path.replace('/', "\\"))
}

/// The ids of the `<ComponentGroup>`s a .wxs file defines.
fn component_groups(path: &Path) -> Result<Vec<String>> {
    let text = std::fs::read_to_string(path).with_context(|| format!("[package.msi] extra-sources: reading {}", slash(path)))?;
    let pattern = regex::Regex::new(r#"<ComponentGroup\s[^>]*\bId\s*=\s*"([^"]+)""#).unwrap();

    Ok(pattern.captures_iter(&text).map(|captures| captures[1].to_string()).collect())
}

/// wix: in %WIX%\bin, on PATH, else the newest `C:\Program Files\WiX Toolset v*\bin`.
fn find_wix() -> Result<PathBuf> {
    if let Some(wix) = std::env::var_os("WIX")
        .map(|folder| PathBuf::from(folder).join("bin").join("wix.exe"))
        .filter(|wix| wix.is_file())
    {
        return Ok(wix);
    }
    if let Some(wix) = util::which("wix") {
        return Ok(wix);
    }

    let program_files = std::env::var_os("ProgramFiles")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Program Files"));
    let mut installed: Vec<(Vec<u32>, PathBuf)> = std::fs::read_dir(&program_files)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            let version = name.strip_prefix("WiX Toolset v")?;
            let numbers = version.split('.').filter_map(|part| part.parse().ok()).collect();
            Some((numbers, entry.path().join("bin").join("wix.exe")))
        })
        .filter(|(_, wix)| wix.is_file())
        .collect();
    installed.sort();
    if let Some((_, wix)) = installed.pop() {
        return Ok(wix);
    }

    bail!(
        "msi: WiX is not installed (looked in %WIX%\\bin, on PATH and in {}\\WiX Toolset v*). Install WiX {OLDEST_WIX} or newer: `dotnet tool install --global wix` (with the .NET SDK), or the installer from https://github.com/wixtoolset/wix/releases",
        program_files.display()
    )
}

/// `wix --version`'s version (`6.0.2` of `6.0.2+b3f3403`), which must be v5 or newer.
fn wix_version(wix: &Path) -> Result<String> {
    let output = std::process::Command::new(wix)
        .arg("--version")
        .output()
        .with_context(|| format!("running {}", slash(wix)))?;
    let text = String::from_utf8_lossy(&output.stdout);
    let version = text.trim().split('+').next().unwrap_or_default().to_string();
    let major: u32 = version.split('.').next().and_then(|major| major.parse().ok()).unwrap_or(0);
    if major < OLDEST_WIX {
        bail!(
            "msi: {} is WiX {}; Anvil needs WiX {OLDEST_WIX} or newer: `dotnet tool update --global wix`, or the installer from https://github.com/wixtoolset/wix/releases",
            slash(wix),
            if version.is_empty() { "of an unknown version" } else { &version }
        );
    }

    Ok(version)
}

/// The installer's dialogs come from WiX's UI extension, of WiX's own version, in the global cache.
fn check_ui_extension(wix: &Path, version: &str) -> Result<()> {
    let output = std::process::Command::new(wix)
        .args(["extension", "list", "-g"])
        .output()
        .with_context(|| format!("running {}", slash(wix)))?;
    let text = String::from_utf8_lossy(&output.stdout);
    let installed = text.lines().any(|line| {
        let mut words = line.split_whitespace();
        words.next() == Some(UI_EXTENSION) && words.next() == Some(version)
    });
    if !installed {
        bail!(
            "msi: the installer's dialogs need WiX's UI extension {version}, which is not installed: run `wix extension add -g {UI_EXTENSION}/{version}` (or set [package.msi] ui = \"none\")"
        );
    }

    Ok(())
}

/// A name-based UUID (version 5) in `namespace`, as RFC 9562 makes it.
fn uuid_v5(namespace: &[u8; 16], name: &[u8]) -> [u8; 16] {
    use sha1::Digest;
    let mut hasher = sha1::Sha1::new();
    hasher.update(namespace);
    hasher.update(name);
    let digest = hasher.finalize();

    let mut uuid = [0u8; 16];
    uuid.copy_from_slice(&digest[..16]);
    uuid[6] = (uuid[6] & 0x0f) | 0x50;
    uuid[8] = (uuid[8] & 0x3f) | 0x80;
    uuid
}

/// `12345678-9ABC-...`, as WiX writes GUIDs.
fn guid_text(bytes: &[u8; 16]) -> String {
    let hex: String = bytes.iter().map(|byte| format!("{byte:02X}")).collect();
    format!("{}-{}-{}-{}-{}", &hex[..8], &hex[8..12], &hex[12..16], &hex[16..20], &hex[20..])
}

/// A file's id: its path hashed, so it stays the same from build to build.
fn file_id(path: &str) -> String {
    format!("f{:016x}", util::hash_bytes(path.to_ascii_lowercase().as_bytes()))
}

fn folder_id(folder: &str) -> String {
    match folder {
        "" => "INSTALLFOLDER".to_string(),
        folder => format!("d{:016x}", util::hash_bytes(folder.to_ascii_lowercase().as_bytes())),
    }
}

/// Letters, digits, `_` and `.` of a name, for a ProgId.
fn identifier(name: &str) -> String {
    name.chars()
        .filter(|character| character.is_ascii_alphanumeric() || "_.".contains(*character))
        .collect()
}

/// An argument on a Windows command line.
fn windows_quote(arg: &str) -> String {
    match arg.contains([' ', '\t', '"']) || arg.is_empty() {
        true => format!("\"{}\"", arg.replace('"', "\\\"")),
        false => arg.to_string(),
    }
}

fn indent(depth: usize) -> String {
    "  ".repeat(depth)
}

/// Text inside an XML attribute.
fn xml(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

/// Plain text as RTF, for the license dialog: `\`, `{` and `}` escaped, a paragraph per line, other characters as
/// `\uN?`.
fn rtf_from_text(text: &str) -> String {
    let mut rtf = String::from("{\\rtf1\\ansi\\ansicpg1252\\deff0{\\fonttbl{\\f0\\fnil\\fcharset0 Segoe UI;}}\\f0\\fs18\n");
    for line in text.lines() {
        for character in line.chars() {
            match character {
                '\\' | '{' | '}' => {
                    rtf.push('\\');
                    rtf.push(character);
                }
                '\t' => rtf.push_str("\\tab "),
                character if character.is_ascii() => rtf.push(character),
                character => {
                    let mut units = [0u16; 2];
                    for unit in character.encode_utf16(&mut units) {
                        rtf.push_str(&format!("\\u{}?", *unit as i16));
                    }
                }
            }
        }
        rtf.push_str("\\par\n");
    }
    rtf.push('}');

    rtf
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_are_name_based_uuids() {
        // RFC 9562's example: the DNS namespace and "www.example.com"
        let dns = parse_guid("6ba7b810-9dad-11d1-80b4-00c04fd430c8").unwrap();
        assert_eq!(guid_text(&uuid_v5(&dns, b"www.example.com")), "2ED6657D-E927-568B-95E1-2665A8AEA6A2");
        let upgrade = uuid_v5(&CODE_NAMESPACE, b"Acme/Forge");
        assert_eq!(upgrade, uuid_v5(&CODE_NAMESPACE, b"Acme/Forge"));
        assert_ne!(uuid_v5(&upgrade, b"1.4.0"), uuid_v5(&upgrade, b"1.5.0"));
    }

    #[test]
    fn license_text_becomes_rtf() {
        let rtf = rtf_from_text("MIT {License}\nC:\\path ünï\n");
        assert!(rtf.starts_with("{\\rtf1"));
        assert!(rtf.contains("MIT \\{License\\}\\par\n"));
        assert!(rtf.contains("C:\\\\path \\u252?n\\u239?\\par"));
        assert!(rtf.ends_with('}'));
    }

    #[test]
    fn folders_nest() {
        let entries = [
            super::super::tests::file("bin/game.exe", "x", super::super::FileKind::Program),
            super::super::tests::file("bin/plugins/a.dll", "x", super::super::FileKind::Library),
            super::super::tests::file("share/doc/game/LICENSE", "x", super::super::FileKind::Data),
        ];
        let folders = folders(&entries);
        assert_eq!(folders, ["bin", "bin/plugins", "share", "share/doc", "share/doc/game"]);
        let mut text = String::new();
        folder_elements(&mut text, &folders, "", 0);
        assert_eq!(text.matches("<Directory ").count(), 5);
        assert!(text.contains(&format!("<Directory Id=\"{}\" Name=\"bin\">", folder_id("bin"))));
        assert_eq!(windows_quote("two words"), "\"two words\"");
        assert_eq!(xml("a<\"b\">&"), "a&lt;&quot;b&quot;&gt;&amp;");
    }
}
