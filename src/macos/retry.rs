//! Runs an attempt until it answers or its time is up.

use std::time::{Duration, Instant};

/// Calls `attempt` until it returns `Some`, sleeping `pause` between failed tries and giving up
/// once `deadline` has passed since the first try.
pub fn retry<T>(
    mut attempt: impl FnMut() -> Option<T>,
    pause: Duration,
    deadline: Duration,
) -> Option<T> {
    let started = Instant::now();
    loop {
        if let Some(value) = attempt() {
            return Some(value);
        }
        let elapsed = started.elapsed();
        if elapsed >= deadline {
            return None;
        }
        std::thread::sleep(pause.min(deadline - elapsed));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stops_at_the_first_answer() {
        let mut tries = 0;
        let answer = retry(
            || {
                tries += 1;
                (tries == 3).then_some(tries)
            },
            Duration::from_millis(1),
            Duration::from_secs(5),
        );
        assert_eq!(answer, Some(3));
        assert_eq!(tries, 3);
    }

    #[test]
    fn gives_up_after_the_deadline() {
        let mut tries = 0;
        let answer: Option<u8> = retry(
            || {
                tries += 1;
                None
            },
            Duration::from_millis(10),
            Duration::from_millis(50),
        );
        assert!(answer.is_none());
        assert!(tries >= 2);
    }
}
