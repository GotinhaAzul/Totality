//! Judging a reply's usage for a prompt the server may have cut.

use crate::context::TokenBudget;
use crate::provider::Usage;
use crate::session::AssistantData;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct TruncationSignal {
    pub(super) source: String,
    pub(super) limit: Option<u32>,
    pub(super) prompt_tokens: Option<u32>,
    pub(super) kind: SignalKind,
}

/// How much a truncation signal proves on its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SignalKind {
    /// The engine said so (`truncated=true`, a context shift).
    Engine,
    /// More characters per reported token than any real text has.
    Ratio,
    /// The reported count is well under the harness estimate.
    Shortfall,
}

/// What the loop does with a truncation signal after looking for a second
/// witness.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum TruncationVerdict {
    /// End the turn: the prompt was cut.
    Confirmed(TruncationSignal),
    /// The usage report, not the prompt, is wrong: keep the reply, warn once
    /// and stop learning from usage on this endpoint.
    UsageUnreliable(String),
    /// Not confirmed yet: keep the reply, warn once naming both
    /// explanations.
    Suspected(String),
    /// Explained (uncached-only report, or the estimate was off).
    Dismissed,
}

/// Fewest prompt tokens a real truncation leaves. Engines cut at their
/// window (2048 at the smallest common default), not at a handful of tokens;
/// a lower report is a broken usage field.
const MIN_PLAUSIBLE_TRUNCATED_PROMPT: u32 = 512;

/// Usage-report health for one endpoint, shared across turns.
#[derive(Debug, Default)]
pub struct UsageCheck {
    /// The endpoint's `prompt_tokens` disagreed with its own tokenizer or was
    /// implausible: usage no longer calibrates or flags truncation.
    pub unreliable: bool,
    /// Consecutive calls with an unconfirmed shortfall.
    pub shortfall_streak: u32,
    /// The one-time notice was shown.
    pub warned: bool,
}

/// Look for a second witness before ending a turn on arithmetic.
///
/// The engine's own flags are proof. A ratio or shortfall is a suspicion: an
/// uncached-only report (`prompt_tokens + cached_tokens` covers the prompt)
/// explains it; `/tokenize` decides between a cut prompt (the exact count
/// exceeds the window) and a wrong report (it fits); a count no engine would
/// truncate to is a wrong report; a physically impossible text density with a
/// plausible count is a cut; a plain shortfall must repeat on the next call.
pub(super) fn judge_truncation(
    signal: TruncationSignal,
    usage: Option<&Usage>,
    estimated_tokens: u32,
    exact_tokens: Option<u32>,
    budget: &TokenBudget,
    check: &mut UsageCheck,
) -> TruncationVerdict {
    if signal.kind == SignalKind::Engine {
        return TruncationVerdict::Confirmed(signal);
    }
    if check.unreliable {
        return TruncationVerdict::Dismissed;
    }
    let reported = usage.map(|usage| usage.prompt_tokens).unwrap_or(0);
    // Only when the sum lands on the estimate: where cached tokens are a
    // subset of `prompt_tokens`, a looser test would hide a real cut.
    if let Some(cached) = usage.and_then(|usage| usage.cached_tokens)
        && cached > 0
        && estimated_tokens.saturating_sub(reported.saturating_add(cached)) <= budget.safety_margin
        && reported.saturating_add(cached) <= estimated_tokens.saturating_add(budget.safety_margin)
    {
        return TruncationVerdict::Dismissed;
    }
    if let Some(exact) = exact_tokens {
        if exact > budget.context_window {
            return TruncationVerdict::Confirmed(signal);
        }
        let disagrees =
            exact.saturating_sub(reported) > budget.safety_margin && reported < exact * 3 / 4;
        if disagrees {
            check.unreliable = true;
            return TruncationVerdict::UsageUnreliable(format!(
                "the server reported {reported} prompt tokens, but its own tokenizer counts {exact} for this prompt, which fits the {}-token window. The usage report is wrong, not the prompt; the reply was kept and usage is no longer used to calibrate the estimate on this endpoint.",
                budget.context_window
            ));
        }
        return TruncationVerdict::Dismissed;
    }
    if reported < MIN_PLAUSIBLE_TRUNCATED_PROMPT {
        check.unreliable = true;
        return TruncationVerdict::UsageUnreliable(format!(
            "the server reported {reported} prompt tokens for a prompt the harness estimates at {estimated_tokens}. No engine truncates to that, so the usage report is unreliable; the reply was kept and usage is no longer used to calibrate the estimate on this endpoint. `tot doctor` compares the report with the tokenizer."
        ));
    }
    if signal.kind == SignalKind::Ratio {
        return TruncationVerdict::Confirmed(signal);
    }
    check.shortfall_streak += 1;
    if check.shortfall_streak >= 2 {
        return TruncationVerdict::Confirmed(signal);
    }
    TruncationVerdict::Suspected(format!(
        "the server counted {reported} prompt tokens for a prompt the harness estimates at {estimated_tokens}. Either the server truncated the prompt (raise the engine context) or its usage report is unreliable; run `tot doctor` to compare it with the tokenizer. The turn continues; a second shortfall in a row ends it."
    ))
}

impl TruncationSignal {
    pub(super) fn message(&self, budget: &TokenBudget, estimated_tokens: u32) -> String {
        let mut out = format!(
            "the server truncated the prompt ({}): the harness estimated {} tokens, the server counted {}; effective window {} tokens.",
            self.source,
            estimated_tokens,
            self.prompt_tokens
                .map(|tokens| tokens.to_string())
                .unwrap_or_else(|| "an unknown number".into()),
            budget.context_window,
        );
        if let Some(limit) = self.limit {
            out.push_str(&format!(
                " The server appears to accept about {limit} prompt tokens."
            ));
        }
        let suggested = budget.context_window.max(8192);
        out.push_str(&format!(
            " The reply was discarded and the turn stopped; do not continue this branch. Raise the engine context (llama.cpp --ctx-size {suggested}; Ollama OLLAMA_CONTEXT_LENGTH={suggested}; vLLM --max-model-len {suggested}), then run /compact or /new."
        ));
        out
    }
}

/// A turn-ending truncation signal: the engine's own flag, a context shift,
/// the usage-ratio heuristic, or a prompt-token shortfall larger than the
/// safety margin. Returns `None` when the prompt was served whole.
pub(super) fn detect_truncation(
    budget: &mut TokenBudget,
    assistant: &AssistantData,
    estimated_tokens: u32,
) -> Option<TruncationSignal> {
    if let Some(limit) = budget.truncated_at.take() {
        return Some(TruncationSignal {
            source: "usage ratio: the server counted far fewer tokens than the text contains"
                .into(),
            limit: Some(limit),
            prompt_tokens: assistant.usage.as_ref().map(|usage| usage.prompt_tokens),
            kind: SignalKind::Ratio,
        });
    }
    let usage = assistant.usage.as_ref()?;
    if usage.truncated == Some(true) {
        return Some(TruncationSignal {
            source: "the engine reported truncated=true".into(),
            limit: Some(usage.prompt_tokens).filter(|tokens| *tokens > 0),
            prompt_tokens: Some(usage.prompt_tokens),
            kind: SignalKind::Engine,
        });
    }
    if usage.context_shift.unwrap_or(0) > 0 {
        return Some(TruncationSignal {
            source: format!(
                "the engine reported {} context-shift event(s)",
                usage.context_shift.unwrap_or(0)
            ),
            limit: None,
            prompt_tokens: Some(usage.prompt_tokens),
            kind: SignalKind::Engine,
        });
    }
    if usage.prompt_tokens > 0 && estimated_tokens >= 2_048 {
        let shortfall = estimated_tokens.saturating_sub(usage.prompt_tokens);
        // A small tokenizer disagreement is normal; a shortfall larger than
        // the safety margin, and at least a quarter of the prompt, means the
        // server dropped messages or tools.
        if shortfall > budget.safety_margin && usage.prompt_tokens < estimated_tokens * 3 / 4 {
            return Some(TruncationSignal {
                source: format!(
                    "prompt-token shortfall: estimated {estimated_tokens}, server counted {}",
                    usage.prompt_tokens
                ),
                limit: None,
                prompt_tokens: Some(usage.prompt_tokens),
                kind: SignalKind::Shortfall,
            });
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncation_is_detected_from_engine_flag_and_shortfall() {
        let mut budget = TokenBudget::new(8192, 1024);
        let assistant = AssistantData {
            usage: Some(Usage {
                prompt_tokens: 100,
                truncated: Some(true),
                ..Usage::default()
            }),
            ..AssistantData::default()
        };
        let signal = detect_truncation(&mut budget, &assistant, 4000).expect("engine flag");
        assert!(signal.source.contains("truncated=true"));

        let mut budget = TokenBudget::new(8192, 1024);
        let assistant = AssistantData {
            usage: Some(Usage {
                prompt_tokens: 1000,
                ..Usage::default()
            }),
            ..AssistantData::default()
        };
        let signal = detect_truncation(&mut budget, &assistant, 6000).expect("shortfall");
        assert!(signal.source.contains("shortfall"));

        // A small tokenizer disagreement is not truncation.
        let mut budget = TokenBudget::new(8192, 1024);
        let assistant = AssistantData {
            usage: Some(Usage {
                prompt_tokens: 3900,
                ..Usage::default()
            }),
            ..AssistantData::default()
        };
        assert!(detect_truncation(&mut budget, &assistant, 4000).is_none());
    }

    fn signal(kind: SignalKind) -> TruncationSignal {
        TruncationSignal {
            source: "test".into(),
            limit: None,
            prompt_tokens: None,
            kind,
        }
    }

    #[test]
    fn arithmetic_truncation_needs_a_second_witness() {
        let budget = TokenBudget::new(32_768, 4096);
        let usage = |prompt: u32, cached: Option<u32>| Usage {
            prompt_tokens: prompt,
            cached_tokens: cached,
            ..Usage::default()
        };
        let judge = |kind, usage: &Usage, exact, check: &mut UsageCheck| {
            judge_truncation(signal(kind), Some(usage), 6000, exact, &budget, check)
        };

        // Engine flags are proof, even on an endpoint marked unreliable.
        let mut check = UsageCheck {
            unreliable: true,
            ..UsageCheck::default()
        };
        assert!(matches!(
            judge(SignalKind::Engine, &usage(100, None), None, &mut check),
            TruncationVerdict::Confirmed(_)
        ));

        // An implausible count is a broken report, not a cut.
        let mut check = UsageCheck::default();
        assert!(matches!(
            judge(SignalKind::Ratio, &usage(10, None), None, &mut check),
            TruncationVerdict::UsageUnreliable(_)
        ));
        assert!(check.unreliable);
        assert_eq!(
            judge(SignalKind::Ratio, &usage(10, None), None, &mut check),
            TruncationVerdict::Dismissed
        );

        // Uncached-only reporting is explained by cached_tokens.
        let mut check = UsageCheck::default();
        assert_eq!(
            judge(
                SignalKind::Shortfall,
                &usage(900, Some(5000)),
                None,
                &mut check
            ),
            TruncationVerdict::Dismissed
        );

        // The tokenizer decides: fits the window -> wrong report; exceeds
        // it -> a real cut; agrees with the server -> the estimate was off.
        let mut check = UsageCheck::default();
        assert!(matches!(
            judge(
                SignalKind::Shortfall,
                &usage(1500, None),
                Some(5900),
                &mut check
            ),
            TruncationVerdict::UsageUnreliable(_)
        ));
        let mut check = UsageCheck::default();
        assert!(matches!(
            judge(
                SignalKind::Shortfall,
                &usage(1500, None),
                Some(40_000),
                &mut check
            ),
            TruncationVerdict::Confirmed(_)
        ));
        let mut check = UsageCheck::default();
        assert_eq!(
            judge(
                SignalKind::Shortfall,
                &usage(1500, None),
                Some(1550),
                &mut check
            ),
            TruncationVerdict::Dismissed
        );

        // A plausible count with impossible text density is a cut.
        let mut check = UsageCheck::default();
        assert!(matches!(
            judge(SignalKind::Ratio, &usage(2000, None), None, &mut check),
            TruncationVerdict::Confirmed(_)
        ));

        // A plain shortfall must repeat.
        let mut check = UsageCheck::default();
        assert!(matches!(
            judge(SignalKind::Shortfall, &usage(2000, None), None, &mut check),
            TruncationVerdict::Suspected(_)
        ));
        assert!(matches!(
            judge(SignalKind::Shortfall, &usage(2000, None), None, &mut check),
            TruncationVerdict::Confirmed(_)
        ));
    }

    #[test]
    fn usage_ratio_truncation_signal_is_taken_once() {
        let mut budget = TokenBudget::new(8192, 1024);
        budget.truncated_at = Some(2048);
        let assistant = AssistantData::default();
        assert!(detect_truncation(&mut budget, &assistant, 4000).is_some());
        assert!(budget.truncated_at.is_none());
        assert!(detect_truncation(&mut budget, &assistant, 4000).is_none());
    }
}
