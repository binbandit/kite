//! Build planned commits, accepting hook edits only to each commit's files.

use std::collections::{HashMap, HashSet};

use anyhow::{Context, Result};

use crate::git::{Hooks, changed_paths, check_ref, commit_git, execute_git, execute_git_with};
use crate::synth::CommitGroup;

/// Each path that changed between saves `from` and `to`, with the
/// `update-index --index-info` record that sets it to its entry in `to`.
///
/// Commits are staged from these records, never from the files on disk. The
/// files cannot always reproduce a save: one that stops tracking a file the
/// user keeps, a case-only rename on a case-insensitive filesystem, a mode
/// the filesystem does not hold, or a submodule that is not checked out. No
/// file passes through a clean filter again either.
pub(super) fn saved_entries(from: &str, to: &str) -> Result<HashMap<String, String>> {
    let changes = execute_git(&[
        "diff-tree",
        "-r",
        "-z",
        "--no-renames",
        "--ignore-submodules=none",
        from,
        to,
    ])?;
    index_records(&changes)
}

/// Turns `diff-tree -z` records (`:old new old-oid new-oid status`, then the
/// path) into `--index-info` records that set each path to its new entry. A
/// deleted path has mode 0, which removes it; a submodule keeps mode 160000
/// and its commit.
fn index_records(raw: &str) -> Result<HashMap<String, String>> {
    let mut fields = raw.split('\0');
    let mut records = HashMap::new();
    while let Some(header) = fields.next().filter(|header| !header.is_empty()) {
        let path = fields
            .next()
            .with_context(|| format!("diff-tree record {header:?} has no path"))?;
        let parts: Vec<&str> = header.trim_start_matches(':').split(' ').collect();
        let [_, mode, _, oid, _] = parts.as_slice() else {
            anyhow::bail!("Unexpected diff-tree record {header:?}");
        };
        records.insert(path.to_string(), format!("{mode} {oid}\t{path}\0"));
    }
    Ok(records)
}

fn stage_saved(entries: &HashMap<String, String>, files: &[String]) -> Result<()> {
    let mut records = String::new();
    for path in files {
        let record = entries
            .get(path)
            .with_context(|| format!("{path:?} has no saved entry to stage"))?;
        records.push_str(record);
    }
    execute_git_with(
        &["update-index", "-z", "--index-info"],
        &[],
        Some(records.as_bytes()),
    )?;
    // Entries written this way carry no file timestamps. Refresh them so
    // hooks comparing the index with the files see no phantom edits.
    let _ = execute_git(&["update-index", "-q", "--refresh"]);
    Ok(())
}

/// The commit history is being built on, if any yet, and its tree. The index
/// holds that tree before every commit: the caller starts it that way, and
/// each commit proves it still does, so a tip is never asked for twice.
#[derive(Clone, Debug)]
pub(super) struct Tip {
    pub(super) commit: Option<String>,
    pub(super) tree: String,
}

impl Tip {
    /// `HEAD` and the tree in the index, which match before commits are built.
    pub(super) fn current() -> Result<Self> {
        Ok(Self {
            commit: check_ref("HEAD"),
            tree: execute_git(&["write-tree"])?.trim().to_string(),
        })
    }
}

/// Builds `commits` on `tip`, each staged from `entries` (see
/// `saved_entries`), returning where history then ends and the files commit
/// hooks changed.
pub(super) fn create_commits(
    commits: &[CommitGroup],
    hooks: Hooks,
    entries: &HashMap<String, String>,
    mut tip: Tip,
) -> Result<(Tip, HashSet<String>)> {
    let mut hook_changes = HashSet::new();
    for commit in commits {
        // Large lands check thousands of paths against thousands of files.
        let planned: HashSet<&str> = commit.files.iter().map(String::as_str).collect();
        if !commit.files.is_empty() {
            stage_saved(entries, &commit.files)?;
        }
        let staged_tree = execute_git(&["write-tree"])?.trim().to_string();
        // Staging a file under a path that is still a file, or a file over a
        // directory, drops the entries in its way. Do not silently absorb a
        // later group's deletion.
        for path in changed_paths(&tip.tree, &staged_tree)? {
            if !planned.contains(path.as_str()) {
                anyhow::bail!(
                    "Staging included {path:?} outside this commit's planned files. Keep a file-to-directory replacement in one commit."
                );
            }
        }
        // Formatting can cancel every change in this group. Let hooks finish,
        // then remove an empty result instead of asking for another save.
        commit_git(&commit.message, hooks)?;
        let committed = execute_git(&["rev-parse", "HEAD", "HEAD^{tree}"])?;
        let Some((head, committed_tree)) = committed.trim().split_once('\n') else {
            anyhow::bail!("Could not resolve the commit just created");
        };

        // A successful formatter may replace staged contents. It must not
        // pull other groups or unrelated files into this commit.
        if committed_tree != staged_tree {
            for path in changed_paths(&staged_tree, committed_tree)? {
                if !planned.contains(path.as_str()) {
                    anyhow::bail!(
                        "A commit hook changed {path:?}, which is outside this commit's planned files. Keep hook staging limited to the current commit's files."
                    );
                }
                hook_changes.insert(path);
            }
        }
        // Post-commit hooks run after Git writes the commit. Do not let their
        // staged leftovers slip into the next group as if Kite staged them.
        if hooks == Hooks::Run && execute_git(&["write-tree"])?.trim() != committed_tree {
            anyhow::bail!(
                "A commit hook left staged changes after committing. Those changes were not included; adjust the hook to stage them before the commit is written."
            );
        }
        match &tip.commit {
            Some(parent) if committed_tree == tip.tree => {
                execute_git(&["reset", "--soft", parent])?;
            }
            _ => {
                tip = Tip {
                    commit: Some(head.to_string()),
                    tree: committed_tree.to_string(),
                };
            }
        }
    }
    Ok((tip, hook_changes))
}

pub(super) fn verify_saved_tree(saved: &str, hook_changes: &HashSet<String>) -> Result<()> {
    for path in changed_paths(saved, "HEAD")? {
        if !hook_changes.contains(&path) {
            anyhow::bail!(
                "The landed contents of {path:?} differ from the saves without a committed hook change."
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diff_tree_records_become_index_records() {
        let zero = "0".repeat(40);
        let old = "1".repeat(40);
        let new = "2".repeat(40);
        let raw = format!(
            ":100644 100644 {old} {new} M\0src/a.rs\0:100644 000000 {old} {zero} D\0gone\nline.txt\0:000000 120000 {zero} {new} A\0link\0:160000 160000 {old} {new} M\0module\0"
        );

        let records = index_records(&raw).unwrap();
        assert_eq!(records.len(), 4);
        assert_eq!(records["src/a.rs"], format!("100644 {new}\tsrc/a.rs\0"));
        assert_eq!(
            records["gone\nline.txt"],
            format!("000000 {zero}\tgone\nline.txt\0")
        );
        assert_eq!(records["link"], format!("120000 {new}\tlink\0"));
        // A submodule pointer is staged as the commit it was saved at.
        assert_eq!(records["module"], format!("160000 {new}\tmodule\0"));
        assert!(index_records("").unwrap().is_empty());
        index_records(":100644 100644 x\0").expect_err("a malformed record must not be guessed at");
    }
}
