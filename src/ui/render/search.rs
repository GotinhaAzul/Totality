//! Map a search in logical transcript text back to the displayed rows.
//! In particular, a terminal-width wrap is not a newline in a tool's output.
use super::*;
use std::collections::{BTreeMap, HashMap};

#[derive(Debug)]
pub(in crate::ui) struct TranscriptHit {
    pub(in crate::ui) row: usize,
    pub(in crate::ui) folded: bool,
    pub(in crate::ui) fragments: Vec<String>,
}

impl Transcript {
    /// Rows matching the lowercased query, with a flag for hidden tool output.
    pub fn search_rows(&self, query: &str) -> Vec<(usize, bool)> {
        self.search_hits(query)
            .into_iter()
            .map(|hit| (hit.row, hit.folded))
            .collect()
    }

    pub(in crate::ui) fn search_hits(&self, query: &str) -> Vec<TranscriptHit> {
        if query.is_empty() {
            return Vec::new();
        }
        let mut matches = BTreeMap::new();
        for (row, line) in self.lines.iter().enumerate() {
            let text: String = line
                .spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect();
            if text.to_lowercase().contains(query) {
                matches.insert(
                    row,
                    TranscriptHit {
                        row,
                        folded: false,
                        fragments: Vec::new(),
                    },
                );
            }
        }
        for (block, range) in self.surface_blocks().into_iter().zip(&self.block_rows) {
            let Some(lines) = self.lines.get(range.clone()) else {
                continue;
            };
            if query.chars().nth(1).is_some() && lines.len() >= 2 {
                let mut bodies: Vec<_> = lines.iter().map(search_body).collect();
                // These blocks introduce their payload with a generated title.
                // A title can coincidentally be text present later in a file;
                // it must not consume an occurrence from the file itself.
                if matches!(
                    block.kind,
                    BlockKind::Tool { .. }
                        | BlockKind::Note { .. }
                        | BlockKind::Compaction { .. }
                        | BlockKind::Error { .. }
                ) {
                    bodies[0].clear();
                }
                for (local, fragments) in
                    wrapped_hits(query, &bodies, || logical_text(block, self.show_reasoning))
                {
                    let row = range.start + local;
                    matches.entry(row).or_insert(TranscriptHit {
                        row,
                        folded: false,
                        fragments,
                    });
                }
            }
            let BlockKind::Tool {
                call_id: Some(id),
                preview,
                ..
            } = &block.kind
            else {
                continue;
            };
            if !range.is_empty()
                && matches.range(range.clone()).next().is_none()
                && !self
                    .tool_expansion
                    .get(id)
                    .copied()
                    .unwrap_or(self.expand_tools)
                && crate::sanitize::display(preview)
                    .to_lowercase()
                    .contains(query)
            {
                matches.insert(
                    range.start,
                    TranscriptHit {
                        row: range.start,
                        folded: true,
                        fragments: Vec::new(),
                    },
                );
            }
        }
        matches.into_values().collect()
    }
}

// Remove the renderer's separate gutter spans, not a fixed number of bytes:
// markers may be wide, and plain output, a diff, reasoning and code are nested
// differently. Repeated indentation is layout, not repeated source text.
fn search_body(line: &Line<'_>) -> String {
    let body: String = line
        .spans
        .iter()
        .skip_while(|span| {
            matches!(
                span.content.as_ref(),
                "● " | "▌ " | "  " | "⎿ " | "│ " | "⇣ " | "∴ "
            )
        })
        .map(|span| span.content.as_ref())
        .collect();
    body.trim_start_matches(' ').to_lowercase()
}

// Read the same visible words, before wrapping. A genuine hard break remains
// a boundary; in Markdown an ordinary source newline is a soft space.
// Non-textual UI summaries continue to be searched on their displayed rows.
fn logical_text(block: &Block, show_reasoning: bool) -> String {
    use pulldown_cmark::{Event, Options, Parser};
    let text = match &block.kind {
        BlockKind::Assistant { text, reasoning } => {
            let mut plain = String::new();
            if show_reasoning && let Some(reasoning) = reasoning {
                plain.push_str(reasoning);
                plain.push('\n');
            }
            let opts =
                Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;
            for event in Parser::new_ext(text, opts) {
                match event {
                    Event::Text(s) | Event::Code(s) | Event::Html(s) | Event::InlineHtml(s) => {
                        plain.push_str(&s)
                    }
                    Event::SoftBreak => plain.push(' '),
                    Event::HardBreak | Event::Rule => plain.push('\n'),
                    Event::End(
                        pulldown_cmark::TagEnd::Paragraph
                        | pulldown_cmark::TagEnd::Heading(_)
                        | pulldown_cmark::TagEnd::CodeBlock
                        | pulldown_cmark::TagEnd::TableCell
                        | pulldown_cmark::TagEnd::Item,
                    ) => plain.push('\n'),
                    _ => {}
                }
            }
            return crate::sanitize::display(&plain).to_lowercase();
        }
        BlockKind::User(text) => text,
        BlockKind::Tool { preview, .. } => preview,
        BlockKind::Note { body, .. } => body,
        BlockKind::Error { message, .. } => message,
        BlockKind::Compaction { summary, .. } => summary,
        _ => return String::new(),
    };
    crate::sanitize::display(text).to_lowercase()
}

// Only a proper prefix of the query can be continued on the following row.
fn wrap_starts<'a>(body: &'a str, query: &'a str) -> impl Iterator<Item = usize> + 'a {
    let from = body.len().saturating_sub(query.len().saturating_sub(1));
    body.char_indices()
        .skip_while(move |(at, _)| *at < from)
        .filter_map(move |(at, _)| query.starts_with(&body[at..]).then_some(at))
}

struct MappedRow {
    row: usize,
    start: usize,
    end: usize,
}

fn wrapped_hits(
    query: &str,
    bodies: &[String],
    logical_text: impl FnOnce() -> String,
) -> Vec<(usize, Vec<String>)> {
    if !bodies.windows(2).any(|pair| {
        wrap_starts(&pair[0], query).any(|at| {
            let rest = query[pair[0].len() - at..].trim_start_matches(' ');
            !rest.is_empty()
                && !pair[1].is_empty()
                && (rest.starts_with(&pair[1]) || pair[1].starts_with(rest))
        })
    }) {
        return Vec::new();
    }

    let source = logical_text();
    if !source.contains(query) {
        return Vec::new();
    }
    let mut rows = Vec::new();
    let mut cursor = 0;
    let mut later_lines = None;
    for (row, body) in bodies.iter().enumerate() {
        let body = body.trim_end_matches(' ');
        if body.is_empty() {
            continue;
        }
        let rest = &source[cursor..];
        let next = rest.trim_start_matches(char::is_whitespace);
        let mut start = source.len() - next.len();
        if !next.starts_with(body) {
            // Decorations and folding can omit source material. Re-sync only
            // at a subsequent actual logical line, never at a similarly spelled
            // suffix inside another word or an earlier occurrence.
            if body.len() < 8 {
                continue;
            }
            let starts = later_lines.get_or_insert_with(|| source_line_starts(&source));
            let Some(candidates) = starts.get(&body.as_bytes()[..8]) else {
                continue;
            };
            let from = candidates.partition_point(|at| *at < cursor);
            let Some(&found) = candidates[from..]
                .iter()
                .find(|at| source[**at..].starts_with(body))
            else {
                continue;
            };
            start = found;
        }
        cursor = start + body.len();
        rows.push(MappedRow {
            row,
            start,
            end: cursor,
        });
    }
    let mut hits = BTreeMap::new();
    for (at, _) in source.match_indices(query) {
        let end = at + query.len();
        let from = rows.partition_point(|r| r.end <= at);
        let Some(first) = rows.get(from) else {
            break;
        };
        if at < first.start || end <= first.end || hits.contains_key(&first.row) {
            continue;
        }
        let mut fragments = vec![source[at..first.end].to_owned()];
        let mut last = first;
        for next in &rows[from + 1..] {
            if next.row != last.row + 1
                || next.start >= end
                || !source[last.end..next.start].bytes().all(|b| b == b' ')
            {
                break;
            }
            fragments.push(source[next.start..next.end.min(end)].to_owned());
            if end <= next.end {
                hits.insert(first.row, fragments);
                break;
            }
            last = next;
        }
    }
    hits.into_iter().collect()
}

fn source_line_starts(source: &str) -> HashMap<&[u8], Vec<usize>> {
    let mut starts: HashMap<&[u8], Vec<usize>> = HashMap::new();
    let mut cursor = 0;
    for line in source.split_inclusive('\n') {
        let body = line.trim_start_matches(char::is_whitespace);
        if let Some(prefix) = body.as_bytes().get(..8) {
            starts
                .entry(prefix)
                .or_default()
                .push(cursor + line.len() - body.len());
        }
        cursor += line.len();
    }
    starts
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn unicode_phrase_can_cross_more_than_one_soft_wrap_without_crossing_a_hard_break() {
        let rows = ["prefixo vali", "da", "ção intacta"].map(String::from);
        assert_eq!(
            wrapped_hits("validação", &rows, || "prefixo validação intacta".into()),
            vec![(0, vec!["vali".to_string(), "da".into(), "ção".into()])]
        );
        let rows = ["trocar a", "prova"].map(String::from);
        assert!(
            wrapped_hits("a prova", &rows, || "trocar a\nprova\noutra prova".into()).is_empty()
        );
        let rows = ["uma palavra", "seguinte"].map(String::from);
        assert_eq!(
            wrapped_hits("palavra seguinte", &rows, || "uma palavra seguinte".into()),
            vec![(0, vec!["palavra".to_string(), "seguinte".into()])]
        );
    }

    #[test]
    fn a_later_real_occurrence_cannot_bridge_two_earlier_hard_lines() {
        let rows = ["vali", "dar", "validar"].map(String::from);
        assert!(wrapped_hits("validar", &rows, || "vali\ndar\nvalidar".into()).is_empty());
        let mut transcript = Transcript::new(false);
        transcript.set_session(vec![Block::user("vali\ndar\nvalidar")]);
        transcript.prepare(80, &Theme::bundled("default"), false);
        let public_rows: Vec<(usize, bool)> = transcript.search_rows("validar");
        assert_eq!(public_rows, [(2, false)]);
        let matches = transcript.search_hits("validar");
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].row, 2);
        assert!(matches[0].fragments.is_empty());
    }

    #[test]
    fn no_candidate_does_not_read_source_and_repeated_candidates_scan_it_once() {
        let distinct = ["noise", "more noise"].map(String::from);
        assert!(wrapped_hits("validar", &distinct, || panic!("no wrap")).is_empty());
        let rows = (0..128)
            .flat_map(|_| ["vali".to_string(), "dar".into()])
            .collect::<Vec<_>>();
        let hits = wrapped_hits("validar", &rows, || "validar\n".repeat(128));
        assert_eq!(hits.len(), 128);
    }
}
