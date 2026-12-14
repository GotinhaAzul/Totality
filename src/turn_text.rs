//! Reply-text projection shared by turn consumers. Retries retract Unicode
//! scalar values from the active reply. The frontend owns display, segment
//! boundaries, and whether a live transport can retract already-sent text.

#[derive(Default)]
pub(crate) struct AcceptedText(String);

impl AcceptedText {
    pub(crate) fn push(&mut self, delta: &str) {
        self.0.push_str(delta);
    }

    pub(crate) fn discard(&mut self, chars: usize) {
        discard_suffix(&mut self.0, chars);
    }

    pub(crate) fn clear(&mut self) {
        self.0.clear();
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }

    pub(crate) fn take(&mut self) -> String {
        std::mem::take(&mut self.0)
    }
}

/// Retract from the current segment only. Use a reverse walk and truncate
/// at a UTF-8 boundary rather than allocating a second copy of the prefix.
pub(crate) fn discard_suffix(text: &mut String, chars: usize) {
    if let Some(last) = chars.checked_sub(1) {
        let keep = text.char_indices().rev().nth(last).map_or(0, |(i, _)| i);
        text.truncate(keep);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn projects_unicode_retry_without_touching_the_accepted_prefix() {
        let mut reply = AcceptedText::default();
        reply.push("settled 🦀: ");
        reply.push("début");
        reply.push("🙂");
        reply.discard(0);
        assert_eq!(reply.as_str(), "settled 🦀: début🙂");
        reply.discard(6);
        reply.push("reprise");
        assert_eq!(reply.take(), "settled 🦀: reprise");
        reply.push("é");
        reply.discard(usize::MAX);
        assert_eq!(reply.as_str(), "");
    }
}
