// SPDX-License-Identifier: BSD-3-Clause
//! `cargo xtask fuzz`: the libFuzzer targets of `crates/jos-hv/fuzz`,
//! which feed the hypervisor's parsers of guest- and firmware-controlled
//! data (instruction bytes, page tables, ACPI tables, bzImages, device
//! ports) with arbitrary input.
//!
//! cargo-fuzz instruments the build with flags only nightly rustc takes,
//! so it runs on a pinned nightly ([`TOOLCHAIN`]); everything else about
//! the fuzz crate (fmt, clippy, audit) uses the repository's toolchain.
//! Builds use AddressSanitizer (`-s address`): it supplies the sanitizer
//! runtime libFuzzer expects and also checks the dependencies, while the
//! release profile of the fuzz crate keeps overflow checks and debug
//! assertions on. Leak checking is off because it needs ptrace, which
//! seccomp often blocks; these short-lived targets are not leak tests.

use std::path::Path;
use std::process::Command;

use anyhow::{bail, Context};

/// The fuzz crate, relative to the repository root.
pub const DIR: &str = "crates/jos-hv/fuzz";
/// The nightly cargo-fuzz builds with (pinned so runs are reproducible).
pub const TOOLCHAIN: &str = "nightly-2026-11-30";
/// Use the dynamically linked CI host target; ASan is incompatible with musl's
/// statically linked libc, and cargo-fuzz must not select musl implicitly.
const FUZZ_TARGET: &str = "x86_64-unknown-linux-gnu";
/// Seconds per target of `cargo xtask fuzz` without `--time`.
const DEFAULT_SECS: u64 = 60;
/// `cargo xtask ci`'s smoke run: this many inputs per target from a fixed
/// seed. Deterministic, so it cannot fail at random; a few seconds each.
const SMOKE_RUNS: u64 = 20_000;

/// How long each target runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Budget {
    Seconds(u64),
    /// A fixed number of inputs from a fixed seed.
    Smoke,
}

/// `cargo xtask fuzz [target] [--time SECS]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Options {
    pub target: Option<String>,
    pub budget: Budget,
}

/// Parse the arguments after `fuzz`.
pub fn parse_args(args: &[String]) -> anyhow::Result<Options> {
    let mut target = None;
    let mut budget = Budget::Seconds(DEFAULT_SECS);
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--time" => {
                let secs = it
                    .next()
                    .and_then(|s| s.parse().ok())
                    .filter(|&s: &u64| s > 0)
                    .context("--time takes a number of seconds")?;
                budget = Budget::Seconds(secs);
            }
            "--smoke" => budget = Budget::Smoke,
            flag if flag.starts_with('-') => bail!("unknown fuzz option {flag:?}"),
            name if target.is_none() => target = Some(name.to_string()),
            extra => bail!("one target at most (got {extra:?} too)"),
        }
    }
    Ok(Options { target, budget })
}

/// The targets, from the `[[bin]]` entries of the fuzz crate's manifest.
pub fn targets(manifest: &str) -> anyhow::Result<Vec<String>> {
    let table: toml::Table = manifest.parse()?;
    let bins = table
        .get("bin")
        .and_then(|b| b.as_array())
        .context("the fuzz crate lists no [[bin]] targets")?;
    bins.iter()
        .map(|b| {
            b.get("name")
                .and_then(|n| n.as_str())
                .map(String::from)
                .context("a [[bin]] without a name")
        })
        .collect()
}

/// libFuzzer's options for a budget.
pub fn libfuzzer_args(budget: Budget) -> Vec<String> {
    let mut args = match budget {
        Budget::Seconds(secs) => vec![format!("-max_total_time={secs}")],
        Budget::Smoke => vec![format!("-runs={SMOKE_RUNS}"), "-seed=1".into()],
    };
    // An input that takes this long is a hang worth reporting.
    args.push("-timeout=10".into());
    args
}

fn fuzz_command_args(target: &str, budget: Budget) -> Vec<String> {
    let mut args = vec![
        format!("+{TOOLCHAIN}"),
        "fuzz".into(),
        "run".into(),
        "--target".into(),
        FUZZ_TARGET.into(),
        "-s".into(),
        "address".into(),
        target.into(),
        "--".into(),
    ];
    args.extend(libfuzzer_args(budget));
    args
}

/// Is the pinned nightly installed? Install it (minimal profile) if not.
fn ensure_toolchain() -> anyhow::Result<()> {
    let installed = Command::new("rustup")
        .args(["run", TOOLCHAIN, "rustc", "--version"])
        .output()
        .is_ok_and(|o| o.status.success());
    if installed {
        return Ok(());
    }
    println!("$ rustup toolchain install {TOOLCHAIN} --profile minimal");
    let st = Command::new("rustup")
        .args(["toolchain", "install", TOOLCHAIN, "--profile", "minimal"])
        .status()
        .context("running rustup")?;
    if !st.success() {
        bail!("installing {TOOLCHAIN} failed ({st})");
    }
    Ok(())
}

/// Run `options.target`, or every target in turn.
pub fn run(root: &Path, options: &Options) -> anyhow::Result<()> {
    super::require("fuzz", "cargo install --locked cargo-fuzz")?;
    ensure_toolchain()?;
    let dir = root.join(DIR);
    let manifest = std::fs::read_to_string(dir.join("Cargo.toml"))
        .with_context(|| format!("reading {DIR}/Cargo.toml"))?;
    let all = targets(&manifest)?;
    let chosen = match &options.target {
        Some(t) if all.contains(t) => vec![t.clone()],
        Some(t) => bail!("no fuzz target {t:?}; there are: {}", all.join(", ")),
        None => all,
    };
    for target in &chosen {
        let args = fuzz_command_args(target, options.budget);
        println!("\n$ (cd {DIR}) cargo {}", args.join(" "));
        // The rustup proxy, not $CARGO: only the proxy reads `+toolchain`.
        let st = Command::new("cargo")
            .current_dir(&dir)
            .args(&args)
            // LeakSanitizer needs ptrace, unavailable under some seccomp
            // policies. AddressSanitizer's memory checks stay enabled.
            .env("ASAN_OPTIONS", "detect_leaks=0")
            .status()
            .context("running cargo fuzz")?;
        if !st.success() {
            bail!(
                "fuzz target {target} failed ({st}); the input is in {DIR}/artifacts/{target}/ \
                 (replay it with `cargo +{TOOLCHAIN} fuzz run --target {FUZZ_TARGET} \
                 -s address {target} <file>`)"
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn options() {
        assert_eq!(
            parse_args(&[]).unwrap(),
            Options {
                target: None,
                budget: Budget::Seconds(DEFAULT_SECS)
            }
        );
        assert_eq!(
            parse_args(&args(&["decode", "--time", "300"])).unwrap(),
            Options {
                target: Some("decode".into()),
                budget: Budget::Seconds(300)
            }
        );
        assert_eq!(
            parse_args(&args(&["--smoke"])).unwrap().budget,
            Budget::Smoke
        );
        for bad in [
            &["--time"][..],
            &["--time", "0"],
            &["--time", "soon"],
            &["--fast"],
            &["decode", "walk"],
        ] {
            assert!(parse_args(&args(bad)).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn budgets() {
        assert_eq!(
            libfuzzer_args(Budget::Seconds(5)),
            ["-max_total_time=5", "-timeout=10"]
        );
        assert_eq!(
            libfuzzer_args(Budget::Smoke),
            ["-runs=20000", "-seed=1", "-timeout=10"]
        );
    }

    #[test]
    fn fuzz_build_uses_the_dynamic_ci_host_target() {
        assert_eq!(
            fuzz_command_args("decode", Budget::Smoke),
            [
                "+nightly-2026-11-30",
                "fuzz",
                "run",
                "--target",
                "x86_64-unknown-linux-gnu",
                "-s",
                "address",
                "decode",
                "--",
                "-runs=20000",
                "-seed=1",
                "-timeout=10",
            ]
        );
    }

    #[test]
    fn the_fuzz_crate_targets() {
        let dir = super::super::root().unwrap().join(DIR);
        let manifest = std::fs::read_to_string(dir.join("Cargo.toml")).unwrap();
        let all = targets(&manifest).unwrap();
        for t in ["decode", "walk", "acpi", "linux", "devices"] {
            assert!(all.iter().any(|a| a == t), "{t}");
        }
        for t in &all {
            assert!(dir.join(format!("fuzz_targets/{t}.rs")).is_file(), "{t}");
            let seed = dir.join(format!("corpus/{t}/seed"));
            assert!(
                seed.metadata().is_ok_and(|m| m.len() > 0),
                "{t} needs a non-empty seed corpus"
            );
        }
        assert!(targets("").is_err());
        assert!(targets("[[bin]]\npath = \"x.rs\"\n").is_err());
        assert!(targets("not toml").is_err());
    }
}
