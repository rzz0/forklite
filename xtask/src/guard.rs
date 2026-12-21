//! The guard on outward commands.
//!
//! Publishing is the one mistake here that cannot be taken back, and the
//! owner keeps some acts for themself: releases, tags, pushes to `main`,
//! merges that bypass the gate, repository settings, cloud resources. This
//! module reads the text of a shell command before it runs and refuses those.
//!
//! It is a pattern on text, so it stops mistakes and nothing more. A command
//! built at run time (a variable, `eval`, a script file, an encoded string)
//! passes unseen. What holds against that is on the other side: the branch
//! rules of the repository and the checks CI runs on what was pushed.
//!
//! Two rules are set per clone, in its git configuration, because what a
//! clone keeps to itself is not the repository's business:
//!
//! ```text
//! git config --add xtask.localonly  <branch or ref, a trailing * allowed>
//! git config --add xtask.privatepath <path>
//! ```
//!
//! A push of a `localonly` branch is refused, and so is a push whose
//! unpublished commits touch a `privatepath`.

/// What the guard has to ask the repository. A trait so that the rules can be
/// tested without one.
pub trait Repo {
    /// The checked-out branch, or `None` when there is none or it is unknown.
    fn current_branch(&self) -> Option<String>;
    /// Branch or ref patterns that must not be pushed from this clone. A
    /// trailing `*` matches any ending.
    fn local_only(&self) -> Vec<String>;
    /// Paths marked private in this clone that commits reachable from `src`
    /// and not yet on any remote would publish.
    fn private_paths_unpublished(&self, src: &str) -> Vec<String>;
}

/// The repository in `dir`, asked through git.
pub struct GitRepo {
    pub dir: std::path::PathBuf,
}

impl GitRepo {
    /// The values of a multi-valued key of the clone's git configuration.
    /// Empty when the key is not set.
    fn config(&self, key: &str) -> Vec<String> {
        crate::evidence::capture(&self.dir, &["git", "config", "--get-all", key])
            .map(|text| text.lines().map(|line| line.trim().to_string()).collect())
            .unwrap_or_default()
    }
}

impl Repo for GitRepo {
    fn current_branch(&self) -> Option<String> {
        crate::evidence::capture(&self.dir, &["git", "branch", "--show-current"])
            .filter(|name| !name.is_empty())
    }

    fn local_only(&self) -> Vec<String> {
        self.config("xtask.localonly")
    }

    fn private_paths_unpublished(&self, src: &str) -> Vec<String> {
        let private = self.config("xtask.privatepath");
        if private.is_empty() {
            return Vec::new();
        }
        // The paths touched by commits that no remote has yet.
        let listing = crate::evidence::capture(
            &self.dir,
            &["git", "log", "--format=", "--name-only", src, "--not", "--remotes"],
        );
        let Some(listing) = listing else {
            // Not knowing is not a reason to let it through.
            return vec![format!("(the commits of `{src}` could not be listed)")];
        };
        let mut found: Vec<String> = listing
            .lines()
            .filter(|path| {
                private.iter().any(|p| {
                    let p = p.trim_end_matches('/');
                    *path == p || path.starts_with(&format!("{p}/"))
                })
            })
            .map(str::to_string)
            .collect();
        found.sort();
        found.dedup();
        found
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct Refusal {
    /// A short stable name for the rule, for tests and for the message.
    pub rule: &'static str,
    pub why: String,
}

impl Refusal {
    /// True for what the owner does together with the agent, one yes at a
    /// time: the command is put to the person at the keyboard and not
    /// refused. Everything else is refused outright.
    pub fn asks_the_owner(&self) -> bool {
        matches!(self.rule, "cloud" | "merge-now")
    }
}

fn refuse(rule: &'static str, why: impl Into<String>) -> Result<(), Refusal> {
    Err(Refusal { rule, why: why.into() })
}

/// Checks the text of one shell command, Bash or PowerShell.
pub fn check(command: &str, repo: &dyn Repo) -> Result<(), Refusal> {
    for words in simple_commands(command) {
        // A program is looked for at every position, not only the first, so
        // that `sudo git push`, `env X=1 git push` and `bash -c "git push"`
        // are read the same as `git push`. The price is that a message which
        // spells out such a command is refused too; put it in a file.
        for (at, word) in words.iter().enumerate() {
            let rest = &words[at + 1..];
            match program(word).as_str() {
                "git" => git(rest, command, repo)?,
                "gh" => gh(rest, command)?,
                "cargo" => cargo(rest)?,
                "maturin" | "twine" => {
                    if matches!(rest.first().map(String::as_str), Some("publish" | "upload")) {
                        return refuse(
                            "publish",
                            "publishing a package is the owner's act, one authorization each time",
                        );
                    }
                }
                "terraform" | "tofu" => {
                    if rest.iter().any(|w| matches!(w.as_str(), "apply" | "destroy" | "import")) {
                        return refuse(
                            "cloud",
                            "changing cloud resources happens only in a session with the owner",
                        );
                    }
                }
                "aws" => {
                    return refuse("cloud", "the AWS CLI runs only in a session with the owner");
                }
                _ => {}
            }
        }
    }
    Ok(())
}

/// Splits a command line into simple commands, each a list of words. Quotes
/// are dropped and not honoured, so a command inside a quoted string is seen.
fn simple_commands(command: &str) -> Vec<Vec<String>> {
    let mut text = String::with_capacity(command.len());
    let mut chars = command.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' | '\'' => {}
            // A redirection is not an argument. The descriptor before it
            // (`2>`) and the target after it (`&1`, a file) are dropped, or
            // `git push origin step 2>&1` would read as a push of `2`.
            '<' | '>' => {
                let digits = text.chars().rev().take_while(char::is_ascii_digit).count();
                let before = text.len() - digits;
                if text[..before].chars().next_back().is_none_or(char::is_whitespace) {
                    text.truncate(before);
                }
                while chars.next_if(|c| matches!(c, '<' | '>' | '&' | ' ' | '\t')).is_some() {}
                while chars
                    .next_if(|c| {
                        !c.is_whitespace()
                            && !matches!(
                                c,
                                ';' | '|' | '&' | '(' | ')' | '{' | '}' | '`' | '<' | '>'
                            )
                    })
                    .is_some()
                {}
                text.push(' ');
            }
            // Everything that can start another command.
            ';' | '|' | '&' | '\n' | '\r' | '(' | ')' | '{' | '}' | '`' => text.push('\n'),
            other => text.push(other),
        }
    }
    text.lines()
        .map(|line| line.split_whitespace().map(str::to_string).collect::<Vec<_>>())
        .filter(|words| !words.is_empty())
        .collect()
}

/// The program a word names: `C:\x\Git.EXE` and `/usr/bin/git` are `git`.
fn program(word: &str) -> String {
    let name = word.rsplit(['/', '\\']).next().unwrap_or(word).to_ascii_lowercase();
    for ending in [".exe", ".cmd", ".bat"] {
        if let Some(stem) = name.strip_suffix(ending) {
            return stem.to_string();
        }
    }
    name
}

/// True for `-f`, and for a cluster of short flags such as `-fu`.
fn has_short_flag(arg: &str, flag: char) -> bool {
    arg.len() > 1
        && arg.starts_with('-')
        && !arg.starts_with("--")
        && arg[1..].chars().all(|c| c.is_ascii_alphabetic())
        && arg[1..].contains(flag)
}

fn matches_pattern(pattern: &str, name: &str) -> bool {
    match pattern.strip_suffix('*') {
        Some(prefix) => name.starts_with(prefix),
        None => pattern == name,
    }
}

fn git(rest: &[String], command: &str, repo: &dyn Repo) -> Result<(), Refusal> {
    // Skip git's own options to reach the subcommand.
    let mut at = 0;
    while let Some(word) = rest.get(at) {
        match word.as_str() {
            "-C" | "-c" | "--git-dir" | "--work-tree" | "--namespace" => at += 2,
            option if option.starts_with('-') => at += 1,
            _ => break,
        }
    }
    let Some(subcommand) = rest.get(at) else { return Ok(()) };
    let args = &rest[at + 1..];
    match subcommand.as_str() {
        "push" => git_push(args, repo),
        "tag" => {
            let listing = args.is_empty()
                || args.iter().all(|a| {
                    matches!(
                        a.as_str(),
                        "-l" | "--list" | "--contains" | "--points-at" | "--merged"
                    ) || a.starts_with("--sort")
                        || a.starts_with("-n")
                        || !a.starts_with('-') && args.iter().any(|b| b == "-l" || b == "--list")
                });
            if listing {
                Ok(())
            } else {
                refuse("tag", "creating, moving or deleting a tag is the owner's act")
            }
        }
        "commit" | "merge" | "revert" | "cherry-pick" | "notes" => attribution(command),
        _ => Ok(()),
    }
}

fn git_push(args: &[String], repo: &dyn Repo) -> Result<(), Refusal> {
    let mut positional = Vec::new();
    let mut skip = false;
    let deleting = args.iter().any(|a| a == "--delete" || has_short_flag(a, 'd'));
    for arg in args {
        if skip {
            skip = false;
            continue;
        }
        match arg.as_str() {
            "--force" => {
                return refuse(
                    "force-push",
                    "use --force-with-lease, and only on the branch of the step",
                );
            }
            "--tags" | "--follow-tags" => return refuse("tag", "pushing tags is the owner's act"),
            "--all" | "--mirror" | "--branches" => {
                return refuse(
                    "push-all",
                    "push one named branch; this form would also push `main` and local branches",
                );
            }
            "-o" | "--push-option" | "--repo" | "--receive-pack" | "--exec" => skip = true,
            short if has_short_flag(short, 'f') => {
                return refuse(
                    "force-push",
                    "use --force-with-lease, and only on the branch of the step",
                );
            }
            option if option.starts_with('-') => {}
            _ => positional.push(arg.as_str()),
        }
    }
    // The first positional argument is the remote; the rest are refspecs.
    let refspecs: Vec<&str> = positional.iter().skip(1).copied().collect();
    let mut sources = Vec::new();
    if refspecs.is_empty() {
        let Some(branch) = repo.current_branch() else {
            return refuse(
                "push-unnamed",
                "name the branch to push; the current branch could not be read",
            );
        };
        destination(&branch, repo)?;
        sources.push(branch);
    }
    for (index, refspec) in refspecs.iter().enumerate() {
        if *refspec == "tag" || index > 0 && refspecs[index - 1] == "tag" {
            return refuse("tag", "pushing tags is the owner's act");
        }
        if refspec.starts_with('+') {
            return refuse("force-push", "a `+` refspec forces the push; use --force-with-lease");
        }
        let (source, target) = refspec.split_once(':').unwrap_or((refspec, refspec));
        destination(target, repo)?;
        if !source.is_empty() && !deleting {
            local_only(source, repo)?;
            sources.push(source.to_string());
        }
    }
    for source in sources {
        let private = repo.private_paths_unpublished(&source);
        if !private.is_empty() {
            return refuse(
                "private-path",
                format!(
                    "`{source}` has commits that would publish {}, which this clone marks private",
                    private.join(", ")
                ),
            );
        }
    }
    Ok(())
}

fn short_name(reference: &str) -> &str {
    reference.strip_prefix("refs/heads/").unwrap_or(reference)
}

fn destination(target: &str, repo: &dyn Repo) -> Result<(), Refusal> {
    if target.starts_with("refs/tags/") {
        return refuse("tag", "pushing tags is the owner's act");
    }
    if matches!(short_name(target), "main" | "master") {
        return refuse(
            "push-main",
            "`main` changes only through a pull request that the gate passed",
        );
    }
    local_only(target, repo)
}

fn local_only(reference: &str, repo: &dyn Repo) -> Result<(), Refusal> {
    for pattern in repo.local_only() {
        if matches_pattern(&pattern, reference) || matches_pattern(&pattern, short_name(reference))
        {
            return refuse(
                "local-only",
                format!(
                    "`{reference}` is marked local-only in this clone (git config xtask.localonly); the owner decides when it is published"
                ),
            );
        }
    }
    Ok(())
}

/// Commits and pull requests name the owner as their only author. The whole
/// command is read, because a message given on the command line may span
/// lines.
fn attribution(command: &str) -> Result<(), Refusal> {
    let text = command.to_ascii_lowercase();
    if text.contains("co-authored-by") || text.contains("generated with") {
        return refuse(
            "attribution",
            "commits and pull requests here carry no co-author or \"generated with\" line",
        );
    }
    Ok(())
}

fn gh(rest: &[String], command: &str) -> Result<(), Refusal> {
    // The command group and its verb are the first two words that are not
    // options. `-R owner/repo` may come anywhere.
    let mut names = Vec::new();
    let mut skip = false;
    for word in rest {
        if skip {
            skip = false;
        } else if matches!(word.as_str(), "-R" | "--repo" | "--hostname") {
            skip = true;
        } else if !word.starts_with('-') {
            names.push(word.as_str());
        }
        if names.len() == 2 {
            break;
        }
    }
    let group = names.first().copied().unwrap_or("");
    let verb = names.get(1).copied().unwrap_or("");
    let has = |flag: &str| rest.iter().any(|w| w == flag || w.starts_with(&format!("{flag}=")));
    match (group, verb) {
        ("release", "list" | "view" | "download") => Ok(()),
        ("release", _) => {
            refuse("release", "a release is the owner's act, one authorization each time")
        }
        ("pr", "merge") => {
            if has("--admin") {
                return refuse("merge-admin", "--admin bypasses the gate");
            }
            if has("--squash")
                || has("--merge")
                || rest.iter().any(|w| has_short_flag(w, 's') || has_short_flag(w, 'm'))
            {
                return refuse(
                    "merge-method",
                    "merge with --rebase: a squash or a merge commit does not keep the author",
                );
            }
            if !(has("--rebase") || rest.iter().any(|w| has_short_flag(w, 'r'))) {
                return refuse("merge-method", "say --rebase; the repository merges no other way");
            }
            if !has("--auto") {
                return refuse(
                    "merge-now",
                    "merging now, and not when the gate passes (--auto), needs the owner's yes each time",
                );
            }
            Ok(())
        }
        ("pr" | "issue", _) => {
            if has("--add-label") || has("--remove-label") {
                return refuse(
                    "label",
                    "labels are how the owner approves; an agent does not set them",
                );
            }
            attribution(command)
        }
        ("label", "list") => Ok(()),
        ("label", _) => {
            refuse("label", "labels are how the owner approves; an agent does not set them")
        }
        ("repo", "view" | "list" | "clone" | "sync" | "set-default") => Ok(()),
        ("repo", _) => refuse("settings", "repository settings are the owner's"),
        ("secret" | "variable", "list" | "get") => Ok(()),
        ("secret" | "variable", _) => {
            refuse("settings", "repository secrets and variables are the owner's")
        }
        ("auth", "status") => Ok(()),
        ("auth", _) => {
            refuse("identity", "which account is signed in, and its token, are the owner's")
        }
        ("api", _) => {
            let mut method = None;
            let mut writes = false;
            for (index, word) in rest.iter().enumerate() {
                match word.as_str() {
                    "-X" | "--method" => {
                        method = rest.get(index + 1).map(|m| m.to_ascii_uppercase())
                    }
                    "-f" | "-F" | "--field" | "--raw-field" | "--input" => writes = true,
                    other => {
                        let attached =
                            other.strip_prefix("--method=").or_else(|| other.strip_prefix("-X"));
                        if let Some(value) = attached.filter(|value| !value.is_empty()) {
                            method = Some(value.to_ascii_uppercase());
                        }
                    }
                }
            }
            match method.as_deref() {
                Some("GET") => Ok(()),
                None if !writes => Ok(()),
                _ => refuse(
                    "api-write",
                    "a write through the GitHub API; use a `gh` subcommand, or ask the owner",
                ),
            }
        }
        _ => Ok(()),
    }
}

fn cargo(rest: &[String]) -> Result<(), Refusal> {
    // `cargo +toolchain publish` and options before the subcommand.
    let subcommand = rest.iter().find(|w| !w.starts_with('+') && !w.starts_with('-'));
    match subcommand.map(String::as_str) {
        Some("publish" | "yank" | "owner" | "login" | "logout") => refuse(
            "publish",
            "publishing a package is the owner's act, one authorization each time",
        ),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fake {
        branch: Option<&'static str>,
    }

    impl Repo for Fake {
        fn current_branch(&self) -> Option<String> {
            self.branch.map(str::to_string)
        }
        fn local_only(&self) -> Vec<String> {
            vec!["wip-engine".to_string(), "refs/backup/*".to_string()]
        }
        fn private_paths_unpublished(&self, src: &str) -> Vec<String> {
            if src == "has-notes" { vec!["docs/private.md".to_string()] } else { Vec::new() }
        }
    }

    const ON_STEP: Fake = Fake { branch: Some("a5-guard") };
    const ON_MAIN: Fake = Fake { branch: Some("main") };
    const DETACHED: Fake = Fake { branch: None };

    fn rule(command: &str, repo: &Fake) -> Option<&'static str> {
        check(command, repo).err().map(|refusal| refusal.rule)
    }

    #[test]
    fn commands_that_must_be_refused() {
        let cases: &[(&str, &str)] = &[
            // Packages and releases.
            ("cargo publish", "publish"),
            ("cargo publish -p forklite --dry-run", "publish"),
            ("cargo +nightly publish", "publish"),
            ("cargo test && cargo publish", "publish"),
            ("cd python; maturin publish", "publish"),
            ("twine upload dist/*", "publish"),
            ("gh release create v0.2.0 --generate-notes", "release"),
            ("gh -R rzz0/forklite release upload v0.1.1 x.whl", "release"),
            // Tags.
            ("git tag v0.2.0", "tag"),
            ("git tag -a v0.2.0 -m release", "tag"),
            ("git tag -d v0.1.0", "tag"),
            ("git push origin v1 --tags", "tag"),
            ("git push origin tag v0.2.0", "tag"),
            ("git push origin refs/tags/v0.2.0", "tag"),
            // main.
            ("git push origin main", "push-main"),
            ("git -C . push origin main", "push-main"),
            ("git -c user.name=x push origin HEAD:main", "push-main"),
            ("git push origin a5-guard:refs/heads/main", "push-main"),
            ("git push origin :main", "push-main"),
            ("git push origin a5-guard main", "push-main"),
            ("git push --all origin", "push-all"),
            ("git push --mirror", "push-all"),
            // Force.
            ("git push --force origin a5-guard", "force-push"),
            ("git push -f origin a5-guard", "force-push"),
            ("git push -fu origin a5-guard", "force-push"),
            ("git push origin +a5-guard", "force-push"),
            // Hidden behind another program or a quoted string.
            ("sudo git push origin main", "push-main"),
            ("env GIT_TRACE=1 git push origin main", "push-main"),
            ("bash -c \"git push origin main\"", "push-main"),
            ("powershell -Command \"& git push origin main\"", "push-main"),
            ("echo $(git push origin main)", "push-main"),
            ("C:\\Program Files\\Git\\cmd\\git.exe push origin main", "push-main"),
            ("true\ngit push origin main", "push-main"),
            // A redirection hides nothing and adds nothing.
            ("git push origin main 2>&1", "push-main"),
            ("git push origin > push.log main", "push-main"),
            // Branches and paths this clone keeps to itself.
            ("git push -u origin wip-engine", "local-only"),
            ("git push origin wip-engine:preview", "local-only"),
            ("git push origin refs/backup/with-notes", "local-only"),
            ("git push origin has-notes", "private-path"),
            // Merges that go around the gate or lose the author.
            ("gh pr merge 7 --admin --rebase", "merge-admin"),
            ("gh pr merge 7 --squash", "merge-method"),
            ("gh pr merge 7 -s -d", "merge-method"),
            ("gh pr merge 7 --merge --auto", "merge-method"),
            ("gh pr merge 7", "merge-method"),
            ("gh pr merge 7 --rebase", "merge-now"),
            ("gh pr merge 7 -r -d", "merge-now"),
            ("git push origin --delete main", "push-main"),
            // The owner's approval and the owner's settings.
            ("gh pr edit 7 --add-label owner-approved", "label"),
            ("gh label create owner-approved", "label"),
            ("gh repo edit --enable-auto-merge", "settings"),
            ("gh secret set TOKEN", "settings"),
            ("gh api -X PUT repos/rzz0/forklite/branches/main/protection", "api-write"),
            ("gh api repos/rzz0/forklite/rulesets --input ruleset.json", "api-write"),
            ("gh api --method=DELETE repos/rzz0/forklite/git/refs/heads/x", "api-write"),
            ("gh auth token", "identity"),
            ("gh auth switch", "identity"),
            // Cloud.
            ("aws ec2 run-instances --image-id ami-1", "cloud"),
            ("terraform -chdir=infra apply -auto-approve", "cloud"),
            // Attribution.
            (
                "git commit -m \"Fix it\n\nCo-Authored-By: An Assistant <a@example.com>\"",
                "attribution",
            ),
            ("gh pr create --title x --body \"Generated with a tool\"", "attribution"),
        ];
        for (command, expected) in cases {
            assert_eq!(rule(command, &ON_STEP), Some(*expected), "{command}");
        }
    }

    #[test]
    fn a_push_that_names_no_branch_is_judged_by_the_current_one() {
        assert_eq!(rule("git push", &ON_MAIN), Some("push-main"));
        assert_eq!(rule("git push origin", &ON_MAIN), Some("push-main"));
        assert_eq!(rule("git push", &DETACHED), Some("push-unnamed"));
        assert_eq!(rule("git push", &Fake { branch: Some("wip-engine") }), Some("local-only"));
        assert_eq!(rule("git push", &Fake { branch: Some("has-notes") }), Some("private-path"));
        assert_eq!(rule("git push", &ON_STEP), None);
    }

    #[test]
    fn commands_that_must_pass() {
        let cases = [
            "git push -u origin a5-guard",
            "git push --force-with-lease origin a5-guard",
            "git push --force-with-lease=a5-guard:0123abc origin a5-guard",
            "git push origin --delete a5-guard",
            "git push origin HEAD:a5-guard",
            "git push -u origin a5-guard 2>&1 | tail -1",
            "git push origin a5-guard > push.log 2>&1",
            "git push origin a5-guard 2>$null",
            "git status --short",
            "git log --oneline main..HEAD",
            "git fetch origin main",
            "git switch main",
            "git rebase main",
            "git commit -F message.txt",
            "git commit -m \"Pin the toolchain\"",
            "git tag",
            "git tag -l",
            "git tag --list v0.1.*",
            "cargo test --workspace --locked",
            "cargo xtask verify --full",
            "cargo package -p forklite --locked",
            "gh pr create --base main --head a5-guard --title x --body-file body.md",
            "gh pr merge 7 --rebase --auto",
            "gh pr merge 7 --auto -r -d",
            "git push origin --delete has-notes",
            "gh pr view 7 --json state",
            "gh pr checks 7",
            "gh run rerun 123 --failed",
            "gh release list",
            "gh release view v0.1.1",
            "gh api repos/rzz0/forklite/rulesets",
            "gh api -X GET repos/rzz0/forklite/actions/runs -f per_page=5",
            "gh auth status",
            "gh repo view --json name",
            "gh label list",
            "terraform plan",
            "terraform fmt -check",
            "rustup toolchain install",
            "ls target/package",
        ];
        for command in cases {
            assert_eq!(rule(command, &ON_STEP), None, "{command}");
        }
    }

    #[test]
    fn only_what_the_owner_does_with_the_agent_is_asked() {
        let asks = |command: &str| check(command, &ON_STEP).unwrap_err().asks_the_owner();
        assert!(asks("aws s3 ls"));
        assert!(asks("terraform apply"));
        assert!(asks("gh pr merge 7 --rebase"));
        assert!(!asks("cargo publish"));
        assert!(!asks("git push origin main"));
        assert!(!asks("gh pr merge 7 --admin --rebase"));
        assert!(!asks("git tag v1"));
    }

    #[test]
    fn programs_are_named_the_same_with_a_path_or_an_extension() {
        assert_eq!(program("git"), "git");
        assert_eq!(program("/usr/bin/git"), "git");
        assert_eq!(program("C:\\tools\\GH.EXE"), "gh");
        assert_eq!(program("cargo.cmd"), "cargo");
    }
}
