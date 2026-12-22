//! Contracts live in replay/src/lib.rt. Both compilers use gate.rt verbatim.

#[path = "../replay/src/gate.rt"]
mod gate;
pub(crate) use gate::{Delivery, Gate};

pub(crate) trait ReplayPolicy {
    fn advance(credit: usize, bytes: usize, output: bool) -> usize;
    fn permits(credit: usize, status: u16) -> bool;
    fn delivery(pending: bool, terminal: bool) -> Delivery;
    fn fits(used: usize, incoming: usize, limit: usize) -> bool;
    fn preferred(rank: usize, mai: bool, best_rank: usize, best_mai: bool) -> bool;
}

#[cfg(test)]
mod tests {
    use super::*;

    // Bit i says frame i is a terminal. A valid trace is exactly 0*1,
    // independent of the state machine used by the implementation.
    #[test]
    fn only_one_terminal_in_last_position_can_be_released() {
        for len in 0..=16 {
            for mask in 0..1u32 << len {
                let mut pending = false;
                let mut forwarded = 0;
                let mut rejected = false;
                for i in 0..len {
                    match Gate::delivery(pending, mask & (1 << i) != 0) {
                        Delivery::Forward => forwarded += 1,
                        Delivery::Hold => pending = true,
                        Delivery::Reject => {
                            rejected = true;
                            break;
                        }
                    }
                }
                let expected = len > 0 && mask == 1 << (len - 1);
                assert_eq!(pending && !rejected, expected, "{len} frames: {mask:b}");
                if expected {
                    assert_eq!(forwarded, len - 1);
                }
            }
        }
    }

    #[test]
    fn capacity_matches_checked_add_even_at_the_machine_limit() {
        let samples: Vec<_> = (0..=32).chain(usize::MAX - 32..=usize::MAX).collect();
        for &used in &samples {
            for &incoming in &samples {
                let sum = used.checked_add(incoming);
                for &limit in &samples {
                    assert_eq!(
                        Gate::fits(used, incoming, limit),
                        sum.is_some_and(|n| n <= limit),
                        "used={used} incoming={incoming} limit={limit}"
                    );
                }
            }
        }
    }
}
