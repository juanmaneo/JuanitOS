// SPDX-License-Identifier: BSD-3-Clause
//! Dead code is deleted, not silenced: no Rust file may carry
//! `allow(dead_code)` or any of the `unused*` lints under `allow` or
//! `expect`. The one exception is an attribute conditioned on *not*
//! being on the target the code runs on (`cfg_attr(not(target_os =
//! "freebsd"), allow(dead_code))`): that code is live on its target and
//! merely cross-compiled and tested on the development host.
//!
//! Like the SPDX check, this looks at the files git knows about,
//! untracked ones included.

use std::path::Path;

use anyhow::{bail, Context};

/// Lints whose silencing hides code that should be deleted.
const FORBIDDEN: &[&str] = &["dead_code", "unused"];

/// Check every `.rs` file of the repository.
pub fn check(root: &Path) -> anyhow::Result<()> {
    let Some(files) = super::spdx::repository_files(root) else {
        println!("note: not a git checkout, allow(dead_code) not checked");
        return Ok(());
    };
    let mut found = Vec::new();
    for file in files.iter().filter(|f| f.ends_with(".rs")) {
        let text = match std::fs::read_to_string(root.join(file)) {
            Ok(text) => text,
            // Deleted in the working tree, not yet staged.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e).context(format!("reading {file}")),
        };
        found.extend(problems(&text).map(|(line, lint)| format!("{file}:{line}: {lint}")));
    }
    if found.is_empty() {
        return Ok(());
    }
    for p in &found {
        eprintln!("  {p}");
    }
    bail!(
        "{} silenced dead-code lint(s): delete the dead code instead of allowing it",
        found.len()
    )
}

/// Every forbidden `allow(...)`/`expect(...)` in `text`: (line number,
/// what was found).
fn problems(text: &str) -> impl Iterator<Item = (usize, String)> + '_ {
    attributes(text)
        .into_iter()
        .filter(|a| !a.target_conditional)
        .flat_map(|a| {
            a.lints
                .into_iter()
                .filter(|lint| is_forbidden(lint))
                .map(move |lint| (a.line, format!("{}({lint})", a.kind)))
        })
}

/// `dead_code`, `unused`, `unused_imports`, ... but not `unused_unit`
/// (a clippy style lint), so only the rustc `unused` group counts.
fn is_forbidden(lint: &str) -> bool {
    let lint = lint.trim_start_matches("rustc::");
    FORBIDDEN.contains(&lint)
        || matches!(
            lint,
            "unused_imports"
                | "unused_variables"
                | "unused_mut"
                | "unused_assignments"
                | "unused_must_use"
                | "unused_macros"
                | "unused_results"
                | "unused_attributes"
                | "unreachable_code"
                | "unreachable_pub"
        )
}

/// One `allow(...)` or `expect(...)`, wherever it is in the file.
struct Attribute {
    line: usize,
    kind: &'static str,
    /// The lint names between the parentheses.
    lints: Vec<String>,
    /// Inside a `cfg_attr(not(...), ...)`: only on a host that is not
    /// the target, which is not dead code.
    target_conditional: bool,
}

fn attributes(text: &str) -> Vec<Attribute> {
    let mut out = Vec::new();
    for kind in ["allow", "expect"] {
        let needle = format!("{kind}(");
        let mut from = 0;
        while let Some(at) = text[from..].find(&needle) {
            let start = from + at;
            from = start + needle.len();
            // Part of a longer identifier (`disallow(`)?
            if text[..start]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_alphanumeric() || c == '_')
            {
                continue;
            }
            // In a comment or a string literal (this file's own tests).
            let line_start = text[..start].rfind('\n').map_or(0, |i| i + 1);
            let before = &text[line_start..start];
            if before.contains("//") || unescaped_quotes(before) % 2 == 1 {
                continue;
            }
            let Some(inner) = balanced(&text[from..]) else {
                continue;
            };
            let line = text[..start].matches('\n').count() + 1;
            let attribute_start = text[..start]
                .rfind("#[")
                .or_else(|| text[..start].rfind("#!["));
            let target_conditional =
                attribute_start.is_some_and(|a| text[a..start].contains("cfg_attr(not("));
            out.push(Attribute {
                line,
                kind,
                lints: inner
                    .split(',')
                    .map(|l| l.trim().to_string())
                    .filter(|l| !l.is_empty() && !l.starts_with("reason"))
                    .collect(),
                target_conditional,
            });
        }
    }
    out.sort_by_key(|a| a.line);
    out
}

/// `"` characters not preceded by a backslash.
fn unescaped_quotes(text: &str) -> usize {
    let mut n = 0;
    let mut escaped = false;
    for c in text.chars() {
        match c {
            '\\' => escaped = !escaped,
            '"' if !escaped => n += 1,
            _ => escaped = false,
        }
    }
    n
}

/// The text up to the parenthesis closing the one just opened.
fn balanced(text: &str) -> Option<&str> {
    let mut depth = 1;
    for (i, c) in text.char_indices() {
        match c {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(&text[..i]);
                }
            }
            _ => {}
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(text: &str) -> Vec<(usize, String)> {
        problems(text).collect()
    }

    #[test]
    fn plain_allows_are_found() {
        assert_eq!(
            found("#![allow(dead_code)]\n"),
            [(1, "allow(dead_code)".to_string())]
        );
        assert_eq!(
            found("fn a() {}\n\n#[allow(unused_imports, clippy::unwrap_used)]\nuse x;\n"),
            [(3, "allow(unused_imports)".to_string())]
        );
        assert_eq!(
            found("#[expect(dead_code, reason = \"later\")]\nfn f() {}\n"),
            [(1, "expect(dead_code)".to_string())]
        );
        assert_eq!(
            found("#![allow(\n    unused,\n    clippy::panic\n)]\n"),
            [(1, "allow(unused)".to_string())]
        );
        assert_eq!(
            found("#[allow(rustc::unused_variables)]"),
            [(1, "allow(rustc::unused_variables)".to_string())]
        );
    }

    #[test]
    fn clippy_and_other_lints_pass() {
        assert!(found("#![allow(clippy::unwrap_used, clippy::expect_used)]\n").is_empty());
        assert!(found("#![allow(unsafe_code)]\n").is_empty());
        assert!(found("#[allow(clippy::unused_unit)]\n").is_empty());
        assert!(found("fn disallow(x: u8) {}\n").is_empty());
        assert!(found("#[allow(dead_code is never closed\n").is_empty());
        assert!(found("// #[allow(dead_code)] in a comment\n").is_empty());
        assert!(found("let s = \"#[allow(dead_code)]\";\n").is_empty());
        assert!(found("").is_empty());
    }

    #[test]
    fn target_conditional_allows_pass() {
        let text = "#[cfg_attr(not(target_os = \"freebsd\"), allow(dead_code))]\nmod gui;\n";
        assert!(found(text).is_empty());
        let text = "#![cfg_attr(not(unix), allow(dead_code))]\n";
        assert!(found(text).is_empty());
        // The attribute must be the one holding the cfg_attr.
        let text =
            "#[cfg_attr(not(unix), derive(Debug))]\nstruct A;\n#[allow(dead_code)]\nfn f() {}\n";
        assert_eq!(found(text), [(3, "allow(dead_code)".to_string())]);
        // A positive cfg_attr still hides dead code.
        let text = "#[cfg_attr(test, allow(dead_code))]\nfn f() {}\n";
        assert_eq!(found(text), [(1, "allow(dead_code)".to_string())]);
    }

    #[test]
    fn the_repository_is_clean() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
        check(root).unwrap();
    }

    #[test]
    fn quotes() {
        assert_eq!(unescaped_quotes("a \"b\" c"), 2);
        assert_eq!(unescaped_quotes("\"\\\""), 1);
        assert_eq!(unescaped_quotes("\"\\\\\""), 2);
    }

    #[test]
    fn balanced_parentheses() {
        assert_eq!(balanced("a, b(c)) d"), Some("a, b(c)"));
        assert_eq!(balanced("a, b(c"), None);
    }
}
