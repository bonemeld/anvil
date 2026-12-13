//! Windows code signing: `[package.sign] windows`, a command with `{file}` (signtool, AzureSignTool, a key vault's
//! tool), run on every program and DLL before they are packaged, then on the msi.

use crate::platform::{Cpu, Platform};
use crate::util::{self, slash};
use anyhow::{bail, Context, Result};
use std::path::{Path, PathBuf};

// The placeholder the command signs
const FILE_PLACEHOLDER: &str = "{file}";

/// Signs one file with the command, `{file}` filled in. `signtool` is found in the Windows SDK when PATH lacks it.
pub fn sign(command: &[String], file: &Path) -> Result<()> {
    let Some((program, args)) = command.split_first() else {
        bail!("[package.sign] windows is empty; give the signing command, with {FILE_PLACEHOLDER} where the file goes");
    };
    let program = expand(program, file)?;
    let program = resolve(&program)?;
    let args: Vec<String> = args.iter().map(|arg| expand(arg, file)).collect::<Result<_>>()?;

    let output = std::process::Command::new(&program)
        .args(&args)
        .output()
        .with_context(|| format!("[package.sign] windows: running {}", slash(&program)))?;
    if !output.status.success() {
        bail!(
            "[package.sign] windows: signing {} failed ({}):\n{}{}",
            slash(file),
            output.status,
            String::from_utf8_lossy(&output.stdout).trim(),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }

    Ok(())
}

/// The command names the file it signs.
pub fn check(command: &[String]) -> std::result::Result<(), String> {
    if command.is_empty() {
        return Err(
            "[package.sign] windows is empty; give the signing command, such as [\"signtool\", \"sign\", \"/fd\", \"SHA256\", \"/a\", \"{file}\"]"
                .to_string(),
        );
    }
    if !command.iter().any(|word| word.contains(FILE_PLACEHOLDER)) {
        return Err(format!(
            "[package.sign] windows names no {FILE_PLACEHOLDER}: write {FILE_PLACEHOLDER} where the file to sign goes"
        ));
    }

    Ok(())
}

/// A word with `{file}` and `{env:NAME}` filled in.
fn expand(word: &str, file: &Path) -> Result<String> {
    let word = util::expand_env_placeholders(word)?;
    Ok(word.replace(FILE_PLACEHOLDER, &file.to_string_lossy()))
}

/// The program: as written when it is a path or on PATH, else signtool from the newest Windows SDK.
fn resolve(program: &str) -> Result<PathBuf> {
    if let Some(found) = util::which(program) {
        return Ok(found);
    }

    let is_signtool = program.eq_ignore_ascii_case("signtool") || program.eq_ignore_ascii_case("signtool.exe");
    if !is_signtool {
        bail!("[package.sign] windows: `{program}` is not on PATH; give its path, or put it on PATH");
    }
    let folder = sdk_bin_folder();
    match folder.as_ref().map(|folder| folder.join("signtool.exe")).filter(|signtool| signtool.is_file()) {
        Some(signtool) => Ok(signtool),
        None => bail!(
            "[package.sign] windows: signtool is not on PATH, nor in the Windows SDK ({}); install the Windows SDK's signing tools, or give signtool's path",
            folder
                .as_deref()
                .map(slash)
                .unwrap_or_else(|| "C:/Program Files (x86)/Windows Kits/10/bin, which does not exist".to_string())
        ),
    }
}

/// The newest Windows SDK's tools for this machine: `.../Windows Kits/10/bin/10.0.26100.0/x64`.
fn sdk_bin_folder() -> Option<PathBuf> {
    let program_files = std::env::var_os("ProgramFiles(x86)")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Program Files (x86)"));
    let bin = program_files.join(r"Windows Kits\10\bin");
    let host = match Platform::host().cpu {
        Cpu::Arm64 => "arm64",
        Cpu::X86 => "x86",
        _ => "x64",
    };

    let mut versions: Vec<(Vec<u32>, PathBuf)> = std::fs::read_dir(&bin)
        .ok()?
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            let numbers: Option<Vec<u32>> = name.split('.').map(|part| part.parse().ok()).collect();
            Some((numbers.filter(|numbers| numbers.len() == 4)?, entry.path().join(host)))
        })
        .filter(|(_, folder)| folder.join("signtool.exe").is_file())
        .collect();
    versions.sort();

    versions.pop().map(|(_, folder)| folder).or(Some(bin))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_command_must_name_the_file() {
        assert!(check(&["signtool".into(), "sign".into(), "{file}".into()]).is_ok());
        assert!(check(&["signtool".into(), "sign".into()]).unwrap_err().contains("names no {file}"));
        assert!(check(&[]).is_err());
        assert_eq!(expand("/f:{file}", Path::new("a b.exe")).unwrap(), "/f:a b.exe");
    }
}
