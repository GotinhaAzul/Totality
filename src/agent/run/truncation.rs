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
    /// The server keeps counting new text, so the estimate is high by this
    /// many tokens and should be corrected.
    EstimateHigh { excess: u32 },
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
    /// The last unconfirmed shortfall, cleared by a call without one.
    pub shortfall: Option<Shortfall>,
    /// Exact-enough token cost of the `tools` array, learned once the server
    /// has shown that it counts new text and the estimate was high.
    pub tools_tokens: Option<u32>,
    /// The one-time notice was shown.
    pub warned: bool,
}

/// One call whose reported prompt was well under the estimate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Shortfall {
    estimated: u32,
    reported: u32,
    /// Calls in a row in which the server counted the text added since.
    counted: u32,
}

/// Prompt change, in estimated tokens, that is too small to tell whether the
/// server counted it.
const MIN_TELLING_CHANGE: u32 = 16;

/// Calls in a row that must count the new text before the estimate is
/// corrected. A server that drops whole messages can match one by accident.
const COUNTED_CALLS_TO_LEARN: u32 = 2;

impl Shortfall {
    /// Whether the server's count followed the prompt from this call to the
    /// next: at least half of the estimated change, in the same direction. An
    /// estimate that is merely high leaves a steady gap; a server that cuts at
    /// its limit cannot count text past it. `None` when the prompt barely
    /// changed.
    fn followed_by(&self, estimated: u32, reported: u32) -> Option<bool> {
        let expected = i64::from(estimated) - i64::from(self.estimated);
        if expected.unsigned_abs() < u64::from(MIN_TELLING_CHANGE) {
            return None;
        }
        let counted = i64::from(reported) - i64::from(self.reported);
        Some(counted.signum() == expected.signum() && counted.abs() * 2 >= expected.abs())
    }
}

/// Look for a second witness before ending a turn on arithmetic.
///
/// The engine's own flags are proof. A ratio or shortfall is a suspicion: an
/// uncached-only report (`prompt_tokens + cached_tokens` covers the prompt)
/// explains it; `/tokenize` decides between a cut prompt (the exact count
/// exceeds the window) and a wrong report (it fits); a count no engine would
/// truncate to is a wrong report; a physically impossible text density with a
/// plausible count is a cut; a plain shortfall is a cut only when the next call
/// shows that the server did not count the text added to the prompt.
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
    let mut current = Shortfall {
        estimated: estimated_tokens,
        reported,
        counted: 0,
    };
    if let Some(previous) = check.shortfall {
        match previous.followed_by(estimated_tokens, reported) {
            Some(false) => return TruncationVerdict::Confirmed(signal),
            Some(true) => {
                current.counted = previous.counted + 1;
                check.shortfall = Some(current);
                return if current.counted >= COUNTED_CALLS_TO_LEARN {
                    TruncationVerdict::EstimateHigh {
                        excess: estimated_tokens.saturating_sub(reported),
                    }
                } else {
                    TruncationVerdict::Dismissed
                };
            }
            // Keep the older call to compare with, so small changes add up.
            None => return TruncationVerdict::Dismissed,
        }
    }
    check.shortfall = Some(current);
    TruncationVerdict::Suspected(format!(
        "the server counted {reported} prompt tokens for a prompt the harness estimates at {estimated_tokens}. Either the estimate is high or the server truncated the prompt; run `tot doctor` to compare it with the tokenizer. The turn continues, and ends if the server does not count the text added to the next prompt."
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
    // Always consume the heuristic for this reply, but never let it mask
    // an explicit engine signal (even if reported token usage is implausible).
    let ratio_limit = budget.truncated_at.take();
    let usage = assistant.usage.as_ref();
    if let Some(usage) = usage {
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
    }
    if let Some(limit) = ratio_limit {
        return Some(TruncationSignal {
            source: "usage ratio: the server counted far fewer tokens than the text contains"
                .into(),
            limit: Some(limit),
            prompt_tokens: usage.map(|usage| usage.prompt_tokens),
            kind: SignalKind::Ratio,
        });
    }
    let usage = usage?;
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

    #[test]
    fn explicit_engine_flags_win_over_heuristics_even_with_low_or_cached_usage() {
        for ratio in [None, Some(128)] {
            for shifted in [false, true] {
                let assistant = AssistantData {
                    usage: Some(Usage {
                        prompt_tokens: 128,
                        cached_tokens: Some(8_000),
                        truncated: (!shifted).then_some(true),
                        context_shift: shifted.then_some(1),
                        ..Usage::default()
                    }),
                    ..AssistantData::default()
                };
                let mut budget = TokenBudget::new(8192, 1024);
                budget.truncated_at = ratio;
                let signal = detect_truncation(&mut budget, &assistant, 8192).unwrap();
                assert_eq!(signal.kind, SignalKind::Engine);
                assert!(budget.truncated_at.is_none());
                let mut check = UsageCheck {
                    unreliable: true,
                    ..Default::default()
                };
                assert!(matches!(
                    judge_truncation(
                        signal,
                        assistant.usage.as_ref(),
                        8192,
                        None,
                        &budget,
                        &mut check
                    ),
                    TruncationVerdict::Confirmed(_)
                ));
            }
        }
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
    }

    /// Judge a run of `(estimated, reported)` calls without a tokenizer.
    fn judge_calls(calls: &[(u32, u32)]) -> Vec<TruncationVerdict> {
        let budget = TokenBudget::new(32_768, 4096);
        let mut check = UsageCheck::default();
        calls
            .iter()
            .map(|(estimated, reported)| {
                let usage = Usage::new(*reported, 1);
                judge_truncation(
                    signal(SignalKind::Shortfall),
                    Some(&usage),
                    *estimated,
                    None,
                    &budget,
                    &mut check,
                )
            })
            .collect()
    }

    #[test]
    fn a_high_estimate_is_corrected_instead_of_ending_the_turn() {
        // The first two calls are from a real turn that was ended by mistake.
        let verdicts = judge_calls(&[(6305, 4521), (6342, 4580), (6646, 4888)]);
        assert!(
            matches!(verdicts[0], TruncationVerdict::Suspected(_)),
            "{verdicts:?}"
        );
        assert_eq!(verdicts[1], TruncationVerdict::Dismissed);
        assert_eq!(
            verdicts[2],
            TruncationVerdict::EstimateHigh { excess: 1758 }
        );
        // A compaction shrinks both numbers.
        let verdicts = judge_calls(&[(9000, 6400), (6000, 4100)]);
        assert_eq!(verdicts[1], TruncationVerdict::Dismissed);
    }

    #[test]
    fn a_server_that_does_not_count_new_text_cut_the_prompt() {
        let ends = |calls: &[(u32, u32)]| {
            matches!(
                judge_calls(calls).last(),
                Some(TruncationVerdict::Confirmed(_))
            )
        };
        // Pinned at its limit.
        assert!(ends(&[(6000, 2048), (6400, 2048)]));
        // Dropping whole messages moves the count a little, not with the text.
        assert!(ends(&[(6000, 1900), (6400, 2040)]));
        assert!(ends(&[(6000, 2040), (6400, 1700)]));
        // A match by accident is caught once the limit is reached again.
        assert!(ends(&[(6000, 1700), (6300, 2000), (6900, 2040)]));
        // Small changes are not evidence alone, but they add up.
        assert!(!ends(&[(6000, 2048), (6010, 2048)]));
        assert!(ends(&[(6000, 2048), (6010, 2048), (6020, 2048)]));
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
