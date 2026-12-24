use std::time::Duration;

/// Wall-clock time during which each of `N` phases had work, however many tasks shared it. Times
/// count from the owner's start.
#[derive(Debug, Clone)]
pub struct PhaseSpans<const N: usize>([Span; N]);

#[derive(Debug, Clone, Copy, Default)]
struct Span {
    active: u32,
    since: Duration,
    spent: Option<Duration>,
}

impl<const N: usize> Default for PhaseSpans<N> {
    fn default() -> Self {
        Self([Span::default(); N])
    }
}

impl<const N: usize> PhaseSpans<N> {
    pub fn begin(&mut self, phase: usize, at: Duration) {
        let span = &mut self.0[phase];
        if span.active == 0 {
            span.since = at;
            span.spent.get_or_insert_default();
        }
        span.active += 1;
    }

    pub fn end(&mut self, phase: usize, at: Duration) {
        let span = &mut self.0[phase];
        span.active = span.active.saturating_sub(1);
        if span.active == 0 {
            *span.spent.get_or_insert_default() += at.saturating_sub(span.since);
        }
    }

    /// Milliseconds up to `at`, or `None` if the phase never began.
    pub fn elapsed_ms(&self, phase: usize, at: Duration) -> Option<u64> {
        let span = self.0[phase];
        let open = match span.active {
            0 => Duration::ZERO,
            _ => at.saturating_sub(span.since),
        };
        u64::try_from((span.spent? + open).as_millis()).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overlapping_work_counts_once_and_an_unused_phase_has_no_time() {
        let ms = Duration::from_millis;
        let mut spans = PhaseSpans::<3>::default();
        spans.begin(0, ms(10));
        spans.begin(0, ms(20));
        spans.end(0, ms(30));
        assert_eq!(spans.elapsed_ms(0, ms(35)), Some(25));
        spans.end(0, ms(50));
        spans.begin(0, ms(100));
        spans.end(0, ms(101));
        spans.begin(1, ms(60));
        spans.end(1, ms(60));
        assert_eq!(spans.elapsed_ms(0, ms(500)), Some(41));
        assert_eq!(spans.elapsed_ms(1, ms(500)), Some(0));
        assert_eq!(spans.elapsed_ms(2, ms(500)), None);
    }
}
