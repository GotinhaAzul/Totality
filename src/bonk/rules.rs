//! Bonk rules: regex lints over what a tool call would add, enforced before
//! the call runs.
//!
//! A rule file is TOML with one `[[rule]]` table per rule:
//!
//! ```toml
//! [[rule]]
//! id = "py-input-str"
//! message = "input() already returns str; drop the str() around it."
//! pattern = 'str\(\s*input\s*\('
//! paths = ["*.py"]          # optional; globs on the target file
//! tools = ["write", "edit"] # optional; default write, edit, patch
//! action = "fix"            # fix (default), block, or warn
//! bonks = ["b260101-120000-ab12"]
//! ```
//!
//! Two files load, both optional: `<config dir>/bonk-rules.toml` for the
//! person, and `.harness/bonk-rules.toml` for the project, which loads only
//! in a trusted project (it puts text in front of the model, like any
//! project config). Each file is re-read when it changes, so a rule applied
//! mid-session is enforced on the next call.
//!
//! What a rule sees per tool: `write` its `content`, `edit` its `new`,
//! `patch` its `replacement` or the `text` of its operations, `bash` and
//! `bg` the `command`, and any other tool every string in its arguments. A
//! match whose text the file (or the edit's `old`) already contains is
//! ignored, so a rule fires on the mistake being made, not on old code.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use globset::{Glob, GlobSet, GlobSetBuilder};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::paths::Paths;

/// File name in the config dir and in `.harness/`.
pub const RULES_FILE: &str = "bonk-rules.toml";
/// Tools a rule applies to when it names none: the ones that write files.
pub const DEFAULT_TOOLS: &[&str] = &["write", "edit", "patch"];
/// Longest pattern accepted; a rule is a lint, not a parser.
pub const PATTERN_CHARS: usize = 400;
/// Longest message accepted.
pub const MESSAGE_CHARS: usize = 600;
/// A file larger than this is not read to filter pre-existing matches.
const BEFORE_LIMIT: u64 = 2 * 1024 * 1024;

/// What a matching rule does.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Action {
    /// A file change lands with the message in front of its result, and the
    /// turn cannot settle while the flagged text is still in the file, so
    /// one bad line never costs the rest of a write. A command has nothing
    /// to fix after it ran, so it is denied instead (a retry loses nothing).
    #[default]
    Fix,
    /// Deny the call outright, file changes included.
    Block,
    /// Run the call; the message goes in front of its result. Nothing is
    /// enforced.
    Warn,
}

impl Action {
    pub fn label(self) -> &'static str {
        match self {
            Action::Fix => "fix",
            Action::Block => "block",
            Action::Warn => "warn",
        }
    }
}

/// Tools whose change [`Action::Fix`] lets land and then requires fixed.
pub const FIXABLE_TOOLS: &[&str] = &["write", "edit", "patch"];

/// One rule as written in the file.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuleSpec {
    pub id: String,
    pub message: String,
    pub pattern: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub paths: Vec<String>,
    #[serde(default)]
    pub action: Action,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bonks: Vec<String>,
}

#[derive(Debug, Default, Deserialize)]
struct RuleFile {
    #[serde(default)]
    rule: Vec<RuleSpec>,
}

/// A rule ready to match.
#[derive(Debug, Clone)]
pub struct Rule {
    pub spec: RuleSpec,
    pub regex: Regex,
    pub globs: Option<GlobSet>,
    /// The file the rule came from.
    pub source: PathBuf,
}

impl Rule {
    /// Check one spec: id, message, a regex that compiles and does not match
    /// empty text, and globs that compile.
    pub fn compile(spec: RuleSpec, source: &Path) -> Result<Self, String> {
        let id = spec.id.trim();
        if id.is_empty()
            || !id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
        {
            return Err(format!(
                "rule id {:?} must be letters, digits, '-', '_' or '.'",
                spec.id
            ));
        }
        if spec.message.trim().is_empty() {
            return Err(format!("rule {id}: message is empty"));
        }
        if spec.message.chars().count() > MESSAGE_CHARS {
            return Err(format!(
                "rule {id}: message is over {MESSAGE_CHARS} characters"
            ));
        }
        if spec.pattern.is_empty() {
            return Err(format!("rule {id}: pattern is empty"));
        }
        if spec.pattern.chars().count() > PATTERN_CHARS {
            return Err(format!(
                "rule {id}: pattern is over {PATTERN_CHARS} characters"
            ));
        }
        let regex = regex::RegexBuilder::new(&spec.pattern)
            .multi_line(true)
            .size_limit(1 << 20)
            .build()
            .map_err(|error| {
                format!(
                    "rule {id}: pattern does not compile: {}",
                    error.to_string().lines().last().unwrap_or("invalid regex")
                )
            })?;
        if regex.is_match("") {
            return Err(format!(
                "rule {id}: pattern matches empty text, so it would fire on every call"
            ));
        }
        let globs = if spec.paths.is_empty() {
            None
        } else {
            let mut builder = GlobSetBuilder::new();
            for pattern in &spec.paths {
                let glob = Glob::new(pattern)
                    .map_err(|error| format!("rule {id}: path glob {pattern:?}: {error}"))?;
                builder.add(glob);
                // `*.py` should also match `src/a.py`.
                if !pattern.contains('/')
                    && let Ok(glob) = Glob::new(&format!("**/{pattern}"))
                {
                    builder.add(glob);
                }
            }
            Some(
                builder
                    .build()
                    .map_err(|error| format!("rule {id}: path globs: {error}"))?,
            )
        };
        Ok(Self {
            spec: RuleSpec {
                id: id.to_string(),
                ..spec
            },
            regex,
            globs,
            source: source.to_path_buf(),
        })
    }

    /// Whether the rule looks at calls to `tool`.
    pub fn applies_to(&self, tool: &str) -> bool {
        if self.spec.tools.is_empty() {
            DEFAULT_TOOLS.contains(&tool)
        } else {
            self.spec
                .tools
                .iter()
                .any(|name| name == tool || name == "*")
        }
    }

    fn path_matches(&self, path: Option<&str>) -> bool {
        match (&self.globs, path) {
            (None, _) => true,
            (Some(globs), Some(path)) => globs.is_match(path),
            // A path-scoped rule never fires on a call without a file.
            (Some(_), None) => false,
        }
    }
}

/// Every rule in force, and what was wrong with the ones that are not.
#[derive(Debug, Clone, Default)]
pub struct RuleSet {
    pub rules: Vec<Rule>,
    pub errors: Vec<String>,
    /// The files that were read.
    pub sources: Vec<PathBuf>,
}

impl RuleSet {
    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }

    /// Parse `text` from `source` and add its rules. A rule that does not
    /// check out is skipped with an error; a file that does not parse adds
    /// one error and no rules.
    pub fn add_file(&mut self, source: &Path, text: &str) {
        self.sources.push(source.to_path_buf());
        let file: RuleFile = match toml::from_str(text) {
            Ok(file) => file,
            Err(error) => {
                self.errors.push(format!(
                    "{} does not parse: {}",
                    source.display(),
                    error.message()
                ));
                return;
            }
        };
        for spec in file.rule {
            if self.rules.iter().any(|rule| rule.spec.id == spec.id.trim()) {
                self.errors.push(format!(
                    "{}: rule id {:?} is already defined; this copy is ignored",
                    source.display(),
                    spec.id
                ));
                continue;
            }
            match Rule::compile(spec, source) {
                Ok(rule) => self.rules.push(rule),
                Err(error) => self.errors.push(format!("{}: {error}", source.display())),
            }
        }
    }

    /// Ids of every rule, for de-duplicating new ones.
    pub fn ids(&self) -> BTreeSet<String> {
        self.rules.iter().map(|rule| rule.spec.id.clone()).collect()
    }
}

/// The person's rule file.
pub fn global_file(paths: &Paths) -> PathBuf {
    paths.config_dir.join(RULES_FILE)
}

/// The project's rule file.
pub fn project_file(paths: &Paths) -> PathBuf {
    paths.project_dir().join(RULES_FILE)
}

/// The files that load: the person's always, the project's when trusted.
pub fn files(paths: &Paths, trusted: bool) -> Vec<PathBuf> {
    let mut out = vec![global_file(paths)];
    if trusted {
        out.push(project_file(paths));
    }
    out
}

type CacheKey = Vec<(PathBuf, Option<SystemTime>, u64)>;

static CACHE: Mutex<Option<(CacheKey, Arc<RuleSet>)>> = Mutex::new(None);

/// The rules in force for `paths`, re-read only when a file changed.
pub fn load(paths: &Paths, trusted: bool) -> Arc<RuleSet> {
    load_files(&files(paths, trusted))
}

/// The rules in `files`, cached by each file's mtime and size.
pub fn load_files(files: &[PathBuf]) -> Arc<RuleSet> {
    let key: CacheKey = files
        .iter()
        .map(|path| {
            let meta = std::fs::metadata(path).ok();
            (
                path.clone(),
                meta.as_ref().and_then(|meta| meta.modified().ok()),
                meta.map(|meta| meta.len()).unwrap_or(0),
            )
        })
        .collect();
    if let Ok(cache) = CACHE.lock()
        && let Some((cached, set)) = cache.as_ref()
        && *cached == key
    {
        return set.clone();
    }
    let mut set = RuleSet::default();
    for path in files {
        if let Ok(text) = std::fs::read_to_string(path) {
            set.add_file(path, &text);
        }
    }
    let set = Arc::new(set);
    if let Ok(mut cache) = CACHE.lock() {
        *cache = Some((key, set.clone()));
    }
    set
}

/// One rule that matched one call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hit {
    pub rule: String,
    pub message: String,
    pub action: Action,
    /// 1-based line of the match in the added text.
    pub line: usize,
    /// The matching line, clipped.
    pub excerpt: String,
    /// The exact text the pattern matched.
    pub matched: String,
    /// The target file, relative to the working directory.
    pub path: Option<String>,
}

impl Hit {
    /// The text the model reads.
    pub fn advice(&self) -> String {
        format!(
            "bonk rule {:?}: {} (matched at line {}: `{}`)",
            self.rule, self.message, self.line, self.excerpt
        )
    }
}

/// What a call adds, what was there before, and the file it targets.
#[derive(Debug, Default)]
pub struct Subject {
    pub added: String,
    pub before: String,
    pub path: Option<String>,
}

/// Collect the text a call would add. `cwd` locates the target file so
/// matches it already contains can be ignored.
pub fn subject(tool: &str, args: &Value, cwd: &Path) -> Subject {
    let text = |key: &str| {
        args.get(key)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    };
    let path = args
        .get("path")
        .and_then(Value::as_str)
        // A hash-mode patch names `path#snapshot`.
        .map(|raw| raw.split_once('#').map_or(raw, |(path, _)| path))
        .map(|raw| relative(raw, cwd));
    let existing = || {
        path.as_deref()
            .map(|path| cwd.join(path))
            .filter(|path| {
                std::fs::metadata(path)
                    .map(|meta| meta.is_file() && meta.len() <= BEFORE_LIMIT)
                    .unwrap_or(false)
            })
            .and_then(|path| std::fs::read_to_string(path).ok())
            .unwrap_or_default()
    };
    match tool {
        "write" => Subject {
            added: text("content"),
            before: existing(),
            path,
        },
        "edit" => Subject {
            added: text("new"),
            before: text("old"),
            path,
        },
        "patch" => {
            let mut added = text("replacement");
            for op in args
                .get("ops")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                if let Some(text) = op.get("text").and_then(Value::as_str) {
                    if !added.is_empty() {
                        added.push('\n');
                    }
                    added.push_str(text);
                }
            }
            Subject {
                added,
                before: existing(),
                path,
            }
        }
        "bash" | "bg" => Subject {
            added: text("command"),
            before: String::new(),
            path: None,
        },
        _ => {
            let mut strings = Vec::new();
            collect_strings(args, &mut strings);
            Subject {
                added: strings.join("\n"),
                before: String::new(),
                path,
            }
        }
    }
}

fn collect_strings<'a>(value: &'a Value, out: &mut Vec<&'a str>) {
    match value {
        Value::String(text) => out.push(text),
        Value::Array(items) => items.iter().for_each(|item| collect_strings(item, out)),
        Value::Object(map) => map.values().for_each(|item| collect_strings(item, out)),
        _ => {}
    }
}

/// `raw` relative to `cwd` with `/` separators, when it is inside it.
fn relative(raw: &str, cwd: &Path) -> String {
    let path = Path::new(raw);
    let path = path.strip_prefix(cwd).unwrap_or(path);
    let text = path.to_string_lossy().replace('\\', "/");
    text.strip_prefix("./").unwrap_or(&text).to_string()
}

/// Every rule in `set` that the call trips, at most one hit per rule.
pub fn check(set: &RuleSet, tool: &str, args: &Value, cwd: &Path) -> Vec<Hit> {
    if !set.rules.iter().any(|rule| rule.applies_to(tool)) {
        return Vec::new();
    }
    let subject = subject(tool, args, cwd);
    check_subject(set, tool, &subject)
}

/// [`check`] on an already collected subject.
pub fn check_subject(set: &RuleSet, tool: &str, subject: &Subject) -> Vec<Hit> {
    if subject.added.is_empty() {
        return Vec::new();
    }
    let mut hits = Vec::new();
    for rule in &set.rules {
        if !rule.applies_to(tool) || !rule.path_matches(subject.path.as_deref()) {
            continue;
        }
        if let Some(hit) = first_new_match(rule, subject) {
            hits.push(hit);
        }
    }
    hits
}

fn first_new_match(rule: &Rule, subject: &Subject) -> Option<Hit> {
    for found in rule.regex.find_iter(&subject.added) {
        if !subject.before.is_empty() && subject.before.contains(found.as_str()) {
            continue;
        }
        let start = found.start();
        let line = subject.added[..start].matches('\n').count() + 1;
        let line_start = subject.added[..start].rfind('\n').map_or(0, |at| at + 1);
        let line_end = subject.added[start..]
            .find('\n')
            .map_or(subject.added.len(), |at| start + at);
        let excerpt = crate::text::clip(subject.added[line_start..line_end].trim(), 160);
        return Some(Hit {
            rule: rule.spec.id.clone(),
            message: rule.spec.message.trim().to_string(),
            action: rule.spec.action,
            line,
            excerpt,
            matched: found.as_str().to_string(),
            path: subject.path.clone(),
        });
    }
    None
}

/// Lint one file's content as if it were being written: every rule that
/// applies to `write` and matches, for `tot bonk check <file>`.
pub fn lint_text(set: &RuleSet, path: &str, text: &str) -> Vec<Hit> {
    let subject = Subject {
        added: text.to_string(),
        before: String::new(),
        path: Some(path.to_string()),
    };
    check_subject(set, "write", &subject)
}

/// A summary of the rules in force, for `/bonk rules` and `tot bonk check`.
pub fn render(set: &RuleSet) -> String {
    let mut out = String::new();
    if set.rules.is_empty() {
        out.push_str("no bonk rules in force\n");
    }
    for rule in &set.rules {
        let tools = if rule.spec.tools.is_empty() {
            DEFAULT_TOOLS.join(",")
        } else {
            rule.spec.tools.join(",")
        };
        let paths = if rule.spec.paths.is_empty() {
            String::new()
        } else {
            format!(" · {}", rule.spec.paths.join(","))
        };
        out.push_str(&format!(
            "{} [{}] {}{} · /{}/\n    {}\n",
            rule.spec.id,
            rule.spec.action.label(),
            tools,
            paths,
            rule.spec.pattern,
            crate::text::clip(rule.spec.message.trim(), 200)
        ));
    }
    for error in &set.errors {
        out.push_str(&format!("! {error}\n"));
    }
    if !set.sources.is_empty() {
        let sources: Vec<String> = set
            .sources
            .iter()
            .map(|path| path.display().to_string())
            .collect();
        out.push_str(&format!("files: {}\n", sources.join(", ")));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn set(text: &str) -> RuleSet {
        let mut set = RuleSet::default();
        set.add_file(Path::new("rules.toml"), text);
        set
    }

    const INPUT_RULE: &str = r#"
[[rule]]
id = "py-input-str"
message = "input() already returns str; drop the str()."
pattern = 'str\(\s*input\s*\('
paths = ["*.py"]
"#;

    #[test]
    fn a_write_that_adds_the_mistake_is_blocked() {
        let set = set(INPUT_RULE);
        assert!(set.errors.is_empty(), "{:?}", set.errors);
        let dir = tempfile::tempdir().unwrap();
        let hits = check(
            &set,
            "write",
            &json!({"path": "app/main.py", "content": "x = 1\nname = str(input(\"name? \"))\n"}),
            dir.path(),
        );
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].action, Action::Fix);
        assert_eq!(hits[0].line, 2);
        assert_eq!(hits[0].matched, "str(input(");
        assert_eq!(hits[0].path.as_deref(), Some("app/main.py"));
        assert_eq!(hits[0].excerpt, "name = str(input(\"name? \"))");
        assert!(hits[0].advice().contains("input() already returns str"));
    }

    #[test]
    fn paths_and_tools_scope_a_rule() {
        let set = set(INPUT_RULE);
        let dir = tempfile::tempdir().unwrap();
        let args = json!({"path": "notes.md", "content": "str(input())"});
        assert!(check(&set, "write", &args, dir.path()).is_empty());
        let args = json!({"command": "python -c 'str(input())'"});
        assert!(check(&set, "bash", &args, dir.path()).is_empty());
    }

    #[test]
    fn a_match_the_file_already_had_is_ignored() {
        let set = set(INPUT_RULE);
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.py"), "n = str(input())\n").unwrap();
        let args = json!({"path": "a.py", "content": "n = str(input())\nprint(n)\n"});
        assert!(check(&set, "write", &args, dir.path()).is_empty());
        let args =
            json!({"path": "a.py", "old": "n = str(input())", "new": "n = str(input())  # ok"});
        assert!(check(&set, "edit", &args, dir.path()).is_empty());
        let args = json!({"path": "a.py", "old": "print(n)", "new": "m = str( input())"});
        assert_eq!(check(&set, "edit", &args, dir.path()).len(), 1);
    }

    #[test]
    fn bash_rules_match_the_command_and_warn() {
        let set = set(r#"
[[rule]]
id = "use-uv"
message = "Run Python through uv: `uv run script.py`."
pattern = '(^|[;&|]\s*)python3?\s'
tools = ["bash", "bg"]
action = "warn"
"#);
        assert!(set.errors.is_empty(), "{:?}", set.errors);
        let dir = tempfile::tempdir().unwrap();
        let hits = check(
            &set,
            "bash",
            &json!({"command": "ls && python3 colors.py"}),
            dir.path(),
        );
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].action, Action::Warn);
        assert!(
            check(
                &set,
                "bash",
                &json!({"command": "uv run colors.py"}),
                dir.path()
            )
            .is_empty()
        );
        // Not a file tool, so the default does not include write.
        assert!(
            check(
                &set,
                "write",
                &json!({"path": "a.sh", "content": "python3 x.py"}),
                dir.path()
            )
            .is_empty()
        );
    }

    #[test]
    fn patch_ops_and_hash_paths_are_read() {
        let set = set(INPUT_RULE);
        let dir = tempfile::tempdir().unwrap();
        let args = json!({"path": "src/a.py#abc123", "ops": [{"op": "PUT", "line": 1, "hash": "00000000", "text": "v = str(input())"}]});
        assert_eq!(check(&set, "patch", &args, dir.path()).len(), 1);
    }

    #[test]
    fn bad_rules_are_reported_and_skipped() {
        let set = set(r#"
[[rule]]
id = "empty"
message = "x"
pattern = '.*'

[[rule]]
id = "broken"
message = "x"
pattern = '('

[[rule]]
id = "bad id!"
message = "x"
pattern = 'a'

[[rule]]
id = "ok"
message = "x"
pattern = 'a'

[[rule]]
id = "ok"
message = "dup"
pattern = 'b'
"#);
        assert_eq!(set.rules.len(), 1);
        assert_eq!(set.errors.len(), 4, "{:?}", set.errors);
        assert!(set.errors[0].contains("matches empty text"));
        assert!(set.errors[1].contains("does not compile"));
        assert!(set.errors[3].contains("already defined"));
    }

    #[test]
    fn a_file_that_does_not_parse_is_one_error() {
        let set = set("[[rule]\nid=");
        assert!(set.rules.is_empty());
        assert_eq!(set.errors.len(), 1);
    }

    #[test]
    fn load_rereads_a_changed_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(RULES_FILE);
        assert!(load_files(std::slice::from_ref(&path)).is_empty());
        std::fs::write(&path, INPUT_RULE).unwrap();
        let set = load_files(std::slice::from_ref(&path));
        assert_eq!(set.rules.len(), 1);
        assert_eq!(set.rules[0].source, path);
    }

    #[test]
    fn other_tools_match_any_string_argument() {
        let set = set(r#"
[[rule]]
id = "no-force-push"
message = "never force-push"
pattern = '--force\b'
tools = ["*"]
"#);
        let dir = tempfile::tempdir().unwrap();
        let hits = check(
            &set,
            "git",
            &json!({"action": "push", "args": ["--force"]}),
            dir.path(),
        );
        assert_eq!(hits.len(), 1);
    }
}
