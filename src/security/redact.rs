//! Secret redaction for what Totality writes to disk or sends off the
//! machine on the user's behalf.
//!
//! Session files, archived artifacts, evidence, findings evidence, exported
//! reports, PR bodies, and the staged-diff commit check pass through
//! [`Redactor`]. Detection is deliberately shape-based: private key blocks,
//! provider token prefixes, bearer/authorization headers, secret-like `.env`
//! assignments, and the exact values of environment variables whose names
//! look secret. Replacements keep the value comparable without exposing it:
//!
//! ```text
//! [REDACTED:<kind>:<first4>...<hash8>]
//! ```
//!
//! Redaction is a persistence transform only. It is never applied to text the
//! model reads in the live session (tool results, `recall`, `bg` logs, its own
//! earlier tool-call arguments), because a model that sees a placeholder in
//! place of file content writes the placeholder back and corrupts the file.
//! This holds even for correct matches: rewriting a `.env` file the model saw
//! redacted would destroy the real values. Text replayed from disk after a
//! resume can still carry placeholders; [`new_placeholders`] lets the file
//! writers refuse to introduce them.
//!
//! File paths and command names are never matched on their own; only values
//! are replaced. The module uses the existing `regex` and `sha2` dependencies.

use std::borrow::Cow;
use std::sync::LazyLock;

use regex::{Captures, Match, Regex};
use sha2::{Digest, Sha256};

/// Environment variable names containing any of these are treated as secret.
const ENV_NAME_MARKERS: &[&str] = &["TOKEN", "SECRET", "KEY", "PASSWORD"];

/// Values shorter than this are not redacted by exact environment match. It
/// would otherwise replace common substrings such as `true` or `dev` in every
/// tool result.
const MIN_ENV_VALUE_CHARS: usize = 8;

/// Regex alternatives, one named group per secret value. The surrounding
/// context (scheme, `NAME=`, `AccountKey=`) stays in the match but outside the
/// named group, so it is preserved verbatim.
const PATTERN: &str = concat!(
    // PEM/OpenSSH private key blocks, including a truncated block at EOF.
    r"(?P<private_key>-----BEGIN[ A-Z0-9]*PRIVATE KEY(?: BLOCK)?-----[\s\S]*?(?:-----END[ A-Z0-9]*PRIVATE KEY(?: BLOCK)?-----|$))",
    r"|(?P<github>\b(?:gh[pousr]_[A-Za-z0-9]{36,255}|github_pat_[A-Za-z0-9_]{20,255})\b)",
    r"|(?P<aws>\b(?:AKIA|ASIA|AIDA|AROA|AIPA|ANPA|ANVA|ASCA|AGPA)[A-Z0-9]{16}\b)",
    r"|(?P<gcp>\b(?:AIza[0-9A-Za-z_-]{35}|GOCSPX-[0-9A-Za-z_-]{20,}|ya29\.[0-9A-Za-z_-]{20,})\b)",
    r"|(?i:(?:\bAccountKey=|SharedAccessKey=|[?&]sig=))(?P<azure_value>[A-Za-z0-9%+/=]{20,})",
    r"|(?i:\bAuthorization\s*:\s*(?:(?:Bearer|Basic|Digest|Token|ApiKey|Key)\s+)?)(?P<auth_value>[A-Za-z0-9\-._~+/]{12,}=*)",
    r"|(?i:\bBearer\s+)(?P<bearer_value>[A-Za-z0-9\-._~+/]{12,}=*)",
    // `.env`, shell, and line-numbered file output. `read` returns lines as
    // `12  NAME=value`, so an optional number, diff marker, and `export` are
    // accepted before the assignment.
    concat!(
        r"|(?m:^[ \t]*(?:[+\-][ \t]*)?(?:\d+[ \t]+)?(?:export[ \t]+)?",
        r"(?P<env_name>[A-Za-z_][A-Za-z0-9_]*(?i:TOKEN|SECRET|KEY|PASSWORD|PASSWD|CREDENTIAL)[A-Za-z0-9_]*)",
        r"[ \t]*=[ \t]*)",
        r#"(?P<env_value>"[^"\r\n]*"|'[^'\r\n]*'|[^\s#\r\n]+)"#,
    ),
    // `.env` files also carry connection strings and opaque tokens under names
    // that do not contain a marker word. Only env-style (upper-case) names are
    // considered, so `name = Column(Text)` in source code never matches, and
    // only values that look sensitive are redacted; paths, code, and ordinary
    // settings stay readable.
    concat!(
        r"|(?m:^[ \t]*(?:[+\-][ \t]*)?(?:\d+[ \t]+)?(?:export[ \t]+)?",
        r"(?P<env_generic_name>[A-Z_][A-Z0-9_]*)[ \t]*=[ \t]*)",
        r#"(?P<env_generic_value>"[^"\r\n]*"|'[^'\r\n]*'|[^\s#;\r\n]+)"#,
    ),
);

static PATTERNS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(PATTERN).expect("redaction pattern compiles"));

const GROUPS: &[(&str, &str)] = &[
    ("private_key", "private_key"),
    ("github", "github"),
    ("aws", "aws"),
    ("gcp", "gcp"),
    ("azure_value", "azure"),
    ("auth_value", "auth_header"),
    ("bearer_value", "bearer"),
    ("env_value", "env"),
    ("env_generic_value", "env_generic"),
    ("env_exact", "env"),
];

/// Redacts secret values in text. Cloning is cheap after construction; the
/// environment snapshot is compiled once per instance.
#[derive(Debug, Clone)]
pub struct Redactor {
    enabled: bool,
    /// Static patterns plus the exact values of secret-like environment
    /// variables, compiled once per instance.
    patterns: Option<Regex>,
}

impl Redactor {
    /// Build a redactor from the current process environment. With
    /// `enabled = false` [`Redactor::redact`] returns the input untouched.
    pub fn new(enabled: bool) -> Self {
        if !enabled {
            return Self {
                enabled: false,
                patterns: None,
            };
        }
        // `vars()` panics on non-Unicode entries; a harness must not.
        let values = std::env::vars_os().filter_map(|(name, value)| {
            let name = name.into_string().ok()?;
            let value = value.into_string().ok()?;
            (env_name_is_secret(&name) && env_value_is_usable(&value)).then_some(value)
        });
        Self::from_values(values)
    }

    pub fn enabled(&self) -> bool {
        self.enabled
    }

    /// Redact every detected value. Returns a borrow when nothing matched.
    pub fn redact<'a>(&self, text: &'a str) -> Cow<'a, str> {
        self.redact_text(text, false)
    }

    /// A text attachment has a file type. Only browser source snapshots may
    /// disambiguate expressions that look like generic env assignments.
    pub(crate) fn redact_attachment(&self, path: &str, text: &str) -> String {
        let browser_source = matches!(
            std::path::Path::new(path)
                .extension()
                .and_then(|s| s.to_str()),
            Some("html" | "htm" | "js" | "mjs" | "cjs" | "jsx" | "ts" | "tsx" | "vue" | "svelte")
        );
        self.redact_text(text, browser_source).into_owned()
    }

    fn redact_text<'a>(&self, text: &'a str, browser_source: bool) -> Cow<'a, str> {
        let Some(patterns) = &self.patterns else {
            return Cow::Borrowed(text);
        };
        if text.is_empty() {
            return Cow::Borrowed(text);
        }

        let mut matches = patterns.captures_iter(text).peekable();
        if matches.peek().is_none() {
            return Cow::Borrowed(text);
        }

        let mut replaced = String::with_capacity(text.len());
        let mut last = 0usize;
        let mut changed = false;
        for caps in matches {
            let Some(whole) = caps.get(0) else {
                continue;
            };
            replaced.push_str(&text[last..whole.start()]);
            let Some((raw_kind, value)) = classify(&caps) else {
                replaced.push_str(whole.as_str());
                last = whole.end();
                continue;
            };
            let name = caps
                .name("env_name")
                .or_else(|| caps.name("env_generic_name"))
                .map_or("", |name| name.as_str());
            // The whole assignment matched before its RHS. Recheck the
            // expression itself so an exact secret or provider token always
            // takes precedence over the generic entropy heuristic.
            let browser_reference = browser_source
                && raw_kind == "env_generic"
                && is_browser_reference(value.as_str())
                && !patterns.is_match(value.as_str());
            if !browser_reference && should_redact(raw_kind, name, value.as_str(), whole.as_str()) {
                let kind = refine_kind(raw_kind, value.as_str());
                changed = true;
                replaced.push_str(&text[whole.start()..value.start()]);
                replaced.push_str(&placeholder(kind, value.as_str()));
                replaced.push_str(&text[value.end()..whole.end()]);
            } else {
                replaced.push_str(whole.as_str());
            }
            last = whole.end();
        }
        if !changed {
            return Cow::Borrowed(text);
        }
        replaced.push_str(&text[last..]);
        Cow::Owned(replaced)
    }

    /// Convenience wrapper for the common persistence path.
    pub fn redact_owned(&self, text: &str) -> String {
        match self.redact(text) {
            Cow::Borrowed(_) => text.to_string(),
            Cow::Owned(redacted) => redacted,
        }
    }

    /// Redact every string in a JSON value, leaving object keys untouched.
    pub fn redact_json(&self, value: &mut serde_json::Value) {
        if !self.enabled {
            return;
        }
        match value {
            serde_json::Value::String(text) => *text = self.redact_owned(text),
            serde_json::Value::Array(items) => {
                for item in items {
                    self.redact_json(item);
                }
            }
            serde_json::Value::Object(map) => {
                for item in map.values_mut() {
                    self.redact_json(item);
                }
            }
            _ => {}
        }
    }

    /// Build a redactor from an explicit value list. Environment names are
    /// checked here so tests can exercise the same filtering as production.
    fn from_values<I>(values: I) -> Self
    where
        I: IntoIterator<Item = String>,
    {
        let mut values: Vec<String> = values
            .into_iter()
            .filter(|value| env_value_is_usable(value))
            .collect();
        values.sort_by_key(|value| std::cmp::Reverse(value.len()));
        values.dedup();
        values.truncate(256);

        let patterns = if values.is_empty() {
            PATTERNS.clone()
        } else {
            let alternation = values
                .iter()
                .map(|value| regex::escape(value))
                .collect::<Vec<_>>()
                .join("|");
            Regex::new(&format!("{PATTERN}|(?P<env_exact>{alternation})"))
                .unwrap_or_else(|_| PATTERNS.clone())
        };
        Self {
            enabled: true,
            patterns: Some(patterns),
        }
    }

    #[cfg(test)]
    fn with_env_values(values: &[(&str, &str)]) -> Self {
        let values = values
            .iter()
            .filter(|(name, _)| env_name_is_secret(name))
            .map(|(_, value)| (*value).to_string());
        Self::from_values(values)
    }
}

fn env_name_is_secret(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    ENV_NAME_MARKERS.iter().any(|marker| upper.contains(marker))
}

fn env_value_is_usable(value: &str) -> bool {
    value.chars().count() >= MIN_ENV_VALUE_CHARS
        && value.len() <= 1024
        && !value.contains('\n')
        && !value.contains('\r')
        && !is_placeholder(value)
}

fn classify<'h>(caps: &Captures<'h>) -> Option<(&'static str, Match<'h>)> {
    GROUPS
        .iter()
        .find_map(|(group, kind)| caps.name(group).map(|found| (*kind, found)))
}

/// An assignment can contain a provider token. Keep the more specific kind
/// (for example `aws`) so evidence placeholders stay descriptive.
fn refine_kind(kind: &str, value: &str) -> &'static str {
    if !matches!(kind, "env" | "env_generic") {
        return match kind {
            "private_key" => "private_key",
            "github" => "github",
            "aws" => "aws",
            "gcp" => "gcp",
            "azure" => "azure",
            "auth_header" => "auth_header",
            "bearer" => "bearer",
            _ => "env",
        };
    }
    let value = value.trim_matches(|ch| ch == '"' || ch == '\'');
    let upper = value.to_ascii_uppercase();
    if upper.len() == 20
        && [
            "AKIA", "ASIA", "AIDA", "AROA", "AIPA", "ANPA", "ANVA", "ASCA", "AGPA",
        ]
        .iter()
        .any(|prefix| upper.starts_with(prefix))
        && upper.chars().all(|ch| ch.is_ascii_alphanumeric())
    {
        "aws"
    } else if value.starts_with("ghp_")
        || value.starts_with("gho_")
        || value.starts_with("ghu_")
        || value.starts_with("ghs_")
        || value.starts_with("ghr_")
        || value.starts_with("github_pat_")
    {
        "github"
    } else if value.starts_with("AIza") || value.starts_with("GOCSPX-") {
        "gcp"
    } else if value.starts_with("AccountKey=") {
        "azure"
    } else {
        "env"
    }
}

fn should_redact(kind: &str, name: &str, value: &str, whole: &str) -> bool {
    if value.is_empty() || is_placeholder(value) {
        return false;
    }
    match kind {
        "auth_header" | "bearer" => {
            if whole.to_ascii_lowercase().contains("bearer ") {
                // A bearer scheme is already an explicit credential signal.
                // Long values are tokens; short ones still need entropy so
                // prose such as "Bearer authentication" stays readable.
                value.chars().count() >= 20 || looks_high_entropy(value)
            } else {
                looks_high_entropy(value)
            }
        }
        "env" if !name.is_empty() => looks_secret_assignment(name, value),
        "env_generic" => !looks_like_code(value) && looks_sensitive_assignment(value),
        _ => true,
    }
}

/// A value assigned to a secret-named variable (`DB_PASSWORD=...`,
/// `api_key = ...`). Quoted literals are redacted as before. Unquoted values
/// that are code (`primary_key = compute(a, b)`, `secret_key =
/// os.environ["X"]`, `token = settings.token`) are not. Env-style upper-case
/// names keep any other value; lower-case names, which are usually source
/// code or INI keys, additionally need an opaque, high-entropy value.
fn looks_secret_assignment(name: &str, value: &str) -> bool {
    if is_quoted(value) {
        return true;
    }
    if looks_like_code(value) {
        return false;
    }
    if is_env_style_name(name) {
        return true;
    }
    // A provider token keeps its shape wherever it appears.
    if refine_kind("env", value) != "env" {
        return true;
    }
    !is_code_reference(value) && looks_high_entropy(value)
}

fn is_quoted(value: &str) -> bool {
    value.len() >= 2
        && ((value.starts_with('"') && value.ends_with('"'))
            || (value.starts_with('\'') && value.ends_with('\'')))
}

/// `NAME` or `NAME_2`: no lower-case letters, the shape of `.env` and shell
/// variables rather than source-code identifiers.
fn is_env_style_name(name: &str) -> bool {
    !name.is_empty() && !name.chars().any(|ch| ch.is_ascii_lowercase())
}

/// Unquoted values with call, index, collection, or comparison syntax, or a
/// shell expansion, are expressions rather than secret literals. Credentials
/// in `.env` files do not carry these characters unquoted.
fn looks_like_code(value: &str) -> bool {
    if is_quoted(value) {
        return false;
    }
    value.starts_with('=')
        || value.contains(['(', ')', '[', ']', '{', '}', ',', '<', '>', ';', '$', '`'])
}

/// `self.value` or `os.environ` (a dotted attribute path), or a plain
/// identifier without digits such as `getToken`. Opaque tokens such as
/// `Zx81Kq0LmP2vB7wR` are identifier-shaped too, so a single segment with a
/// digit is left to the entropy check.
fn is_code_reference(value: &str) -> bool {
    if !value.contains('.') && value.chars().any(|ch| ch.is_ascii_digit()) {
        return false;
    }
    !value.is_empty()
        && value.split('.').all(|part| {
            let mut chars = part.chars();
            chars
                .next()
                .is_some_and(|first| first.is_ascii_alphabetic() || first == '_')
                && chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
        })
}

/// An unquoted property chain rooted at a browser global, not an arbitrary
/// dotted string. Quoted literals and secret-named assignments are never exempt.
fn is_browser_reference(value: &str) -> bool {
    matches!(
        value.split_once('.'),
        Some((
            "window" | "document" | "screen" | "navigator" | "globalThis" | "visualViewport",
            _
        ))
    ) && is_code_reference(value)
        && !value.bytes().any(|b| b.is_ascii_digit())
}

/// A generic `.env` value is redacted only when it looks like a credential or
/// a URL with userinfo. Plain paths (which are never redacted) and ordinary
/// settings such as `PORT=8080` pass through.
fn looks_sensitive_assignment(value: &str) -> bool {
    let value = value.trim_matches(|ch| ch == '"' || ch == '\'');
    if looks_like_path(value) {
        return false;
    }
    if let Some(scheme) = value.find("://") {
        // Ordinary URLs are not secrets; userinfo in a URL is.
        return value[scheme + 3..].contains('@');
    }
    looks_high_entropy(value)
}

fn looks_like_path(value: &str) -> bool {
    if value.starts_with('/')
        || value.starts_with("./")
        || value.starts_with("../")
        || value.starts_with('~')
        || value.starts_with("C:\\")
        || value.starts_with("c:\\")
    {
        return true;
    }
    !value.contains("://") && value.contains('/') && !value.contains('@')
}

/// Heuristic for opaque authorization values. `authentication` and prose do
/// not qualify; base64/hex tokens with a few character classes do.
fn looks_high_entropy(value: &str) -> bool {
    let chars: Vec<char> = value.chars().collect();
    if chars.len() < 8 {
        return false;
    }
    let (mut lower, mut upper, mut digit, mut symbol) = (false, false, false, false);
    for ch in &chars {
        if ch.is_ascii_lowercase() {
            lower = true;
        } else if ch.is_ascii_uppercase() {
            upper = true;
        } else if ch.is_ascii_digit() {
            digit = true;
        } else {
            symbol = true;
        }
    }
    let classes = [lower, upper, digit, symbol]
        .into_iter()
        .filter(|present| *present)
        .count();
    classes >= 2 && shannon_entropy(&chars) >= 3.0
}

fn shannon_entropy(chars: &[char]) -> f64 {
    use std::collections::HashMap;
    let mut counts: HashMap<char, usize> = HashMap::new();
    for ch in chars {
        *counts.entry(*ch).or_insert(0) += 1;
    }
    let len = chars.len() as f64;
    counts.values().fold(0.0, |entropy, count| {
        let probability = *count as f64 / len;
        entropy - probability * probability.log2()
    })
}

static PLACEHOLDER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\[REDACTED:[a-z_]+:[^\r\n]{0,4}?\.\.\.[0-9a-f]{8}\]")
        .expect("placeholder pattern compiles")
});

/// True when `text` holds at least one redaction placeholder of the exact
/// shape this module writes.
pub fn contains_placeholder(text: &str) -> bool {
    PLACEHOLDER.is_match(text)
}

/// Placeholders in `after` that `before` does not already hold (counted, so a
/// second copy of an existing placeholder is also new). File writers use this
/// to refuse writing a placeholder a model copied from a replayed, redacted
/// tool result, while files that legitimately contain placeholder text (such
/// as this module's tests) stay editable.
pub fn new_placeholders<'a>(before: &str, after: &'a str) -> Vec<&'a str> {
    use std::collections::HashMap;
    let mut existing: HashMap<&str, usize> = HashMap::new();
    for found in PLACEHOLDER.find_iter(before) {
        *existing.entry(found.as_str()).or_insert(0) += 1;
    }
    let mut new = Vec::new();
    for found in PLACEHOLDER.find_iter(after) {
        match existing.get_mut(found.as_str()) {
            Some(count) if *count > 0 => *count -= 1,
            _ => new.push(found.as_str()),
        }
    }
    new
}

fn is_placeholder(value: &str) -> bool {
    let trimmed = value.trim_matches(|ch| ch == '"' || ch == '\'' || ch == ' ' || ch == '\t');
    trimmed.starts_with("[REDACTED:")
}

/// Build `[REDACTED:<kind>:<first4>...<hash8>]`. The first four characters
/// are omitted for short values so the prefix cannot reveal most of a secret.
fn placeholder(kind: &str, value: &str) -> String {
    let prefix: String = if value.chars().count() >= 12 {
        value.chars().take(4).collect()
    } else {
        String::new()
    };
    let digest = Sha256::digest(value.as_bytes());
    let hash = format!("{digest:x}");
    format!(
        "[REDACTED:{kind}:{prefix}...{}]",
        hash.get(..8).unwrap_or(&hash)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const AWS_KEY: &str = "AKIAIOSFODNN7EXAMPLE";
    const GITHUB_TOKEN: &str = "ghp_0123456789abcdefghijklmnopqrstuvwxyz";
    const GCP_KEY: &str = "AIza0123456789abcdefghijklmnopqrstuvwxy";

    fn redactor() -> Redactor {
        Redactor::with_env_values(&[("TOT_TEST_TOKEN", "env-secret-value-123")])
    }

    #[test]
    fn redacts_aws_keys_and_keeps_context() {
        let text = format!("aws_access_key_id = {AWS_KEY}\n");
        let redacted = redactor().redact_owned(&text);
        assert!(!redacted.contains(AWS_KEY), "{redacted}");
        assert!(redacted.contains("aws_access_key_id = "), "{redacted}");
        assert!(redacted.contains("[REDACTED:aws:AKIA..."), "{redacted}");
        assert!(redacted.contains("..."), "{redacted}");
    }

    #[test]
    fn redacts_github_and_gcp_tokens() {
        let redacted =
            redactor().redact_owned(&format!("remote: {GITHUB_TOKEN}\nkey: {GCP_KEY}\n"));
        assert!(!redacted.contains(GITHUB_TOKEN), "{redacted}");
        assert!(!redacted.contains(GCP_KEY), "{redacted}");
        assert!(redacted.contains("[REDACTED:github:ghp_..."), "{redacted}");
        assert!(redacted.contains("[REDACTED:gcp:AIza..."), "{redacted}");
    }

    #[test]
    fn redacts_azure_connection_string_values() {
        let text = "DefaultEndpointsProtocol=https;AccountName=demo;AccountKey=c3VwZXJzZWNyZXRrZXl2YWx1ZTEyMzQ1Njc4OTA=\n";
        let redacted = redactor().redact_owned(text);
        assert!(
            !redacted.contains("c3VwZXJzZWNyZXRrZXl2YWx1ZTEyMzQ1Njc4OTA"),
            "{redacted}"
        );
        assert!(redacted.contains("AccountKey="), "{redacted}");
        assert!(redacted.contains("[REDACTED:azure:"), "{redacted}");
    }

    #[test]
    fn redacts_bearer_headers_and_keeps_scheme_and_command() {
        let token = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.signature";
        let text = format!("curl -H \"Authorization: Bearer {token}\" https://example.test\n");
        let redacted = redactor().redact_owned(&text);
        assert!(!redacted.contains(token), "{redacted}");
        assert!(
            redacted.contains("curl -H \"Authorization: Bearer "),
            "{redacted}"
        );
        assert!(redacted.contains("[REDACTED:auth_header:"), "{redacted}");
    }

    #[test]
    fn redacts_high_entropy_basic_authorization_values() {
        let text = "Authorization: Basic dXNlcjpwYXNzd29yZA==\n";
        let redacted = redactor().redact_owned(text);
        assert!(!redacted.contains("dXNlcjpwYXNzd29yZA=="), "{redacted}");
        assert!(
            redacted.contains("Authorization: Basic [REDACTED:auth_header:"),
            "{redacted}"
        );
    }

    #[test]
    fn redacts_private_key_blocks() {
        let text = "-----BEGIN OPENSSH PRIVATE KEY-----\nb3BlbnNzaC1rZXktdjEAAAAA\n-----END OPENSSH PRIVATE KEY-----\nafter\n";
        let redacted = redactor().redact_owned(text);
        assert!(!redacted.contains("b3BlbnNzaC1rZXktdjEAAAAA"), "{redacted}");
        assert!(
            redacted.contains("[REDACTED:private_key:----..."),
            "{redacted}"
        );
        assert!(redacted.contains("after"), "{redacted}");

        let pgp =
            "-----BEGIN PGP PRIVATE KEY BLOCK-----\nbody\n-----END PGP PRIVATE KEY BLOCK-----\n";
        let redacted = redactor().redact_owned(pgp);
        assert!(!redacted.contains("body"), "{redacted}");
        assert!(redacted.contains("[REDACTED:private_key:"), "{redacted}");
    }

    #[test]
    fn env_assignments_keep_names_and_skip_ordinary_values() {
        let text = "1  DB_PASSWORD=hunter2\n2  GITHUB_TOKEN=abc123456789\n3  PORT=8080\n4  export API_KEY=\"quoted-secret\"\n5  DATABASE_URL=postgres://user:pass@db.test/app\n6  HOME=/home/user\n7  PACKAGE=src/lib.rs\n8  RUST_LOG=debug\n9  API_BASE=https://api.example.test/v1\n";
        let redacted = redactor().redact_owned(text);
        assert!(!redacted.contains("hunter2"), "{redacted}");
        assert!(!redacted.contains("abc123456789"), "{redacted}");
        assert!(!redacted.contains("quoted-secret"), "{redacted}");
        assert!(!redacted.contains("pass@db.test"), "{redacted}");
        assert!(
            redacted.contains("DB_PASSWORD=[REDACTED:env:"),
            "{redacted}"
        );
        assert!(
            redacted.contains("GITHUB_TOKEN=[REDACTED:env:"),
            "{redacted}"
        );
        assert!(
            redacted.contains("DATABASE_URL=[REDACTED:env:"),
            "{redacted}"
        );
        assert!(redacted.contains("PORT=8080"), "{redacted}");
        assert!(redacted.contains("HOME=/home/user"), "{redacted}");
        assert!(redacted.contains("PACKAGE=src/lib.rs"), "{redacted}");
        assert!(redacted.contains("RUST_LOG=debug"), "{redacted}");
        assert!(
            redacted.contains("API_BASE=https://api.example.test/v1"),
            "{redacted}"
        );
        assert!(redacted.contains("export API_KEY="), "{redacted}");
    }

    /// The exact lines from the CyberTiel report, plus code under
    /// secret-looking names. None of it is a secret.
    const PYTHON_SOURCE: &str = "from sqlalchemy import Column, Integer, Text\nfrom sqlalchemy.orm import declarative_base\n\nBase = declarative_base()\n\nclass Task(Base):\n    id = Column(Integer, primary_key=True)\n    name = Column(Text)\n\n    def get(self, task_id, user_id):\n        task = self.getbyid(task_id, user_id)\n        data = open(path).read()\n        return task\n\nprimary_key = compute(a, b)\nsecret_key = os.environ[\"SECRET_KEY\"]\napi_key = settings.api_key\ntoken = response.json()\nBASE = declarative_base()\nAPI_TOKEN = os.getenv(\"API_TOKEN\")\nif primary_key == other_key:\n    pass\n";

    #[test]
    fn source_code_assignments_are_never_redacted() {
        let redacted = redactor().redact_owned(PYTHON_SOURCE);
        assert_eq!(redacted, PYTHON_SOURCE);
        // `read` prefixes line numbers; the result must be the same.
        let numbered: String = PYTHON_SOURCE
            .lines()
            .enumerate()
            .map(|(index, line)| format!("{:>3}  {line}\n", index + 1))
            .collect();
        assert_eq!(redactor().redact_owned(&numbered), numbered);
    }

    #[test]
    fn secret_literals_in_source_are_still_redacted() {
        // Built at runtime so no token-shaped literal is committed.
        let quoted = format!("insecure-{}", "aZ9".repeat(4));
        let opaque = ["Zx", "81", "Kq", "0L", "mP", "2v", "B7", "wR"].concat();
        let aws_tail = "Z".repeat(16);
        let text = format!(
            "secret_key = \"{quoted}\"\naws_secret = AKIA{aws_tail}\nclient_token = {opaque}\n"
        );
        let redacted = redactor().redact_owned(&text);
        assert!(!redacted.contains(&quoted), "{redacted}");
        assert!(!redacted.contains(&opaque), "{redacted}");
        assert!(!redacted.contains(&aws_tail), "{redacted}");
        assert!(
            redacted.contains("secret_key = [REDACTED:env:"),
            "{redacted}"
        );
    }

    #[test]
    fn browser_references_only_disambiguate_generic_source_values() {
        let source = "1  W = window.innerWidth;\n2  H = document.documentElement.clientHeight;\n";
        assert_eq!(redactor().redact_attachment("scene.js", source), source);
        assert!(
            !redactor()
                .redact_attachment(".env", source)
                .contains("window.innerWidth")
        );
        let exact = Redactor::with_env_values(&[("TEST_TOKEN", "window.innerWidth")]);
        assert!(
            !exact
                .redact_attachment("scene.js", source)
                .contains("window.innerWidth")
        );
        for line in ["DB_PASSWORD=window.innerWidth", "X=\"window.innerWidth\""] {
            assert!(contains_placeholder(
                &redactor().redact_attachment("scene.html", line)
            ));
        }
    }

    #[test]
    fn placeholders_are_detected_by_exact_shape() {
        let long = placeholder("env", "Column(Text)");
        assert!(contains_placeholder(&long), "{long}");
        assert!(contains_placeholder(&placeholder("env", "short")));
        assert!(!contains_placeholder("see [REDACTED:env:...] in the docs"));
        assert!(!contains_placeholder("[REDACTED]"));
    }

    #[test]
    fn new_placeholders_ignores_ones_already_in_the_file() {
        let one = placeholder("aws", "AKIAZZZZZZZZZZZZZZZZ");
        let two = placeholder("env", "Column(Text)");
        let before = format!("fixture = \"{one}\"\n");
        let kept = format!("fixture = \"{one}\"\nother = 1\n");
        assert!(new_placeholders(&before, &kept).is_empty());
        let added = format!("fixture = \"{one}\"\nname = {two}\n");
        assert_eq!(new_placeholders(&before, &added), vec![two.as_str()]);
        let doubled = format!("{one}\n{one}\n");
        assert_eq!(new_placeholders(&before, &doubled), vec![one.as_str()]);
    }

    #[test]
    fn redacts_exact_environment_values() {
        let redacted = redactor().redact_owned("the value is env-secret-value-123 here");
        assert!(!redacted.contains("env-secret-value-123"), "{redacted}");
        assert!(redacted.contains("[REDACTED:env:env-..."), "{redacted}");
    }

    #[test]
    fn leaves_paths_commands_and_ordinary_text_alone() {
        let text =
            "nmap example.test\n/home/user/.ssh/id_rsa\nAuthorization: Bearer authentication\n";
        let redacted = redactor().redact_owned(text);
        assert_eq!(redacted, text);
    }

    #[test]
    fn disabled_returns_the_input_untouched() {
        let redactor = Redactor::new(false);
        let text = format!("{AWS_KEY}\n");
        assert!(matches!(redactor.redact(&text), Cow::Borrowed(_)));
        assert_eq!(redactor.redact_owned(&text), text);
    }

    #[test]
    fn redaction_is_idempotent() {
        let text = format!("key = {AWS_KEY}\nDB_PASSWORD=hunter2\n");
        let once = redactor().redact_owned(&text);
        let twice = redactor().redact_owned(&once);
        assert_eq!(once, twice);
    }

    #[test]
    fn same_value_has_same_placeholder_and_different_values_differ() {
        let redactor = redactor();
        let one = redactor.redact_owned(&format!("{AWS_KEY} and {AWS_KEY}"));
        assert_eq!(one.matches("[REDACTED:aws:").count(), 2);
        let left = one.split(" and ").next().unwrap().to_string();
        let right = one.split(" and ").nth(1).unwrap().to_string();
        assert_eq!(left, right);
        let other = redactor.redact_owned("AKIAZZZZZZZZZZZZZZZZ");
        assert_ne!(left, other);
    }

    #[test]
    fn short_values_do_not_leak_a_prefix() {
        let redactor = Redactor::with_env_values(&[("TOT_PASSWORD", "abcdefgh")]);
        let redacted = redactor.redact_owned("abcdefgh");
        assert!(redacted.starts_with("[REDACTED:env:..."), "{redacted}");
    }

    #[test]
    fn redaction_stays_under_five_milliseconds() {
        let redactor = Redactor::new(true);
        let text = "PORT 443 open\nserver: nginx\n".repeat(2048);
        // Warm the regex so the measurement covers redaction, not compilation.
        let _ = redactor.redact_owned(&text);
        // The fastest of several runs: scheduling noise on a loaded test
        // machine only ever adds time.
        let mut per_result = std::time::Duration::MAX;
        for _ in 0..20 {
            let started = std::time::Instant::now();
            let redacted = redactor.redact_owned(&text);
            per_result = per_result.min(started.elapsed());
            assert!(!redacted.is_empty());
        }
        assert!(
            per_result < std::time::Duration::from_millis(5),
            "redaction took {per_result:?} per 61 KB result"
        );
    }

    #[test]
    fn a_provider_token_in_any_assignment_keeps_its_kind() {
        assert_eq!(refine_kind("env_generic", "AKIAIOSFODNN7EXAMPLE"), "aws");
        assert_eq!(refine_kind("env", "AKIAIOSFODNN7EXAMPLE"), "aws");
        assert_eq!(refine_kind("env_generic", "plain"), "env");
    }
}
