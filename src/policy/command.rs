//! Shell command classification for the policy engine: which `bash` commands
//! are read-only (allowed in plan mode) and which reach the network.
//!
//! Both checks are conservative. "Read-only" is an allowlist: anything the
//! classifier does not understand is treated as mutating. "Network" is a
//! heuristic for rule matching; the OS sandbox is the hard network boundary.

/// Programs that only read the filesystem and print, with no flag that writes.
const READ_ONLY_PROGRAMS: &[&str] = &[
    "ls", "cat", "head", "tail", "wc", "grep", "rg", "find", "tree", "pwd", "file", "stat", "du",
    "df", "which", "echo", "printf", "basename", "dirname", "realpath", "sort", "uniq", "cut",
    "tr", "diff", "cmp", "true", "false", "test", "env", "date", "whoami", "uname", "nl", "less",
    "more", "column", "jq", "fd",
];

/// `git` subcommands that never write the repository or contact a remote.
const READ_ONLY_GIT: &[&str] = &[
    "status",
    "log",
    "diff",
    "show",
    "blame",
    "ls-files",
    "ls-tree",
    "grep",
    "rev-parse",
    "describe",
    "shortlog",
    "cat-file",
    "merge-base",
    "reflog",
];

/// `git branch` flags that write: delete, move, copy, create, force, or change
/// the upstream of a branch.
const MUTATING_BRANCH_FLAGS: &[&str] = &[
    "-d",
    "-D",
    "-m",
    "-M",
    "-c",
    "-C",
    "-f",
    "-u",
    "--delete",
    "--move",
    "--copy",
    "--force",
    "--create-reflog",
    "--set-upstream-to",
    "--unset-upstream",
    "--edit-description",
    "--track",
    "--no-track",
];

/// Flags that turn an otherwise read-only program into a writer or executor.
/// The last field lists the short options that take a value.
const WRITING_FLAGS: &[(&str, &[&str], &str)] = &[
    (
        "find",
        &[
            "-exec", "-execdir", "-ok", "-okdir", "-delete", "-fprint", "-fprint0", "-fprintf",
            "-fls",
        ],
        "",
    ),
    ("sort", &["-o", "--output"], "kStT"),
    ("rg", &["--pre"], ""),
    ("fd", &["-x", "--exec", "-X", "--exec-batch"], "cdeEjSt"),
];

/// Programs and git subcommands treated as network access by `network` rules.
const NETWORK_PROGRAMS: &[&str] = &[
    "curl", "wget", "ssh", "scp", "sftp", "rsync", "nc", "ncat", "netcat", "telnet", "ftp", "gh",
    "http", "https", "ping", "dig", "nslookup", "nmap",
];
const NETWORK_GIT: &[&str] = &["push", "pull", "fetch", "clone", "ls-remote", "remote"];
const NETWORK_INSTALL: &[(&str, &[&str])] = &[
    ("npm", &["install", "i", "ci", "publish", "add"]),
    ("pnpm", &["install", "i", "add", "publish"]),
    ("yarn", &["install", "add", "publish"]),
    ("pip", &["install", "download"]),
    ("pip3", &["install", "download"]),
    (
        "cargo",
        &["install", "publish", "fetch", "update", "search"],
    ),
    ("go", &["get", "install"]),
    ("apt", &["install", "update"]),
    ("apt-get", &["install", "update"]),
    ("brew", &["install", "update"]),
    ("docker", &["pull", "push", "login"]),
];

/// Split a command line into simple commands on `|`, `;`, `&&`, `||`, `&`,
/// and newlines. Quotes are respected so `grep "a|b"` stays one command.
fn segments(command: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut chars = command.chars().peekable();
    while let Some(ch) = chars.next() {
        match quote {
            Some(q) => {
                current.push(ch);
                if ch == q {
                    quote = None;
                } else if ch == '\\'
                    && q == '"'
                    && let Some(next) = chars.next()
                {
                    current.push(next);
                }
            }
            None => match ch {
                '\'' | '"' => {
                    quote = Some(ch);
                    current.push(ch);
                }
                '\\' => {
                    current.push(ch);
                    if let Some(next) = chars.next() {
                        current.push(next);
                    }
                }
                '|' | ';' | '&' | '\n' => {
                    if !current.trim().is_empty() {
                        out.push(current.trim().to_string());
                    }
                    current.clear();
                    // Collapse `||` and `&&`.
                    if matches!(chars.peek(), Some('|') | Some('&')) {
                        chars.next();
                    }
                }
                _ => current.push(ch),
            },
        }
    }
    if !current.trim().is_empty() {
        out.push(current.trim().to_string());
    }
    out
}

/// Whitespace words of one simple command with surrounding quotes removed.
fn words(segment: &str) -> Vec<String> {
    segment
        .split_whitespace()
        .map(|word| word.trim_matches(|c| c == '"' || c == '\'').to_string())
        .collect()
}

/// The program and arguments after leading `VAR=value` assignments.
fn program(words: &[String]) -> Option<(&str, &[String])> {
    let start = words
        .iter()
        .position(|word| !word.contains('=') || word.starts_with('-'))?;
    let name = words[start]
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(&words[start]);
    Some((name, &words[start + 1..]))
}

/// The git subcommand, skipping global options such as `-C dir` or `--no-pager`.
fn git_subcommand(args: &[String]) -> Option<&str> {
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if matches!(arg.as_str(), "-C" | "-c" | "--git-dir" | "--work-tree") {
            iter.next();
            continue;
        }
        if arg.starts_with('-') {
            continue;
        }
        return Some(arg.as_str());
    }
    None
}

/// `gh` subcommands that only read: `pr view|list|diff|checks`,
/// `issue view|list`, and an `api` request that is not a write.
fn gh_reads(args: &[String]) -> bool {
    let Some((group, rest)) = args.split_first() else {
        return false;
    };
    match group.as_str() {
        "pr" => rest
            .first()
            .is_some_and(|op| matches!(op.as_str(), "view" | "list" | "diff" | "checks")),
        "issue" => rest
            .first()
            .is_some_and(|op| matches!(op.as_str(), "view" | "list")),
        "api" => gh_api_reads(rest),
        _ => false,
    }
}

/// `gh api` reads unless it names a method other than GET or sends a body.
fn gh_api_reads(args: &[String]) -> bool {
    let mut index = 0;
    while let Some(arg) = args.get(index) {
        match arg.as_str() {
            "-f" | "-F" | "--field" | "--raw-field" | "--input" => return false,
            "-X" | "--method" => {
                let Some(method) = args.get(index + 1) else {
                    return false;
                };
                if !method.eq_ignore_ascii_case("GET") {
                    return false;
                }
                index += 2;
                continue;
            }
            other => {
                let method = other.strip_prefix("--method=");
                if let Some(method) = method {
                    if !method.eq_ignore_ascii_case("GET") {
                        return false;
                    }
                } else if other.starts_with("-f")
                    || other.starts_with("-F")
                    || other.starts_with("--field=")
                    || other.starts_with("--raw-field=")
                {
                    return false;
                }
            }
        }
        index += 1;
    }
    true
}

/// `git branch` and `git worktree` are read-only only in their listing form:
/// no branch name to create, and no flag that moves, deletes, or re-points one.
fn git_lists(args: &[String], sub: &str) -> bool {
    let start = args
        .iter()
        .position(|arg| arg == sub)
        .map_or(0, |position| position + 1);
    let rest = &args[start..];
    match sub {
        "worktree" => rest.first().is_some_and(|op| op == "list"),
        "branch" => {
            let listed = rest.iter().any(|arg| arg == "--list");
            !selects(rest, MUTATING_BRANCH_FLAGS, "")
                && (listed || rest.iter().all(|arg| arg.starts_with('-')))
        }
        _ => false,
    }
}

/// Flags that make `curl` write a file, upload one, or send a request body.
const CURL_WRITING_FLAGS: &[&str] = &[
    "-X",
    "--request",
    "-d",
    "--data",
    "--data-raw",
    "--data-binary",
    "--data-urlencode",
    "--json",
    "-T",
    "--upload-file",
    "-o",
    "--output",
    "--output-dir",
    "--create-dirs",
    "-O",
    "--remote-name",
    "--remote-name-all",
    "-F",
    "--form",
    "-c",
    "--cookie-jar",
    "-D",
    "--dump-header",
    "-K",
    "--config",
];

/// Flags that make `wget` write a file or send a request body.
const WGET_WRITING_FLAGS: &[&str] = &[
    "-O",
    "--output-document",
    "-o",
    "--output-file",
    "-a",
    "--append-output",
    "-P",
    "--directory-prefix",
    "--post-data",
    "--post-file",
    "--body-data",
    "--body-file",
];

fn curl_reads(args: &[String]) -> bool {
    !selects(args, CURL_WRITING_FLAGS, "AbCeEHmPQrtuUwxyYz")
}

fn wget_reads(args: &[String]) -> bool {
    !selects(args, WGET_WRITING_FLAGS, "ABDeiIlQRtTUwX")
}

/// True when every simple command in `command` is on the read-only allowlist
/// and nothing redirects output, substitutes commands, or spawns a subshell.
pub fn is_read_only(command: &str) -> bool {
    classify_read_only(command, false)
}

/// Read-only for the loop guard, which exempts inspection from its
/// unproductive-call budget: like [`is_read_only`], but also accepts the
/// remote and repository reads that plan mode keeps out of its allowlist —
/// `curl`/`wget` without a writing flag, `gh pr/issue/api` reads, and
/// `git branch`/`git worktree` listings. A distinct `curl` GET or
/// `git show HEAD~3:file` is exploration, not a loop.
pub fn reads_only(command: &str) -> bool {
    classify_read_only(command, true)
}

fn classify_read_only(command: &str, remote_reads: bool) -> bool {
    let trimmed = command.trim();
    if trimmed.is_empty() {
        return false;
    }
    // Redirection, substitution, and subshells can write or execute anything.
    if outside_quotes(trimmed)
        .chars()
        .any(|c| matches!(c, '>' | '<' | '`' | '(' | ')' | '{' | '}'))
        || trimmed.contains("$(")
    {
        return false;
    }
    segments(trimmed).iter().all(|segment| {
        let words = words(segment);
        let Some((name, args)) = program(&words) else {
            return false;
        };
        if words[0].contains('=') {
            // `VAR=value cmd` changes the environment of what runs.
            return false;
        }
        if name == "git" {
            return git_subcommand(args).is_some_and(|sub| {
                (READ_ONLY_GIT.contains(&sub) && (sub != "reflog" || reflog_is_read_only(args)))
                    || (remote_reads && git_lists(args, sub))
            }) && !args
                .iter()
                .any(|a| a == "--output" || a.starts_with("--output="));
        }
        if name == "env" && !args.is_empty() {
            // `env cmd` runs another program.
            return false;
        }
        if remote_reads {
            match name {
                "curl" => return curl_reads(args),
                "wget" => return wget_reads(args),
                "gh" => return gh_reads(args),
                _ => {}
            }
        }
        if !READ_ONLY_PROGRAMS.contains(&name) {
            return false;
        }
        if let Some((_, flags, with_value)) = WRITING_FLAGS.iter().find(|(p, ..)| *p == name) {
            // `find` parses expressions after its path list; its `--` is not
            // a general end-of-options marker. The getopt-style readers can
            // safely treat a leading `--` as an explicit operand boundary.
            let options = match name {
                "sort" => sort_options(args),
                "fd" | "rg" if args.first().is_some_and(|arg| arg == "--") => &[],
                _ => args,
            };
            return !selects(options, flags, with_value);
        }
        true
    })
}

/// Sort's operands after a real `--` are filenames, even when their names
/// begin with `-`. A `--` supplied as the value of an option is not the
/// terminator. For unfamiliar options, keep the conservative scan.
fn sort_options(args: &[String]) -> &[String] {
    const NO_VALUE_SHORT: &str = "bdfghiMnRrVcCmsuz";
    const NO_VALUE_LONG: &[&str] = &[
        "--ignore-leading-blanks",
        "--dictionary-order",
        "--ignore-case",
        "--general-numeric-sort",
        "--human-numeric-sort",
        "--ignore-nonprinting",
        "--month-sort",
        "--numeric-sort",
        "--random-sort",
        "--reverse",
        "--version-sort",
        "--check",
        "--debug",
        "--merge",
        "--stable",
        "--unique",
        "--zero-terminated",
        "--help",
        "--version",
    ];
    let mut takes_value = false;
    for (index, arg) in args.iter().enumerate() {
        if takes_value {
            takes_value = false;
            continue;
        }
        if arg == "--" {
            return &args[..index];
        }
        if arg.starts_with("--") {
            takes_value = !arg.contains('=') && !NO_VALUE_LONG.contains(&arg.as_str());
        } else if let Some(cluster) = arg.strip_prefix('-') {
            let mut flags = cluster.chars().peekable();
            while let Some(flag) = flags.next() {
                if "kStTo".contains(flag) {
                    takes_value = flags.peek().is_none();
                    break;
                }
                if !NO_VALUE_SHORT.contains(flag) {
                    takes_value = true;
                    break;
                }
            }
        }
    }
    args
}

/// Whether `arg` selects `flag`, including an attached short-option value
/// (`sort -oFILE`) and the `--flag=value` form.
fn flag_matches(arg: &str, flag: &str) -> bool {
    arg == flag
        || arg.starts_with(&format!("{flag}="))
        || (flag.starts_with('-')
            && !flag.starts_with("--")
            && arg.len() > flag.len()
            && arg.starts_with(flag))
}

/// Whether `arg` is a cluster of short options that includes `flag`
/// (`sort -ro out`). `with_value` lists the program's options that take a
/// value: whatever follows one of those is its value, not more options.
fn cluster_has(arg: &str, flag: &str, with_value: &str) -> bool {
    let (Some(cluster), Some(flag)) = (arg.strip_prefix('-'), flag.strip_prefix('-')) else {
        return false;
    };
    if cluster.starts_with('-') || flag.chars().count() != 1 {
        return false;
    }
    for option in cluster.chars() {
        if flag.starts_with(option) {
            return true;
        }
        if !option.is_ascii_alphabetic() || with_value.contains(option) {
            return false;
        }
    }
    false
}

/// Whether any argument selects one of `flags`, alone or in a cluster.
fn selects(args: &[String], flags: &[&str], with_value: &str) -> bool {
    args.iter().any(|arg| {
        flags
            .iter()
            .any(|flag| flag_matches(arg, flag) || cluster_has(arg, flag, with_value))
    })
}

/// `git reflog` is read-only only for `show` (or no action). `expire`,
/// `delete`, and `drop` rewrite the recovery log.
fn reflog_is_read_only(args: &[String]) -> bool {
    let Some(position) = args.iter().position(|arg| arg == "reflog") else {
        return false;
    };
    args.iter()
        .skip(position + 1)
        .find(|arg| !arg.starts_with('-'))
        .is_none_or(|action| action == "show")
}

/// True when some simple command in `command` is a known network client, a
/// remote git operation, or a package install/publish.
pub fn touches_network(command: &str) -> bool {
    segments(command).iter().any(|segment| {
        let words = words(segment);
        let Some((name, args)) = program(&words) else {
            return false;
        };
        // `bash -c 'curl ...'`, `cmd /c curl ...`, and
        // `powershell -Command 'curl ...'` are opaque to a word-level scan;
        // classify their payload instead of silently missing the network.
        if let Some(inner) = wrapper_payload(name, args) {
            return touches_network(&inner);
        }
        if NETWORK_PROGRAMS.contains(&name) {
            return true;
        }
        if name == "git" {
            return git_subcommand(args).is_some_and(|sub| NETWORK_GIT.contains(&sub));
        }
        if let Some((_, subs)) = NETWORK_INSTALL.iter().find(|(p, _)| *p == name) {
            return args
                .iter()
                .find(|a| !a.starts_with('-'))
                .is_some_and(|sub| subs.contains(&sub.as_str()));
        }
        false
    })
}

/// The string a shell wrapper would run, if this simple command is one.
fn wrapper_payload(name: &str, args: &[String]) -> Option<String> {
    let (index, join_rest) = match name {
        // PowerShell and cmd may be invoked with a full path; `program`
        // already reduced the basename. Flags are case-insensitive.
        "bash" | "sh" | "zsh" | "dash" => (
            args.iter().position(|arg| arg == "-c" || arg == "-lc")? + 1,
            false,
        ),
        "cmd" | "cmd.exe" => (
            args.iter()
                .position(|arg| arg.eq_ignore_ascii_case("/c") || arg.eq_ignore_ascii_case("/k"))?
                + 1,
            true,
        ),
        "powershell" | "powershell.exe" | "pwsh" | "pwsh.exe" => (
            args.iter().position(|arg| {
                arg.eq_ignore_ascii_case("-Command")
                    || arg.eq_ignore_ascii_case("-c")
                    || arg.eq_ignore_ascii_case("-File")
            })? + 1,
            true,
        ),
        _ => return None,
    };
    let rest = args.get(index..)?;
    if rest.is_empty() {
        return None;
    }
    Some(if join_rest {
        rest.join(" ")
    } else {
        rest[0].clone()
    })
}

/// The command with quoted spans blanked, so metacharacters inside quotes
/// (`grep "a>b"`) are not mistaken for redirection.
fn outside_quotes(command: &str) -> String {
    let mut out = String::with_capacity(command.len());
    let mut quote: Option<char> = None;
    for ch in command.chars() {
        match quote {
            Some(q) if ch == q => {
                quote = None;
                out.push(' ');
            }
            Some(_) => out.push(' '),
            None if ch == '\'' || ch == '"' => {
                quote = Some(ch);
                out.push(' ');
            }
            None => out.push(ch),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_only_commands_are_recognized() {
        for command in [
            "ls -la",
            "git status",
            "git -C sub log --oneline -5",
            "git diff HEAD~1 | head -50",
            "rg 'fn main' src && wc -l src/main.rs",
            "grep \"a>b\" file.txt",
            "find . -name '*.rs'",
            "git reflog",
            "git reflog show --date=iso",
        ] {
            assert!(is_read_only(command), "{command}");
        }
    }

    #[test]
    fn mutating_commands_are_not_read_only() {
        for command in [
            "git commit -m x",
            "git push origin main",
            "rm -rf target",
            "echo hi > file",
            "cat a >> b",
            "find . -delete",
            "find . -exec rm {} ;",
            "ls; touch x",
            "ls && cargo build",
            "echo $(rm x)",
            "echo `rm x`",
            "FOO=1 make",
            "env rm x",
            "sort -o out in",
            "sort -oout in",
            "sort -o/tmp/out in",
            "git reflog expire --expire=now --all",
            "git reflog delete HEAD@{1}",
            "(cd x && ls)",
            "",
        ] {
            assert!(!is_read_only(command), "{command}");
        }
    }

    #[test]
    fn inspection_commands_are_read_only_for_the_loop_guard() {
        for command in [
            "curl -s https://example.com/report",
            "curl -sS -H 'Accept: text/plain' https://example.com/a",
            "curl --compressed https://example.com",
            "wget -q https://example.com",
            "git show HEAD~3:src/main.rs",
            "git -C sub show HEAD:src/main.rs",
            "git blame src/main.rs",
            "git ls-files",
            "git rev-parse HEAD",
            "git grep todo",
            "git branch",
            "git branch -a -v",
            "git branch --list 'feat*'",
            "git worktree list",
            "gh pr view 12",
            "gh pr list",
            "gh pr diff 12",
            "gh pr checks",
            "gh issue view 7",
            "gh issue list",
            "gh api repos/owner/repo",
            "gh api -X GET repos/owner/repo",
            "gh api --method=GET repos/owner/repo",
            "curl -s https://example.com | head -20",
        ] {
            assert!(reads_only(command), "{command}");
        }
    }

    #[test]
    fn writing_remote_commands_are_not_read_only() {
        for command in [
            "curl -X POST https://example.com",
            "curl -d a=b https://example.com",
            "curl --data-binary @f https://example.com",
            "curl -T report.txt https://example.com",
            "curl -o out.txt https://example.com",
            "curl -O https://example.com/a.txt",
            "curl -F file=@a.png https://example.com",
            "wget -O out.txt https://example.com/a",
            "wget --post-data=a=b https://example.com",
            "gh pr create",
            "gh pr comment 12",
            "gh api -X POST repos/owner/repo",
            "gh api -f title=x repos/owner/repo",
            "gh api --input body.json repos/owner/repo",
            "git branch new-branch",
            "git branch -D old",
            "git branch --move a b",
            "git worktree add ../x",
            "git push",
            "git show HEAD:file > out.txt",
        ] {
            assert!(!reads_only(command), "{command}");
        }
    }

    #[test]
    fn plan_mode_read_only_stays_strict() {
        // Remote reads are not plan-mode read-only: they reach the network.
        for command in [
            "curl -s https://example.com",
            "wget -q https://example.com",
            "gh pr list",
            "git branch",
        ] {
            assert!(!is_read_only(command), "{command}");
            assert!(reads_only(command), "{command}");
        }
    }

    #[test]
    fn network_commands_are_detected() {
        assert!(touches_network("curl https://example.com"));
        assert!(touches_network("cd x && git push origin main"));
        assert!(touches_network("npm install left-pad"));
        assert!(touches_network("/usr/bin/wget x"));
        // Windows launchers and nested POSIX shells must not hide a network
        // client from the classifier.
        assert!(touches_network(r#"cmd /c curl https://example.com"#));
        assert!(touches_network(
            r#"powershell -NoProfile -Command "curl https://example.com""#
        ));
        assert!(touches_network(r#"bash -c "wget https://example.com/a""#));
        assert!(!touches_network(r#"powershell -Command "git status""#));
        assert!(!touches_network("git status"));
        assert!(!touches_network("cargo test"));
        assert!(!touches_network("echo curl"));
    }

    #[test]
    fn a_writing_flag_inside_a_cluster_is_seen() {
        for writes in [
            "sort -ro out in",
            "sort -uno out in",
            "fd -Hx rm",
            "fd -HIX rm",
            "curl -sSo out https://example.com",
            "curl -sLO https://example.com/a",
            "wget -qO out https://example.com",
            "git branch -vD topic",
        ] {
            assert!(!is_read_only(writes), "{writes}");
            assert!(!classify_read_only(writes, true), "{writes}");
        }
        for reads in [
            "sort -rn in",
            "sort -to -k2 in",
            "fd -Hetxt",
            "sort -k2,2n in",
        ] {
            assert!(is_read_only(reads), "{reads}");
        }
        assert!(classify_read_only("curl -sSfL https://example.com", true));
        assert!(classify_read_only(
            "curl -sHAccept:json https://example.com",
            true
        ));
    }
    #[test]
    fn clustered_write_flags_do_not_treat_explicit_filename_operands_as_options() {
        for command in [
            "sort -- -report.txt",
            "sort -r -- -folder.txt",
            "sort --reverse -- -folder.txt",
            "sort -k 1 -- -report.txt",
            "sort -k1 -- -report.txt",
            "fd -- -ax.txt",
        ] {
            assert!(is_read_only(command), "{command}");
            assert!(reads_only(command), "{command}");
        }
        // Real options before the marker must still count, including those
        // after an attached/separate option argument.
        assert!(!is_read_only("sort -ro report.txt -- input.txt"));
        assert!(!is_read_only("sort -k 1 -ro report.txt -- input.txt"));
        assert!(!is_read_only("sort -t : -o report.txt -- input.txt"));
    }
}
