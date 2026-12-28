use std::time::{Duration, Instant};

use log::info;

pub(super) const WRITE_RETRY_BASE_SEC: u64 = 60;
pub(super) const WRITE_RETRY_MAX_SEC: u64 = 120;
const MIN_ACTION_WAIT: Duration = Duration::from_secs(1);
const PROBE_RETRY_MAX: Duration = Duration::from_secs(86_400);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ScanAction {
    FullPass,
    MtimeCheck,
    LibraryCheck,
    DatabaseCheck,
    CopyCheck,
    Look,
    RetryFailed,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Schedule {
    pub(super) full_pass: Instant,
    pub(super) mtime_check: Instant,
    pub(super) library_check: Option<Instant>,
    pub(super) database_check: Option<Instant>,
    pub(super) look: Option<Instant>,
    pub(super) look_from: Instant,
    pub(super) copy_check: Option<Instant>,
    pub(super) numbers_wait: Option<Duration>,
    pub(super) quiet_until: Instant,
    pub(super) failed_probes: Option<Instant>,
    pub(super) write_retry: Option<(ScanAction, Instant)>,
    pub(super) write_delay: Option<Duration>,
    pub(super) write_base: Duration,
}

impl Schedule {
    pub(super) fn write_failed(&mut self, action: ScanAction, at: Instant, maximum: Duration) {
        let delay = match self.write_delay {
            Some(current) => current.saturating_mul(2),
            None => self.write_base,
        }
        .min(maximum);
        self.write_delay = Some(delay);
        self.write_retry = Some((action, at + delay));
    }

    pub(super) fn write_succeeded(&mut self) {
        self.write_retry = None;
        self.write_delay = None;
    }

    pub(super) fn library_missing(&mut self, now: Instant, grace_end: Option<Instant>) {
        self.library_check = Some(now + self.write_base);
        self.full_pass = grace_end.map_or(self.full_pass, |end| self.full_pass.min(end));
    }

    pub(super) fn trigger(&mut self, found: &str, now: Instant) {
        let at = self.quiet_until.max(now);
        if at < self.full_pass {
            info!("{found}; scanning in {} s", (at - now).as_secs());
            self.full_pass = at;
        }
    }
}

fn action_rank(action: ScanAction) -> u8 {
    match action {
        ScanAction::RetryFailed => 0,
        ScanAction::MtimeCheck => 1,
        ScanAction::LibraryCheck => 2,
        ScanAction::DatabaseCheck => 3,
        ScanAction::CopyCheck => 4,
        ScanAction::Look => 5,
        ScanAction::FullPass => 6,
    }
}

fn earlier_action(
    current: Option<(ScanAction, Instant)>,
    candidate: (ScanAction, Instant),
) -> Option<(ScanAction, Instant)> {
    match current {
        None => Some(candidate),
        Some(current) => {
            let replace = candidate.1 < current.1
                || (candidate.1 == current.1 && action_rank(candidate.0) < action_rank(current.0));
            if replace {
                Some(candidate)
            } else {
                Some(current)
            }
        }
    }
}

fn next_action(schedule: &Schedule, now: Instant) -> (ScanAction, Instant) {
    let mut earliest = if let Some((action, at)) = schedule.write_retry {
        if at <= schedule.mtime_check {
            return (action, at);
        }
        Some((action, at))
    } else {
        let full = Some((ScanAction::FullPass, schedule.full_pass));
        match schedule.failed_probes {
            Some(at) => earlier_action(full, (ScanAction::RetryFailed, at)),
            None => full,
        }
    };
    earliest = earlier_action(earliest, (ScanAction::MtimeCheck, schedule.mtime_check));
    if let Some(at) = schedule.library_check {
        earliest = earlier_action(earliest, (ScanAction::LibraryCheck, at));
    }
    if let Some(at) = schedule.database_check {
        earliest = earlier_action(earliest, (ScanAction::DatabaseCheck, at));
    }
    if let Some(at) = schedule.copy_check {
        earliest = earlier_action(earliest, (ScanAction::CopyCheck, at));
    }
    if let Some(at) = schedule.look {
        earliest = earlier_action(earliest, (ScanAction::Look, at));
    }
    match earliest {
        Some(action) => action,
        None => (ScanAction::FullPass, now),
    }
}

pub(super) fn action_wait(schedule: &Schedule, now: Instant) -> (ScanAction, Duration) {
    let (action, at) = next_action(schedule, now);
    (
        action,
        at.saturating_duration_since(now).max(MIN_ACTION_WAIT),
    )
}

pub(super) fn longer_wait(last: Duration, first: Duration) -> Duration {
    last.saturating_mul(2).min(PROBE_RETRY_MAX).max(first)
}

#[cfg(test)]
mod schedule_tests {
    use super::*;

    fn schedule(now: Instant) -> Schedule {
        Schedule {
            full_pass: now + Duration::from_secs(60),
            mtime_check: now + Duration::from_secs(30),
            library_check: None,
            database_check: None,
            look: None,
            look_from: now,
            copy_check: None,
            numbers_wait: None,
            quiet_until: now,
            failed_probes: Some(now + Duration::from_secs(10)),
            write_retry: None,
            write_delay: None,
            write_base: Duration::from_secs(WRITE_RETRY_BASE_SEC),
        }
    }

    #[test]
    fn next_action_uses_the_earliest_independent_clock() {
        let now = Instant::now();
        let mut schedule = schedule(now);
        assert_eq!(
            next_action(&schedule, now),
            (ScanAction::RetryFailed, now + Duration::from_secs(10))
        );
        schedule.failed_probes = None;
        assert_eq!(
            next_action(&schedule, now),
            (ScanAction::MtimeCheck, now + Duration::from_secs(30))
        );
        schedule.mtime_check = now + Duration::from_secs(90);
        assert_eq!(
            next_action(&schedule, now),
            (ScanAction::FullPass, now + Duration::from_secs(60))
        );
    }

    #[test]
    fn write_retry_defers_writes_but_not_mtime_checks() {
        let now = Instant::now();
        let mut schedule = schedule(now);
        schedule.full_pass = now;
        schedule.failed_probes = Some(now);
        schedule.write_retry = Some((ScanAction::FullPass, now + Duration::from_secs(60)));
        assert_eq!(
            next_action(&schedule, now),
            (ScanAction::MtimeCheck, now + Duration::from_secs(30))
        );
        schedule.mtime_check = now + Duration::from_secs(120);
        assert_eq!(
            next_action(&schedule, now),
            (ScanAction::FullPass, now + Duration::from_secs(60))
        );
    }

    #[test]
    fn a_missing_library_is_looked_at_often_and_scanned_when_its_grace_ends() {
        let now = Instant::now();
        let hours = |count: u64| now + Duration::from_secs(count * 3_600);
        let mut schedule = schedule(now);
        schedule.failed_probes = None;
        schedule.mtime_check = hours(1);
        schedule.full_pass = hours(24);
        schedule.library_missing(now, Some(hours(6)));
        assert_eq!(
            next_action(&schedule, now),
            (ScanAction::LibraryCheck, now + Duration::from_secs(60))
        );
        assert_eq!(schedule.full_pass, hours(6));
        schedule.full_pass = hours(2);
        schedule.library_missing(now, Some(hours(6)));
        assert_eq!(schedule.full_pass, hours(2));
    }

    #[test]
    fn wait_for_a_broken_film_doubles_up_to_a_day() {
        let minutes = |count: u64| Duration::from_secs(count * 60);
        let waits = std::iter::successors(Some(minutes(10)), |last| {
            Some(longer_wait(*last, minutes(10)))
        });
        let expected = [10, 20, 40, 80, 160, 320, 640, 1_280, 1_440, 1_440];
        assert!(waits.take(10).eq(expected.map(minutes)));
        assert_eq!(longer_wait(minutes(2_000), minutes(2_000)), minutes(2_000));
    }

    #[test]
    fn action_wait_has_a_one_second_floor() {
        let now = Instant::now();
        let mut schedule = schedule(now);
        schedule.failed_probes = Some(now);
        assert_eq!(
            action_wait(&schedule, now),
            (ScanAction::RetryFailed, MIN_ACTION_WAIT)
        );
    }

    #[test]
    fn write_backoff_doubles_caps_and_resets() {
        let now = Instant::now();
        let mut schedule = schedule(now);
        let maximum = Duration::from_secs(150);
        schedule.write_failed(ScanAction::FullPass, now, maximum);
        assert_eq!(
            schedule.write_retry,
            Some((ScanAction::FullPass, now + Duration::from_secs(60)))
        );
        schedule.write_failed(ScanAction::FullPass, now + Duration::from_secs(60), maximum);
        assert_eq!(
            schedule.write_retry,
            Some((ScanAction::FullPass, now + Duration::from_secs(180)))
        );
        schedule.write_failed(
            ScanAction::FullPass,
            now + Duration::from_secs(180),
            maximum,
        );
        assert_eq!(
            schedule.write_retry,
            Some((ScanAction::FullPass, now + Duration::from_secs(330)))
        );
        schedule.write_succeeded();
        assert_eq!(schedule.write_retry, None);
        assert_eq!(schedule.write_delay, None);
    }
}
