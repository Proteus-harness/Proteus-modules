use ModelContextObservation::{ContextWindowExceeded, HistoryCompacted, Usage};
use proteus_contracts::contracts::ModelContextObservation;

/// The preflight hint is not provider-reported usage. An overflow resets the
/// accounted total to the usable window; a compaction clears only the hint.
pub(crate) fn preflight_estimate_hint(observations: &[ModelContextObservation]) -> Option<u32> {
    let (last, prior) = observations.split_last()?;
    match *last {
        Usage { last_tokens, .. } => Some(last_tokens),
        HistoryCompacted => None,
        ContextWindowExceeded { max_input_tokens } => {
            Some(overflow_remaining(max_input_tokens, prior.iter().rev()))
        }
    }
}

fn overflow_remaining<'a>(
    max_input_tokens: u32,
    prior: impl Iterator<Item = &'a ModelContextObservation>,
) -> u32 {
    let mut remaining = usable_window(max_input_tokens);
    if remaining == 0 {
        return 0;
    }
    for observation in prior {
        match *observation {
            Usage { total_tokens, .. } => {
                // Older usage cannot increase the remaining window.
                if total_tokens >= remaining {
                    return 0;
                }
                remaining -= total_tokens;
            }
            HistoryCompacted => {}
            ContextWindowExceeded { max_input_tokens } => {
                return remaining.saturating_sub(usable_window(max_input_tokens)) as u32;
            }
        }
    }
    remaining as u32
}

// The result is at most max_input_tokens, so an overflow hint fits in u32.
fn usable_window(max_input_tokens: u32) -> u64 {
    u64::from(max_input_tokens) * 95 / 100
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overflow_uses_remaining_usable_window_after_real_usage() {
        assert_eq!(
            preflight_estimate_hint(&[
                Usage {
                    total_tokens: 400,
                    last_tokens: 150,
                },
                ContextWindowExceeded {
                    max_input_tokens: 1_000,
                },
            ]),
            Some(550),
        );
    }

    #[test]
    fn repeated_overflow_uses_previous_synthetic_total() {
        let overflow = ContextWindowExceeded {
            max_input_tokens: 1_000,
        };
        assert_eq!(
            preflight_estimate_hint(&[overflow.clone(), overflow]),
            Some(0)
        );
    }

    #[test]
    fn usage_replaces_hint_and_compaction_clears_it_without_resetting_cumulative_accounting() {
        let prior = ContextWindowExceeded {
            max_input_tokens: 1_000,
        };
        let usage = Usage {
            total_tokens: 20,
            last_tokens: 20,
        };
        assert_eq!(
            preflight_estimate_hint(&[prior.clone(), usage.clone()]),
            Some(20)
        );
        assert_eq!(
            preflight_estimate_hint(&[prior.clone(), HistoryCompacted]),
            None
        );
        assert_eq!(
            preflight_estimate_hint(&[
                prior,
                HistoryCompacted,
                usage,
                ContextWindowExceeded {
                    max_input_tokens: 2_000,
                },
            ]),
            Some(930),
        );
    }

    #[test]
    fn successful_usage_informs_preflight_without_an_overflow() {
        assert_eq!(
            preflight_estimate_hint(&[Usage {
                total_tokens: 400,
                last_tokens: 150,
            }]),
            Some(150),
        );
    }

    #[test]
    fn saturated_overflow_ignores_older_usage_and_compaction_records() {
        let usage = Usage {
            total_tokens: 500,
            last_tokens: 500,
        };
        let recent = [HistoryCompacted, usage.clone(), usage.clone()];
        let reads = std::cell::Cell::new(0);
        let prior = recent
            .iter()
            .chain(std::iter::repeat(&usage).take(65_536))
            .inspect(|_| reads.set(reads.get() + 1));
        assert_eq!(overflow_remaining(1_000, prior), 0);
        assert_eq!(reads.get(), recent.len());

        let prior = std::iter::once(&usage).inspect(|_| reads.set(reads.get() + 1));
        assert_eq!(overflow_remaining(1, prior), 0);
        assert_eq!(reads.get(), recent.len());

        let last = ContextWindowExceeded {
            max_input_tokens: 1_000,
        };
        let history = std::iter::repeat_n(usage, 65_538)
            .chain([last])
            .collect::<Vec<_>>();
        assert_eq!(preflight_estimate_hint(&history), Some(0));
    }

    #[test]
    fn overflow_reset_stops_before_saturated_usage() {
        let enormous = Usage {
            total_tokens: u64::MAX,
            last_tokens: u32::MAX,
        };
        let prior = ContextWindowExceeded {
            max_input_tokens: 100,
        };
        let last = ContextWindowExceeded {
            max_input_tokens: 200,
        };
        assert_eq!(
            preflight_estimate_hint(&[enormous.clone(), prior.clone(), last.clone()]),
            Some(95)
        );
        assert_eq!(preflight_estimate_hint(&[prior, enormous, last]), Some(0));
        assert_eq!(preflight_estimate_hint(&[]), None);
    }
}
