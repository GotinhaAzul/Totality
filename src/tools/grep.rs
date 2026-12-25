//! `grep` tool.

use std::path::Path;

use async_trait::async_trait;
use globset::Glob;
use ignore::WalkBuilder;
use regex::{Regex, RegexBuilder};
use serde_json::{Value, json};

use crate::text::clip;
use crate::tools::read::split_lines;
use crate::tools::{
    Tool, ToolContext, ToolPack, ToolResult, display_path, optional_bool, optional_str,
    optional_u64, required_str,
};

const MAX_MATCHES: usize = 200;
const MAX_CONTEXT: usize = 5;
const MAX_LINE_CHARS: usize = 400;

/// Formats that never hold searchable text. A directory search passes over
/// them without reading the file or reporting it: a repository with
/// screenshots would otherwise pay for the same list on every search.
const MEDIA_EXTENSIONS: &[&str] = &[
    "png", "jpg", "jpeg", "gif", "webp", "avif", "ico", "bmp", "tif", "tiff", "mp3", "mp4", "m4a",
    "mov", "mkv", "webm", "avi", "wav", "ogg", "flac", "woff", "woff2", "ttf", "otf", "eot",
];

fn is_media(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            MEDIA_EXTENSIONS
                .iter()
                .any(|media| extension.eq_ignore_ascii_case(media))
        })
}

pub struct GrepTool;

impl GrepTool {}

#[async_trait]
impl Tool for GrepTool {
    fn name(&self) -> &'static str {
        "grep"
    }

    fn description(&self) -> &'static str {
        "Regex search with optional context and glob filter; gitignore-aware."
    }

    fn schema(&self) -> Value {
        crate::tools::object_schema(
            json!({
                "pattern": {"type": "string", "description": "Rust regex to search for."},
                "path": {"type": "string", "description": "File or directory to search (default: working directory)."},
                "glob": {"type": "string", "description": "Only search files matching this glob, e.g. \"**/*.rs\"."},
                "context": {"type": "integer", "description": "Lines of context before and after each match (0-5)."},
                "max_matches": {"type": "integer", "description": "Stop after this many matches (default 200)."},
                "case_sensitive": {"type": "boolean", "description": "Match case exactly (default false)."}
            }),
            &["pattern"],
        )
    }

    fn pack(&self) -> ToolPack {
        ToolPack::Core
    }

    fn read_only(&self) -> bool {
        true
    }

    async fn call(&self, ctx: &ToolContext, args: Value) -> ToolResult {
        match run(ctx, &args) {
            Ok(result) => result,
            Err(err) => err,
        }
    }
}

/// One output line and whether the output may be cut before it (the start
/// of a context group or a separator), so a cut never splits a match from
/// its context.
struct OutLine {
    text: String,
    is_match: bool,
    cut_before: bool,
}

struct ScanOutcome {
    matches: usize,
    truncated: bool,
    had_hit: bool,
}

impl ScanOutcome {
    fn none() -> Self {
        Self {
            matches: 0,
            truncated: false,
            had_hit: false,
        }
    }
}

fn run(ctx: &ToolContext, args: &Value) -> Result<ToolResult, ToolResult> {
    let pattern = required_str(args, "pattern")?;
    let context = optional_u64(args, "context")
        .unwrap_or(0)
        .min(MAX_CONTEXT as u64) as usize;
    let max_matches = optional_u64(args, "max_matches")
        .unwrap_or(MAX_MATCHES as u64)
        .clamp(1, MAX_MATCHES as u64) as usize;
    let case_sensitive = optional_bool(args, "case_sensitive").unwrap_or(false);

    let build = |source: &str| {
        RegexBuilder::new(source)
            .case_insensitive(!case_sensitive)
            .build()
    };
    // An invalid regex is almost always code pasted as a pattern (`foo(`,
    // `arr[0]`). Searching it literally answers the question instead of
    // spending a turn on an error.
    let (regex, fallback) = match build(&pattern) {
        Ok(regex) => (regex, None),
        Err(err) => {
            let reason = err
                .to_string()
                .lines()
                .rev()
                .find(|line| !line.trim().is_empty())
                .unwrap_or("parse error")
                .trim()
                .trim_start_matches("error: ")
                .to_string();
            let literal = build(&regex::escape(&pattern)).map_err(|err| {
                ToolResult::err(
                    "bad_pattern",
                    format!(r#"invalid regex: {err}; example: "fn\s+\w+\(" matches a function signature."#),
                )
            })?;
            let note = format!(
                "note: {pattern:?} is not a valid regex ({reason}); searched it as literal text. Rust regex has no look-around or backreferences; escape ( [ {{ . * + ? | with \\ for regex matching."
            );
            (literal, Some(note))
        }
    };
    let prefix = fallback
        .as_ref()
        .map(|note| format!("{note}\n"))
        .unwrap_or_default();

    let include_hidden = optional_str(args, "glob")
        .is_some_and(|glob| crate::tools::glob_names_hidden(&glob))
        || crate::tools::glob_names_hidden(&raw_path_hint(args));
    let matcher = match optional_str(args, "glob") {
        Some(glob) => {
            let compiled = Glob::new(&glob).map_err(|err| {
                ToolResult::err(
                    "bad_glob",
                    format!(
                        r#"invalid glob {glob:?}: {err}; example: "**/*.rs" matches Rust sources."#
                    ),
                )
            })?;
            Some(compiled.compile_matcher())
        }
        None => None,
    };

    let raw = optional_str(args, "path").unwrap_or_else(|| ".".to_string());

    let mut out: Vec<OutLine> = Vec::new();
    let mut matches = 0usize;
    let mut files_with_matches = 0usize;
    let mut truncated = false;
    let mut skipped: Vec<String> = Vec::new();
    let root_display;

    // `artifact:out-3` searches a stored tool result without a file, so a
    // fetched page can be searched after the fact.
    if let Some(id) = raw.strip_prefix("artifact:") {
        let id = id.trim();
        let text = ctx.artifacts.read_all(id).map_err(|err| {
            ToolResult::err(
                "NO_ARTIFACT",
                format!("cannot read artifact {id:?}: {err}; pass an artifact id named by a result or fetch"),
            )
        })?;
        root_display = format!("artifact:{id}");
        let label = root_display.clone();
        let outcome = scan_text(&label, &text, &regex, context, max_matches, &mut out);
        matches = outcome.matches;
        truncated = outcome.truncated;
        if outcome.had_hit {
            files_with_matches = 1;
        }
    } else {
        let root = ctx.resolve(&raw)?;
        root_display = rel_display(&ctx.cwd, &root);
        let metadata = std::fs::metadata(&root).map_err(|err| {
            ToolResult::err(
                "NO_SUCH_PATH",
                format!("cannot search {root_display}: {err}. Pass an existing file or directory."),
            )
        })?;

        if metadata.is_file() {
            let label = rel_display(&ctx.cwd, &root);
            let outcome = scan_file(
                &root,
                &label,
                &regex,
                context,
                max_matches,
                &mut out,
                &mut skipped,
            );
            matches = outcome.matches;
            truncated = outcome.truncated;
            if outcome.had_hit {
                files_with_matches = 1;
            }
        } else {
            let mut walker = WalkBuilder::new(&root);
            crate::tools::configure_walker(&mut walker, include_hidden);

            for entry in walker.build() {
                if ctx.is_cancelled() {
                    return Err(ToolResult::err("cancelled", "grep was cancelled"));
                }
                if truncated && matches >= max_matches {
                    break;
                }
                let Some(entry) = crate::tools::file_entry(entry) else {
                    continue;
                };
                let path = entry.path();
                if let Some(matcher) = &matcher {
                    let rel_root = path.strip_prefix(&root).unwrap_or(path);
                    let rel_cwd = path.strip_prefix(&ctx.cwd).unwrap_or(rel_root);
                    if !matcher.is_match(rel_root) && !matcher.is_match(rel_cwd) {
                        continue;
                    }
                } else if is_media(path) {
                    // Named by path or glob, a media file is still reported.
                    continue;
                }
                let label = rel_display(&ctx.cwd, path);
                if matches >= max_matches {
                    // The cap is reached; only one more hit makes the result
                    // incomplete.
                    let more = scan_file(path, &label, &regex, 0, 1, &mut Vec::new(), &mut skipped);
                    truncated = more.had_hit;
                    continue;
                }
                let outcome = scan_file(
                    path,
                    &label,
                    &regex,
                    context,
                    max_matches - matches,
                    &mut out,
                    &mut skipped,
                );
                matches += outcome.matches;
                if outcome.had_hit {
                    files_with_matches += 1;
                }
                if outcome.truncated {
                    truncated = true;
                }
            }
        }
    }

    // Say what was not searched. A UTF-16 file now decodes and is searched, so
    // only real binary is skipped, and silence about it reads as "no match".
    let mut prefix = prefix;
    if !skipped.is_empty() {
        let shown: Vec<&str> = skipped.iter().take(5).map(String::as_str).collect();
        let more = skipped.len().saturating_sub(shown.len());
        let more = if more > 0 {
            format!(", and {more} more")
        } else {
            String::new()
        };
        prefix.push_str(&format!(
            "[skipped {} unreadable binary file(s): {}{more}; they were not searched]\n",
            skipped.len(),
            shown.join(", ")
        ));
    }

    if matches == 0 {
        let text = format!("{prefix}no matches for {pattern:?} in {root_display}");
        return Ok(ToolResult::ok(text).with_details(json!({
            "matches": 0,
            "files": 0,
            "truncated": false,
            "skipped": skipped.len(),
            "literal_fallback": fallback.is_some(),
        })));
    }

    // Fit whole groups within the result budget, so the loop never cuts the
    // output mid-line and the trailer states what was shown.
    let budget = ctx
        .caps
        .tool_budget()
        .saturating_sub(prefix.chars().count() + 120);
    let mut keep = out.len();
    let mut used = 0usize;
    let mut last_cut = 0usize;
    for (index, line) in out.iter().enumerate() {
        if line.cut_before {
            last_cut = index;
        }
        used += line.text.chars().count() + 1;
        if used > budget && index > 0 {
            keep = if last_cut > 0 { last_cut } else { index };
            break;
        }
    }
    // Drop a trailing separator left at the cut.
    while keep > 0 && out[keep - 1].text == "--" && !out[keep - 1].is_match {
        keep -= 1;
    }
    let shown = out[..keep].iter().filter(|line| line.is_match).count();
    let lines: Vec<&str> = out[..keep].iter().map(|line| line.text.as_str()).collect();
    let mut text = prefix + &lines.join("\n");
    let more = if truncated { "+" } else { "" };
    if shown < matches {
        text.push_str(&format!(
            "\n[{shown} of {matches}{more} matches shown; narrow the pattern or pass path= or glob=]"
        ));
    } else if truncated {
        text.push_str(&format!(
            "\n[truncated at {max_matches} matches; narrow the pattern, path, or glob]"
        ));
    }
    Ok(ToolResult::ok(text).with_details(json!({
        "matches": matches,
        "shown": shown,
        "files": files_with_matches,
        "skipped": skipped.len(),
        "truncated": truncated || shown < matches,
        "literal_fallback": fallback.is_some(),
    })))
}

fn scan_file(
    path: &Path,
    label: &str,
    regex: &Regex,
    context: usize,
    budget: usize,
    out: &mut Vec<OutLine>,
    skipped: &mut Vec<String>,
) -> ScanOutcome {
    if budget == 0 {
        return ScanOutcome::none();
    }
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(_) => return ScanOutcome::none(),
    };
    if bytes.is_empty() {
        return ScanOutcome::none();
    }
    let text = match crate::tools::encoding::decode(&bytes) {
        crate::tools::encoding::Decoded::Text { text, .. } => text,
        crate::tools::encoding::Decoded::Binary => {
            // A tree of binaries must not grow this list without bound;
            // the trailer shows the first few and the count.
            if skipped.len() < 200 {
                skipped.push(label.to_string());
            }
            return ScanOutcome::none();
        }
    };
    scan_text(label, &text, regex, context, budget, out)
}

/// Search already-decoded text (a file or an artifact).
fn scan_text(
    label: &str,
    text: &str,
    regex: &Regex,
    context: usize,
    budget: usize,
    out: &mut Vec<OutLine>,
) -> ScanOutcome {
    if budget == 0 {
        return ScanOutcome::none();
    }
    let lines = split_lines(text);
    if lines.is_empty() {
        return ScanOutcome::none();
    }

    let mut hits: Vec<usize> = Vec::new();
    for (index, line) in lines.iter().enumerate() {
        if regex.is_match(line) {
            hits.push(index);
        }
    }
    if hits.is_empty() {
        return ScanOutcome::none();
    }

    let take = budget.min(hits.len());
    let mut emitted_until: Option<usize> = None;
    for hit in hits.iter().take(take) {
        let lo = hit.saturating_sub(context);
        let hi = (*hit + context).min(lines.len() - 1);
        let previous = emitted_until;
        let start = previous.map(|prev| (prev + 1).max(lo)).unwrap_or(lo);
        if start > hi {
            continue;
        }
        // A separator marks a gap between context groups. Without context
        // lines every hit already stands alone, so it would only add a line
        // per match (as in grep itself, which prints none there).
        let new_group = previous.map(|prev| lo > prev + 1).unwrap_or(true);
        if context > 0 && previous.is_some() && new_group {
            out.push(OutLine {
                text: "--".to_string(),
                is_match: false,
                cut_before: true,
            });
        }
        for (offset, line) in lines[start..=hi].iter().enumerate() {
            let index = start + offset;
            let line = clip(line, MAX_LINE_CHARS);
            let is_match = hits.binary_search(&index).is_ok();
            let text = if is_match {
                format!("{label}:{}:{line}", index + 1)
            } else {
                format!("{label}-{}-{line}", index + 1)
            };
            out.push(OutLine {
                text,
                is_match,
                cut_before: offset == 0 && (new_group || context == 0),
            });
        }
        emitted_until = Some(hi);
    }

    ScanOutcome {
        matches: take,
        truncated: hits.len() > take,
        had_hit: true,
    }
}

/// The `path` argument, for deciding whether hidden entries were asked for.
fn raw_path_hint(args: &Value) -> String {
    optional_str(args, "path").unwrap_or_default()
}

fn rel_display(cwd: &Path, path: &Path) -> String {
    let display = display_path(cwd, path);
    if display.is_empty() {
        ".".to_string()
    } else {
        display
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::write::test_context;
    use serde_json::json;

    #[tokio::test]
    async fn output_ends_on_a_whole_match_and_counts_what_was_shown() {
        let dir = tempfile::tempdir().unwrap();
        let body: String = (1..=150)
            .map(|n| format!("fn handler_{n}(request: Request) -> Response {{ todo!() }}\n"))
            .collect();
        std::fs::write(dir.path().join("a.rs"), body).unwrap();
        let ctx = test_context(dir.path());

        let result = GrepTool
            .call(&ctx, json!({"pattern": "fn ", "path": "a.rs"}))
            .await;
        assert!(!result.is_error, "{}", result.content);
        assert!(result.content.chars().count() <= ctx.caps.tool_budget());
        let details = result.details.unwrap();
        let shown = details["shown"].as_u64().unwrap() as usize;
        assert!(shown > 5 && shown < 150, "{shown}");
        let (body, trailer) = result.content.rsplit_once('\n').unwrap();
        assert_eq!(
            trailer,
            format!("[{shown} of 150 matches shown; narrow the pattern or pass path= or glob=]")
        );
        assert_eq!(body.lines().count(), shown);
        for line in body.lines() {
            assert!(line.ends_with("{ todo!() }"), "{line}");
        }

        // With context, the cut falls between groups.
        let grouped = GrepTool
            .call(
                &ctx,
                json!({"pattern": "handler_\\d*0\\(", "path": "a.rs", "context": 2}),
            )
            .await;
        let body = grouped.content.rsplit_once('\n').unwrap().0;
        assert!(!body.ends_with("--"), "{}", grouped.content);
        let last = body.lines().last().unwrap();
        assert!(
            last.starts_with("a.rs-"),
            "group ends on its trailing context: {last}"
        );
    }

    #[tokio::test]
    async fn separators_appear_only_between_context_groups() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("a.txt"),
            "hit one\nfiller\nfiller\nfiller\nhit two\nfiller\nfiller\nfiller\nhit three\n",
        )
        .unwrap();
        let ctx = test_context(dir.path());

        let plain = GrepTool
            .call(&ctx, json!({"pattern": "hit", "path": "a.txt"}))
            .await;
        assert!(!plain.is_error, "{}", plain.content);
        assert!(
            plain.content.contains("a.txt:5:hit two"),
            "{}",
            plain.content
        );
        assert!(
            !plain.content.lines().any(|line| line == "--"),
            "no separators without context lines: {}",
            plain.content
        );

        let grouped = GrepTool
            .call(
                &ctx,
                json!({"pattern": "hit", "path": "a.txt", "context": 1}),
            )
            .await;
        assert_eq!(
            grouped.content.lines().filter(|line| *line == "--").count(),
            2,
            "{}",
            grouped.content
        );
    }

    #[tokio::test]
    async fn reports_matches_with_context_markers() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "one\ntwo\nthree\n").unwrap();
        let ctx = test_context(dir.path());

        let result = GrepTool
            .call(
                &ctx,
                json!({"pattern": "two", "path": "a.txt", "context": 1, "case_sensitive": true}),
            )
            .await;
        assert!(!result.is_error, "{}", result.content);
        assert!(result.content.contains("a.txt:2:two"), "{}", result.content);
        assert!(result.content.contains("a.txt-1-one"), "{}", result.content);
        assert!(
            result.content.contains("a.txt-3-three"),
            "{}",
            result.content
        );
        assert_eq!(result.details.unwrap()["matches"].as_u64(), Some(1));
    }

    #[tokio::test]
    async fn defaults_to_case_insensitive() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("b.txt"), "TWO\n").unwrap();
        let ctx = test_context(dir.path());

        let result = GrepTool.call(&ctx, json!({"pattern": "two"})).await;
        assert!(!result.is_error, "{}", result.content);
        assert!(result.content.contains("b.txt:1:TWO"), "{}", result.content);
    }

    #[tokio::test]
    async fn invalid_regex_falls_back_to_a_literal_search() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.rs"), "let v = call(arr[0]);\nother\n").unwrap();
        let ctx = test_context(dir.path());

        let result = GrepTool.call(&ctx, json!({"pattern": "call(arr["})).await;
        assert!(!result.is_error, "{}", result.content);
        assert!(
            result.content.contains("searched it as literal text"),
            "{}",
            result.content
        );
        assert!(result.content.contains("a.rs:1"), "{}", result.content);
        assert_eq!(result.details.unwrap()["literal_fallback"], true);
    }

    #[tokio::test]
    async fn utf16_files_are_searched_and_binary_files_are_reported() {
        let dir = tempfile::tempdir().unwrap();
        let mut utf16 = vec![0xff, 0xfe];
        for unit in "app.title=Nimbus\r\n".encode_utf16() {
            utf16.extend(unit.to_le_bytes());
        }
        std::fs::write(dir.path().join("strings_en.txt"), utf16).unwrap();
        std::fs::write(dir.path().join("blob.bin"), [0u8, 1, 2, 3]).unwrap();
        let ctx = test_context(dir.path());

        let result = GrepTool.call(&ctx, json!({"pattern": "Nimbus"})).await;
        assert!(!result.is_error, "{}", result.content);
        assert!(
            result.content.contains("strings_en.txt:1:app.title=Nimbus"),
            "{}",
            result.content
        );
        assert!(
            result.content.contains("skipped 1 unreadable binary file"),
            "{}",
            result.content
        );
        assert!(result.content.contains("blob.bin"), "{}", result.content);
    }

    #[tokio::test]
    async fn media_files_are_reported_only_when_asked_for() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("shot.PNG"), [0x89u8, b'P', 0, 0]).unwrap();
        std::fs::write(dir.path().join("a.txt"), "needle\n").unwrap();
        let ctx = test_context(dir.path());

        let broad = GrepTool.call(&ctx, json!({"pattern": "needle"})).await;
        assert_eq!(broad.content, "a.txt:1:needle");
        assert_eq!(broad.details.unwrap()["skipped"].as_u64(), Some(0));
        for named in [
            json!({"pattern": "needle", "path": "shot.PNG"}),
            json!({"pattern": "needle", "glob": "*.PNG"}),
        ] {
            let result = GrepTool.call(&ctx, named).await;
            assert!(
                result.content.contains("skipped 1 unreadable binary file"),
                "{}",
                result.content
            );
            assert_eq!(result.details.unwrap()["skipped"].as_u64(), Some(1));
        }
    }

    #[tokio::test]
    async fn an_artifact_is_searchable_by_id() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = test_context(dir.path());
        let artifact = ctx
            .artifacts
            .write("first line\nneedle 9110 lives here\nlast line\n")
            .unwrap();
        let result = GrepTool
            .call(
                &ctx,
                json!({"pattern": "needle 9110", "context": 1, "path": format!("artifact:{}", artifact.id)}),
            )
            .await;
        assert!(!result.is_error, "{}", result.content);
        assert!(
            result
                .content
                .contains(&format!("artifact:{}:2:needle 9110", artifact.id)),
            "{}",
            result.content
        );
        assert!(
            result.content.contains("first line"),
            "context lines come from the artifact: {}",
            result.content
        );
    }

    #[tokio::test]
    async fn no_matches_is_success() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "alpha\n").unwrap();
        let ctx = test_context(dir.path());

        let result = GrepTool.call(&ctx, json!({"pattern": "zzz"})).await;
        assert!(!result.is_error, "{}", result.content);
        assert!(result.content.contains("no matches"), "{}", result.content);
    }

    #[tokio::test]
    async fn glob_filter_limits_files() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "needle\n").unwrap();
        std::fs::write(dir.path().join("b.rs"), "needle\n").unwrap();
        let ctx = test_context(dir.path());

        let result = GrepTool
            .call(&ctx, json!({"pattern": "needle", "glob": "*.rs"}))
            .await;
        assert!(!result.is_error, "{}", result.content);
        assert!(
            result.content.contains("b.rs:1:needle"),
            "{}",
            result.content
        );
        assert!(!result.content.contains("a.txt"), "{}", result.content);
    }

    #[tokio::test]
    async fn reaching_the_cap_is_truncation_only_when_more_matches_exist() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "needle\n").unwrap();
        std::fs::write(dir.path().join("b.txt"), "hay\n").unwrap();
        let ctx = crate::tools::write::test_context(dir.path());
        let args = json!({"pattern": "needle", "path": ".", "max_matches": 1});
        let exact = GrepTool.call(&ctx, args.clone()).await;
        assert_eq!(exact.details.unwrap()["truncated"], false);
        std::fs::write(dir.path().join("c.txt"), "needle\n").unwrap();
        let more = GrepTool.call(&ctx, args).await;
        assert_eq!(more.details.unwrap()["truncated"], true);
    }
}
