//! What a `bash` command does, in terms of the native tools.
//!
//! Models trained on shell-first harnesses read, search, and edit files
//! through `bash`. The harness cannot stop that without fighting the model,
//! so it reads the command instead: [`classify`] names the native tools a
//! command only duplicates (recorded on the result and used for a short
//! note), and [`plain_reads`] lists the files a plain `cat`, `head`, `tail`,
//! or `sed -n` printed whole or in a known range, so the read-before-edit
//! guard can credit them like a `read`.
//!
//! This is a small, conservative reader, not a shell parser. Anything it does
//! not understand (substitution, subshells, braces, unknown programs) has no
//! native equivalent and credits nothing.

use std::path::PathBuf;

/// A native tool whose job a command only did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Native {
    Read,
    Grep,
    Glob,
    Write,
    Edit,
}

impl Native {
    pub fn tool(self) -> &'static str {
        match self {
            Native::Read => "read",
            Native::Grep => "grep",
            Native::Glob => "glob",
            Native::Write => "write",
            Native::Edit => "edit",
        }
    }

    /// What the native tool gives that the command did not.
    pub fn reason(self) -> &'static str {
        match self {
            Native::Read => "read numbers lines and stays within the result budget",
            Native::Grep => "grep is gitignore-aware and capped",
            Native::Glob => "glob lists files without walking build output",
            Native::Write => "write is atomic, formatted, and undoable",
            Native::Edit => "edit is exact, formatted, and undoable",
        }
    }
}

/// Which lines of a file a plain read printed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lines {
    All,
    Head(usize),
    Tail(usize),
    From(usize),
    Range(usize, usize),
}

impl Lines {
    /// The 1-based inclusive range printed from a file of `total` lines, or
    /// `None` when nothing was printed.
    pub fn resolve(self, total: usize) -> Option<(usize, usize)> {
        if total == 0 {
            return None;
        }
        let (start, end) = match self {
            Lines::All => (1, total),
            Lines::Head(count) => (1, count.min(total)),
            Lines::Tail(count) => (total.saturating_sub(count).saturating_add(1), total),
            Lines::From(start) => (start.max(1), total),
            Lines::Range(start, end) => (start.max(1), end.min(total)),
        };
        (start <= end && start <= total).then_some((start, end))
    }
}

/// A file a command printed, relative to the command's working directory
/// unless absolute.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlainRead {
    pub path: PathBuf,
    pub lines: Lines,
}

/// The native tools `command` only duplicates, in first-use order. Empty
/// when any part of it does something no native tool does (build, test,
/// git, an unknown program) or when it cannot be read.
pub fn classify(command: &str) -> Vec<Native> {
    let Some(pipelines) = parse(command) else {
        return Vec::new();
    };
    let mut natives = Vec::new();
    for pipeline in &pipelines {
        match pipeline_kind(pipeline, command) {
            Kind::Glue => {}
            Kind::Native(native) => {
                if !natives.contains(&native) {
                    natives.push(native);
                }
            }
            Kind::Filter | Kind::Other => return Vec::new(),
        }
    }
    natives
}

/// Files printed whole or in a known range by a command that does nothing
/// else: every part is a plain read, another read-only native equivalent
/// (`grep`, `find`), or glue (`cd`, `echo`, `ls`). A pipe after a read
/// filters what the model saw, so a piped read credits nothing; so does any
/// command that also runs something else, which could change the file after
/// it was printed.
pub fn plain_reads(command: &str) -> Vec<PlainRead> {
    let Some(pipelines) = parse(command) else {
        return Vec::new();
    };
    let mut reads = Vec::new();
    let mut dir = PathBuf::new();
    let mut stack: Vec<PathBuf> = Vec::new();
    for pipeline in &pipelines {
        let kind = pipeline_kind(pipeline, command);
        if let [stage] = pipeline.as_slice()
            && let Some((program, args)) = program(&stage.words)
        {
            if matches!(program, "cd" | "pushd" | "popd") {
                match (program, args) {
                    ("cd", [target]) if plain_path(target) => dir.push(target),
                    ("pushd", [target]) if plain_path(target) => {
                        stack.push(dir.clone());
                        dir.push(target);
                    }
                    ("popd", []) => match stack.pop() {
                        Some(previous) => dir = previous,
                        None => return Vec::new(),
                    },
                    _ => return Vec::new(),
                }
                continue;
            }
            if kind == Kind::Native(Native::Read) {
                match stage_reads(program, args) {
                    Some(found) => {
                        reads.extend(found.into_iter().map(|(path, lines)| PlainRead {
                            path: dir.join(path),
                            lines,
                        }));
                        continue;
                    }
                    None => return Vec::new(),
                }
            }
        }
        match kind {
            Kind::Glue | Kind::Native(Native::Grep | Native::Glob) => {}
            Kind::Native(Native::Read) => {}
            _ => return Vec::new(),
        }
    }
    reads
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// Changes nothing and prints nothing worth a tool: `cd`, `echo`, `ls`.
    Glue,
    Native(Native),
    /// A text filter that is only meaningful after a pipe.
    Filter,
    Other,
}

/// One simple command: its words, the files its stdout is redirected to,
/// and whether its stdin is a here-document or here-string.
#[derive(Debug, Default, Clone)]
struct Stage {
    words: Vec<String>,
    outputs: Vec<String>,
    stdin_text: bool,
    stdin_file: bool,
}

type Pipeline = Vec<Stage>;

#[derive(Debug, Clone, Copy)]
enum Redirect {
    Out,
    Err,
    In,
    Text,
}

/// Split a command into pipelines (at `&&`, `||`, `;`, `&`, newlines) of
/// stages (at `|`). Here-document bodies are dropped. `None` for anything
/// that runs code this reader cannot see: `$(...)`, backticks, subshells,
/// and brace groups.
fn parse(command: &str) -> Option<Vec<Pipeline>> {
    let text = crate::agent::limits::strip_heredocs(command);
    let mut pipelines: Vec<Pipeline> = Vec::new();
    let mut pipeline: Pipeline = Vec::new();
    let mut stage = Stage::default();
    let mut word = String::new();
    let mut started = false;
    let mut pending: Option<Redirect> = None;
    let mut quote: Option<char> = None;
    let mut chars = text.chars().peekable();

    fn finish_word(
        word: &mut String,
        started: &mut bool,
        pending: &mut Option<Redirect>,
        stage: &mut Stage,
    ) {
        if word.is_empty() && !*started {
            return;
        }
        let done = std::mem::take(word);
        *started = false;
        match pending.take() {
            Some(Redirect::Out) => stage.outputs.push(done),
            Some(Redirect::Err) => {}
            Some(Redirect::In) => stage.stdin_file = true,
            Some(Redirect::Text) => stage.stdin_text = true,
            None => stage.words.push(done),
        }
    }
    fn finish_stage(stage: &mut Stage, pipeline: &mut Pipeline) {
        if !stage.words.is_empty() || !stage.outputs.is_empty() {
            pipeline.push(std::mem::take(stage));
        } else {
            *stage = Stage::default();
        }
    }
    fn finish_pipeline(pipeline: &mut Pipeline, pipelines: &mut Vec<Pipeline>) {
        if !pipeline.is_empty() {
            pipelines.push(std::mem::take(pipeline));
        }
    }

    while let Some(ch) = chars.next() {
        if let Some(open) = quote {
            if ch == open {
                quote = None;
            } else if open == '"' && ch == '\\' {
                if let Some(next) = chars.next() {
                    word.push(next);
                }
            } else if open == '"' && (ch == '`' || (ch == '$' && chars.peek() == Some(&'('))) {
                return None;
            } else {
                word.push(ch);
            }
            continue;
        }
        match ch {
            '\'' | '"' => {
                quote = Some(ch);
                started = true;
            }
            '\\' => {
                if let Some(next) = chars.next()
                    && next != '\n'
                {
                    word.push(next);
                }
            }
            '`' | '(' | ')' | '{' | '}' => return None,
            '$' if chars.peek() == Some(&'(') => return None,
            ' ' | '\t' => finish_word(&mut word, &mut started, &mut pending, &mut stage),
            '\n' | ';' => {
                finish_word(&mut word, &mut started, &mut pending, &mut stage);
                finish_stage(&mut stage, &mut pipeline);
                finish_pipeline(&mut pipeline, &mut pipelines);
            }
            '&' => {
                finish_word(&mut word, &mut started, &mut pending, &mut stage);
                match chars.peek() {
                    Some('>') => {
                        chars.next();
                        if chars.peek() == Some(&'>') {
                            chars.next();
                        }
                        pending = Some(Redirect::Out);
                    }
                    Some('&') => {
                        chars.next();
                        finish_stage(&mut stage, &mut pipeline);
                        finish_pipeline(&mut pipeline, &mut pipelines);
                    }
                    _ => {
                        finish_stage(&mut stage, &mut pipeline);
                        finish_pipeline(&mut pipeline, &mut pipelines);
                    }
                }
            }
            '|' => {
                finish_word(&mut word, &mut started, &mut pending, &mut stage);
                finish_stage(&mut stage, &mut pipeline);
                match chars.peek() {
                    Some('|') => {
                        chars.next();
                        finish_pipeline(&mut pipeline, &mut pipelines);
                    }
                    Some('&') => {
                        chars.next();
                    }
                    _ => {}
                }
            }
            '>' => {
                // `2>` names stderr; a bare or `1>` redirect names stdout.
                let fd = if !word.is_empty() && word.chars().all(|c| c.is_ascii_digit()) {
                    Some(std::mem::take(&mut word))
                } else {
                    finish_word(&mut word, &mut started, &mut pending, &mut stage);
                    None
                };
                if matches!(chars.peek(), Some('>') | Some('|')) {
                    chars.next();
                }
                if chars.peek() == Some(&'&') {
                    chars.next();
                    let mut duplicates = false;
                    while chars
                        .peek()
                        .is_some_and(|next| next.is_ascii_digit() || *next == '-')
                    {
                        chars.next();
                        duplicates = true;
                    }
                    if duplicates {
                        // `2>&1`: a duplication, no file.
                        continue;
                    }
                    // `>&file` writes stdout and stderr to a file.
                }
                pending = Some(match fd.as_deref() {
                    None | Some("1") => Redirect::Out,
                    Some(_) => Redirect::Err,
                });
            }
            '<' => {
                if !word.is_empty() && word.chars().all(|c| c.is_ascii_digit()) {
                    word.clear();
                } else {
                    finish_word(&mut word, &mut started, &mut pending, &mut stage);
                }
                if chars.peek() == Some(&'<') {
                    chars.next();
                    // `<<<` (here-string) or `<<-` (tab-stripped heredoc).
                    if matches!(chars.peek(), Some('<') | Some('-')) {
                        chars.next();
                    }
                    pending = Some(Redirect::Text);
                } else {
                    pending = Some(Redirect::In);
                }
            }
            other => word.push(other),
        }
    }
    if quote.is_some() {
        return None;
    }
    finish_word(&mut word, &mut started, &mut pending, &mut stage);
    finish_stage(&mut stage, &mut pipeline);
    finish_pipeline(&mut pipeline, &mut pipelines);
    Some(pipelines)
}

/// The program and its arguments, skipping `VAR=value` prefixes.
fn program(words: &[String]) -> Option<(&str, &[String])> {
    let start = words
        .iter()
        .position(|word| !word.contains('=') || word.starts_with('-'))?;
    let name = words[start].rsplit('/').next().unwrap_or(&words[start]);
    Some((name, &words[start + 1..]))
}

const GLUE: &[&str] = &[
    "cd", "pushd", "popd", "pwd", "true", ":", "export", "set", "echo", "printf", "ls", "clear",
    "which", "wc", "file", "stat",
];
const PAGERS: &[&str] = &["cat", "nl", "bat", "batcat", "less", "more", "head", "tail"];
const SEARCHERS: &[&str] = &["grep", "egrep", "fgrep", "rg", "ag", "ack"];
const FILTERS: &[&str] = &[
    "head", "tail", "grep", "egrep", "fgrep", "rg", "sort", "uniq", "wc", "cut", "tr", "awk",
    "sed", "nl", "column", "less", "more", "cat", "jq",
];
const INTERPRETERS: &[&str] = &[
    "python", "python3", "node", "ruby", "perl", "deno", "bun", "php",
];
/// Calls that mean an interpreter one-liner writes a file.
const WRITE_MARKERS: &[&str] = &[
    ".write(",
    "write_text(",
    "write_bytes(",
    "writeFileSync",
    "writeFile(",
    "File.write",
    "file_put_contents",
];

/// Positional arguments, skipping flags and the values of `value_flags`.
fn positionals<'a>(args: &'a [String], value_flags: &[&str]) -> Vec<&'a str> {
    let mut out = Vec::new();
    let mut literal = false;
    let mut skip = false;
    for arg in args {
        if skip {
            skip = false;
            continue;
        }
        if !literal && arg == "--" {
            literal = true;
            continue;
        }
        if !literal && arg.starts_with('-') && arg.len() > 1 {
            if value_flags.contains(&arg.as_str()) {
                skip = true;
            }
            continue;
        }
        out.push(arg.as_str());
    }
    out
}

fn sed_in_place(args: &[String]) -> bool {
    args.iter().any(|arg| {
        arg == "--in-place"
            || arg.starts_with("--in-place=")
            || (arg.starts_with('-')
                && !arg.starts_with("--")
                && arg[1..].chars().all(|c| c.is_ascii_alphabetic())
                && arg.contains('i'))
            || arg.starts_with("-i")
    })
}

fn perl_in_place(args: &[String]) -> bool {
    args.iter()
        .any(|arg| arg.starts_with('-') && !arg.starts_with("--") && arg[1..].contains('i'))
}

/// Kind of a pipeline's first stage, on its own.
fn stage_kind(stage: &Stage, raw: &str) -> Kind {
    let Some((name, args)) = program(&stage.words) else {
        return Kind::Other;
    };
    let writes_output = !stage.outputs.is_empty();
    if name == "git" {
        return if !writes_output && args.first().is_some_and(|sub| sub == "grep") {
            Kind::Native(Native::Grep)
        } else {
            Kind::Other
        };
    }
    if writes_output {
        // `cat <<EOF > f`, `echo x > f`, `printf ... > f`: a file body.
        let body = match name {
            "echo" | "printf" => true,
            "cat" => positionals(args, &[]).is_empty() && !stage.stdin_file,
            _ => false,
        };
        return if body {
            Kind::Native(Native::Write)
        } else {
            Kind::Other
        };
    }
    match name {
        "sed" => {
            let files = positionals(args, &["-e", "-f", "--expression", "--file"]);
            if sed_in_place(args) {
                return Kind::Native(Native::Edit);
            }
            let has_script_flag = args.iter().any(|arg| arg == "-e" || arg == "-f");
            let file_count = files.len().saturating_sub(usize::from(!has_script_flag));
            if args.iter().any(|arg| arg == "-n") && file_count > 0 {
                Kind::Native(Native::Read)
            } else {
                Kind::Filter
            }
        }
        "perl" if perl_in_place(args) => Kind::Native(Native::Edit),
        name if INTERPRETERS.contains(&name) => {
            let inline = args
                .iter()
                .any(|arg| matches!(arg.as_str(), "-c" | "-e" | "-"))
                || stage.stdin_text;
            if inline && WRITE_MARKERS.iter().any(|marker| raw.contains(marker)) {
                Kind::Native(Native::Edit)
            } else {
                Kind::Other
            }
        }
        name if PAGERS.contains(&name) => {
            let files = positionals(args, &["-n", "-c", "--lines", "--bytes"]);
            if !files.is_empty() && !stage.stdin_text {
                Kind::Native(Native::Read)
            } else {
                Kind::Filter
            }
        }
        name if SEARCHERS.contains(&name) => Kind::Native(Native::Grep),
        "find" => {
            let acts = args.iter().any(|arg| {
                matches!(
                    arg.as_str(),
                    "-exec" | "-execdir" | "-ok" | "-okdir" | "-delete" | "-fprint" | "-fls"
                )
            });
            if acts {
                Kind::Other
            } else {
                Kind::Native(Native::Glob)
            }
        }
        "fd" | "fdfind" | "tree" => Kind::Native(Native::Glob),
        name if GLUE.contains(&name) => Kind::Glue,
        name if FILTERS.contains(&name) => Kind::Filter,
        _ => Kind::Other,
    }
}

fn pipeline_kind(pipeline: &Pipeline, raw: &str) -> Kind {
    let Some((first, rest)) = pipeline.split_first() else {
        return Kind::Glue;
    };
    let head = stage_kind(first, raw);
    if rest.is_empty() {
        return head;
    }
    // `cat <<EOF | tee f`, `echo x | sudo tee f`: a file body.
    let body_source = program(&first.words).is_some_and(|(name, args)| match name {
        "echo" | "printf" => true,
        "cat" => positionals(args, &[]).is_empty(),
        _ => false,
    }) && first.outputs.is_empty();
    if body_source
        && let [last] = rest
        && let Some((name, args)) = program(&last.words)
    {
        let (name, args) = if name == "sudo" {
            match program(args) {
                Some(inner) => inner,
                None => return Kind::Other,
            }
        } else {
            (name, args)
        };
        if name == "tee" && !positionals(args, &[]).is_empty() {
            return Kind::Native(Native::Write);
        }
    }
    let filters_only = rest.iter().all(|stage| {
        stage.outputs.is_empty()
            && program(&stage.words).is_some_and(|(name, args)| {
                FILTERS.contains(&name) && !(name == "sed" && sed_in_place(args))
            })
    });
    match head {
        Kind::Native(Native::Read | Native::Grep | Native::Glob) if filters_only => head,
        Kind::Glue if filters_only => Kind::Glue,
        _ => Kind::Other,
    }
}

/// A path word with no expansion the reader would have to guess.
fn plain_path(word: &str) -> bool {
    !word.is_empty()
        && word != "-"
        && !word.starts_with('~')
        && !word.contains(['$', '*', '?', '[', ']'])
}

/// The files and line ranges one plain read stage printed, or `None` when a
/// flag makes the output differ from the file's lines.
fn stage_reads(program: &str, args: &[String]) -> Option<Vec<(String, Lines)>> {
    let files = |values: &[&str]| -> Option<Vec<String>> {
        let found = positionals(args, values);
        (!found.is_empty() && found.iter().all(|word| plain_path(word)))
            .then(|| found.into_iter().map(str::to_string).collect())
    };
    match program {
        "cat" => {
            // `-s` drops blank lines; every other flag keeps one output line
            // per file line.
            if args
                .iter()
                .any(|arg| arg.starts_with('-') && !arg.starts_with("--") && arg.contains('s'))
            {
                return None;
            }
            Some(files(&[])?.into_iter().map(|f| (f, Lines::All)).collect())
        }
        "head" | "tail" => {
            let lines = count_flag(program, args)?;
            Some(
                files(&["-n", "--lines"])?
                    .into_iter()
                    .map(|f| (f, lines))
                    .collect(),
            )
        }
        "sed" => {
            let mut script: Option<&str> = None;
            let mut rest: Vec<&str> = Vec::new();
            let mut iter = args.iter();
            while let Some(arg) = iter.next() {
                match arg.as_str() {
                    "-n" | "-E" | "-r" | "--quiet" | "--silent" => {}
                    "-e" | "--expression" => script = Some(iter.next()?.as_str()),
                    flag if flag.starts_with('-') => return None,
                    word => rest.push(word),
                }
            }
            if script.is_none() && !rest.is_empty() {
                script = Some(rest.remove(0));
            }
            let lines = sed_print_range(script?)?;
            match rest.as_slice() {
                [file] if plain_path(file) => Some(vec![(file.to_string(), lines)]),
                _ => None,
            }
        }
        _ => None,
    }
}

/// The lines `head`/`tail` print, from `-n N`, `-nN`, `-N`, `--lines=N`, or
/// the default of ten. Byte counts, `head -n -K`, and `tail -f` are refused.
fn count_flag(program: &str, args: &[String]) -> Option<Lines> {
    let mut value: Option<String> = None;
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        let arg = arg.as_str();
        if arg == "-n" || arg == "--lines" {
            value = Some(iter.next()?.clone());
        } else if let Some(rest) = arg.strip_prefix("--lines=") {
            value = Some(rest.to_string());
        } else if let Some(rest) = arg.strip_prefix("-n") {
            value = Some(rest.to_string());
        } else if arg.starts_with('-') && arg[1..].chars().all(|c| c.is_ascii_digit()) {
            value = Some(arg[1..].to_string());
        } else if matches!(arg, "-q" | "-v" | "--quiet" | "--silent" | "--verbose") {
        } else if arg.starts_with('-') && arg.len() > 1 {
            return None;
        }
    }
    let Some(value) = value else {
        return Some(if program == "head" {
            Lines::Head(10)
        } else {
            Lines::Tail(10)
        });
    };
    if program == "tail"
        && let Some(from) = value.strip_prefix('+')
    {
        return from.parse().ok().map(Lines::From);
    }
    let count: usize = value.parse().ok()?;
    Some(if program == "head" {
        Lines::Head(count)
    } else {
        Lines::Tail(count)
    })
}

/// `Np`, `A,Bp`, and `A,$p`.
fn sed_print_range(script: &str) -> Option<Lines> {
    let body = script.trim().strip_suffix('p')?;
    let (start, end) = match body.split_once(',') {
        Some((start, end)) => (start, Some(end)),
        None => (body, None),
    };
    let start: usize = start.trim().parse().ok()?;
    match end.map(str::trim) {
        None => Some(Lines::Range(start, start)),
        Some("$") => Some(Lines::From(start)),
        Some(end) => {
            let end: usize = end.parse().ok()?;
            (end >= start).then_some(Lines::Range(start, end))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tools(command: &str) -> Vec<&'static str> {
        classify(command).into_iter().map(Native::tool).collect()
    }

    #[test]
    fn file_work_is_named_by_its_native_tool() {
        for (command, expected) in [
            ("cat src/lib.rs", vec!["read"]),
            ("cd src && sed -n '10,40p' main.rs", vec!["read"]),
            ("head -50 a.rs | grep fn", vec!["read"]),
            ("rg -n 'fn main' src", vec!["grep"]),
            ("git grep -n TODO", vec!["grep"]),
            ("find . -name '*.rs' | head", vec!["glob"]),
            ("cat > a.rs <<'EOF'\nfn main() {}\nEOF", vec!["write"]),
            ("cat <<EOF | tee notes.md\nhello\nEOF", vec!["write"]),
            ("echo hi > a.txt", vec!["write"]),
            ("sed -i 's/a/b/' a.rs", vec!["edit"]),
            ("perl -pi -e 's/a/b/' a.rs", vec!["edit"]),
            (
                "python3 - <<'EOF'\nfrom pathlib import Path\nPath('a').write_text('x')\nEOF",
                vec!["edit"],
            ),
            ("ls src && cat a.rs && rg foo", vec!["read", "grep"]),
        ] {
            assert_eq!(tools(command), expected, "{command}");
        }
    }

    #[test]
    fn real_programs_and_unreadable_commands_have_no_native_equivalent() {
        for command in [
            "cargo test",
            "cat a.rs && cargo build",
            "git status",
            "grep foo a.rs > out.txt",
            "cat a b > c",
            "find . -name '*.tmp' -delete",
            "find . -exec rm {} \\;",
            "cat $(ls)",
            "python3 script.py",
            "cat a.rs | xargs rm",
            "echo done",
            "",
        ] {
            assert!(tools(command).is_empty(), "{command}: {:?}", tools(command));
        }
    }

    #[test]
    fn plain_reads_name_the_printed_range() {
        let reads = |command: &str| -> Vec<(String, Lines)> {
            plain_reads(command)
                .into_iter()
                .map(|read| (read.path.to_string_lossy().replace('\\', "/"), read.lines))
                .collect()
        };
        assert_eq!(
            reads("cat -n a.rs b.rs"),
            [("a.rs".into(), Lines::All), ("b.rs".into(), Lines::All)]
        );
        assert_eq!(
            reads("cd src && head -n 20 lib.rs"),
            [("src/lib.rs".into(), Lines::Head(20))]
        );
        assert_eq!(reads("tail -n +5 a.rs"), [("a.rs".into(), Lines::From(5))]);
        assert_eq!(reads("tail a.rs"), [("a.rs".into(), Lines::Tail(10))]);
        assert_eq!(
            reads("sed -n '3,9p' a.rs"),
            [("a.rs".into(), Lines::Range(3, 9))]
        );
        assert_eq!(
            reads("sed -n 4p a.rs"),
            [("a.rs".into(), Lines::Range(4, 4))]
        );
        assert_eq!(
            reads("sed -n '7,$p' a.rs"),
            [("a.rs".into(), Lines::From(7))]
        );
        assert_eq!(
            reads("cat a.rs && rg foo src"),
            [("a.rs".into(), Lines::All)]
        );
    }

    #[test]
    fn filtered_or_followed_reads_credit_nothing() {
        for command in [
            "cat a.rs | grep fn",
            "cat -s a.rs",
            "head -c 100 a.rs",
            "head -n -5 a.rs",
            "tail -f log.txt",
            "sed -n '/fn/p' a.rs",
            "cat a.rs && sed -i 's/a/b/' a.rs",
            "cat a.rs && cargo fmt",
            "cat $FILE",
            "cd ~ && cat a.rs",
        ] {
            assert!(plain_reads(command).is_empty(), "{command}");
        }
    }

    #[test]
    fn printed_ranges_resolve_against_the_file_length() {
        assert_eq!(Lines::All.resolve(5), Some((1, 5)));
        assert_eq!(Lines::Head(10).resolve(5), Some((1, 5)));
        assert_eq!(Lines::Tail(2).resolve(5), Some((4, 5)));
        assert_eq!(Lines::Tail(10).resolve(5), Some((1, 5)));
        assert_eq!(Lines::From(9).resolve(5), None);
        assert_eq!(Lines::Range(2, 3).resolve(5), Some((2, 3)));
        assert_eq!(Lines::All.resolve(0), None);
    }

    #[test]
    fn a_combined_redirect_to_a_file_is_an_output() {
        for command in [
            "cat a.rs >&out.txt",
            "cat a.rs >& out.txt",
            "cat a.rs &>out.txt",
        ] {
            let stage = &parse(command).unwrap()[0][0];
            assert_eq!(stage.words, ["cat", "a.rs"], "{command}");
            assert_eq!(stage.outputs, ["out.txt"], "{command}");
            assert!(plain_reads(command).is_empty(), "{command}");
        }
        let stage = &parse("cat a.rs 2>&1").unwrap()[0][0];
        assert_eq!(stage.words, ["cat", "a.rs"]);
        assert!(stage.outputs.is_empty());
    }

    #[test]
    fn pushd_and_popd_move_later_reads() {
        let paths = |command: &str| -> Vec<PathBuf> {
            plain_reads(command)
                .into_iter()
                .map(|read| read.path)
                .collect()
        };
        assert_eq!(
            paths("pushd sub && cat a.rs && popd && cat b.rs"),
            [PathBuf::from("sub/a.rs"), PathBuf::from("b.rs")]
        );
        assert!(paths("popd && cat a.rs").is_empty());
    }
}
