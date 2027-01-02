//! The `AGENTS.md` files have to stay small enough to be read.
//!
//! Claude Code loads the root file into every session in full, so its
//! size is paid on every task. A nested file loads when an agent reads or
//! edits a file under its folder, and a session with a 200K context window
//! gets only its first 40,000 characters. So:
//!
//! - every nested `AGENTS.md` stays under 40,000 characters,
//! - the root one stays under its budget,
//! - no `CLAUDE.md` is in the tree: Claude Code reads `AGENTS.md` itself,
//!   and under its default `instructionFiles` (`claude-md-or-agents-md`) a
//!   `CLAUDE.md` in a folder or above it turns every `AGENTS.md` off,
//! - and a path one of these files points at exists.
//!
//! When the first two fail, the fix is to move detail down a level: a
//! subsystem's notes belong in the nested file beside its code, with a
//! line and a pointer left where they were.

use std::path::{Path, PathBuf};

/// Claude Code's per-file limit for an instruction file that loads on
/// demand, in a session with a 200K context window.
const NESTED_LIMIT: usize = 40_000;

/// The root file is loaded whole whatever its size, so this is a budget,
/// not a hard limit.
const ROOT_BUDGET: usize = 80_000;

/// Folders that hold no project notes: build output, dependencies,
/// local state, and agent worktrees (whole checkouts of this repo).
const SKIP: &[&str] = &[
    "target",
    "node_modules",
    "data",
    "site",
    ".git",
    ".claude",
    ".agents",
];

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// Every file named `file` under `dir`, outside the `SKIP` folders.
fn collect(dir: &Path, file: &str, found: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_dir() {
            if !SKIP.contains(&name.as_ref()) && !name.starts_with(".venv") {
                collect(&path, file, found);
            }
        } else if name == file {
            found.push(path);
        }
    }
}

/// Every `AGENTS.md` in the repository, the root one first.
fn agents_files() -> Vec<PathBuf> {
    let mut found = Vec::new();
    collect(&repo_root(), "AGENTS.md", &mut found);
    found.sort();
    assert!(
        found.contains(&repo_root().join("AGENTS.md")),
        "the root AGENTS.md was not found; is the walk skipping too much?"
    );
    found
}

fn relative(path: &Path) -> String {
    path.strip_prefix(repo_root())
        .unwrap_or(path)
        .display()
        .to_string()
}

fn chars(path: &Path) -> usize {
    std::fs::read_to_string(path)
        .unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
        .chars()
        .count()
}

#[test]
fn nested_agents_files_fit_the_on_demand_limit() {
    let root = repo_root().join("AGENTS.md");
    let over: Vec<String> = agents_files()
        .iter()
        .filter(|p| **p != root)
        .map(|p| (relative(p), chars(p)))
        .filter(|(_, n)| *n >= NESTED_LIMIT)
        .map(|(p, n)| format!("{p}: {n} characters"))
        .collect();
    assert!(
        over.is_empty(),
        "a nested AGENTS.md has to stay under {NESTED_LIMIT} characters: a Claude Code session with a \
         200K context window is given only the start of a longer one. Split these by subfolder, \
         or cut what the code already says:\n  {}",
        over.join("\n  ")
    );
}

#[test]
fn root_agents_file_stays_within_its_budget() {
    let n = chars(&repo_root().join("AGENTS.md"));
    assert!(
        n <= ROOT_BUDGET,
        "the root AGENTS.md is {n} characters, over its budget of {ROOT_BUDGET}. It is loaded \
         into every session in full. Move the subsystem detail into the nested AGENTS.md beside \
         that code and leave a line with a pointer."
    );
}

#[test]
fn no_claude_md_shadows_the_agents_files() {
    let mut found = Vec::new();
    collect(&repo_root(), "CLAUDE.md", &mut found);
    let dot_claude = repo_root().join(".claude").join("CLAUDE.md");
    if dot_claude.symlink_metadata().is_ok() {
        found.push(dot_claude);
    }
    found.sort();
    let found: Vec<String> = found.iter().map(|p| relative(p)).collect();
    assert!(
        found.is_empty(),
        "Claude Code reads AGENTS.md itself; a CLAUDE.md makes it skip every AGENTS.md under \
         its default setting, or read both under the other. Remove:\n  {}",
        found.join("\n  ")
    );
}

/// A `path/to/AGENTS.md` in backticks is a pointer a reader follows; a
/// moved or renamed file must not leave one dangling.
#[test]
fn pointers_between_agents_files_resolve() {
    let mut dangling = Vec::new();
    for agents in agents_files() {
        let text = std::fs::read_to_string(&agents).unwrap();
        for piece in text.split('`').skip(1).step_by(2) {
            if !piece.ends_with("/AGENTS.md") || piece.contains(' ') || piece.contains('*') {
                continue;
            }
            // Written from the repository root, or, in a nested file's
            // own title, from `src/`.
            let found = [repo_root().join(piece), repo_root().join("src").join(piece)]
                .iter()
                .any(|p| p.is_file());
            if !found {
                dangling.push(format!("{} names `{piece}`", relative(&agents)));
            }
        }
    }
    assert!(
        dangling.is_empty(),
        "an AGENTS.md points at a file that does not exist:\n  {}",
        dangling.join("\n  ")
    );
}
