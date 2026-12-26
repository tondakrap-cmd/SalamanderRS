//! How fast an operation goes and how long it will still take.

use std::collections::VecDeque;
use std::time::Duration;

/// Only the last while counts: the beginning may have come from a cache, or the files differ.
const WINDOW: Duration = Duration::from_secs(10);
const STEP: Duration = Duration::from_millis(200);
/// Nothing is said before there is something to judge by.
const SPEED_AFTER: Duration = Duration::from_millis(500);
const REMAINING_AFTER: Duration = Duration::from_secs(3);
/// Creating a file takes about as long as writing this many bytes.
const FILE_COST: u64 = 100_000;

#[derive(Clone, Copy)]
struct Sample {
    at: Duration,
    files: u64,
    bytes: u64,
}

impl Sample {
    fn work(&self) -> u64 {
        self.bytes.saturating_add(self.files.saturating_mul(FILE_COST))
    }
}

#[derive(Default)]
pub struct Pace {
    /// From the oldest one.
    samples: VecDeque<Sample>,
    last: Option<Sample>,
}

impl Pace {
    /// What was done by the time `at`, which is measured from any fixed moment.
    pub fn record(&mut self, at: Duration, files: u64, bytes: u64) {
        let sample = Sample { at, files, bytes };
        if self.last.is_some_and(|last| last.work() > sample.work()) {
            // Another file, when they are counted one by one.
            self.interrupt();
        }
        self.last = Some(sample);
        if self.samples.back().is_none_or(|back| at.saturating_sub(back.at) >= STEP) {
            self.samples.push_back(sample);
        }
        while self.samples.get(1).is_some_and(|second| at.saturating_sub(second.at) >= WINDOW) {
            self.samples.pop_front();
        }
    }

    /// The time until the next record does not count: a pause or a question to the user.
    pub fn interrupt(&mut self) {
        self.samples.clear();
        self.last = None;
    }

    /// The work and the time it took.
    fn recent(&self, at_least: Duration, work: fn(&Sample) -> u64) -> Option<(f64, f64)> {
        let (first, last) = (self.samples.front()?, self.last.as_ref()?);
        let time = last.at.saturating_sub(first.at);
        let done = work(last).saturating_sub(work(first));
        (time >= at_least && done > 0).then_some((done as f64, time.as_secs_f64()))
    }

    /// Bytes per second.
    pub fn speed(&self) -> Option<u64> {
        self.recent(SPEED_AFTER, |sample| sample.bytes).map(|(bytes, time)| (bytes / time) as u64)
    }

    pub fn remaining(&self, total_files: u64, total_bytes: u64) -> Option<Duration> {
        let (done, time) = self.recent(REMAINING_AFTER, Sample::work)?;
        let total = Sample { at: Duration::ZERO, files: total_files, bytes: total_bytes }.work();
        let rest = total.saturating_sub(self.last?.work());
        Duration::try_from_secs_f64(rest as f64 * time / done).ok()
    }
}

/// Rounded, so that it does not jump all the time.
pub fn remaining_text(time: Duration) -> String {
    let seconds = time.as_secs();
    let minutes = (seconds + 30) / 60;
    match seconds {
        0..5 => "za chvíli hotovo".to_owned(),
        5..55 => format!("zbývá asi {} s", seconds.div_ceil(5) * 5),
        55..3570 => format!("zbývá asi {minutes} min"),
        3570..86_400 => match (minutes / 60, (minutes % 60) / 5 * 5) {
            (hours, 0) => format!("zbývá asi {hours} h"),
            (hours, minutes) => format!("zbývá asi {hours} h {minutes} min"),
        },
        _ => "zbývá více než den".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MB: u64 = 1_000_000;

    fn at(seconds: f64) -> Duration {
        Duration::from_secs_f64(seconds)
    }

    #[test]
    fn speed_of_the_last_while() {
        let mut pace = Pace::default();
        pace.record(at(0.0), 0, 0);
        pace.record(at(0.1), 0, 100 * MB);
        assert_eq!((pace.speed(), pace.remaining(1, 1000 * MB)), (None, None));
        // 100 MB/s at first, then 10 MB/s.
        for tenth in 1..=50 {
            pace.record(at(f64::from(tenth) / 10.0), 0, u64::from(tenth as u32) * 10 * MB);
        }
        assert_eq!(pace.speed(), Some(100 * MB));
        assert_eq!(pace.remaining(0, 1000 * MB).unwrap().as_secs(), 5);
        for tenth in 1..=200 {
            pace.record(at(5.0 + f64::from(tenth) / 10.0), 0, 500 * MB + u64::from(tenth as u32) * MB);
        }
        assert!(pace.speed().unwrap().abs_diff(10 * MB) < MB / 10, "{:?}", pace.speed());
        assert_eq!(pace.remaining(0, 1000 * MB).unwrap().as_secs(), 30);
        assert!(pace.samples.len() < 60);
    }

    #[test]
    fn small_and_empty_files_count_too() {
        let mut pace = Pace::default();
        for second in 0..=4 {
            pace.record(at(second as f64), second * 100, 0);
        }
        assert_eq!(pace.speed(), None);
        assert_eq!(pace.remaining(1000, 0).unwrap().as_secs(), 6);
    }

    #[test]
    fn waiting_does_not_count() {
        let mut pace = Pace::default();
        for second in 0..=4 {
            pace.record(at(second as f64), 0, second * MB);
        }
        pace.interrupt();
        assert_eq!(pace.speed(), None);
        for second in 100..=104 {
            pace.record(at(second as f64), 0, (second - 96) * MB);
        }
        assert_eq!(pace.speed(), Some(MB));
        // The next file starts from zero.
        pace.record(at(105.0), 0, 10);
        assert_eq!(pace.speed(), None);
    }

    #[test]
    fn texts() {
        for (seconds, text) in [
            (0, "za chvíli hotovo"),
            (5, "zbývá asi 5 s"),
            (6, "zbývá asi 10 s"),
            (54, "zbývá asi 55 s"),
            (55, "zbývá asi 1 min"),
            (100, "zbývá asi 2 min"),
            (3569, "zbývá asi 59 min"),
            (3570, "zbývá asi 1 h"),
            (5000, "zbývá asi 1 h 20 min"),
            (100_000, "zbývá více než den"),
        ] {
            assert_eq!(remaining_text(Duration::from_secs(seconds)), text, "{seconds}");
        }
    }
}
