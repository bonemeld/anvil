//! C++20 named modules. Each C++ source of a target that uses modules is scanned (P1689, written by cl's
//! /scanDependencies, clang-scan-deps or gcc's -fdeps-format); the target's collate, run inside Anvil, reads the scans
//! and the modules its dependencies provide, checks them (names, missing modules, cycles, flags) and writes each
//! compile's module map: the arguments naming the BMIs it reads, and those BMIs, which the compile records as inputs.

use crate::toolchain::Family;
use crate::util::{self, slash};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};

/// The extensions of module units: sources that declare a module interface or partition, and build a BMI.
pub const MODULE_EXTENSIONS: &[&str] = &["cppm", "ixx", "ccm", "cxxm", "c++m", "mpp"];

// The names `import std;` and `import std.compat;` ask for
const STD_MODULE: &str = "std";
const STD_COMPAT_MODULE: &str = "std.compat";

/// What one target's collate works on: its scanned sources, and where the modules it may import come from.
#[derive(Debug, Clone)]
pub struct ModuleScope {
    pub target: String,
    pub family: Family,
    pub units: Vec<Unit>,

    /// The scopes of the libraries in the target's closure that provide modules.
    pub providers: Vec<usize>,

    /// `import-std` is in effect: the std and std.compat BMIs its compiles may read.
    pub std: Option<StdModules>,

    /// This target's collate.json, and the project's other module-providing targets (name, a library?, their
    /// collate.json) for "add it to deps" hints.
    pub collate_file: PathBuf,
    pub others: Vec<(String, bool, PathBuf)>,

    /// The project's folder, for paths in messages.
    pub root: PathBuf,
}

/// One scanned translation unit.
#[derive(Debug, Clone)]
pub struct Unit {
    pub source: PathBuf,
    pub scan: PathBuf,
    pub module_map: PathBuf,
    /// gcc's module mapper file, which the compile reads.
    pub mapper: Option<PathBuf>,
    /// The compile action.
    pub compile: usize,

    /// A module unit (by extension or a file rule): it builds this BMI.
    pub bmi: Option<PathBuf>,

    /// The flags that decide whether a BMI fits: the language mode, without defines, includes and warnings.
    pub dialect: Vec<String>,
}

/// The standard library's modules for one consumer's flags.
#[derive(Debug, Clone)]
pub struct StdModules {
    pub std: PathBuf,
    pub compat: PathBuf,
}

/// What a collate leaves for its dependents and the scheduler: the modules the target provides, and per unit the BMIs
/// its compile reads (in unit order). Written to collate.json.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Collated {
    pub provides: Vec<ProvidedModule>,
    pub reads: Vec<Vec<PathBuf>>,
}

/// A module a target provides.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProvidedModule {
    pub name: String,
    pub target: String,
    pub source: PathBuf,
    pub bmi: PathBuf,
    pub requires: Vec<String>,
    pub dialect: Vec<String>,
}

/// What a scan found in one source.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Scanned {
    /// The module it declares, and whether it is an interface (`export module`) rather than an internal partition.
    pub provides: Option<(String, bool)>,
    pub requires: Vec<String>,
    /// Header units it imports (`import <vector>;`), as written.
    pub header_units: Vec<String>,
}

/// One compile's module map: the arguments spliced into its command, and the BMIs it reads.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ModuleMap {
    pub args: Vec<String>,
    pub reads: Vec<PathBuf>,

    /// gcc: its module mapper file's text.
    #[serde(skip)]
    pub mapper: String,
}

// P1689 (version 1): what Anvil reads of a scan
#[derive(Deserialize)]
struct P1689 {
    rules: Vec<P1689Rule>,
}

#[derive(Deserialize)]
struct P1689Rule {
    #[serde(default)]
    provides: Vec<P1689Provided>,
    #[serde(default)]
    requires: Vec<P1689Required>,
}

#[derive(Deserialize)]
struct P1689Provided {
    #[serde(rename = "logical-name")]
    name: String,
    #[serde(rename = "is-interface", default = "interface_by_default")]
    is_interface: bool,
}

#[derive(Deserialize)]
struct P1689Required {
    #[serde(rename = "logical-name")]
    name: String,
    #[serde(rename = "lookup-method")]
    lookup_method: Option<String>,
}

/// Where a module the collate knows comes from.
struct Known<'a> {
    target: &'a str,
    source: &'a Path,
    bmi: &'a Path,
    requires: &'a [String],
    /// Its own unit's position in this scope, or None for a dependency's (and std's).
    own: Option<usize>,
    dialect: &'a [String],
}

fn interface_by_default() -> bool {
    true
}

/// Whether a file name's extension makes it a module unit.
pub fn has_module_extension(source: &Path) -> bool {
    let extension = source.extension().map(|extension| extension.to_string_lossy().to_lowercase());
    extension.is_some_and(|extension| MODULE_EXTENSIONS.contains(&extension.as_str()))
}

/// Reads one scan's P1689 output.
pub fn parse_scan(text: &str) -> Result<Scanned, String> {
    let parsed: P1689 = serde_json::from_str(text).map_err(|error| format!("not a P1689 scan result ({error})"))?;
    let mut scanned = Scanned::default();

    for rule in parsed.rules {
        if let Some(provided) = rule.provides.into_iter().next() {
            scanned.provides = Some((provided.name, provided.is_interface));
        }
        for required in rule.requires {
            let header =
                matches!(required.lookup_method.as_deref(), Some("include-angle" | "include-quote")) || required.name.starts_with(['<', '"']);
            if header {
                scanned.header_units.push(required.name);
            } else {
                scanned.requires.push(required.name);
            }
        }
    }

    Ok(scanned)
}

/// Runs a target's collate: reads its scans and its providers' collate.json, then writes each unit's module map (and
/// gcc mapper) and the target's collate.json, each only when it changed. The errors, one per line, on failure.
pub fn collate(scope: &ModuleScope, scopes: &[ModuleScope]) -> Result<Collated, String> {
    // The scans
    let mut scans = Vec::with_capacity(scope.units.len());
    for unit in &scope.units {
        let text = std::fs::read_to_string(&unit.scan).map_err(|error| format!("reading {}: {error}", slash(&unit.scan)))?;
        let scanned = parse_scan(&text).map_err(|error| format!("{}: {error}", slash(&unit.scan)))?;
        scans.push(scanned);
    }

    // What the libraries in its closure provide
    let mut provided = Vec::new();
    for provider in &scope.providers {
        provided.extend(read_collated(&scopes[*provider].collate_file)?.provides);
    }

    let (collated, maps) = resolve(scope, &scans, &provided).map_err(|errors| errors.join("\n"))?;

    // The module maps, then what the target provides
    for (unit, map) in scope.units.iter().zip(&maps) {
        let text = serde_json::to_string_pretty(map).unwrap_or_default();
        util::write_if_changed(&unit.module_map, text.as_bytes()).map_err(|error| format!("{error:#}"))?;
        if let Some(mapper) = &unit.mapper {
            util::write_if_changed(mapper, map.mapper.as_bytes()).map_err(|error| format!("{error:#}"))?;
        }
    }
    let text = serde_json::to_string_pretty(&collated).unwrap_or_default();
    util::write_if_changed(&scope.collate_file, text.as_bytes()).map_err(|error| format!("{error:#}"))?;

    Ok(collated)
}

/// A collate.json an earlier collate wrote.
pub fn read_collated(file: &Path) -> Result<Collated, String> {
    let text = std::fs::read_to_string(file).map_err(|error| format!("reading {}: {error}", slash(file)))?;
    serde_json::from_str(&text).map_err(|error| format!("{}: {error}", slash(file)))
}

/// A module map a collate wrote.
pub fn read_module_map(file: &Path) -> Result<ModuleMap, String> {
    let text = std::fs::read_to_string(file).map_err(|error| format!("reading {}: {error}", slash(file)))?;
    serde_json::from_str(&text).map_err(|error| format!("{}: {error}", slash(file)))
}

/// The checks and maps of a collate, given its scans and what its providers provide.
fn resolve(scope: &ModuleScope, scans: &[Scanned], provided: &[ProvidedModule]) -> Result<(Collated, Vec<ModuleMap>), Vec<String>> {
    let mut errors = Vec::new();
    let show = |path: &Path| util::rel(path, &scope.root);

    // Each unit's kind against its file name
    for (unit, scanned) in scope.units.iter().zip(scans) {
        for header in &scanned.header_units {
            errors.push(format!(
                "{}: import {header}; is a header unit, which Anvil does not build; use #include {header} or import std;",
                show(&unit.source)
            ));
        }

        match (&scanned.provides, unit.bmi.is_some()) {
            (Some((name, interface)), false) => {
                let declaration = if *interface { format!("export module {name};") } else { format!("module {name};") };
                let what = if *interface { "a module interface" } else { "a module partition" };
                errors.push(format!(
                    "{} declares `{declaration}`: {what} needs a module extension so Anvil builds its BMI; rename it {} (or add a [[file]] rule with module = true)",
                    show(&unit.source),
                    show(&unit.source.with_extension("cppm"))
                ));
            }
            (None, true) => errors.push(format!(
                "{} declares no module interface or partition (it is an implementation unit, `module name;`, or an ordinary source): give it a .cpp extension",
                show(&unit.source)
            )),
            _ => {}
        }
    }

    // Every module the target can see: its own, then its providers'
    let mut known: HashMap<&str, Known> = HashMap::new();
    for (position, (unit, scanned)) in scope.units.iter().zip(scans).enumerate() {
        let (Some((name, _)), Some(bmi)) = (&scanned.provides, &unit.bmi) else {
            continue;
        };
        let entry = Known {
            target: &scope.target,
            source: &unit.source,
            bmi,
            requires: &scanned.requires,
            own: Some(position),
            dialect: &unit.dialect,
        };
        if let Some(other) = known.insert(name, entry) {
            errors.push(duplicate_message(name, &other, &known[name.as_str()], scope));
        }
    }
    for module in provided {
        let entry = Known {
            target: &module.target,
            source: &module.source,
            bmi: &module.bmi,
            requires: &module.requires,
            own: None,
            dialect: &module.dialect,
        };
        match known.get(module.name.as_str()) {
            Some(other) if other.bmi != module.bmi => errors.push(duplicate_message(&module.name, other, &entry, scope)),
            Some(_) => {}
            None => {
                known.insert(&module.name, entry);
            }
        }
    }

    // The standard library's, when import-std is in effect
    let std_requires = [STD_MODULE.to_string()];
    if let Some(std) = &scope.std {
        for (name, bmi, requires) in [(STD_MODULE, &std.std, &[][..]), (STD_COMPAT_MODULE, &std.compat, &std_requires[..])] {
            known.insert(
                name,
                Known {
                    target: "",
                    source: Path::new(""),
                    bmi,
                    requires,
                    own: None,
                    dialect: &[],
                },
            );
        }
    }

    // Import cycles among its own modules (a library cannot see its dependents' modules)
    if let Some(cycle) = find_cycle(&known) {
        let path: Vec<String> = cycle
            .iter()
            .enumerate()
            .map(|(position, name)| match position + 1 == cycle.len() {
                true => name.to_string(),
                false => format!("{name} ({})", show(known[name.as_str()].source)),
            })
            .collect();
        errors.push(format!("import cycle: {}", path.join(" -> ")));
    }

    // Each unit's imports, the whole closure of them (compilers need every BMI it reaches)
    let mut maps = Vec::with_capacity(scope.units.len());
    let mut reads = Vec::with_capacity(scope.units.len());
    for (unit, scanned) in scope.units.iter().zip(scans) {
        let own_module = scanned.provides.as_ref().map(|(name, _)| module_of(name));
        let mut closure = BTreeSet::new();
        let mut pending: Vec<&str> = Vec::new();

        for name in &scanned.requires {
            if let Some(error) = check_import(scope, unit, scanned, own_module, name, &known, provided) {
                errors.push(error);
                continue;
            }
            pending.push(name);
        }
        while let Some(name) = pending.pop() {
            let Some(module) = known.get(name) else { continue };
            if closure.insert(name) {
                pending.extend(module.requires.iter().map(String::as_str).filter(|required| known.contains_key(required)));
            }
        }

        // A dependency's module built with other flags is a BMI this compile cannot use
        for name in &closure {
            let module = &known[*name];
            if module.own.is_none() && !module.target.is_empty() && module.dialect != unit.dialect.as_slice() {
                errors.push(mismatch_message(scope, unit, name, module));
            }
        }

        let map = module_map(scope.family, scanned, unit.bmi.as_ref(), &closure, &known);
        reads.push(map.reads.clone());
        maps.push(map);
    }

    if !errors.is_empty() {
        errors.dedup();
        return Err(errors);
    }

    // What this target provides, for its dependents
    let mut provides = Vec::new();
    for (unit, scanned) in scope.units.iter().zip(scans) {
        let (Some((name, _)), Some(bmi)) = (&scanned.provides, &unit.bmi) else {
            continue;
        };
        provides.push(ProvidedModule {
            name: name.clone(),
            target: scope.target.clone(),
            source: unit.source.clone(),
            bmi: bmi.clone(),
            requires: scanned.requires.clone(),
            dialect: unit.dialect.clone(),
        });
    }

    Ok((Collated { provides, reads }, maps))
}

/// Why a unit cannot import `name`, or None when it can.
fn check_import(
    scope: &ModuleScope,
    unit: &Unit,
    scanned: &Scanned,
    own_module: Option<&str>,
    name: &str,
    known: &HashMap<&str, Known>,
    provided: &[ProvidedModule],
) -> Option<String> {
    let source = util::rel(&unit.source, &scope.root);

    // A partition belongs to its module's own units (an implementation unit asks for its module too)
    if let Some((module, _)) = name.split_once(':') {
        let inside = own_module == Some(module) || scanned.requires.iter().any(|required| required == module);
        if !inside {
            return Some(format!(
                "{source} imports {name}; a partition can be imported only by units of module {module}"
            ));
        }
    }
    if known.contains_key(name) {
        return None;
    }

    // The standard library, without the key
    if name == STD_MODULE || name == STD_COMPAT_MODULE {
        return Some(format!("{source} imports {name}; set import-std = true on {}", scope.target));
    }

    // A module of another target of the project, which this one does not depend on
    for (other, library, collate_file) in &scope.others {
        let Ok(collated) = read_collated(collate_file) else { continue };
        if !collated.provides.iter().any(|module| module.name == name) {
            continue;
        }
        return Some(match library {
            true => format!(
                "{source} imports {name}, which neither {} nor its deps provide; it is provided by target {other}: add \"{other}\" to {}'s deps",
                scope.target, scope.target
            ),
            false => format!(
                "{source} imports {name}, which neither {} nor its deps provide; it belongs to the program {other}, and a program's modules are not visible to other targets: move it to a library",
                scope.target
            ),
        });
    }

    // A misspelling
    let names = known.keys().copied().filter(|candidate| !candidate.contains(':'));
    let hint = util::suggest(name, names)
        .map(|close| {
            let target = provided
                .iter()
                .find(|module| module.name == close)
                .map_or(scope.target.as_str(), |module| module.target.as_str());
            match target.is_empty() {
                true => format!("; did you mean {close}?"),
                false => format!("; did you mean {close} (target {target})?"),
            }
        })
        .unwrap_or_default();

    Some(format!(
        "{source} imports {name}, which neither {} nor its deps provide{hint}",
        scope.target
    ))
}

/// The arguments and BMIs of one compile: its unit's kind (cl), and every module of its closure by name.
fn module_map(family: Family, scanned: &Scanned, bmi: Option<&PathBuf>, closure: &BTreeSet<&str>, known: &HashMap<&str, Known>) -> ModuleMap {
    let mut map = ModuleMap::default();

    // cl: what kind of module unit it is
    if family == Family::Msvc {
        match &scanned.provides {
            Some((_, true)) => map.args.push("/interface".into()),
            Some((_, false)) => map.args.push("/internalPartition".into()),
            None => {}
        }
    }

    for name in closure {
        let bmi = known[*name].bmi;
        match family {
            Family::Msvc => map.args.extend(["/reference".to_string(), format!("{name}={}", path_text(bmi))]),
            Family::Clang | Family::ClangCl => map.args.push(format!("-fmodule-file={name}={}", path_text(bmi))),
            Family::Gcc => {}
        }
        map.reads.push(bmi.to_path_buf());
    }

    // gcc: the module the unit builds, then those it reads, in its mapper file
    if family == Family::Gcc {
        let own = match (&scanned.provides, bmi) {
            (Some((name, _)), Some(bmi)) => Some((name.as_str(), bmi.as_path())),
            _ => None,
        };
        let read = closure.iter().map(|name| (*name, known[*name].bmi));
        map.mapper = gcc_mapper_text(own.into_iter().chain(read));
    }

    map
}

/// A gcc module mapper file: one line per module, its name and its BMI.
pub fn gcc_mapper_text<'a>(modules: impl IntoIterator<Item = (&'a str, &'a Path)>) -> String {
    modules.into_iter().map(|(name, bmi)| format!("{name} {}\n", slash(bmi))).collect()
}

fn path_text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// The module a module or partition name belongs to (`core:detail` -> `core`).
fn module_of(name: &str) -> &str {
    name.split_once(':').map_or(name, |(module, _)| module)
}

/// The first import cycle among the target's own modules, as the names along it (the first again at the end).
fn find_cycle<'a>(known: &HashMap<&'a str, Known<'a>>) -> Option<Vec<String>> {
    let mut state: HashMap<&str, u8> = HashMap::new();
    let mut names: Vec<&str> = known.iter().filter(|(_, module)| module.own.is_some()).map(|(name, _)| *name).collect();
    names.sort_unstable();

    fn visit<'a>(
        name: &'a str,
        known: &HashMap<&'a str, Known<'a>>,
        state: &mut HashMap<&'a str, u8>,
        path: &mut Vec<&'a str>,
    ) -> Option<Vec<String>> {
        match state.get(name) {
            Some(2) => return None,
            Some(_) => {
                let start = path.iter().position(|step| *step == name).unwrap_or(0);
                let mut cycle: Vec<String> = path[start..].iter().map(|step| step.to_string()).collect();
                cycle.push(name.to_string());
                return Some(cycle);
            }
            None => {}
        }
        let module = known.get(name)?;
        if module.own.is_none() {
            return None;
        }

        state.insert(name, 1);
        path.push(name);
        for required in module.requires {
            if let Some((key, _)) = known.get_key_value(required.as_str()) {
                if let Some(cycle) = visit(key, known, state, path) {
                    return Some(cycle);
                }
            }
        }
        path.pop();
        state.insert(name, 2);

        None
    }

    for name in names {
        let mut path = Vec::new();
        if let Some(cycle) = visit(name, known, &mut state, &mut path) {
            return Some(cycle);
        }
    }

    None
}

fn duplicate_message(name: &str, first: &Known, second: &Known, scope: &ModuleScope) -> String {
    let show = |path: &Path| util::rel(path, &scope.root);
    let reached = if first.target != second.target {
        format!(", both reached by {}", scope.target)
    } else {
        String::new()
    };

    format!(
        "module {name} is declared twice: {} ({}) and {} ({}){reached}",
        show(first.source),
        first.target,
        show(second.source),
        second.target
    )
}

/// A dependency's BMI was built with other flags than a unit that reads it.
fn mismatch_message(scope: &ModuleScope, unit: &Unit, name: &str, module: &Known) -> String {
    let is_standard = |flag: &str| flag.starts_with("-std=") || flag.starts_with("/std:") || flag.starts_with("/clang:-std=");
    let standard = |flags: &[String]| flags.iter().find(|flag| is_standard(flag)).cloned().unwrap_or_else(|| "no -std".into());

    // The standards, then the other flags that differ
    let mut differences: Vec<String> = Vec::new();
    for flag in module.dialect.iter().filter(|flag| !is_standard(flag)) {
        if !unit.dialect.contains(flag) {
            differences.push(format!("{} only: {flag}", module.target));
        }
    }
    for flag in unit.dialect.iter().filter(|flag| !is_standard(flag)) {
        if !module.dialect.contains(flag) {
            differences.push(format!("{} only: {flag}", scope.target));
        }
    }
    let also = match differences.is_empty() {
        true => String::new(),
        false => format!(" (also differs: {})", differences.join(", ")),
    };

    format!(
        "{}: {} imports `{name}`, whose BMI is built for a different language mode:\n  {} compiles with {}, {} with {}{also}\n  A BMI only works with the flags it was built with. Give {} and {} the same `std` and `flags`",
        scope.target,
        util::rel(&unit.source, &scope.root),
        module.target,
        standard(module.dialect),
        scope.target,
        standard(&unit.dialect),
        scope.target,
        module.target
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    // cl 19.51's /scanDependencies output for `export module m; export import :part; import :impl;`
    const MSVC_INTERFACE: &str = r#"{
        "version": 1, "revision": 0,
        "rules": [{
            "primary-output": "m.obj",
            "outputs": ["m.ddi", "m.ddi.json", "m.ifc"],
            "provides": [{ "logical-name": "m", "source-path": "c:\\p\\m.cppm", "is-interface": true }],
            "requires": [{ "logical-name": "m:part" }, { "logical-name": "m:impl" }]
        }]
    }"#;

    // clang-scan-deps 22's for `module m:impl;`, and for an importer
    const CLANG_INTERNAL: &str = r#"{
        "revision": 0,
        "rules": [{ "primary-output": "impl.o", "provides": [{ "is-interface": false, "logical-name": "m:impl", "source-path": "impl.cppm" }] }],
        "version": 1
    }"#;
    const CLANG_IMPORTER: &str =
        r#"{ "revision": 0, "rules": [{ "primary-output": "main.o", "requires": [{ "logical-name": "m" }] }], "version": 1 }"#;

    #[test]
    fn reads_scans() {
        let scanned = parse_scan(MSVC_INTERFACE).unwrap();
        assert_eq!(scanned.provides, Some(("m".into(), true)));
        assert_eq!(scanned.requires, ["m:part", "m:impl"]);

        assert_eq!(parse_scan(CLANG_INTERNAL).unwrap().provides, Some(("m:impl".into(), false)));
        let importer = parse_scan(CLANG_IMPORTER).unwrap();
        assert_eq!((importer.provides, importer.requires), (None, vec!["m".to_string()]));

        // A header unit, by its lookup method or its name
        let header = r#"{ "version": 1, "rules": [{ "requires": [
            { "logical-name": "C:/vc/include/vector", "lookup-method": "include-angle", "source-path": "C:/vc/include/vector" },
            { "logical-name": "<string>" }, { "logical-name": "x" }] }] }"#;
        let scanned = parse_scan(header).unwrap();
        assert_eq!(scanned.header_units.len(), 2);
        assert_eq!(scanned.requires, ["x"]);

        assert!(parse_scan("not json").is_err());
    }

    fn unit(source: &str, module_unit: bool) -> Unit {
        Unit {
            source: PathBuf::from(format!("/p/{source}")),
            scan: PathBuf::from(format!("/p/out/{source}.ddi")),
            module_map: PathBuf::from(format!("/p/out/{source}.modmap")),
            mapper: None,
            compile: 0,
            bmi: module_unit.then(|| PathBuf::from(format!("/p/out/{source}.ifc"))),
            dialect: vec!["/std:c++20".into()],
        }
    }

    fn scope(family: Family, units: Vec<Unit>) -> ModuleScope {
        ModuleScope {
            target: "app".into(),
            family,
            units,
            providers: Vec::new(),
            std: None,
            collate_file: PathBuf::from("/p/out/collate.json"),
            others: Vec::new(),
            root: PathBuf::from("/p"),
        }
    }

    fn scan(provides: Option<(&str, bool)>, requires: &[&str]) -> Scanned {
        Scanned {
            provides: provides.map(|(name, interface)| (name.to_string(), interface)),
            requires: requires.iter().map(|name| name.to_string()).collect(),
            header_units: Vec::new(),
        }
    }

    fn provided(name: &str, target: &str, requires: &[&str], dialect: &str) -> ProvidedModule {
        ProvidedModule {
            name: name.into(),
            target: target.into(),
            source: PathBuf::from(format!("/p/{target}/{name}.cppm")),
            bmi: PathBuf::from(format!("/p/out/{target}/{name}.ifc")),
            requires: requires.iter().map(|name| name.to_string()).collect(),
            dialect: vec![dialect.into()],
        }
    }

    #[test]
    fn maps_name_the_whole_closure() {
        let scope = scope(
            Family::Msvc,
            vec![
                unit("m.cppm", true),
                unit("part.cppm", true),
                unit("impl.cppm", true),
                unit("main.cpp", false),
            ],
        );
        let scans = [
            scan(Some(("m", true)), &["m:part", "m:impl"]),
            scan(Some(("m:part", true)), &[]),
            scan(Some(("m:impl", false)), &["core"]),
            scan(None, &["m"]),
        ];
        let (collated, maps) = resolve(
            &scope,
            &scans,
            &[
                provided("core", "core", &["core:math"], "/std:c++20"),
                provided("core:math", "core", &[], "/std:c++20"),
            ],
        )
        .unwrap();

        // cl: the unit's kind, then every module it reaches by name (partitions and the dependency's too)
        assert_eq!(maps[0].args[0], "/interface");
        assert_eq!(maps[2].args[0], "/internalPartition");
        let main = &maps[3];
        assert_eq!(
            main.args,
            [
                "/reference",
                "core=/p/out/core/core.ifc",
                "/reference",
                "core:math=/p/out/core/core:math.ifc",
                "/reference",
                "m=/p/out/m.cppm.ifc",
                "/reference",
                "m:impl=/p/out/impl.cppm.ifc",
                "/reference",
                "m:part=/p/out/part.cppm.ifc",
            ]
        );
        assert_eq!(main.reads.len(), 5);
        assert_eq!(collated.reads[3], main.reads);
        assert_eq!(
            collated.provides.iter().map(|module| module.name.as_str()).collect::<Vec<_>>(),
            ["m", "m:part", "m:impl"]
        );

        // clang: -fmodule-file=name=path, no kind
        let clang = super::scope(Family::Clang, scope.units.clone());
        let (_, maps) = resolve(&clang, &scans, &[provided("core", "core", &[], "/std:c++20")]).unwrap();
        assert_eq!(maps[1].args, Vec::<String>::new());
        assert_eq!(maps[3].args[0], "-fmodule-file=core=/p/out/core/core.ifc");
    }

    #[test]
    fn missing_modules_say_what_to_do() {
        let mut scope = scope(Family::Clang, vec![unit("main.cpp", false)]);
        let errors = resolve(
            &scope,
            &[scan(None, &["core.maths"])],
            &[provided("core.math", "core", &[], "/std:c++20")],
        )
        .unwrap_err();
        assert_eq!(
            errors,
            ["main.cpp imports core.maths, which neither app nor its deps provide; did you mean core.math (target core)?"]
        );

        // std without the key
        let errors = resolve(&scope, &[scan(None, &["std"])], &[]).unwrap_err();
        assert_eq!(errors, ["main.cpp imports std; set import-std = true on app"]);

        // Provided by a target of the project app does not depend on
        let folder = std::env::temp_dir().join(format!("anvil_modules_{}", std::process::id()));
        let collate_file = folder.join("collate.json");
        std::fs::create_dir_all(&folder).unwrap();
        let other = Collated {
            provides: vec![provided("net", "net", &[], "/std:c++20")],
            reads: Vec::new(),
        };
        std::fs::write(&collate_file, serde_json::to_string(&other).unwrap()).unwrap();
        scope.others.push(("net".into(), true, collate_file.clone()));
        let errors = resolve(&scope, &[scan(None, &["net"])], &[]).unwrap_err();
        assert!(
            errors[0].ends_with("it is provided by target net: add \"net\" to app's deps"),
            "{errors:?}"
        );
        scope.others[0].1 = false;
        let errors = resolve(&scope, &[scan(None, &["net"])], &[]).unwrap_err();
        assert!(errors[0].contains("belongs to the program net"), "{errors:?}");
        std::fs::remove_dir_all(&folder).unwrap();
    }

    #[test]
    fn cycles_duplicates_and_kinds() {
        // A cycle names each module with its file
        let units = vec![unit("a.cppm", true), unit("b.cppm", true)];
        let errors = resolve(
            &scope(Family::Clang, units),
            &[scan(Some(("a", true)), &["b"]), scan(Some(("b", true)), &["a"])],
            &[],
        )
        .unwrap_err();
        assert_eq!(errors, ["import cycle: a (a.cppm) -> b (b.cppm) -> a"]);

        // One name twice, in the target or across targets
        let units = vec![unit("math.cppm", true), unit("math2.cppm", true)];
        let errors = resolve(
            &scope(Family::Clang, units),
            &[scan(Some(("x", true)), &[]), scan(Some(("x", true)), &[])],
            &[],
        )
        .unwrap_err();
        assert_eq!(errors, ["module x is declared twice: math.cppm (app) and math2.cppm (app)"]);
        let errors = resolve(
            &scope(Family::Clang, vec![unit("math.cppm", true)]),
            &[scan(Some(("core.math", true)), &[])],
            &[provided("core.math", "core2", &[], "/std:c++20")],
        )
        .unwrap_err();
        assert_eq!(
            errors,
            ["module core.math is declared twice: math.cppm (app) and core2/core.math.cppm (core2), both reached by app"]
        );

        // An interface in a .cpp, a .cppm that declares none
        let errors = resolve(
            &scope(Family::Msvc, vec![unit("core.cpp", false)]),
            &[scan(Some(("core", true)), &[])],
            &[],
        )
        .unwrap_err();
        assert_eq!(
            errors,
            ["core.cpp declares `export module core;`: a module interface needs a module extension so Anvil builds its BMI; rename it core.cppm (or add a [[file]] rule with module = true)"]
        );
        let errors = resolve(&scope(Family::Msvc, vec![unit("m.cppm", true)]), &[scan(None, &["m"])], &[]).unwrap_err();
        assert!(errors[0].starts_with("m.cppm declares no module interface or partition"), "{errors:?}");

        // A partition from outside its module
        let errors = resolve(
            &scope(Family::Msvc, vec![unit("main.cpp", false)]),
            &[scan(None, &["core:detail"])],
            &[provided("core:detail", "core", &[], "/std:c++20")],
        )
        .unwrap_err();
        assert_eq!(
            errors,
            ["main.cpp imports core:detail; a partition can be imported only by units of module core"]
        );
    }

    #[test]
    fn a_bmi_with_other_flags_is_an_error() {
        let scope = scope(Family::Msvc, vec![unit("main.cpp", false)]);
        let mut core = provided("core", "core", &[], "/std:c++20");
        core.dialect.push("/Zc:char8_t-".into());
        let mut scans = [scan(None, &["core"])];

        // Same flags: fine
        let mut same = core.clone();
        same.dialect.pop();
        assert!(resolve(&scope, &scans, &[same]).is_ok());

        let mut latest = scope.clone();
        latest.units[0].dialect = vec!["/std:c++latest".into()];
        let errors = resolve(&latest, &scans, &[core]).unwrap_err();
        assert_eq!(
            errors,
            ["app: main.cpp imports `core`, whose BMI is built for a different language mode:\n  core compiles with /std:c++20, app with /std:c++latest (also differs: core only: /Zc:char8_t-)\n  A BMI only works with the flags it was built with. Give app and core the same `std` and `flags`"]
        );

        // A header unit
        scans[0].header_units.push("<vector>".into());
        let errors = resolve(&scope, &scans, &[provided("core", "core", &[], "/std:c++20")]).unwrap_err();
        assert_eq!(
            errors,
            ["main.cpp: import <vector>; is a header unit, which Anvil does not build; use #include <vector> or import std;"]
        );
    }

    #[test]
    fn std_resolves_for_import_std() {
        let mut scope = scope(Family::Clang, vec![unit("main.cpp", false)]);
        scope.std = Some(StdModules {
            std: PathBuf::from("/p/out/std/1/std.pcm"),
            compat: PathBuf::from("/p/out/std/1/std.compat.pcm"),
        });
        let (_, maps) = resolve(&scope, &[scan(None, &["std.compat"])], &[]).unwrap();
        assert_eq!(
            maps[0].args,
            [
                "-fmodule-file=std=/p/out/std/1/std.pcm",
                "-fmodule-file=std.compat=/p/out/std/1/std.compat.pcm"
            ]
        );
    }
}
