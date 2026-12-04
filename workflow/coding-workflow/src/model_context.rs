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
            let mut accounted = 0u64;
            for observation in prior.iter().rev() {
                match *observation {
                    Usage { total_tokens, .. } => {
                        accounted = accounted.saturating_add(total_tokens);
                    }
                    HistoryCompacted => {}
                    ContextWindowExceeded { max_input_tokens } => {
                        accounted = accounted.saturating_add(usable_window(max_input_tokens));
                        break;
                    }
                }
            }
            Some(usable_window(max_input_tokens).saturating_sub(accounted) as u32)
        }
    }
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
