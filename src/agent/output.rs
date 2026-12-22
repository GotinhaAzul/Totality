//! Recovery for imperfect model output.
//!
//! Local models served through chat templates without a reasoning or tool
//! parser put `<think>` blocks in content, write tool calls as text, and
//! sometimes fall into exact repetition loops. Everything here is pure and
//! deterministic so the loop can apply it without guessing.

use serde_json::{Map, Value, json};

use super::repair::{ToolName, resolve_tool_name};

// ---------------------------------------------------------------------------
// Reasoning tags

/// Tags that open a reasoning block in content: `<think>`, `<thinking>`, and
/// the gpt-oss (harmony) analysis channel.
const OPEN_TAGS: [&str; 3] = ["<think>", "<thinking>", "<|channel|>analysis<|message|>"];
/// Tags that close one. A harmony analysis message ends at `<|end|>`, or at
/// the final channel when the engine dropped the end marker.
const CLOSE_TAGS: [&str; 4] = [
    "</think>",
    "</thinking>",
    "<|end|>",
    "<|channel|>final<|message|>",
];
/// Harmony framing that carries no text in either state.
const DROP_TAGS: [&str; 4] = [
    "<|start|>assistant",
    "<|channel|>final<|message|>",
    "<|end|>",
    "<|return|>",
];

/// A piece of streamed content, routed by whether it sat inside a think block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Piece {
    Text(String),
    Reasoning(String),
}

/// Splits `<think>...</think>` (and harmony `<|channel|>analysis` messages)
/// out of streamed content. Tags may arrive split across deltas, so a
/// possible tag prefix at the end of a delta is held back until the next one
/// decides it.
#[derive(Debug, Default)]
pub struct ThinkSplitter {
    inside: bool,
    opened: bool,
    pending: String,
}

impl ThinkSplitter {
    pub fn push(&mut self, delta: &str) -> Vec<Piece> {
        let mut buf = std::mem::take(&mut self.pending);
        buf.push_str(delta);
        let mut out = Vec::new();
        loop {
            let toggles: &[&str] = if self.inside { &CLOSE_TAGS } else { &OPEN_TAGS };
            let toggle = find_first(&buf, toggles);
            let drop = find_first(&buf, &DROP_TAGS);
            // A toggle wins a tie: `<|end|>` closes analysis, else is dropped.
            let next = match (toggle, drop) {
                (Some(t), Some(d)) if d.0 < t.0 => Some((d, false)),
                (Some(t), _) => Some((t, true)),
                (None, Some(d)) => Some((d, false)),
                (None, None) => None,
            };
            if let Some(((at, len), flips)) = next {
                self.emit(&mut out, &buf[..at]);
                buf.drain(..at + len);
                if flips {
                    self.inside = !self.inside;
                    self.opened |= self.inside;
                }
                continue;
            }
            let keep = partial_suffix(&buf, toggles).max(partial_suffix(&buf, &DROP_TAGS));
            let head = buf.len() - keep;
            self.emit(&mut out, &buf[..head]);
            buf.drain(..head);
            self.pending = buf;
            return out;
        }
    }

    /// Emit anything held back at the end of the stream.
    pub fn flush(&mut self) -> Vec<Piece> {
        let rest = std::mem::take(&mut self.pending);
        let mut out = Vec::new();
        self.emit(&mut out, &rest);
        out
    }

    /// Whether an opening tag was seen in content.
    pub fn opened(&self) -> bool {
        self.opened
    }

    fn emit(&self, out: &mut Vec<Piece>, text: &str) {
        if text.is_empty() {
            return;
        }
        match (out.last_mut(), self.inside) {
            (Some(Piece::Reasoning(last)), true) | (Some(Piece::Text(last)), false) => {
                last.push_str(text)
            }
            (_, true) => out.push(Piece::Reasoning(text.to_string())),
            (_, false) => out.push(Piece::Text(text.to_string())),
        }
    }
}

fn find_first(haystack: &str, tags: &[&str]) -> Option<(usize, usize)> {
    tags.iter()
        .filter_map(|tag| haystack.find(tag).map(|at| (at, tag.len())))
        // Earliest match; the longest tag at that position.
        .min_by_key(|&(at, len)| (at, std::cmp::Reverse(len)))
}

/// Length of the longest suffix of `text` that is a proper prefix of a tag.
fn partial_suffix(text: &str, tags: &[&str]) -> usize {
    tags.iter()
        .flat_map(|tag| (1..tag.len()).map(move |k| &tag[..k]))
        .filter(|prefix| text.ends_with(prefix))
        .map(str::len)
        .max()
        .unwrap_or(0)
}

/// Templates that put `<think>` in the prompt stream only the closing tag.
/// Returns `(reasoning, content)` when content holds such a dangling close.
pub fn split_unopened_think(content: &str) -> Option<(String, String)> {
    let (at, len) = find_first(content, &CLOSE_TAGS[..2])?;
    Some((
        content[..at].trim().to_string(),
        content[at + len..].trim_start().to_string(),
    ))
}

/// Split complete content into `(text, reasoning)` with the same rules the
/// stream uses: inline think blocks, harmony channels, and a dangling close.
pub fn split_reasoning(content: &str) -> (String, String) {
    let mut splitter = ThinkSplitter::default();
    let mut pieces = splitter.push(content);
    pieces.extend(splitter.flush());
    let (mut text, mut reasoning) = (String::new(), String::new());
    for piece in pieces {
        match piece {
            Piece::Text(t) => text.push_str(&t),
            Piece::Reasoning(r) => reasoning.push_str(&r),
        }
    }
    if !splitter.opened()
        && let Some((before, after)) = split_unopened_think(&text)
    {
        reasoning.push_str(&before);
        text = after;
    }
    if splitter.opened() {
        text = text.trim_start().to_string();
    }
    (text, reasoning)
}

/// Assistant content as it may be replayed to the model: every reasoning
/// block removed, so old sessions written before reasoning was split out
/// never leak chain-of-thought into the next prompt.
pub fn strip_reasoning_markup(content: &str) -> String {
    split_reasoning(content).0
}

// ---------------------------------------------------------------------------
// Repetition

/// A loop must span at least this many bytes...
const REPEAT_MIN_SPAN: usize = 600;
/// ...and repeat its unit at least this many times.
const REPEAT_MIN_REPEATS: usize = 5;
const REPEAT_MAX_PERIOD: usize = 400;
const REPEAT_CHECK_EVERY: usize = 256;

/// Words in the window the near-loop check reads from the end of reasoning.
const NEAR_LOOP_WINDOW_WORDS: usize = 600;
/// The window is a loop when fewer than this share of its word trigrams are
/// distinct. A loop of P words collapses to about P distinct trigrams, so
/// this catches cycles up to ~120 words. Ordinary reasoning sits far above
/// it, and so does a formulaic list with one changing word in every 15.
const NEAR_LOOP_MAX_DISTINCT: f64 = 0.2;
/// Bytes read from the end of the buffer to find the window. Bounds the cost
/// of each check on very long reasoning.
const NEAR_LOOP_SCAN_BYTES: usize = 32 * 1024;

/// Watches a growing buffer for a repeating tail.
#[derive(Debug, Default)]
pub struct RepetitionGuard {
    checked: usize,
    /// Also stop on near-repetition (see [`near_loop_tail`]). Only safe for
    /// reasoning: visible content can be legitimately repetitive.
    near_loops: bool,
}

impl RepetitionGuard {
    /// A guard for chain-of-thought: exact loops and near-loops.
    pub fn reasoning() -> Self {
        Self {
            near_loops: true,
            ..Self::default()
        }
    }

    /// The byte length to keep when `text` now ends in a degenerate loop.
    /// Checks at most every `REPEAT_CHECK_EVERY` bytes of growth.
    pub fn check(&mut self, text: &str) -> Option<usize> {
        if text.len() < self.checked + REPEAT_CHECK_EVERY {
            return None;
        }
        self.checked = text.len();
        degenerate_tail(text).or_else(|| {
            if self.near_loops {
                near_loop_tail(text)
            } else {
                None
            }
        })
    }
}

/// If the last `NEAR_LOOP_WINDOW_WORDS` words of `text` are a loop that is not
/// byte-exact (`Good. Good.\nGood! good.`, a few sentences cycling in random
/// order, a paragraph too long for [`degenerate_tail`]), return the byte
/// length that keeps everything before the window.
///
/// Words are lowercase alphanumeric runs, so whitespace, punctuation and case
/// noise do not hide a loop. The test is the share of distinct word trigrams.
pub fn near_loop_tail(text: &str) -> Option<usize> {
    let mut start = text.len().saturating_sub(NEAR_LOOP_SCAN_BYTES);
    while !text.is_char_boundary(start) {
        start += 1;
    }
    let tail = &text[start..];
    let mut words: Vec<(usize, &str)> = Vec::new();
    let mut word_start = None;
    for (at, ch) in tail.char_indices().chain([(tail.len(), ' ')]) {
        match (ch.is_alphanumeric(), word_start) {
            (true, None) => word_start = Some(at),
            (false, Some(begin)) => {
                words.push((begin, &tail[begin..at]));
                word_start = None;
            }
            _ => {}
        }
    }
    // A word cut by the scan boundary is not a real word; with the window
    // full it is never inside it anyway.
    if words.len() < NEAR_LOOP_WINDOW_WORDS {
        return None;
    }
    let window = &words[words.len() - NEAR_LOOP_WINDOW_WORDS..];
    let lower: Vec<String> = window.iter().map(|(_, w)| w.to_lowercase()).collect();
    let trigrams = lower.len() - 2;
    let distinct: std::collections::HashSet<&[String]> = lower.windows(3).collect();
    if (distinct.len() as f64) < (trigrams as f64) * NEAR_LOOP_MAX_DISTINCT {
        Some(start + window[0].0)
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// Turn-scoped repetition

/// Reasoning words kept for the cross-message comparison. Each model call can
/// add a block; the history is bounded so a long turn stays cheap.
const TEXT_LOOP_HISTORY_WORDS: usize = 2_000;
/// A block shorter than this is not compared: a heading or one-line
/// acknowledgement cannot carry a plan.
const TEXT_LOOP_MIN_WORDS: usize = 12;
/// Word n-gram used for containment. Five words survive a changed file name
/// inside a sentence without making an unrelated block look contained.
const TEXT_LOOP_GRAM_WORDS: usize = 5;
/// A block is "near" an earlier one when at least this share of its n-grams
/// already appeared in the turn's reasoning.
const TEXT_LOOP_CONTAINMENT: f64 = 0.8;
/// Consecutive near blocks, after the first occurrence, that trip the guard.
/// Two means the third block with the same plan is caught.
const TEXT_LOOP_MIN_BLOCKS: u32 = 2;
/// A decision phrase is a sentence with at least this many words. Exact phrase
/// recurrence separates a repeated plan from a formulaic list that merely has
/// common wording.
const TEXT_LOOP_MIN_PHRASE_WORDS: usize = 4;
/// Decision phrases remembered from earlier blocks.
const TEXT_LOOP_MAX_PHRASES: usize = 256;

/// The result of a cross-message reasoning check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TextLoopTrip {
    /// Consecutive blocks that repeated earlier text, counting this one.
    pub blocks: u32,
}

/// Watches reasoning across the model calls of one turn.
///
/// [`RepetitionGuard`] starts fresh for every model call, so a plan, blocker or
/// diagnosis restated in separate calls separated by tool results never fills
/// its window. This guard keeps a bounded word history for the turn and trips
/// when a block is mostly n-grams already seen and repeats a decision phrase.
///
/// The caller passes a strong-progress generation that it increments on a file
/// change or a passing verification. A repeated block after such progress is a
/// legitimate re-plan, not a loop, so the streak restarts instead of tripping.
#[derive(Debug, Default)]
pub struct TextLoopGuard {
    /// Normalized words from earlier reasoning blocks, oldest first.
    history: Vec<String>,
    /// Hashes of decision phrases from earlier blocks.
    phrases: std::collections::VecDeque<u64>,
    /// Consecutive near blocks since the last strong progress.
    streak: u32,
    /// The strong-progress generation when the streak started.
    streak_progress: u64,
}

impl TextLoopGuard {
    /// Compare one completed reasoning block with the turn's earlier blocks,
    /// then remember it. `strong_progress` must be the caller's monotonic
    /// counter of file changes and passing verifications.
    pub fn observe(&mut self, text: &str, strong_progress: u64) -> Option<TextLoopTrip> {
        let words = normalized_words(text);
        if words.len() < TEXT_LOOP_MIN_WORDS {
            self.remember(&words, text);
            return None;
        }
        let grams = gram_hashes(&words);
        let mut earlier = std::collections::HashSet::with_capacity(self.history.len());
        for window in self.history.windows(TEXT_LOOP_GRAM_WORDS) {
            earlier.insert(hash_words(window));
        }
        let contained = grams.iter().filter(|gram| earlier.contains(gram)).count();
        let near =
            !grams.is_empty() && (contained as f64) >= (grams.len() as f64) * TEXT_LOOP_CONTAINMENT;
        let phrase = decision_phrases(text)
            .iter()
            .any(|phrase| self.phrases.contains(phrase));
        if near && phrase {
            if self.streak_progress == strong_progress {
                self.streak += 1;
            } else {
                // Progress happened since the earlier block: this is the first
                // occurrence of the repeated plan, not a loop.
                self.streak = 1;
                self.streak_progress = strong_progress;
            }
        } else {
            self.streak = 0;
            self.streak_progress = strong_progress;
        }
        self.remember(&words, text);
        (self.streak >= TEXT_LOOP_MIN_BLOCKS).then_some(TextLoopTrip {
            blocks: self.streak,
        })
    }

    /// Forget the turn's reasoning. A new user instruction is new intent and
    /// may legitimately revisit an earlier plan.
    pub fn reset(&mut self) {
        self.history.clear();
        self.phrases.clear();
        self.streak = 0;
        self.streak_progress = 0;
    }

    fn remember(&mut self, words: &[String], text: &str) {
        self.history.extend(words.iter().cloned());
        if self.history.len() > TEXT_LOOP_HISTORY_WORDS {
            let excess = self.history.len() - TEXT_LOOP_HISTORY_WORDS;
            self.history.drain(..excess);
        }
        for phrase in decision_phrases(text) {
            if !self.phrases.contains(&phrase) {
                self.phrases.push_back(phrase);
            }
        }
        while self.phrases.len() > TEXT_LOOP_MAX_PHRASES {
            self.phrases.pop_front();
        }
    }
}

/// Whether most of `text` already appears in `earlier`, by word n-grams or by
/// whole sentences. Sentences matter for a reply the repetition guard cut to
/// one copy of its loop: two copies of it share few n-grams across the seam.
pub fn mostly_repeats(text: &str, earlier: &str) -> bool {
    let contained = |parts: Vec<u64>, known: Vec<u64>| {
        let known: std::collections::HashSet<u64> = known.into_iter().collect();
        let hits = parts.iter().filter(|part| known.contains(part)).count();
        !parts.is_empty() && hits as f64 >= parts.len() as f64 * TEXT_LOOP_CONTAINMENT
    };
    contained(
        gram_hashes(&normalized_words(text)),
        gram_hashes(&normalized_words(earlier)),
    ) || contained(decision_phrases(text), decision_phrases(earlier))
}

/// Lowercase alphanumeric runs: case, punctuation, and whitespace noise cannot
/// hide a repeated plan.
fn normalized_words(text: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut current = String::new();
    for ch in text.chars() {
        if ch.is_alphanumeric() {
            current.extend(ch.to_lowercase());
        } else if !current.is_empty() {
            words.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        words.push(current);
    }
    words
}

fn hash_words(words: &[String]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    words.hash(&mut hasher);
    hasher.finish()
}

fn gram_hashes(words: &[String]) -> Vec<u64> {
    words
        .windows(TEXT_LOOP_GRAM_WORDS)
        .map(hash_words)
        .collect()
}

/// Hashes of the block's sentences long enough to be a decision.
fn decision_phrases(text: &str) -> Vec<u64> {
    text.split(['.', '!', '?', '\n'])
        .filter_map(|sentence| {
            let words = normalized_words(sentence);
            (words.len() >= TEXT_LOOP_MIN_PHRASE_WORDS).then(|| hash_words(&words))
        })
        .collect()
}

/// If `text` ends with one unit repeated back to back (at least
/// `REPEAT_MIN_REPEATS` times and `REPEAT_MIN_SPAN` bytes), return the byte
/// length that keeps everything before the loop plus one copy of the unit.
/// Exact periodicity never fires on ordinary prose or code.
pub fn degenerate_tail(text: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    let n = bytes.len();
    let same = |run: usize, period: usize| bytes[n - 1 - run] == bytes[n - 1 - run - period];
    for period in 1..=REPEAT_MAX_PERIOD.min(n / REPEAT_MIN_REPEATS) {
        let needed = (period * REPEAT_MIN_REPEATS).max(REPEAT_MIN_SPAN);
        if needed > n {
            continue;
        }
        let mut run = 0;
        while run + period < needed && same(run, period) {
            run += 1;
        }
        if run + period < needed {
            continue;
        }
        while run + period < n && same(run, period) {
            run += 1;
        }
        // Drop whole units from the end so the kept copy ends at the same
        // phase the stream did, even when the text before the loop happens
        // to end like the unit does.
        let mut keep = n - (run / period) * period;
        while !text.is_char_boundary(keep) {
            keep -= 1;
        }
        return Some(keep);
    }
    None
}

// ---------------------------------------------------------------------------
// Tool calls written as text

/// A tool call recovered from assistant text.
#[derive(Debug, Clone, PartialEq)]
pub struct TextCall {
    pub name: String,
    pub arguments: Value,
}

/// Calls recovered from text plus the prose left once they are removed.
#[derive(Debug, Clone, PartialEq)]
pub struct TextCalls {
    pub calls: Vec<TextCall>,
    pub prose: String,
    /// Short name of the syntax that matched, for the user notice.
    pub format: &'static str,
}

/// Recover tool calls a model wrote into its content.
///
/// Explicit call syntax (`<tool_call>`, `<function=...>`, `[TOOL_CALLS]`,
/// `<|python_tag|>`) is taken at its word. Fenced blocks and bare JSON lines
/// count only when every call names an active tool and the calls end the
/// response, so a model showing example JSON does not trigger anything.
pub fn extract_text_calls(content: &str, active: &[&str]) -> Option<TextCalls> {
    let finder = Finder { content, active };
    // Strongest signal first; the first syntax that yields calls wins so a
    // block is never counted twice.
    let formats = [
        "tool_call tags",
        "function tags",
        "[TOOL_CALLS]",
        "python_tag",
        "fenced block",
        "JSON line",
    ];
    for format in formats {
        let found = match format {
            "tool_call tags" => finder.tool_call_tags(),
            "function tags" => finder.function_tags(),
            "[TOOL_CALLS]" => finder.mistral(),
            "python_tag" => finder.python_tag(),
            "fenced block" => finder.fenced(),
            _ => finder.json_lines(),
        };
        if found.calls.is_empty() {
            continue;
        }
        // A model that writes a call as text stops and waits for the result.
        // Fenced or bare JSON followed by more prose is an example being
        // explained to the user, not a call.
        let weak = matches!(format, "fenced block" | "JSON line");
        let last_end = found.spans.iter().map(|(_, end)| *end).max().unwrap_or(0);
        if weak && !content[last_end..].trim().is_empty() {
            return None;
        }
        return Some(TextCalls {
            calls: found.calls,
            prose: remove_spans(content, &found.spans),
            format,
        });
    }
    None
}

#[derive(Default)]
struct Found {
    calls: Vec<TextCall>,
    spans: Vec<(usize, usize)>,
}

impl Found {
    fn push(&mut self, span: (usize, usize), calls: Vec<TextCall>) {
        if !calls.is_empty() {
            self.spans.push(span);
            self.calls.extend(calls);
        }
    }
}

struct Finder<'a> {
    content: &'a str,
    active: &'a [&'a str],
}

impl Finder<'_> {
    fn known(&self, name: &str) -> bool {
        !matches!(
            resolve_tool_name(name, self.active),
            ToolName::Unknown { .. }
        )
    }

    /// Hermes/Qwen `<tool_call>` blocks holding JSON, Qwen3-Coder XML, or
    /// GLM `<arg_key>` pairs. An unterminated final block is accepted: the
    /// closing tag is often eaten as a stop sequence.
    fn tool_call_tags(&self) -> Found {
        let mut found = Found::default();
        for (span, inner) in tagged(self.content, "<tool_call>", "</tool_call>") {
            let calls = json_calls(inner)
                .or_else(|| xml_function(inner).map(|call| vec![call]))
                .or_else(|| glm_call(inner).map(|call| vec![call]))
                .or_else(|| name_then_json(inner).map(|call| vec![call]))
                .unwrap_or_default();
            found.push(span, calls);
        }
        found
    }

    /// Bare `<function=name>` blocks with `<parameter=...>` or a JSON body.
    fn function_tags(&self) -> Found {
        let mut found = Found::default();
        for ((start, end), inner) in tagged(self.content, "<function=", "</function>") {
            let block = format!("<function={inner}</function>");
            if let Some(call) = xml_function(&block) {
                found.push((start, end), vec![call]);
            }
        }
        found
    }

    /// Mistral `[TOOL_CALLS] [{...}]` or `[TOOL_CALLS]name[ARGS]{...}`.
    fn mistral(&self) -> Found {
        let mut found = Found::default();
        const MARKER: &str = "[TOOL_CALLS]";
        let mut from = 0;
        while let Some(offset) = self.content[from..].find(MARKER) {
            let start = from + offset;
            let body_at = start + MARKER.len();
            let body = &self.content[body_at..];
            let trimmed = body.trim_start();
            let lead = body.len() - trimmed.len();
            let (calls, used) = if trimmed.starts_with('[') || trimmed.starts_with('{') {
                first_json(trimmed)
                    .map(|(value, used)| (calls_from_value(&value), used))
                    .unwrap_or_default()
            } else if let Some(args_at) = trimmed.find("[ARGS]") {
                let name = trimmed[..args_at].trim().to_string();
                first_json(&trimmed[args_at + 6..])
                    .map(|(arguments, used)| {
                        (vec![TextCall { name, arguments }], args_at + 6 + used)
                    })
                    .unwrap_or_default()
            } else {
                (Vec::new(), 0)
            };
            let end = body_at + lead + used;
            found.push((start, end), calls);
            from = end.max(body_at);
        }
        found
    }

    /// Llama `<|python_tag|>{...}`.
    fn python_tag(&self) -> Found {
        let mut found = Found::default();
        const MARKER: &str = "<|python_tag|>";
        if let Some(start) = self.content.find(MARKER) {
            let body_at = start + MARKER.len();
            let body = &self.content[body_at..];
            let trimmed = body.trim_start();
            let lead = body.len() - trimmed.len();
            if let Some((value, used)) = first_json(trimmed) {
                found.push((start, body_at + lead + used), calls_from_value(&value));
            }
        }
        found
    }

    /// Fenced blocks: JSON call objects, or Gemma-style `tool_code` calls.
    fn fenced(&self) -> Found {
        let mut found = Found::default();
        for (span, lang, body) in fences(self.content) {
            let calls = match lang {
                "tool_code" | "python" | "py" => python_call(body).into_iter().collect(),
                "" | "json" | "tool_call" | "tool" | "function" | "jsonc" => first_json(body)
                    .filter(|(_, used)| body[*used..].trim().is_empty())
                    .map(|(value, _)| calls_from_value(&value))
                    .unwrap_or_default(),
                _ => Vec::new(),
            };
            if !calls.is_empty() && calls.iter().all(|call| self.known(&call.name)) {
                found.push(span, calls);
            }
        }
        found
    }

    /// A JSON call object or array starting a line, e.g. Llama 3 writing
    /// `{"name": "read", "parameters": {...}}` after a sentence.
    fn json_lines(&self) -> Found {
        let mut found = Found::default();
        let mut line_start = 0;
        while line_start < self.content.len() {
            let line_end = self.content[line_start..]
                .find('\n')
                .map_or(self.content.len(), |at| line_start + at);
            let line = &self.content[line_start..line_end];
            let lead = line.len() - line.trim_start().len();
            let at = line_start + lead;
            let mut next = line_end + 1;
            if line[lead..].starts_with(['{', '['])
                && let Some((value, used)) = first_json(&self.content[at..])
            {
                let calls = calls_from_value(&value);
                if !calls.is_empty() && calls.iter().all(|call| self.known(&call.name)) {
                    found.push((at, at + used), calls);
                    next = next.max(at + used);
                }
            }
            line_start = next;
        }
        found
    }
}

/// `(span, inner)` for each `open ... close` block; an unterminated last block
/// runs to the end of the text.
fn tagged<'a>(text: &'a str, open: &str, close: &str) -> Vec<((usize, usize), &'a str)> {
    let mut out = Vec::new();
    let mut from = 0;
    while let Some(offset) = text[from..].find(open) {
        let start = from + offset;
        let inner_at = start + open.len();
        let (inner_end, end) = match text[inner_at..].find(close) {
            Some(at) => (inner_at + at, inner_at + at + close.len()),
            None => (text.len(), text.len()),
        };
        out.push(((start, end), &text[inner_at..inner_end]));
        from = end;
    }
    out
}

/// `(span, language, body)` for each fenced code block.
fn fences(text: &str) -> Vec<((usize, usize), &str, &str)> {
    let mut out = Vec::new();
    let mut from = 0;
    while let Some(offset) = text[from..].find("```") {
        let start = from + offset;
        let after = start + 3;
        let Some(newline) = text[after..].find('\n') else {
            break;
        };
        let lang = text[after..after + newline].trim();
        let body_at = after + newline + 1;
        let Some(close) = text[body_at..].find("```") else {
            break;
        };
        let end = body_at + close + 3;
        out.push(((start, end), lang, &text[body_at..body_at + close]));
        from = end;
    }
    out
}

/// Parse the first JSON value in `text`, returning it and the bytes used.
/// Trailing commas, a common small-model slip, are tolerated.
fn first_json(text: &str) -> Option<(Value, usize)> {
    let mut stream = serde_json::Deserializer::from_str(text).into_iter::<Value>();
    if let Some(Ok(value)) = stream.next() {
        return Some((value, stream.byte_offset()));
    }
    let end = balanced_end(text)?;
    let cleaned = strip_trailing_commas(&text[..end]);
    serde_json::from_str(&cleaned)
        .ok()
        .map(|value| (value, end))
}

/// Byte offset just past the bracket that closes the one `text` starts with.
fn balanced_end(text: &str) -> Option<usize> {
    let mut depth = 0i32;
    let mut in_string = false;
    let mut escaped = false;
    for (index, ch) in text.char_indices() {
        if in_string {
            match ch {
                _ if escaped => escaped = false,
                '\\' => escaped = true,
                '"' => in_string = false,
                _ => {}
            }
            continue;
        }
        match ch {
            '"' => in_string = true,
            '{' | '[' => depth += 1,
            '}' | ']' => {
                depth -= 1;
                if depth == 0 {
                    return Some(index + 1);
                }
            }
            _ => {}
        }
    }
    None
}

fn strip_trailing_commas(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_string = false;
    let mut escaped = false;
    let chars: Vec<char> = text.chars().collect();
    for (index, &ch) in chars.iter().enumerate() {
        if in_string {
            match ch {
                _ if escaped => escaped = false,
                '\\' => escaped = true,
                '"' => in_string = false,
                _ => {}
            }
            out.push(ch);
            continue;
        }
        if ch == '"' {
            in_string = true;
        }
        if ch == ','
            && chars[index + 1..]
                .iter()
                .find(|c| !c.is_whitespace())
                .is_some_and(|c| matches!(c, '}' | ']'))
        {
            continue;
        }
        out.push(ch);
    }
    out
}

/// Every JSON value in `inner` (some models put several objects in one
/// block), as calls. `None` when the block is not call-shaped JSON.
fn json_calls(inner: &str) -> Option<Vec<TextCall>> {
    let mut rest = inner.trim();
    let mut calls = Vec::new();
    while !rest.is_empty() {
        let (value, used) = first_json(rest)?;
        let found = calls_from_value(&value);
        if found.is_empty() {
            return None;
        }
        calls.extend(found);
        rest = rest[used..]
            .trim_start()
            .trim_start_matches(',')
            .trim_start();
    }
    (!calls.is_empty()).then_some(calls)
}

/// One call object or an array of them, in any of the common shapes:
/// `{"name", "arguments"|"parameters"|"args"|"input"}`, OpenAI's
/// `{"function": {"name", "arguments"}}`, or a flat `{"name", ...args}`.
fn calls_from_value(value: &Value) -> Vec<TextCall> {
    match value {
        Value::Array(items) => {
            let calls: Vec<TextCall> = items.iter().filter_map(call_from_object).collect();
            if calls.len() == items.len() {
                calls
            } else {
                Vec::new()
            }
        }
        _ => call_from_object(value).into_iter().collect(),
    }
}

fn call_from_object(value: &Value) -> Option<TextCall> {
    let outer = value.as_object()?;
    let target = outer
        .get("function")
        .and_then(Value::as_object)
        .unwrap_or(outer);
    const NAME_KEYS: [&str; 4] = ["name", "tool", "tool_name", "function"];
    const ARG_KEYS: [&str; 5] = ["arguments", "parameters", "args", "input", "params"];
    let name = NAME_KEYS
        .iter()
        .find_map(|key| target.get(*key).and_then(Value::as_str))?
        .trim()
        .to_string();
    if name.is_empty() {
        return None;
    }
    let arguments = match ARG_KEYS.iter().find_map(|key| target.get(*key)) {
        Some(Value::String(raw)) => serde_json::from_str::<Value>(raw)
            .ok()
            .filter(Value::is_object)
            .unwrap_or_else(|| Value::String(raw.clone())),
        Some(other) => other.clone(),
        None => {
            let flat: Map<String, Value> = target
                .iter()
                .filter(|(key, _)| !NAME_KEYS.contains(&key.as_str()) && *key != "type")
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect();
            Value::Object(flat)
        }
    };
    Some(TextCall { name, arguments })
}

/// Qwen3-Coder style:
/// `<function=read><parameter=path>src/a.rs</parameter></function>`, or a
/// JSON body inside `<function=read>...</function>`.
fn xml_function(inner: &str) -> Option<TextCall> {
    let at = inner.find("<function=")?;
    let rest = &inner[at + "<function=".len()..];
    let close = rest.find('>')?;
    let name = rest[..close].trim().trim_matches(['"', '\'']).to_string();
    if name.is_empty() {
        return None;
    }
    let body = &rest[close + 1..];
    let body = body.find("</function>").map_or(body, |end| &body[..end]);
    let mut arguments = Map::new();
    for (_, param) in tagged(body, "<parameter=", "</parameter>") {
        let Some(split) = param.find('>') else {
            continue;
        };
        let key = param[..split].trim().trim_matches(['"', '\'']).to_string();
        arguments.insert(key, json!(trim_one_newline(&param[split + 1..])));
    }
    if arguments.is_empty() {
        let trimmed = body.trim();
        if trimmed.starts_with('{') {
            let (value, _) = first_json(trimmed)?;
            return Some(TextCall {
                name,
                arguments: value,
            });
        }
    }
    Some(TextCall {
        name,
        arguments: Value::Object(arguments),
    })
}

/// GLM style: `read\n<arg_key>path</arg_key>\n<arg_value>a.rs</arg_value>`.
fn glm_call(inner: &str) -> Option<TextCall> {
    let first_key = inner.find("<arg_key>")?;
    let name = inner[..first_key].trim().to_string();
    if name.is_empty() || name.contains(char::is_whitespace) {
        return None;
    }
    let keys = tagged(&inner[first_key..], "<arg_key>", "</arg_key>");
    let values = tagged(&inner[first_key..], "<arg_value>", "</arg_value>");
    let mut arguments = Map::new();
    for ((_, key), (_, value)) in keys.iter().zip(values.iter()) {
        let value = trim_one_newline(value);
        let parsed = serde_json::from_str::<Value>(value)
            .ok()
            .filter(|v| v.is_array() || v.is_object())
            .unwrap_or_else(|| json!(value));
        arguments.insert(key.trim().to_string(), parsed);
    }
    Some(TextCall {
        name,
        arguments: Value::Object(arguments),
    })
}

/// `name\n{json}` inside a tool_call block.
fn name_then_json(inner: &str) -> Option<TextCall> {
    let trimmed = inner.trim();
    let brace = trimmed.find('{')?;
    let name = trimmed[..brace].trim();
    if name.is_empty() || name.contains(char::is_whitespace) {
        return None;
    }
    let (arguments, _) = first_json(&trimmed[brace..])?;
    arguments.is_object().then(|| TextCall {
        name: name.to_string(),
        arguments,
    })
}

/// Gemma `tool_code`: `read(path="src/a.rs", limit=40)`, optionally wrapped
/// in `print(...)` and prefixed with a module such as `default_api.`.
fn python_call(source: &str) -> Option<TextCall> {
    let mut text = source.trim();
    if let Some(inner) = text.strip_prefix("print(") {
        text = inner.strip_suffix(')')?.trim();
    }
    let open = text.find('(')?;
    let path = text[..open].trim();
    if path.is_empty()
        || !path
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.')
    {
        return None;
    }
    let name = path.rsplit('.').next()?.to_string();
    let body = text[open + 1..].trim_end().strip_suffix(')')?;
    let mut arguments = Map::new();
    let mut rest = body.trim();
    while !rest.is_empty() {
        let eq = rest.find('=')?;
        let key = rest[..eq].trim();
        if key.is_empty() || !key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            return None;
        }
        let (value, used) = python_literal(rest[eq + 1..].trim_start())?;
        arguments.insert(key.to_string(), value);
        let consumed = rest.len() - rest[eq + 1..].trim_start().len() + used;
        rest = rest[consumed..].trim_start();
        rest = rest.strip_prefix(',').unwrap_or(rest).trim_start();
    }
    Some(TextCall {
        name,
        arguments: Value::Object(arguments),
    })
}

/// A Python string, number, bool, None, or JSON-compatible list/dict literal.
fn python_literal(text: &str) -> Option<(Value, usize)> {
    let first = text.chars().next()?;
    if first == '"' || first == '\'' {
        let mut out = String::new();
        let mut escaped = false;
        for (index, ch) in text.char_indices().skip(1) {
            if escaped {
                out.push(match ch {
                    'n' => '\n',
                    't' => '\t',
                    other => other,
                });
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == first {
                return Some((json!(out), index + 1));
            } else {
                out.push(ch);
            }
        }
        return None;
    }
    if first == '[' || first == '{' {
        return first_json(text);
    }
    let end = text.find([',', ')']).unwrap_or(text.len());
    let token = text[..end].trim();
    let value = match token {
        "True" | "true" => json!(true),
        "False" | "false" => json!(false),
        "None" | "null" => Value::Null,
        _ => serde_json::from_str::<Value>(token)
            .ok()
            .filter(Value::is_number)?,
    };
    Some((value, end))
}

fn trim_one_newline(text: &str) -> &str {
    let text = text.strip_prefix('\n').unwrap_or(text);
    text.strip_suffix('\n').unwrap_or(text)
}

fn remove_spans(text: &str, spans: &[(usize, usize)]) -> String {
    let mut spans = spans.to_vec();
    spans.sort_unstable();
    let mut out = String::new();
    let mut from = 0;
    for (start, end) in spans {
        if start >= from {
            out.push_str(&text[from..start]);
            from = end;
        }
    }
    out.push_str(&text[from.min(text.len())..]);
    out.trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    const ACTIVE: &[&str] = &["read", "edit", "bash", "grep", "write"];

    fn split_all(chunks: &[&str]) -> (String, String) {
        let mut splitter = ThinkSplitter::default();
        let mut text = String::new();
        let mut reasoning = String::new();
        let mut pieces: Vec<Piece> = chunks.iter().flat_map(|c| splitter.push(c)).collect();
        pieces.extend(splitter.flush());
        for piece in pieces {
            match piece {
                Piece::Text(t) => text.push_str(&t),
                Piece::Reasoning(r) => reasoning.push_str(&r),
            }
        }
        (text, reasoning)
    }

    #[test]
    fn think_blocks_split_even_across_chunk_boundaries() {
        let (text, reasoning) = split_all(&["<thi", "nk>plan it", "</th", "ink>\n\nAnswer < 3"]);
        assert_eq!(reasoning, "plan it");
        assert_eq!(text, "\n\nAnswer < 3");
        let (text, reasoning) = split_all(&["no tags here <", "b>bold</b>"]);
        assert_eq!(
            (text.as_str(), reasoning.as_str()),
            ("no tags here <b>bold</b>", "")
        );
        // Ran out of tokens while thinking: it all stays reasoning.
        let (text, reasoning) = split_all(&["<thinking>still going"]);
        assert_eq!((text.as_str(), reasoning.as_str()), ("", "still going"));
    }

    #[test]
    fn harmony_analysis_channel_is_reasoning() {
        let (text, reasoning) = split_all(&[
            "<|channel|>analysis<|mess",
            "age|>User wants a file.<|en",
            "d|><|start|>assistant<|channel|>final<|message|>Here it is.<|return|>",
        ]);
        assert_eq!(reasoning, "User wants a file.");
        assert_eq!(text, "Here it is.");
        // Final channel without the end marker still closes analysis.
        let (text, reasoning) =
            split_all(&["<|channel|>analysis<|message|>hmm<|channel|>final<|message|>ok"]);
        assert_eq!((text.as_str(), reasoning.as_str()), ("ok", "hmm"));
    }

    #[test]
    fn every_fixture_normalizes_to_one_reasoning_stream() {
        for content in [
            "<think>plan</think>answer",
            "<thinking>plan</thinking>answer",
            "plan</think>answer",
            "<|channel|>analysis<|message|>plan<|end|><|start|>assistant<|channel|>final<|message|>answer",
        ] {
            assert_eq!(
                split_reasoning(content),
                ("answer".to_string(), "plan".to_string()),
                "{content}"
            );
            assert_eq!(strip_reasoning_markup(content), "answer");
        }
        assert_eq!(strip_reasoning_markup("a < b"), "a < b");
    }

    #[test]
    fn dangling_close_tag_marks_prompt_side_thinking() {
        let (reasoning, content) = split_unopened_think("let me see</think>\n\nDone.").unwrap();
        assert_eq!(reasoning, "let me see");
        assert_eq!(content, "Done.");
        assert!(split_unopened_think("plain").is_none());
    }

    #[test]
    fn exact_loops_are_cut_to_one_copy() {
        let head = "Here is the plan.\n";
        let unit = "I will now read the file to check.\n";
        let text = format!("{head}{}", unit.repeat(30));
        let keep = degenerate_tail(&text).expect("loop detected");
        assert_eq!(&text[..keep], format!("{head}{unit}"));
        let dashes = format!("table\n{}", "-".repeat(700));
        assert!(degenerate_tail(&dashes).is_some());
    }

    #[test]
    fn ordinary_text_and_code_are_not_loops() {
        let code: String = (0..200)
            .map(|n| format!("    assert_eq!(parse(\"{n}\"), Ok({n}));\n"))
            .collect();
        assert!(degenerate_tail(&code).is_none());
        let prose = "The parser reads tokens and builds a tree. ".repeat(4);
        assert!(
            degenerate_tail(&prose).is_none(),
            "4 repeats is below the bar"
        );
        let mut guard = RepetitionGuard::default();
        assert!(guard.check("short").is_none());
    }

    /// Deterministic picks so the noisy loops are reproducible.
    fn noisy(count: usize, options: &[&str]) -> String {
        let mut seed = 7u64;
        (0..count)
            .map(|_| {
                seed = seed
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1_442_695_040_888_963_407);
                options[(seed >> 33) as usize % options.len()]
            })
            .collect()
    }

    #[test]
    fn near_loops_that_are_not_byte_exact_are_caught_in_reasoning() {
        let head = "The user wants the parser fixed. Let me look at the tokenizer first.\n";
        let cases = [
            noisy(600, &["Good. ", "Good.\n", "Good.  ", "Good.\n\n"]),
            noisy(600, &["Good. ", "Good! ", "Good, ", "good. "]),
            noisy(600, &["Good. ", "Good. ", "Okay. ", "Yes. "]),
            noisy(
                80,
                &[
                    "Wait, let me reconsider the approach to the parser. ",
                    "Actually, I think the earlier plan was right. ",
                    "Hmm, let me double-check the tokenizer before editing. ",
                ],
            ),
            // An exact loop with a unit longer than `REPEAT_MAX_PERIOD`.
            "Let me restate the plan in full before acting on it. First I read the \
             module, then I trace every caller of the tokenizer, then I compare the \
             output against the fixture, and only after that do I write the edit. I \
             should also confirm the error type matches what the caller expects, \
             because a mismatch there would fail the build. Then I run the tests, review \
             the diff once more, and summarise the change for the user in one line. "
                .repeat(12),
        ];
        for loop_text in cases {
            assert!(
                degenerate_tail(&loop_text).is_none(),
                "exact guard misses it"
            );
            let text = format!("{head}{loop_text}");
            let keep = near_loop_tail(&text).unwrap_or_else(|| panic!("missed {loop_text:.80?}"));
            assert!(keep >= head.len() - 1, "kept the reasoning before the loop");
            assert!(keep < text.len());
            let mut guard = RepetitionGuard::reasoning();
            assert!(guard.check(&text).is_some());
            // Content keeps the exact-only guard.
            assert!(RepetitionGuard::default().check(&text).is_none());
        }
    }

    #[test]
    fn varied_or_formulaic_reasoning_is_not_a_near_loop() {
        let vocab = [
            "the", "parser", "reads", "tokens", "and", "then", "we", "check", "whether", "error",
            "path", "returns", "early", "so", "caller", "gets", "a", "result", "maybe", "test",
            "fails", "because", "fixture", "changed", "last", "week", "let", "me", "look", "at",
            "function", "body", "again", "it", "builds", "tree", "from", "spans", "which", "might",
            "overlap", "when", "input", "has", "nested", "brackets", "or", "unicode", "escapes",
            "inside", "strings",
        ];
        let options: Vec<String> = vocab.iter().map(|w| format!("{w} ")).collect();
        let refs: Vec<&str> = options.iter().map(String::as_str).collect();
        let varied = noisy(2000, &refs);
        assert!(near_loop_tail(&varied).is_none(), "varied reasoning");

        // Walking a list of files is formulaic, not a loop.
        let checklist: String = (0..300)
            .map(|n| format!("Check src/module_{n}.rs: it imports config, fine.\n"))
            .collect();
        assert!(near_loop_tail(&checklist).is_none(), "checklist");

        // Code drafted in reasoning.
        let code: String = (0..200)
            .map(|n| format!("    assert_eq!(parse(\"{n}\"), Ok({n}));\n"))
            .collect();
        assert!(near_loop_tail(&code).is_none(), "code");

        // Too short to judge.
        assert!(near_loop_tail(&"Good. ".repeat(100)).is_none());
    }

    const REPEATED_BLOCK: &str = "The user wants the export feature. I already created the \
        branch feat/export-html-md. Now I need to write the plan. Let me check if there is a \
        docs/plans directory or similar convention first.";

    #[test]
    fn near_identical_reasoning_across_model_calls_trips() {
        let mut guard = TextLoopGuard::default();
        assert!(
            guard.observe(REPEATED_BLOCK, 0).is_none(),
            "the first block has nothing to repeat"
        );
        assert!(
            guard.observe(REPEATED_BLOCK, 0).is_none(),
            "the second block starts the streak"
        );
        let trip = guard
            .observe(REPEATED_BLOCK, 0)
            .expect("the third near-identical block trips");
        assert_eq!(trip.blocks, 2);
        // A changed file name does not hide the same plan.
        let variant = REPEATED_BLOCK.replace("docs/plans", "docs/plan");
        assert!(guard.observe(&variant, 0).is_some());
    }

    #[test]
    fn a_file_change_since_the_first_occurrence_restarts_the_streak() {
        let mut guard = TextLoopGuard::default();
        assert!(guard.observe(REPEATED_BLOCK, 0).is_none());
        assert!(
            guard.observe(REPEATED_BLOCK, 1).is_none(),
            "a change between the blocks is a legitimate re-plan"
        );
        assert!(
            guard.observe(REPEATED_BLOCK, 1).is_some(),
            "two repeats after the last change still trip"
        );

        // A replay after every change never trips, however long the turn is.
        let mut guard = TextLoopGuard::default();
        for generation in 0..10 {
            assert!(guard.observe(REPEATED_BLOCK, generation).is_none());
        }
    }

    #[test]
    fn checklists_code_tables_and_varied_reviews_are_not_cross_message_loops() {
        let mut checklist = TextLoopGuard::default();
        for n in 0..300 {
            let block =
                format!("Check src/module_{n}.rs: it imports config and returns early, fine.");
            assert!(checklist.observe(&block, 0).is_none(), "checklist {n}");
        }

        let mut tables = TextLoopGuard::default();
        for table in 0..20 {
            let block: String = (0..40)
                .map(|row| {
                    format!(
                        "row {table}{row}: parse input, return Ok(value), log the error path.\n"
                    )
                })
                .collect();
            assert!(tables.observe(&block, 0).is_none(), "code table {table}");
        }

        let mut review = TextLoopGuard::default();
        let reviews = [
            "The parser handles nested brackets correctly. The tokenizer drops comments and \
             keeps spans stable. Error recovery is missing a case for unterminated strings, \
             and the fixture should cover it.",
            "The new endpoint checks the session cookie before parsing the body. It rejects a \
             stale token with a 401 and logs the user id. The handler repeats the permission \
             check that middleware already does, which is harmless but worth deleting.",
            "Three tests fail on the release build. The first is a timing assertion that is \
             too tight on a loaded machine. The second reads a path that only exists in the \
             development fixture. The third compares a float without a tolerance.",
        ];
        for block in reviews {
            assert!(review.observe(block, 0).is_none(), "varied review");
        }
    }

    fn one(content: &str) -> (TextCall, String, &'static str) {
        let found =
            extract_text_calls(content, ACTIVE).unwrap_or_else(|| panic!("no call in {content:?}"));
        assert_eq!(found.calls.len(), 1, "{found:?}");
        (found.calls[0].clone(), found.prose, found.format)
    }

    #[test]
    fn hermes_tool_call_tags() {
        let (call, prose, format) = one(
            "Reading it.\n<tool_call>\n{\"name\": \"read\", \"arguments\": {\"path\": \"a.rs\"}}\n</tool_call>",
        );
        assert_eq!(call.name, "read");
        assert_eq!(call.arguments, json!({"path": "a.rs"}));
        assert_eq!(prose, "Reading it.");
        assert_eq!(format, "tool_call tags");
        // Closing tag eaten by a stop sequence; trailing comma slip.
        let (call, _, _) =
            one("<tool_call>{\"name\":\"bash\",\"arguments\":{\"command\":\"ls\",}}");
        assert_eq!(call.arguments, json!({"command": "ls"}));
    }

    #[test]
    fn several_calls_in_one_response() {
        let found = extract_text_calls(
            "<tool_call>{\"name\":\"read\",\"arguments\":{\"path\":\"a\"}}</tool_call>\n<tool_call>{\"name\":\"read\",\"arguments\":{\"path\":\"b\"}}</tool_call>",
            ACTIVE,
        )
        .unwrap();
        assert_eq!(found.calls.len(), 2);
        assert_eq!(found.calls[1].arguments["path"], "b");
        assert_eq!(found.prose, "");
    }

    #[test]
    fn qwen3_coder_xml_calls() {
        let (call, _, _) = one(
            "<tool_call>\n<function=edit>\n<parameter=path>\nsrc/a.rs\n</parameter>\n<parameter=old>\nlet x = 1;\n</parameter>\n<parameter=new>\nlet x = 2;\n</parameter>\n</function>\n</tool_call>",
        );
        assert_eq!(call.name, "edit");
        assert_eq!(
            call.arguments,
            json!({"path": "src/a.rs", "old": "let x = 1;", "new": "let x = 2;"})
        );
        let (call, _, format) = one("<function=read>{\"path\": \"a.rs\"}</function>");
        assert_eq!(call.arguments, json!({"path": "a.rs"}));
        assert_eq!(format, "function tags");
    }

    #[test]
    fn glm_arg_pairs() {
        let (call, _, _) = one(
            "<tool_call>grep\n<arg_key>pattern</arg_key>\n<arg_value>fn main</arg_value>\n<arg_key>context</arg_key>\n<arg_value>2</arg_value>\n</tool_call>",
        );
        assert_eq!(call.name, "grep");
        assert_eq!(
            call.arguments,
            json!({"pattern": "fn main", "context": "2"})
        );
    }

    #[test]
    fn mistral_and_llama_markers() {
        let (call, _, _) =
            one("[TOOL_CALLS] [{\"name\": \"read\", \"arguments\": {\"path\": \"a\"}}]");
        assert_eq!(call.arguments["path"], "a");
        let (call, _, _) = one("[TOOL_CALLS]bash[ARGS]{\"command\": \"pwd\"}");
        assert_eq!(
            (call.name.as_str(), &call.arguments),
            ("bash", &json!({"command": "pwd"}))
        );
        let (call, _, _) =
            one("<|python_tag|>{\"name\": \"read\", \"parameters\": {\"path\": \"a\"}}");
        assert_eq!(call.arguments["path"], "a");
    }

    #[test]
    fn fenced_and_bare_json_need_a_known_tool() {
        let (call, prose, _) = one(
            "Let me look.\n```json\n{\"name\": \"read_file\", \"arguments\": {\"file_path\": \"a\"}}\n```",
        );
        assert_eq!(call.name, "read_file", "run.rs routes and notes the alias");
        assert_eq!(prose, "Let me look.");
        let (call, _, _) =
            one("I'll search.\n{\"name\": \"grep\", \"parameters\": {\"pattern\": \"x\"}}");
        assert_eq!(call.name, "grep");
        // OpenAI-shaped objects work too.
        let (call, _, _) = one(
            "{\"type\":\"function\",\"function\":{\"name\":\"read\",\"arguments\":\"{\\\"path\\\":\\\"a\\\"}\"}}",
        );
        assert_eq!(call.arguments, json!({"path": "a"}));
        // A call-shaped example followed by more explanation is not a call.
        assert!(
            extract_text_calls(
                "You could run:\n```json\n{\"name\": \"bash\", \"arguments\": {\"command\": \"rm -rf build\"}}\n```\nThat clears the build directory.",
                ACTIVE
            )
            .is_none()
        );
        // Example JSON about something else is left alone.
        assert!(
            extract_text_calls("```json\n{\"name\": \"widget\", \"size\": 3}\n```", ACTIVE)
                .is_none()
        );
        assert!(extract_text_calls("Use {\"name\": \"x\"} in config.", ACTIVE).is_none());
        assert!(extract_text_calls("Plain answer with no calls.", ACTIVE).is_none());
    }

    #[test]
    fn gemma_tool_code() {
        let (call, _, _) =
            one("```tool_code\nprint(default_api.read(path=\"src/a.rs\", limit=40))\n```");
        assert_eq!(call.name, "read");
        assert_eq!(call.arguments, json!({"path": "src/a.rs", "limit": 40}));
        let (call, _, _) = one("```tool_code\nbash(command='echo \"hi\"', timeout=5)\n```");
        assert_eq!(
            call.arguments,
            json!({"command": "echo \"hi\"", "timeout": 5})
        );
    }
}
