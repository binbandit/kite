//! Bounded discovery of repository PR templates and dedicated writing skills.

use std::collections::HashSet;
use std::io::Read;
use std::path::{Path, PathBuf};

use crate::git::{execute_git, execute_git_bytes};

const MAX_SKILLS: usize = 3;
const MAX_SKILL_BYTES: usize = 4_000;
const MAX_TEMPLATE_BYTES: usize = 6_000;

/// A named piece of guidance (a PR template or an agent skill) fed to the AI.
pub(super) struct Guidance {
    pub(super) label: String,
    pub(super) content: String,
}

/// Finds the repository's pull request template in the places GitHub looks:
/// the root, `.github/`, and `docs/`, plus the `.github/PULL_REQUEST_TEMPLATE/`
/// multi-template directory. Matching is case-insensitive, and the first
/// candidate that can be read wins.
pub(super) fn find_pr_template(root: &Path) -> Option<Guidance> {
    for dir in [root.to_path_buf(), root.join(".github"), root.join("docs")] {
        if let Some(path) = find_entry_case_insensitive(&dir, "pull_request_template.md")
            && let Some(template) = read_guidance(root, &path, MAX_TEMPLATE_BYTES)
        {
            return Some(template);
        }
    }

    let template_dir = find_entry_case_insensitive(&root.join(".github"), "PULL_REQUEST_TEMPLATE")
        .filter(|path| path.is_dir())?;
    let mut templates: Vec<PathBuf> = std::fs::read_dir(template_dir)
        .ok()?
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("md"))
        })
        .collect();
    templates.sort();
    templates
        .iter()
        .find_map(|path| read_guidance(root, path, MAX_TEMPLATE_BYTES))
}

/// Project guidance precedes user guidance; the first skill of each name wins.
/// Only immediate SKILL.md files are read; referenced documents and nested
/// skill directories are not followed.
pub(super) fn find_pr_skills(root: &Path) -> Vec<Guidance> {
    let project_dirs: Vec<PathBuf> = [
        ".claude/skills",
        ".codex/skills",
        ".agents/skills",
        "skills",
    ]
    .iter()
    .map(|directory| root.join(directory))
    .collect();
    let user_dirs: Vec<PathBuf> = std::env::home_dir()
        .map(|home| {
            [".claude/skills", ".codex/skills", ".agents/skills"]
                .iter()
                .map(|directory| home.join(directory))
                .collect()
        })
        .unwrap_or_default();
    find_pr_skills_in(root, &project_dirs, &user_dirs)
}

fn find_pr_skills_in(
    root: &Path,
    project_dirs: &[PathBuf],
    user_dirs: &[PathBuf],
) -> Vec<Guidance> {
    let mut seen = HashSet::new();
    let mut skills = Vec::new();

    // The user's own skill directories are theirs to link wherever they like.
    for (scope, directories, repository) in [
        ("project", project_dirs, Some(root)),
        ("user", user_dirs, None),
    ] {
        let mut found = Vec::new();
        for dir in directories {
            let Ok(entries) = std::fs::read_dir(dir) else {
                continue;
            };
            let mut skill_homes: Vec<PathBuf> =
                entries.flatten().map(|entry| entry.path()).collect();
            skill_homes.sort();

            for skill_home in skill_homes {
                let Some(name) = skill_home.file_name().and_then(|name| name.to_str()) else {
                    continue;
                };
                let Some(manifest) = find_entry_case_insensitive(&skill_home, "SKILL.md") else {
                    continue;
                };
                let Some(content) = read_bounded(&manifest, repository, MAX_SKILL_BYTES) else {
                    continue;
                };
                if !seen.insert(name.to_ascii_lowercase()) {
                    continue;
                }
                let Some(sign) = pr_writing_sign(name, &content) else {
                    continue;
                };
                let label = format!("{scope}: {name}");
                found.push((sign, Guidance { label, content }));
            }
        }
        // Stable, so directory and name order hold within each sign. Without
        // this, operational skills that merely open pull requests could fill
        // every place ahead of a skill named for writing them.
        found.sort_by_key(|(sign, _)| *sign);
        skills.extend(found.into_iter().map(|(_, guidance)| guidance));
        if skills.len() >= MAX_SKILLS {
            break;
        }
    }
    skills.truncate(MAX_SKILLS);
    skills
}

/// Where a skill says that it is for writing pull requests. A name that
/// says so is the surer sign and is read first: a description only has to
/// speak of opening or creating one to match, as operational skills do too.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum WritingSign {
    Name,
    Description,
}

/// Match a dedicated writing purpose, rather than incidental references to PRs
/// in operational skills such as use-kite, babysit-pr, or release automation.
fn pr_writing_sign(name: &str, content: &str) -> Option<WritingSign> {
    const ACTIONS: &[&str] = &[
        "write",
        "writing",
        "draft",
        "drafting",
        "create",
        "creating",
        "open",
        "opening",
        "file",
        "filing",
        "compose",
        "composing",
        "format",
        "formatting",
    ];
    const SUBJECTS: &[&str] = &[
        "title",
        "titles",
        "body",
        "bodies",
        "description",
        "descriptions",
        "template",
        "templates",
        "guidance",
        "style",
        "etiquette",
    ];
    let words = |text: &str| -> Vec<String> {
        text.split(|c: char| !c.is_ascii_alphanumeric())
            .filter(|word| !word.is_empty())
            .map(str::to_ascii_lowercase)
            .collect()
    };
    let pr_position = |words: &[String]| {
        words.iter().enumerate().position(|(index, word)| {
            word == "pr"
                || word == "prs"
                || (word == "pull"
                    && words
                        .get(index + 1)
                        .is_some_and(|next| next == "request" || next == "requests"))
        })
    };
    let subject = |word: &String| SUBJECTS.contains(&word.as_str());
    let action_or_subject = |word: &String| ACTIONS.contains(&word.as_str()) || subject(word);

    let name = words(name);
    if pr_position(&name).is_some() && name.iter().any(action_or_subject) {
        return Some(WritingSign::Name);
    }
    let description = words(&skill_description(content));
    let pr = pr_position(&description).filter(|position| *position < 12)?;
    let described = description[pr.saturating_sub(6)..pr]
        .iter()
        .any(action_or_subject)
        || description.iter().skip(pr).take(4).any(subject);
    described.then_some(WritingSign::Description)
}

fn skill_description(content: &str) -> String {
    let mut lines = content.lines();
    if lines.next().is_some_and(|line| line.trim() == "---") {
        while let Some(line) = lines.next() {
            if line.trim() == "---" {
                break;
            }
            if let Some(description) = line.strip_prefix("description:") {
                let description = description.trim();
                if matches!(description, ">" | "|" | ">-" | "|-") {
                    return lines
                        .take_while(|line| line.starts_with(char::is_whitespace))
                        .map(str::trim)
                        .collect::<Vec<_>>()
                        .join(" ");
                }
                return description.trim_matches(['\'', '"']).to_string();
            }
        }
        return String::new();
    }
    content
        .lines()
        .skip_while(|line| line.trim().is_empty() || line.starts_with('#'))
        .take_while(|line| !line.trim().is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

fn find_entry_case_insensitive(dir: &Path, name: &str) -> Option<PathBuf> {
    std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .map(|entry| entry.path())
        .find(|path| {
            path.file_name()
                .and_then(|file_name| file_name.to_str())
                .is_some_and(|file_name| file_name.eq_ignore_ascii_case(name))
        })
}

fn read_guidance(root: &Path, path: &Path, max_bytes: usize) -> Option<Guidance> {
    let content = read_bounded(path, Some(root), max_bytes)?;
    let label = path
        .strip_prefix(root)
        .unwrap_or(path)
        .display()
        .to_string();

    Some(Guidance { label, content })
}

/// Reads at most `max_bytes` of a regular file, so a device or an enormous
/// file costs no more than a small one. Guidance in `repository` that a
/// symlink leads to is read as committed, or not at all.
fn read_bounded(path: &Path, repository: Option<&Path>, max_bytes: usize) -> Option<String> {
    // Also refuses a link to a directory, whose files Git would list instead.
    if !path.metadata().ok()?.is_file() {
        return None;
    }
    let bytes = match repository {
        Some(root) if crosses_symlink(root, path) => {
            committed_content(&tracked_path(path)?, max_bytes)?
        }
        // The file as it is, edits included, so that changing a template or
        // a skill shows in the next draft without a save and a land first.
        _ => read_file(path, max_bytes)?,
    };
    // The cap may split a character; any other invalid UTF-8 is not guidance.
    match String::from_utf8(bytes) {
        Ok(content) => Some(content),
        Err(error) if error.utf8_error().error_len().is_none() => {
            let valid = error.utf8_error().valid_up_to();
            let mut bytes = error.into_bytes();
            bytes.truncate(valid);
            String::from_utf8(bytes).ok()
        }
        Err(_) => None,
    }
}

fn read_file(path: &Path, max_bytes: usize) -> Option<Vec<u8>> {
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .ok()?
        .take(max_bytes as u64)
        .read_to_end(&mut bytes)
        .ok()?;
    Some(bytes)
}

/// The repository path Git tracks at `path`, after following any symlinks.
fn tracked_path(path: &Path) -> Option<String> {
    let resolved = path.canonicalize().ok()?;
    // Asked by absolute path, which Git refuses outside its own work tree.
    let listed = execute_git(&[
        "--literal-pathspecs",
        "ls-files",
        "-z",
        "--full-name",
        "--",
        resolved.to_str()?,
    ])
    .ok()?;
    // A conflicted file is listed once per stage.
    let tracked = listed.split('\0').next()?;
    (!tracked.is_empty()).then(|| tracked.to_string())
}

/// What the last commit holds at the tracked file a symlink leads to.
///
/// A repository can track a symlink to anything on the machine: a credentials
/// file in the home directory, an ignored `.env` beside it, or a tracked file
/// whose working copy is not what was committed, because of local edits
/// (`skip-worktree` even hides those from `git status`) or a smudge filter
/// that decrypts it. Reading the file would send that to the AI, so linked
/// guidance is read from the commit, and a link to a file Git does not track
/// is not followed.
fn committed_content(tracked: &str, max_bytes: usize) -> Option<Vec<u8>> {
    // Guidance is a few kilobytes. A blob far beyond that is not read whole
    // just to keep its first lines.
    const MAX_BLOB_BYTES: usize = 1 << 20;

    let committed = format!("HEAD:{tracked}");
    let size: usize = execute_git(&["cat-file", "-s", &committed])
        .ok()?
        .trim()
        .parse()
        .ok()?;
    if size > MAX_BLOB_BYTES {
        return None;
    }
    let mut content = execute_git_bytes(&["cat-file", "blob", &committed]).ok()?;
    content.truncate(max_bytes);
    Some(content)
}

/// Whether any step from `root` down to `path` is a symlink.
fn crosses_symlink(root: &Path, path: &Path) -> bool {
    let Ok(below_root) = path.strip_prefix(root) else {
        return true;
    };
    let mut step = root.to_path_buf();
    below_root.components().any(|component| {
        step.push(component);
        step.symlink_metadata()
            .is_ok_and(|metadata| metadata.is_symlink())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn is_pr_writing_skill(name: &str, content: &str) -> bool {
        pr_writing_sign(name, content).is_some()
    }
    use crate::test_support::{TempDir, write_file};
    #[cfg(unix)]
    use crate::test_support::{acquire_cwd_lock, git, init_repo, with_repo_cwd};
    #[cfg(unix)]
    use std::os::unix::fs::symlink;

    #[test]
    fn find_pr_template_matches_github_locations_case_insensitively() {
        let dir = TempDir::new("kite-pr-template");
        write_file(
            &dir.path,
            ".github/PULL_REQUEST_TEMPLATE.md",
            "## Summary\n",
        );

        let template = find_pr_template(&dir.path).expect("template should be found");
        assert_eq!(template.label, ".github/PULL_REQUEST_TEMPLATE.md");
        assert_eq!(template.content, "## Summary\n");
    }

    #[test]
    fn find_pr_template_falls_back_to_multi_template_directory() {
        let dir = TempDir::new("kite-pr-template-dir");
        write_file(
            &dir.path,
            ".github/PULL_REQUEST_TEMPLATE/bugfix.md",
            "## Bugfix\n",
        );
        write_file(
            &dir.path,
            ".github/PULL_REQUEST_TEMPLATE/feature.md",
            "## Feature\n",
        );

        let template = find_pr_template(&dir.path).expect("template should be found");
        assert!(template.label.ends_with("bugfix.md"));
        assert_eq!(template.content, "## Bugfix\n");
    }

    #[test]
    fn find_pr_template_skips_entries_it_cannot_read() {
        let dir = TempDir::new("kite-pr-template-unreadable");
        // A directory and a file that is not text both sort before the template.
        write_file(
            &dir.path,
            ".github/PULL_REQUEST_TEMPLATE/0-archive.md/old.txt",
            "## Old\n",
        );
        std::fs::write(
            dir.path.join(".github/PULL_REQUEST_TEMPLATE/1-legacy.md"),
            [0xff, 0xfe, b'\n'],
        )
        .unwrap();
        write_file(
            &dir.path,
            ".github/PULL_REQUEST_TEMPLATE/feature.md",
            "## Feature\n",
        );

        let template = find_pr_template(&dir.path).expect("template should be found");
        assert!(template.label.ends_with("feature.md"));
        assert_eq!(template.content, "## Feature\n");
    }

    #[test]
    fn guidance_is_cut_at_its_cap_on_a_character_boundary() {
        let dir = TempDir::new("kite-pr-template-cap");
        // The last byte the cap allows is the first half of the two-byte "é",
        // and what follows the cap is not even UTF-8: it is never read.
        let within_cap = "a".repeat(MAX_TEMPLATE_BYTES - 1);
        std::fs::write(
            dir.path.join("pull_request_template.md"),
            [
                within_cap.as_bytes(),
                "é after the cap ".as_bytes(),
                &[0xff],
            ]
            .concat(),
        )
        .unwrap();

        let template = find_pr_template(&dir.path).expect("template should be found");
        assert_eq!(template.content, within_cap);
    }

    /// A repository can track a symlink to any file on the machine, and what
    /// its guidance holds is sent to the AI.
    #[cfg(unix)]
    #[test]
    fn repository_guidance_follows_symlinks_only_to_tracked_files() {
        let _lock = acquire_cwd_lock();
        let outside = TempDir::new("kite-pr-outside");
        write_file(&outside.path, "secret", "outside the repository\n");
        let repo = init_repo();
        let root = &repo.path;
        // Inside the repository, but no more its content than the file outside.
        write_file(root, ".gitignore", ".env\n");
        write_file(root, ".env", "ignored\n");
        write_file(root, "docs/pr.md", "## Summary\n");
        for directory in [
            ".github",
            ".claude/skills/write-prs",
            ".agents/skills/write-prs",
        ] {
            std::fs::create_dir_all(root.join(directory)).unwrap();
        }
        // A directory holding one tracked file is not that file.
        write_file(root, "notes/only.md", "internal notes\n");
        symlink("notes", root.join("pull_request_template.md")).unwrap();
        let secret = outside.path.join("secret");
        symlink(&secret, root.join(".github/pull_request_template.md")).unwrap();
        symlink("../.env", root.join("docs/pull_request_template.md")).unwrap();
        symlink(&secret, root.join(".claude/skills/write-prs/SKILL.md")).unwrap();
        symlink(
            "../../../.git/config",
            root.join(".agents/skills/write-prs/SKILL.md"),
        )
        .unwrap();
        git(root, &["add", "--all"]);
        git(root, &["commit", "-qm", "docs: add guidance"]);
        let skill_dirs = [root.join(".claude/skills"), root.join(".agents/skills")];

        with_repo_cwd(root, || {
            assert!(find_pr_template(root).is_none());
            assert!(find_pr_skills_in(root, &skill_dirs, &[]).is_empty());

            // Links between tracked files are ordinary; they must keep working.
            std::fs::remove_file(root.join(".github/pull_request_template.md")).unwrap();
            symlink(
                "../docs/pr.md",
                root.join(".github/pull_request_template.md"),
            )
            .unwrap();
            let template = find_pr_template(root).expect("a tracked file should be read");
            assert_eq!(template.label, ".github/pull_request_template.md");
            assert_eq!(template.content, "## Summary\n");

            // What is read is the commit, not the file: a local edit is not
            // the repository's content, even one `skip-worktree` hides.
            write_file(root, "docs/pr.md", "local only\n");
            git(root, &["update-index", "--skip-worktree", "docs/pr.md"]);
            assert_eq!(find_pr_template(root).unwrap().content, "## Summary\n");
        });
    }

    /// `kt pr` refuses unlanded saves, so if guidance were read as committed,
    /// trying a new wording in a template or a skill would take a save and a
    /// land each time. The file on disk is what the next draft uses.
    #[test]
    fn guidance_is_read_as_it_is_on_disk() {
        let _lock = acquire_cwd_lock();
        let repo = init_repo();
        let root = &repo.path;
        write_file(root, "pull_request_template.md", "## Summary\n");
        git(root, &["add", "--all"]);
        git(root, &["commit", "-qm", "docs: add template"]);
        write_file(
            root,
            "pull_request_template.md",
            "## Summary\n\n## Testing\n",
        );

        with_repo_cwd(root, || {
            assert_eq!(
                find_pr_template(root).unwrap().content,
                "## Summary\n\n## Testing\n"
            );
        });
    }

    /// The user's skills are often links into a dotfiles checkout, so they
    /// may lead anywhere, but only to a regular file.
    #[cfg(unix)]
    #[test]
    fn user_skills_may_be_linked_anywhere_but_not_to_a_device() {
        let dir = TempDir::new("kite-pr-user-skills");
        let user = dir.path.join("home/.claude/skills");
        write_file(
            &dir.path,
            "dotfiles/write-prs/SKILL.md",
            "Lead with the problem.",
        );
        std::fs::create_dir_all(user.join("pr-style")).unwrap();
        symlink(dir.path.join("dotfiles/write-prs"), user.join("write-prs")).unwrap();
        symlink("/dev/zero", user.join("pr-style/SKILL.md")).unwrap();

        let skills = find_pr_skills_in(&dir.path.join("repo"), &[], &[user]);

        assert_eq!(skills.len(), 1);
        assert_eq!(skills[0].label, "user: write-prs");
        assert_eq!(skills[0].content, "Lead with the problem.");
    }

    #[test]
    fn find_pr_template_returns_none_without_templates() {
        let dir = TempDir::new("kite-pr-no-template");
        assert!(find_pr_template(&dir.path).is_none());
    }

    #[test]
    fn find_pr_skills_picks_pull_request_skills_and_dedupes_by_name() {
        let dir = TempDir::new("kite-pr-skills");
        let project = dir.path.join(".claude/skills");
        let user = dir.path.join("home/.claude/skills");

        write_file(
            &dir.path,
            ".claude/skills/write-prs/SKILL.md",
            "---\nname: write-prs\ndescription: Guidance for pull requests.\n---\nAlways link issues.",
        );
        write_file(
            &dir.path,
            "home/.claude/skills/write-prs/SKILL.md",
            "Stale duplicate that must lose to the project copy.",
        );
        write_file(
            &dir.path,
            "home/.claude/skills/unrelated/SKILL.md",
            "---\nname: unrelated\ndescription: Formats SQL.\n---",
        );

        let skills = find_pr_skills_in(&dir.path, &[project], &[user]);

        assert_eq!(skills.len(), 1);
        assert_eq!(skills[0].label, "project: write-prs");
        assert!(skills[0].content.contains("Always link issues."));
    }

    #[test]
    fn pr_writing_skills_are_known_by_name_tokens_and_content() {
        assert!(is_pr_writing_skill("write-prs", ""));
        assert!(!is_pr_writing_skill("pr-helper", ""));
        assert!(is_pr_writing_skill("create-pull-request", ""));
        assert!(is_pr_writing_skill("Pull_Request_Titles", ""));
        assert!(is_pr_writing_skill(
            "shipit",
            "Use this when opening a Pull Request."
        ));
        assert!(is_pr_writing_skill("shipit", "pull-request etiquette"));
        assert!(!is_pr_writing_skill("sprint-notes", "Formats SQL."));
        assert!(!is_pr_writing_skill("prettier-config", ""));
    }

    #[test]
    fn body_only_mentions_do_not_make_a_pr_writing_skill() {
        let body_only = "---\nname: shipit\ndescription: Release automation.\n---\nStep 9: also open a pull request.";
        assert!(!is_pr_writing_skill("shipit", body_only));
    }

    #[test]
    fn operational_skills_are_not_pr_writing_skills() {
        assert!(!is_pr_writing_skill(
            "use-kite",
            include_str!("../../skills/use-kite/SKILL.md")
        ));
        assert!(!is_pr_writing_skill(
            "babysit-pr",
            "---\ndescription: Monitor a pull request through review and CI.\n---"
        ));
        assert!(is_pr_writing_skill(
            "team-style",
            "---\ndescription: >\n  Write concise pull request descriptions\n  for this repository.\n---"
        ));
        // A description that opens with opening pull requests is how a
        // terse writing skill reads, so it must not be dropped.
        assert!(is_pr_writing_skill(
            "team-conventions",
            "---\ndescription: Open pull requests that reviewers can scan.\n---"
        ));
    }

    /// A description that merely opens a pull request matches too, so three
    /// operational skills could take every place alphabetically ahead of the
    /// one skill named for writing them.
    #[test]
    fn a_skill_named_for_writing_prs_is_read_before_ones_only_described_so() {
        let dir = TempDir::new("kite-pr-skill-order");
        let user = dir.path.join("home/.claude/skills");
        for (name, description) in [
            (
                "merge-queue",
                "Requeue a stuck merge. Never create a PR from this skill.",
            ),
            (
                "shipit",
                "Commit and push your work and open a pull request if the branch has none.",
            ),
            (
                "steward",
                "Watch the current branch's open pull request and handle CI failures.",
            ),
            ("write-prs", "How this team words what it ships."),
        ] {
            write_file(
                &dir.path,
                &format!("home/.claude/skills/{name}/SKILL.md"),
                &format!("---\nname: {name}\ndescription: {description}\n---"),
            );
        }

        let skills = find_pr_skills_in(&dir.path, &[], &[user]);

        let labels: Vec<&str> = skills.iter().map(|skill| skill.label.as_str()).collect();
        assert_eq!(
            labels,
            ["user: write-prs", "user: merge-queue", "user: shipit"]
        );
    }

    #[test]
    fn project_codex_guidance_precedes_user_skills() {
        let dir = TempDir::new("kite-project-codex-skills");
        write_file(
            &dir.path,
            ".codex/skills/pr-writing/SKILL.md",
            "Use sentence case titles.",
        );
        let skills = find_pr_skills(&dir.path);
        assert_eq!(skills[0].label, "project: pr-writing");
        assert!(skills[0].content.contains("sentence case"));
    }
}
