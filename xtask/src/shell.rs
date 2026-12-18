// SPDX-License-Identifier: BSD-3-Clause
//! shellcheck on every shell script in the repository: the `.sh` files
//! and the extension-less ones that start with a `#!` line naming `sh`
//! (rc.d scripts, the session and agent scripts). Every finding fails,
//! notes and style hints included.
//!
//! `.shellcheckrc` at the root sets the dialect (FreeBSD's sh is an ash,
//! like dash) and sends `. /etc/rc.subr` to `tools/shellcheck/etc/rc.subr`,
//! a stub of the rc.subr(8) interface, so the variables rc.d scripts set
//! for `run_rc_command` count as read.
//!
//! shellcheck has to be the version in `.shellcheck-version`: each release
//! adds checks, and `cargo xtask ci` must pass or fail the same on every
//! machine.

use std::path::Path;
use std::process::Command;

use anyhow::{bail, Context};

/// Holds the shellcheck version the scripts are checked with.
const VERSION_FILE: &str = ".shellcheck-version";

/// Run shellcheck over the repository's shell scripts.
pub fn check(root: &Path) -> anyhow::Result<()> {
    let Some(files) = super::spdx::repository_files(root) else {
        println!("note: not a git checkout, shell scripts not checked");
        return Ok(());
    };
    let mut scripts = Vec::new();
    for file in files {
        let head = match super::spdx::head(&root.join(&file)) {
            Ok(head) => head,
            // Deleted in the working tree, not yet staged.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e).context(format!("reading {file}")),
        };
        if is_shell_script(&file, &head) {
            scripts.push(file);
        }
    }
    check_version(root, "shellcheck")?;
    // `-x` follows sourced files, through .shellcheckrc's source-path,
    // which is relative to the working directory.
    let st = Command::new("shellcheck")
        .current_dir(root)
        .args(["-x", "--severity=style"])
        .args(&scripts)
        .status()
        .context("running shellcheck")?;
    if !st.success() {
        bail!("shellcheck found problems in the shell scripts ({st})");
    }
    Ok(())
}

/// A `.sh` file, or one whose `#!` line runs a Bourne shell.
fn is_shell_script(path: &str, head: &str) -> bool {
    if path.ends_with(".sh") {
        return true;
    }
    let Some(shebang) = head.lines().next().and_then(|l| l.strip_prefix("#!")) else {
        return false;
    };
    let mut words = shebang.split_whitespace();
    let program = match words.next() {
        Some(p) if p.ends_with("/env") => words.next(),
        p => p,
    };
    program
        .map(|p| p.rsplit('/').next().unwrap_or(p))
        .is_some_and(|name| matches!(name, "sh" | "dash" | "ash" | "bash" | "ksh"))
}

/// Fail unless `tool --version` reports the version in
/// `.shellcheck-version`.
fn check_version(root: &Path, tool: &str) -> anyhow::Result<()> {
    let want = std::fs::read_to_string(root.join(VERSION_FILE))
        .with_context(|| format!("reading {VERSION_FILE}"))?;
    let want = want.trim();
    let reported = match Command::new(tool).arg("--version").output() {
        Ok(out) if out.status.success() => String::from_utf8_lossy(&out.stdout).into_owned(),
        _ => bail!(
            "{tool} is missing: install shellcheck {want} \
             (what CI uses, see .github/workflows/ci.yml)"
        ),
    };
    if !version_matches(&reported, want) {
        bail!(
            "{tool} must be version {want} ({VERSION_FILE}); found:\n  {}",
            reported.trim()
        );
    }
    Ok(())
}

/// Does shellcheck's `--version` output name exactly this version?
fn version_matches(reported: &str, want: &str) -> bool {
    reported
        .lines()
        .any(|l| l.trim() == format!("version: {want}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repo() -> std::path::PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("..")
    }

    #[test]
    fn scripts_are_found_by_extension_or_shebang() {
        assert!(is_shell_script("tools/uefi-test.sh", ""));
        assert!(is_shell_script(
            "freebsd/rc.d/jos",
            "#!/bin/sh\n# PROVIDE: jos\n"
        ));
        assert!(is_shell_script("x", "#!/usr/bin/env bash\n"));
        assert!(is_shell_script("x", "#! /bin/dash -e\n"));
        assert!(!is_shell_script("x.py", "#!/usr/bin/env python3\n"));
        assert!(!is_shell_script("x", "#!/usr/bin/env\n"));
        assert!(!is_shell_script("x", "#!/bin/shx\n"));
        assert!(!is_shell_script("README.md", "# JuanitOS\n"));
        assert!(!is_shell_script("tools/shellcheck/etc/rc.subr", "# SPDX\n"));
    }

    #[test]
    fn version_is_matched_exactly() {
        let banner = "ShellCheck - shell script analysis tool\nversion: 0.11.0\nlicense: GPL\n";
        assert!(version_matches(banner, "0.11.0"));
        assert!(!version_matches(banner, "0.11"));
        assert!(!version_matches(banner, "0.10.0"));
    }

    #[test]
    fn version_file_names_a_release() {
        let want = std::fs::read_to_string(repo().join(VERSION_FILE)).unwrap();
        let parts: Vec<_> = want.trim().split('.').collect();
        assert_eq!(parts.len(), 3);
        assert!(parts.iter().all(|p| p.parse::<u32>().is_ok()));
    }

    #[test]
    fn a_missing_tool_is_reported() {
        let err = check_version(&repo(), "shellcheck-no-such-tool")
            .unwrap_err()
            .to_string();
        assert!(err.contains("is missing"), "{err}");
    }
}
