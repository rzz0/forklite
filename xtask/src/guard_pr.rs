//! The guard on what a pull request changes and how it is made.
//!
//! Some files are the checks themselves: the workflows, this crate, the lint
//! and toolchain configuration, the manifests where a dependency enters, and
//! the oracle tests where a red run can be made green without fixing
//! anything. `.github/protected-paths.txt` lists them. A pull request that
//! touches one fails this guard until the owner has approved it, whatever
//! the other checks say.
//!
//! The guard also holds how a change is made: every commit written by the
//! owner, naming no second author. A pull request carries one step of the
//! plan or the steps of one block, one commit each, so the number of commits
//! is not checked. No approval lifts this part.
//!
//! In CI this runs from the branch a pull request targets
//! (`.github/workflows/guard.yml`), on the commits of the pull request: a
//! pull request that rewrites this file is read by the file as `main` has
//! it. The workflow itself is read from the pull request, so one that
//! rewrites the workflow can still make the job say anything; the guard
//! makes that change visible, and it is the owner who reads it. Run by hand,
//! this is the guard of the checkout it is run in.

use std::path::Path;

/// The list of protected paths, from the root of the repository.
pub const LIST: &str = ".github/protected-paths.txt";

/// The patterns of a list: one per line, `#` starts a comment.
pub fn patterns(text: &str) -> Vec<String> {
    text.lines()
        .map(|line| line.split('#').next().unwrap_or("").trim())
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect()
}

/// Whether a path, written with `/`, matches a pattern. In a pattern `**`
/// stands for any number of directories, none included, and `*` for any run
/// of characters inside one name. A pattern always starts at the root.
pub fn matches(pattern: &str, path: &str) -> bool {
    let pattern: Vec<&str> = pattern.split('/').collect();
    let path: Vec<&str> = path.split('/').collect();
    names(&pattern, &path)
}

fn names(pattern: &[&str], path: &[&str]) -> bool {
    match pattern.split_first() {
        None => path.is_empty(),
        Some((&"**", rest)) => (0..=path.len()).any(|skipped| names(rest, &path[skipped..])),
        Some((first, rest)) => match path.split_first() {
            Some((name, tail)) => wildcard(first, name) && names(rest, tail),
            None => false,
        },
    }
}

fn wildcard(pattern: &str, name: &str) -> bool {
    match pattern.split_once('*') {
        None => pattern == name,
        Some((before, after)) => name.strip_prefix(before).is_some_and(|rest| {
            (0..=rest.len())
                .filter(|&at| rest.is_char_boundary(at))
                .any(|at| wildcard(after, &rest[at..]))
        }),
    }
}

/// The paths among `changed` that a pattern protects, in the order given.
pub fn protected(patterns: &[String], changed: &[String]) -> Vec<String> {
    changed
        .iter()
        .filter(|path| patterns.iter().any(|pattern| matches(pattern, path)))
        .cloned()
        .collect()
}

pub struct Commit {
    pub hash: String,
    pub author: String,
    pub message: String,
}

/// What is wrong with the commits of a pull request. When the owner is not
/// known, the author is not checked.
pub fn shape(commits: &[Commit], owner: Option<&str>) -> Vec<String> {
    let mut problems = Vec::new();
    if commits.is_empty() {
        // A range that selects nothing would otherwise pass unread.
        problems.push("no commit was found between the base and the head".to_string());
    }
    for commit in commits {
        let short = commit.hash.get(..7).unwrap_or(&commit.hash);
        if let Some(owner) = owner
            && !commit.author.eq_ignore_ascii_case(owner)
        {
            problems.push(format!(
                "commit {short} is written by `{}`; the owner, `{owner}`, is the only author",
                commit.author
            ));
        }
        let names_another = commit
            .message
            .lines()
            .any(|line| line.trim_start().to_ascii_lowercase().starts_with("co-authored-by:"));
        if names_another {
            problems.push(format!("commit {short} has a `Co-authored-by` line"));
        }
    }
    problems
}

/// The guard's answer: what to print when it passes, or why it fails.
pub fn verdict(
    protected: &[String],
    problems: &[String],
    approved: bool,
) -> Result<String, String> {
    let listed = |title: &str, items: &[String]| {
        let lines: Vec<String> = items.iter().map(|item| format!("  {item}")).collect();
        format!("{title}\n{}", lines.join("\n"))
    };
    if !problems.is_empty() {
        return Err(listed("These commits are not the owner's alone:", problems));
    }
    if protected.is_empty() {
        return Ok("No protected path is touched.".to_string());
    }
    if approved {
        return Ok(listed("Protected paths touched, approved by the owner:", protected));
    }
    Err(format!(
        "{}\nThese are listed in {LIST}. A change to them waits for the owner, who approves \
         with the label `owner-approved`.",
        listed("Protected paths touched:", protected)
    ))
}

fn git(root: &Path, args: &[&str]) -> Result<String, String> {
    let mut argv = vec!["git", "-c", "core.quotepath=off"];
    argv.extend_from_slice(args);
    crate::evidence::capture(root, &argv).ok_or_else(|| format!("`git {}` failed", args.join(" ")))
}

/// Checks the commits of `head` that `base` does not have.
pub fn check(
    root: &Path,
    base: &str,
    head: &str,
    owner: Option<&str>,
    approved: bool,
) -> Result<String, String> {
    // Both sides of a rename are listed, so a file moved out of a protected
    // directory is seen.
    let range = format!("{base}...{head}");
    let changed: Vec<String> = git(root, &["diff", "--name-only", "--no-renames", &range])?
        .lines()
        .map(str::trim)
        .filter(|path| !path.is_empty())
        .map(str::to_string)
        .collect();

    // The list as the base has it and as the change leaves it, together: a
    // change cannot take a path off the list and edit it at once.
    let mut list = String::new();
    if let Ok(text) = git(root, &["show", &format!("{base}:{LIST}")]) {
        list.push_str(&text);
        list.push('\n');
    }
    if let Ok(text) = git(root, &["show", &format!("{head}:{LIST}")]) {
        list.push_str(&text);
    }
    let patterns = patterns(&list);
    if patterns.is_empty() {
        return Err(format!("{LIST} is missing or empty at `{base}` and at `{head}`"));
    }

    let range = format!("{base}..{head}");
    let commits: Vec<Commit> = git(root, &["log", "--format=%H%x1f%an%x1f%B%x1e", &range])?
        .split('\u{1e}')
        .filter_map(|record| {
            let mut fields = record.trim().splitn(3, '\u{1f}');
            let hash = fields.next().filter(|hash| !hash.is_empty())?;
            Some(Commit {
                hash: hash.to_string(),
                author: fields.next().unwrap_or("").to_string(),
                message: fields.next().unwrap_or("").to_string(),
            })
        })
        .collect();

    verdict(&protected(&patterns, &changed), &shape(&commits, owner), approved)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::process;
    use std::fs;

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| item.to_string()).collect()
    }

    #[test]
    fn a_pattern_matches_from_the_root() {
        let cases = [
            (".github/**", ".github/workflows/ci.yml", true),
            (".github/**", ".github/protected-paths.txt", true),
            (".github/**", "docs/.github/x", false),
            ("CLAUDE.md", "CLAUDE.md", true),
            ("CLAUDE.md", "docs/CLAUDE.md", false),
            ("**/Cargo.toml", "Cargo.toml", true),
            ("**/Cargo.toml", "forklite/Cargo.toml", true),
            ("**/Cargo.toml", "a/b/Cargo.toml", true),
            ("**/Cargo.toml", "Cargo.toml.orig", false),
            ("forklite/tests/common/**", "forklite/tests/common/mod.rs", true),
            ("forklite/tests/common/**", "forklite/tests/pool.rs", false),
            ("forklite/tests/model*.rs", "forklite/tests/model_based.rs", true),
            ("forklite/tests/model*.rs", "forklite/tests/sub/model.rs", false),
            ("*.toml", "clippy.toml", true),
            ("*.toml", "forklite/Cargo.toml", false),
            ("a/**/z", "a/z", true),
            ("a/**/z", "a/b/c/z", true),
            ("a/**/z", "a/b/c", false),
        ];
        for (pattern, path, expected) in cases {
            assert_eq!(matches(pattern, path), expected, "`{pattern}` on `{path}`");
        }
    }

    #[test]
    fn a_list_has_one_pattern_per_line_and_comments() {
        let text = "# the gate\n.github/**   # workflows\n\n  justfile\r\n";
        assert_eq!(patterns(text), strings(&[".github/**", "justfile"]));
    }

    /// The list of this repository protects the checks and leaves the code of
    /// the library and new tests free.
    #[test]
    fn the_list_protects_the_checks_and_leaves_the_code_free() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../.github/protected-paths.txt");
        let patterns = patterns(&fs::read_to_string(path).unwrap());
        let is_protected = |path: &str| patterns.iter().any(|pattern| matches(pattern, path));
        for path in [
            ".github/protected-paths.txt",
            ".github/workflows/ci.yml",
            ".github/pull_request_template.md",
            ".claude/settings.json",
            "CLAUDE.md",
            "justfile",
            "xtask/src/steps.rs",
            "xtask/Cargo.toml",
            ".cargo/config.toml",
            "rust-toolchain.toml",
            "rustfmt.toml",
            "clippy.toml",
            "forklite/clippy.toml",
            "forklite/src/lib.rs",
            "Cargo.toml",
            "Cargo.lock",
            "forklite/Cargo.toml",
            "bench/Cargo.toml",
            "forklite/src/ffi/vfs.rs",
            "forklite/src/ffi/conn.rs",
            "forklite/tests/policy.rs",
            "forklite/tests/differential.rs",
            "forklite/tests/schema_reuse.rs",
            "forklite/tests/model.rs",
            "forklite/tests/model_concurrent.rs",
            "forklite/tests/page_table_model.rs",
            "forklite/tests/faults.rs",
            "forklite/tests/cost.rs",
            "forklite/tests/diff.rs",
            "forklite/tests/diff_wide.rs",
            "forklite/tests/sandbox.rs",
            "forklite/tests/escape.rs",
            "forklite/tests/quota.rs",
            "forklite/tests/common/mod.rs",
            "forklite/tests/common/model.rs",
            "forklite/tests/seeds/mod.rs",
            "forklite/proptest-regressions/page_table.txt",
        ] {
            assert!(is_protected(path), "`{path}` must be protected");
        }
        for path in [
            "forklite/src/db.rs",
            "forklite/src/page_table.rs",
            "forklite/tests/pool.rs",
            "forklite/tests/a_new_test.rs",
            "bench/src/main.rs",
            "README.md",
            "CHANGELOG.md",
            "docs/architecture.md",
        ] {
            assert!(!is_protected(path), "`{path}` must be free");
        }
    }

    /// Where the tests of the library are, from the root of the repository.
    const TESTS: &str = "forklite/tests";

    /// The files under [`TESTS`] that hold no oracle: a pull request changes
    /// them without the owner. Every other file there is on the list.
    const FREE_TESTS: &[&str] = &[
        "forklite/tests/attach.rs",
        "forklite/tests/default_mechanism.rs",
        "forklite/tests/leak.rs",
        "forklite/tests/pool.rs",
        "forklite/tests/promotion.rs",
        "forklite/tests/purge.rs",
        "forklite/tests/smoke.rs",
        "forklite/tests/sqlite_version.rs",
        "forklite/tests/stress.rs",
        "forklite/tests/two_copies.rs",
    ];

    /// The files under `dir`, however deep, each as `prefix` and its path
    /// from `dir`, written with `/`.
    fn files_under(dir: &Path, prefix: &str, found: &mut Vec<String>) {
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let path = format!("{prefix}/{}", entry.file_name().to_str().unwrap());
            if entry.file_type().unwrap().is_dir() {
                files_under(&entry.path(), &path, found);
            } else {
                found.push(path);
            }
        }
    }

    /// The list was written once, and the oracles that came after it were
    /// not on it: a pull request could weaken the library and the test that
    /// would have said so, together and without the owner. Nothing asked
    /// whoever added a test file where it belonged. This does: a file under
    /// [`TESTS`] is on the list or in [`FREE_TESTS`], and not in both.
    #[test]
    fn every_test_file_is_protected_or_named_as_free() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
        let patterns = patterns(&fs::read_to_string(root.join(LIST)).unwrap());
        let mut files = Vec::new();
        files_under(&root.join(TESTS), TESTS, &mut files);
        files.sort_unstable();

        let unplaced: Vec<&str> = files
            .iter()
            .map(String::as_str)
            .filter(|path| {
                let listed = patterns.iter().any(|pattern| matches(pattern, path));
                listed == FREE_TESTS.contains(path)
            })
            .collect();
        assert!(
            unplaced.is_empty(),
            "each of these is in {LIST} and in `FREE_TESTS`, or in neither; a file that holds an \
             oracle goes on the list, any other is named in `FREE_TESTS`: {unplaced:?}"
        );
        for free in FREE_TESTS {
            assert!(files.iter().any(|path| path == free), "`{free}` is free and is not there");
        }
    }

    fn commit(author: &str, message: &str) -> Commit {
        Commit {
            hash: "0123456789abcdef".to_string(),
            author: author.to_string(),
            message: message.to_string(),
        }
    }

    #[test]
    fn every_commit_is_by_the_owner_alone() {
        assert_eq!(shape(&[commit("Owner", "Fix it")], Some("owner")), Vec::<String>::new());
        assert_eq!(shape(&[commit("anyone", "Fix it")], None), Vec::<String>::new());

        // One commit per step, as many steps as the block has.
        let two = shape(&[commit("owner", "One"), commit("owner", "Two")], Some("owner"));
        assert_eq!(two, Vec::<String>::new());
        let mixed = shape(&[commit("owner", "One"), commit("someone", "Two")], Some("owner"));
        assert!(mixed.len() == 1 && mixed[0].contains("`someone`"), "{mixed:?}");
        let none = shape(&[], Some("owner"));
        assert!(none.len() == 1 && none[0].contains("no commit"), "{none:?}");

        let other = shape(&[commit("someone", "Fix it")], Some("owner"));
        assert!(other.len() == 1 && other[0].contains("`someone`"), "{other:?}");

        let message = "Fix it\n\n  co-authored-by: A Tool <tool@example.com>\n";
        let second = shape(&[commit("owner", message)], Some("owner"));
        assert!(second.len() == 1 && second[0].contains("Co-authored-by"), "{second:?}");
        // The words inside a sentence are not a trailer.
        let prose = shape(&[commit("owner", "Refuse a Co-authored-by: line")], Some("owner"));
        assert_eq!(prose, Vec::<String>::new());
    }

    #[test]
    fn approval_lifts_the_protected_paths_and_nothing_else() {
        let touched = strings(&["xtask/src/steps.rs"]);
        let problem = strings(&["commit 0123456 is written by `someone`"]);
        assert!(verdict(&[], &[], false).is_ok());
        let refused = verdict(&touched, &[], false).unwrap_err();
        assert!(refused.contains("xtask/src/steps.rs") && refused.contains("owner-approved"));
        assert!(verdict(&touched, &[], true).unwrap().contains("xtask/src/steps.rs"));
        assert!(verdict(&touched, &problem, true).unwrap_err().contains("`someone`"));
        assert!(verdict(&[], &problem, true).is_err());
    }

    /// The whole check against a repository made for it.
    #[test]
    fn a_pull_request_is_read_from_git() {
        let root = crate::scratch::dir("guard-pr");
        let git = |args: &[&str]| {
            let status = process::command("git")
                .args(["-c", "user.name=owner", "-c", "user.email=owner@example.com"])
                .args(args)
                .current_dir(&root)
                .output()
                .unwrap();
            assert!(status.status.success(), "git {args:?}: {status:?}");
        };
        let write = |path: &str, text: &str| {
            let file = root.join(path);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, text).unwrap();
        };
        git(&["init", "--quiet", "--initial-branch=base"]);
        write(LIST, "checks/**\n");
        write("checks/lint.toml", "strict = true\n");
        write("src/lib.rs", "// one\n");
        git(&["add", "--all"]);
        git(&["commit", "--quiet", "-m", "Base"]);

        git(&["switch", "--quiet", "-c", "free"]);
        write("src/lib.rs", "// two\n");
        git(&["commit", "--quiet", "-am", "Change the code"]);
        let free = check(&root, "base", "free", Some("owner"), false);
        assert_eq!(free.as_deref(), Ok("No protected path is touched."));
        let stranger = check(&root, "base", "free", Some("someone-else"), false).unwrap_err();
        assert!(stranger.contains("`owner`"), "{stranger}");

        // Taking a path off the list and editing it in one change.
        git(&["switch", "--quiet", "-c", "loosen", "base"]);
        write(LIST, "nothing/**\n");
        write("checks/lint.toml", "strict = false\n");
        git(&["commit", "--quiet", "-am", "Relax the lint"]);
        let loosened = check(&root, "base", "loosen", Some("owner"), false).unwrap_err();
        assert!(loosened.contains("checks/lint.toml"), "{loosened}");
        assert!(check(&root, "base", "loosen", Some("owner"), true).is_ok());

        write("src/lib.rs", "// three\n");
        git(&["commit", "--quiet", "-am", "And one more"]);
        assert!(check(&root, "base", "loosen", Some("owner"), true).is_ok(), "two steps");

        write("src/lib.rs", "// four\n");
        git(&["-c", "user.name=someone", "commit", "--quiet", "-am", "Not the owner's"]);
        let mixed = check(&root, "base", "loosen", Some("owner"), true).unwrap_err();
        assert!(mixed.contains("`someone`"), "{mixed}");

        assert!(check(&root, "base", "no-such-branch", Some("owner"), true).is_err());
        fs::remove_dir_all(&root).unwrap();
    }
}
