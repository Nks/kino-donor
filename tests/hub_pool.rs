#![allow(
    clippy::disallowed_methods,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::todo,
    clippy::unimplemented
)]

mod common;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use common::{
    CUT_AFTER, MODE_AUTH, MODE_CLOSE, MODE_COMMAND, MODE_CUT, MODE_DROP, MODE_EMPTY_LINE,
    MODE_HOLD, MODE_STALL, MockHub, make_cert, make_cert_for, make_config,
};
use kino_donor::config::Config;
use kino_donor::hub::pool::{
    BoolCallback, ConnectAttempt, IdleCommand, PoolHandle, PoolPhase, PoolState, Supervisor,
    SupervisorCtx, TunnelHandler, classify_idle_read,
};
use kino_donor::hub::tunnel::{RefusedCommand, TlsSetup};
use kino_donor::shutdown::Stop;
use kino_donor::types::Verdict;

const NOT_THE_PROBE: u64 = u64::MAX;

fn try_start_connect(state: &mut PoolState, now: Instant) -> Option<ConnectAttempt> {
    (state.wanted(now) > 0).then(|| state.start_connect(now))
}

#[test]
fn pool_state_counts_a_batch_as_one_failure_and_probes_once() {
    let started = Instant::now();
    let mut state = PoolState::new(
        4,
        Duration::from_millis(100),
        Duration::from_secs(1),
        Duration::from_secs(5),
    );
    let attempts: Vec<_> = (0..20).map(|_| state.start_connect(started)).collect();
    let first = attempts[0];
    let delay = state.connect_failed(started + Duration::from_millis(1), first, 1.0);
    assert_eq!(delay, Duration::from_millis(100));
    for attempt in attempts.iter().skip(1) {
        let _ = state.connect_failed(started + Duration::from_millis(2), *attempt, 1.0);
    }
    assert_eq!(state.failures(), 1);
    assert_eq!(
        state.phase(started + Duration::from_millis(2)),
        PoolPhase::Backoff
    );
    assert_eq!(state.wanted(started + Duration::from_millis(2)), 0);
    assert_eq!(
        state.next_wake(started + Duration::from_millis(2)),
        Some(started + Duration::from_millis(101))
    );

    let probe_time = started + Duration::from_millis(101);
    assert_eq!(state.wanted(probe_time), 1);
    let probe = try_start_connect(&mut state, probe_time).unwrap();
    assert!(probe.is_probe());
    assert_eq!(state.wanted(probe_time), 0);
    assert!(state.connect_succeeded(probe_time, probe));
    assert_eq!(state.phase(probe_time), PoolPhase::Probing);
    assert_eq!(state.failures(), 1);
    assert_eq!(state.idle(), 1);
    assert_eq!(state.wanted(probe_time), 0);
    assert_eq!(
        state.next_wake(probe_time),
        Some(probe_time + Duration::from_secs(5))
    );
    state.command_received(probe_time, probe.id());
    assert_eq!(state.phase(probe_time), PoolPhase::Healthy);
    assert_eq!(state.failures(), 0);
    assert_eq!(state.idle(), 0);
    assert_eq!(state.active(), 1);
    assert_eq!(state.wanted(probe_time), 4);
}

#[test]
fn pool_state_only_the_probe_itself_ends_a_recovery() {
    let started = Instant::now();
    let mut state = PoolState::new(
        3,
        Duration::from_millis(100),
        Duration::from_secs(1),
        Duration::from_secs(5),
    );
    let [used, lost, failed] = [started; 3].map(|at| state.start_connect(at));
    assert!(state.connect_succeeded(started, used));
    assert!(state.connect_succeeded(started, lost));
    let retry = started + state.connect_failed(started, failed, 1.0);
    let probe = state.start_connect(retry);
    assert!(state.connect_succeeded(retry, probe));
    assert!(!state.command_received(retry, used.id()));
    assert!(!state.idle_lost(retry, lost.id(), OLD, 1.0));
    assert_eq!(state.phase(retry), PoolPhase::Probing);
    assert_eq!(state.wanted(retry), 0);
    assert!(state.command_received(retry, probe.id()));
    assert_eq!(state.phase(retry), PoolPhase::Healthy);
}

#[test]
fn pool_state_probe_that_ends_early_proves_nothing_and_is_replaced() {
    let started = Instant::now();
    let mut state = PoolState::new(
        3,
        Duration::from_millis(100),
        Duration::from_secs(1),
        Duration::from_secs(5),
    );
    let failed = state.start_connect(started);
    let retry = started + state.connect_failed(started, failed, 1.0);
    let probe = state.start_connect(retry);
    assert!(state.connect_succeeded(retry, probe));
    assert_eq!(state.wanted(retry), 0);
    assert!(!state.idle_ended(retry, probe.id()));
    assert_eq!(state.phase(retry), PoolPhase::Probing);
    assert_eq!(state.wanted(retry), 1);
}

#[test]
fn pool_state_exponential_delay_is_capped_and_factor_is_applied() {
    let started = Instant::now();
    let mut state = PoolState::new(
        1,
        Duration::from_millis(100),
        Duration::from_millis(250),
        Duration::from_secs(5),
    );
    let mut now = started;
    for number in 1..=10u32 {
        let attempt = try_start_connect(&mut state, now).unwrap();
        let delay = state.connect_failed(now, attempt, 1.0);
        let exponent = (number - 1).min(8);
        let expected = Duration::from_millis(100)
            .checked_mul(1u32 << exponent)
            .unwrap()
            .min(Duration::from_millis(250));
        assert_eq!(delay, expected, "failure {number}");
        now += delay;
    }

    let mut state = PoolState::new(
        1,
        Duration::from_millis(100),
        Duration::from_secs(1),
        Duration::from_secs(5),
    );
    let attempt = state.start_connect(started);
    assert_eq!(
        state.connect_failed(started, attempt, 0.5),
        Duration::from_millis(50)
    );
}

#[test]
fn pool_state_short_lived_probes_keep_exponential_backoff() {
    let started = Instant::now();
    let mut state = PoolState::new(
        1,
        Duration::from_secs(1),
        Duration::from_secs(60),
        Duration::from_secs(5),
    );
    let mut now = started;
    for expected in [1, 2, 4, 8, 16, 32, 60, 60] {
        let attempt = try_start_connect(&mut state, now).unwrap();
        assert!(state.connect_succeeded(now, attempt));
        state.idle_ended(now, attempt.id());
        let delay = state.short_idle_failed(now, 1.0);
        assert_eq!(delay, Duration::from_secs(expected));
        now += delay;
    }
    assert_eq!(state.failures(), 8);
}

#[test]
fn pool_state_auth_pause_requires_a_successful_probe() {
    let started = Instant::now();
    let mut state = PoolState::new(
        3,
        Duration::from_millis(100),
        Duration::from_secs(1),
        Duration::from_millis(500),
    );
    state.auth_rejected_with_jitter(started, 0.0);
    assert_eq!(state.phase(started), PoolPhase::AuthPaused);
    assert_eq!(state.wanted(started), 0);
    assert_eq!(
        state.next_wake(started),
        Some(started + Duration::from_millis(500))
    );
    assert!(try_start_connect(&mut state, started).is_none());

    let resumed = started + Duration::from_millis(100);
    state.auth_ok(resumed);
    assert_eq!(state.phase(resumed), PoolPhase::Probing);
    assert_eq!(state.wanted(resumed), 1);
    let probe = try_start_connect(&mut state, resumed).unwrap();
    assert!(probe.is_probe());
    assert!(state.connect_succeeded(resumed, probe));
    assert_eq!(state.phase(resumed), PoolPhase::Probing);
    assert_eq!(state.failures(), 1);
    assert_eq!(state.idle(), 1);
    assert_eq!(state.wanted(resumed), 0);
    assert_eq!(
        state.next_wake(resumed),
        Some(resumed + Duration::from_secs(5))
    );
    state.idle_ended(resumed + Duration::from_secs(5), probe.id());
    assert_eq!(state.phase(resumed), PoolPhase::Healthy);
    assert_eq!(state.failures(), 0);
    assert_eq!(state.idle(), 0);
    assert_eq!(state.wanted(resumed), 3);
}

#[test]
fn pool_state_refusal_from_before_auth_ok_does_not_pause_again() {
    let now = Instant::now();
    let mut state = PoolState::new(
        2,
        Duration::from_millis(100),
        Duration::from_secs(1),
        Duration::from_secs(300),
    );
    let [first, late] = [now; 2].map(|at| state.start_connect(at));
    assert!(state.connect_auth_rejected_with_jitter(now, first, 0.0));
    state.auth_ok(now);
    assert!(!state.connect_auth_rejected_with_jitter(now, late, 0.0));
    assert_eq!(state.phase(now), PoolPhase::Probing);
    assert_eq!(state.wanted(now), 1);
    let probe = state.start_connect(now);
    assert!(state.connect_auth_rejected_with_jitter(now, probe, 0.0));
    assert_eq!(state.phase(now), PoolPhase::AuthPaused);
}

#[test]
fn pool_state_refusal_counts_after_a_failure_of_another_connect() {
    let now = Instant::now();
    let mut state = PoolState::new(
        2,
        Duration::from_millis(100),
        Duration::from_secs(1),
        Duration::from_secs(300),
    );
    let [failed, refused] = [now; 2].map(|at| state.start_connect(at));
    let _ = state.connect_failed(now, failed, 1.0);
    state.auth_ok(now);
    assert!(state.connect_auth_rejected_with_jitter(now, refused, 0.0));
    assert_eq!(state.phase(now), PoolPhase::AuthPaused);
}

#[test]
fn pool_state_idle_end_is_not_a_failure_and_full_pool_has_no_timer() {
    let started = Instant::now();
    let mut state = PoolState::new(
        1,
        Duration::from_millis(100),
        Duration::from_secs(1),
        Duration::from_secs(5),
    );
    let attempt = state.start_connect(started);
    assert!(state.connect_succeeded(started, attempt));
    assert_eq!(state.wanted(started), 0);
    assert_eq!(state.next_wake(started), None);
    state.idle_ended(started + Duration::from_secs(260), NOT_THE_PROBE);
    assert_eq!(state.failures(), 0);
    assert_eq!(state.wanted(started + Duration::from_secs(260)), 1);
    assert_eq!(
        state.next_wake(started + Duration::from_secs(260)),
        Some(started + Duration::from_secs(260))
    );
}

#[test]
fn pool_state_loss_waits_once_then_refills_with_recovery_gaps() {
    let started = Instant::now();
    let mut state = PoolState::new(
        8,
        Duration::from_millis(100),
        Duration::from_secs(1),
        Duration::from_secs(5),
    );
    let attempts: Vec<_> = (0..8).map(|_| state.start_connect(started)).collect();
    for attempt in attempts {
        assert!(state.connect_succeeded(started, attempt));
    }
    let lost_at = started + Duration::from_secs(5);
    for index in 0..8 {
        let at = lost_at + Duration::from_millis(index * 100);
        state.idle_lost(at, NOT_THE_PROBE, OLD, if index == 0 { 0.5 } else { 1.0 });
    }
    assert_eq!(state.idle(), 0);
    assert_eq!(state.failures(), 0);
    assert_eq!(state.wanted(lost_at), 0);
    let wake = lost_at + Duration::from_millis(1500);
    assert_eq!(state.next_wake(lost_at), Some(wake));
    assert_eq!(state.wanted(wake), 1);
    let replacement = try_start_connect(&mut state, wake).unwrap();
    assert!(state.connect_succeeded(wake, replacement));
    assert_eq!(state.idle(), 1);
    assert_eq!(state.wanted(wake), 7);
    assert_eq!(state.connect_gap(0.0), Duration::from_millis(100));
    assert_eq!(state.connect_gap(1.0), Duration::from_millis(500));
    let refill: Vec<_> = (0..7).map(|_| state.start_connect(wake)).collect();
    assert_eq!(refill.len(), 7);
    assert_eq!(state.connecting(), 7);
}

fn full_pool(pool_size: usize, backoff_max: Duration, now: Instant) -> PoolState {
    let mut state = PoolState::new(
        pool_size,
        Duration::from_secs(1),
        backoff_max,
        Duration::from_secs(300),
    );
    for _ in 0..pool_size {
        let attempt = try_start_connect(&mut state, now).unwrap();
        assert!(state.connect_succeeded(now, attempt));
    }
    state
}

const OLD: Duration = Duration::from_secs(45);
const YOUNG: Duration = Duration::from_secs(44);
const USED_GAP: Duration = Duration::from_millis(30);
const SPREAD_GAP: Duration = Duration::from_millis(100);

#[test]
fn pool_state_loss_holds_back_only_the_lost_tunnels() {
    let started = Instant::now();
    let mut state = full_pool(8, Duration::from_secs(60), started);
    let lost_at = started + Duration::from_secs(5);
    state.idle_lost(lost_at, NOT_THE_PROBE, OLD, 1.0);
    state.idle_lost(lost_at, NOT_THE_PROBE, OLD, 1.0);
    assert_eq!(state.wanted(lost_at), 0);
    for _ in 0..3 {
        state.command_received(lost_at, NOT_THE_PROBE);
    }
    assert_eq!(state.wanted(lost_at), 3);
    assert_eq!(state.connect_gap(0.0), USED_GAP);
    for _ in 0..3 {
        let attempt = try_start_connect(&mut state, lost_at).unwrap();
        assert!(state.connect_succeeded(lost_at, attempt));
    }
    assert_eq!(state.idle(), 6);
    assert_eq!(state.wanted(lost_at), 0);
    let due = lost_at + Duration::from_secs(3);
    assert_eq!(state.next_wake(lost_at), Some(due));

    let replacement = try_start_connect(&mut state, due).unwrap();
    assert!(try_start_connect(&mut state, due).is_none());
    state.command_received(due, NOT_THE_PROBE);
    assert_eq!(state.wanted(due), 1);
    let used = try_start_connect(&mut state, due).unwrap();
    assert!(state.connect_succeeded(due, used));
    assert_eq!(state.wanted(due), 0);

    assert!(state.connect_succeeded(due, replacement));
    assert_eq!(state.wanted(due), 1);
    assert_eq!(state.connect_gap(0.0), SPREAD_GAP);
    state.command_received(due, NOT_THE_PROBE);
    assert_eq!(state.wanted(due), 2);
    assert_eq!(state.connect_gap(0.0), USED_GAP);
}

fn lose_and_recover(state: &mut PoolState, now: Instant, lived: Duration) -> (Duration, Instant) {
    state.idle_lost(now, NOT_THE_PROBE, lived, 1.0);
    let due = state.next_wake(now).unwrap();
    let attempt = try_start_connect(state, due).unwrap();
    assert!(state.connect_succeeded(due, attempt));
    (due - now, due)
}

#[test]
fn pool_state_young_losses_in_a_row_double_the_wait_and_warn_once() {
    let mut state = full_pool(1, Duration::from_secs(60), Instant::now());
    let mut now = Instant::now();
    let mut warnings = Vec::new();
    for expected in [3, 6, 12, 24, 48, 60, 60] {
        let (wait, recovered) = lose_and_recover(&mut state, now, YOUNG);
        assert_eq!(wait, Duration::from_secs(expected));
        warnings.extend(state.take_loss_warning());
        now = recovered + YOUNG;
    }
    assert_eq!(warnings, vec![Duration::from_secs(6)]);
    assert_eq!(state.failures(), 0);

    for (lived, expected) in [(OLD, 3), (YOUNG, 6), (YOUNG, 12), (OLD, 3), (OLD, 3)] {
        let (wait, recovered) = lose_and_recover(&mut state, now, lived);
        assert_eq!(wait, Duration::from_secs(expected));
        now = recovered + Duration::from_secs(1);
    }
}

#[test]
fn pool_state_young_loss_long_after_the_last_recovery_starts_anew() {
    let mut state = full_pool(1, Duration::from_secs(60), Instant::now());
    let mut now = Instant::now();
    for expected in [3, 6, 12] {
        let (wait, recovered) = lose_and_recover(&mut state, now, YOUNG);
        assert_eq!(wait, Duration::from_secs(expected));
        now = recovered + Duration::from_secs(119);
    }
    let (wait, _) = lose_and_recover(&mut state, now + Duration::from_secs(1), YOUNG);
    assert_eq!(wait, Duration::from_secs(3));
}

#[test]
fn pool_state_old_loss_inside_a_window_resets_the_next_wait() {
    let mut state = full_pool(8, Duration::from_secs(60), Instant::now());
    let mut now = Instant::now();
    for _ in 0..4 {
        (_, now) = lose_and_recover(&mut state, now, YOUNG);
    }
    state.idle_lost(now, NOT_THE_PROBE, YOUNG, 1.0);
    let due = state.next_wake(now).unwrap();
    assert_eq!(due - now, Duration::from_secs(48));
    state.idle_lost(now, NOT_THE_PROBE, OLD, 1.0);
    assert_eq!(state.next_wake(now), Some(due));
    let attempt = try_start_connect(&mut state, due).unwrap();
    assert!(state.connect_succeeded(due, attempt));
    let (wait, _) = lose_and_recover(&mut state, due, YOUNG);
    assert_eq!(wait, Duration::from_secs(6));
}

fn longest_wait_when_cut(cut: Duration, apart: Duration, rounds: usize) -> Duration {
    let started = Instant::now();
    let mut state = full_pool(8, Duration::from_secs(60), started);
    let mut opened: std::collections::VecDeque<Instant> =
        (0..8).map(|index| started + apart * index).collect();
    let mut now = started;
    let mut longest = Duration::ZERO;
    let mut losses = 0;
    while losses < rounds * 8 {
        let cut_at = opened.front().map(|at| *at + cut);
        let connect_at = state
            .next_wake(now)
            .map(|wake| wake.max(now) + state.connect_gap(0.5));
        if let Some(at) = connect_at.filter(|at| cut_at.is_none_or(|cut_at| *at < cut_at)) {
            now = at;
            let attempt = try_start_connect(&mut state, now).unwrap();
            assert!(state.connect_succeeded(now, attempt));
            opened.push_back(now);
        } else {
            now = cut_at.unwrap().max(now);
            opened.pop_front();
            state.idle_lost(now, NOT_THE_PROBE, cut, 1.0);
            longest = longest.max(state.next_wake(now).unwrap() - now);
            losses += 1;
        }
    }
    longest
}

#[test]
fn pool_state_fixed_cut_age_never_grows_the_wait() {
    for cut in [60, 100, 240].map(Duration::from_secs) {
        for apart in [
            Duration::ZERO,
            Duration::from_millis(30),
            Duration::from_millis(1500),
            cut / 8,
        ] {
            assert_eq!(
                longest_wait_when_cut(cut, apart, 12),
                Duration::from_secs(3),
                "cut after {cut:?}, {apart:?} apart"
            );
        }
    }
}

#[test]
fn pool_state_tunnels_dropped_within_seconds_reach_the_longest_wait() {
    assert_eq!(
        longest_wait_when_cut(Duration::from_secs(6), Duration::ZERO, 12),
        Duration::from_secs(60)
    );
}

#[test]
fn pool_state_own_idle_timeouts_are_replaced_with_spread_gaps() {
    let started = Instant::now();
    let mut state = full_pool(8, Duration::from_secs(60), started);
    let ended = started + Duration::from_secs(260);
    for _ in 0..8 {
        state.idle_ended(ended, NOT_THE_PROBE);
    }
    assert_eq!(state.failures(), 0);
    for left in (1..=8).rev() {
        assert_eq!(state.wanted(ended), left);
        assert_eq!(state.next_wake(ended), Some(ended));
        assert_eq!(state.connect_gap(0.0), SPREAD_GAP);
        let _ = try_start_connect(&mut state, ended).unwrap();
    }
    assert_eq!(state.wanted(ended), 0);
}

#[test]
fn pool_state_loss_after_recovered_failures_doubles_the_wait() {
    let started = Instant::now();
    let mut state = full_pool(1, Duration::from_secs(60), started);
    let lost_at = started + Duration::from_secs(300);
    state.idle_lost(lost_at, NOT_THE_PROBE, OLD, 0.0);
    let attempt = try_start_connect(&mut state, lost_at).unwrap();
    let retry = lost_at + state.connect_failed(lost_at, attempt, 1.0);
    let probe = try_start_connect(&mut state, retry).unwrap();
    assert!(state.connect_succeeded(retry, probe));
    let ended = retry + Duration::from_secs(5);
    assert!(state.idle_lost(ended, probe.id(), Duration::from_secs(5), 1.0));
    assert_eq!(state.next_wake(ended), Some(ended + Duration::from_secs(6)));
}

#[test]
fn pool_state_cancelled_loss_connect_keeps_the_loss_open() {
    let started = Instant::now();
    let mut state = full_pool(8, Duration::from_secs(60), started);
    let lost_at = started + Duration::from_secs(5);
    for _ in 0..8 {
        state.idle_lost(lost_at, NOT_THE_PROBE, OLD, 0.0);
    }
    let cancelled = try_start_connect(&mut state, lost_at).unwrap();
    state.connect_cancelled(lost_at, cancelled);
    let resumed = lost_at + Duration::from_secs(60);
    assert_eq!(state.wanted(resumed), 1);
    let attempt = try_start_connect(&mut state, resumed).unwrap();
    assert_eq!(state.wanted(resumed), 0);
    assert!(state.connect_succeeded(resumed, attempt));
    assert_eq!(state.wanted(resumed), 7);
    assert_eq!(state.connect_gap(0.0), SPREAD_GAP);
}

#[test]
fn pool_state_recovery_of_a_full_pool_leaves_no_spread_behind() {
    let started = Instant::now();
    let mut state = full_pool(4, Duration::from_secs(60), started);
    state.auth_rejected_with_jitter(started, 0.0);
    let resumed = started + Duration::from_secs(300);
    let probe = try_start_connect(&mut state, resumed).unwrap();
    assert!(state.connect_succeeded(resumed, probe));
    state.command_received(resumed, probe.id());
    assert_eq!(state.phase(resumed), PoolPhase::Healthy);
    assert_eq!(state.wanted(resumed), 0);
    let later = resumed + Duration::from_secs(3600);
    for used in 1..=3 {
        state.command_received(later, probe.id());
        assert_eq!(state.wanted(later), used);
        assert_eq!(state.connect_gap(0.0), USED_GAP);
    }
}

#[test]
fn pool_state_refill_after_failures_is_spread() {
    let started = Instant::now();
    let mut state = PoolState::new(
        8,
        Duration::from_secs(1),
        Duration::from_secs(60),
        Duration::from_secs(300),
    );
    let attempt = try_start_connect(&mut state, started).unwrap();
    let retry = started + state.connect_failed(started, attempt, 1.0);
    let probe = try_start_connect(&mut state, retry).unwrap();
    assert!(state.connect_succeeded(retry, probe));
    state.command_received(retry, probe.id());
    assert_eq!(state.wanted(retry), 8);
    assert_eq!(state.connect_gap(0.0), USED_GAP);
    let _ = try_start_connect(&mut state, retry).unwrap();
    for left in (1..=7).rev() {
        assert_eq!(state.wanted(retry), left);
        assert_eq!(state.connect_gap(0.0), SPREAD_GAP);
        let _ = try_start_connect(&mut state, retry).unwrap();
    }
    assert_eq!(state.wanted(retry), 0);
}

#[test]
fn only_a_read_of_full_length_is_our_own_timeout() {
    let limit = Duration::from_secs(260);
    let keepalive = || std::io::Error::from_raw_os_error(libc::ETIMEDOUT);
    assert_eq!(keepalive().kind(), std::io::ErrorKind::TimedOut);
    let classify = |error, lasted| classify_idle_read(Err(error), lasted, limit);
    assert_eq!(
        classify(keepalive(), Duration::from_secs(60)),
        IdleCommand::Lost
    );
    assert_eq!(
        classify(std::io::ErrorKind::WouldBlock.into(), limit),
        IdleCommand::Timeout
    );
    assert_eq!(
        classify(std::io::ErrorKind::TimedOut.into(), limit),
        IdleCommand::Timeout
    );
    for kind in [
        std::io::ErrorKind::InvalidData,
        std::io::ErrorKind::ConnectionReset,
        std::io::ErrorKind::UnexpectedEof,
    ] {
        assert_eq!(classify(kind.into(), limit), IdleCommand::Lost);
    }
    assert_eq!(
        classify(std::io::Error::other(RefusedCommand), Duration::ZERO),
        IdleCommand::Refused
    );
    assert_eq!(
        classify_idle_read(Ok(Vec::new()), Duration::ZERO, limit),
        IdleCommand::Refused
    );
}

#[test]
fn pool_state_auth_pause_includes_random_jitter() {
    let started = Instant::now();
    let mut base = PoolState::new(
        1,
        Duration::from_millis(100),
        Duration::from_secs(1),
        Duration::from_millis(500),
    );
    base.auth_rejected_with_jitter(started, 0.0);
    assert_eq!(base.auth_pause(), Duration::from_millis(500));
    assert_eq!(
        base.next_wake(started),
        Some(started + Duration::from_millis(500))
    );

    let mut jittered = PoolState::new(
        1,
        Duration::from_millis(100),
        Duration::from_secs(1),
        Duration::from_millis(500),
    );
    jittered.auth_rejected_with_jitter(started, 1.0);
    assert_eq!(jittered.auth_pause(), Duration::from_millis(600));
    assert_eq!(
        jittered.next_wake(started),
        Some(started + Duration::from_millis(600))
    );
    assert_ne!(base.auth_pause(), jittered.auth_pause());
}

struct RunningPool {
    handle: PoolHandle,
    stop: Stop,
}

impl Drop for RunningPool {
    fn drop(&mut self) {
        self.stop.request();
        self.handle.notify();
    }
}

const LONG_IDLE: Duration = Duration::from_secs(60);
const SHORT_LIFETIME: Duration = Duration::from_millis(300);
const YOUNG_LIFETIME: Duration = Duration::from_secs(45);

fn start_pool(config: Config, blocked: BoolCallback, handler: TunnelHandler) -> RunningPool {
    start_pool_with_times(
        config,
        blocked,
        handler,
        Duration::from_secs(260),
        Duration::from_secs(5),
        YOUNG_LIFETIME,
    )
}

fn start_pool_with_times(
    config: Config,
    blocked: BoolCallback,
    handler: TunnelHandler,
    idle_timeout: Duration,
    short_lifetime: Duration,
    young_lifetime: Duration,
) -> RunningPool {
    let tls = TlsSetup::new(&config).unwrap();
    let stop = Stop::new();
    let ctx = SupervisorCtx::new(
        Arc::new(config),
        tls,
        stop.clone(),
        Arc::new(|| true),
        blocked,
        handler,
    );
    let handle = Supervisor::run_with_times(ctx, idle_timeout, short_lifetime, young_lifetime);
    RunningPool { handle, stop }
}

fn no_handler() -> TunnelHandler {
    Arc::new(|_, _, judge| judge(Verdict::Accepted))
}

fn never_blocked() -> BoolCallback {
    Arc::new(|| false)
}

fn wait_until(mut predicate: impl FnMut() -> bool, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if predicate() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    predicate()
}

fn start_pool_of_eight(hub: &MockHub, config: Config, idle_timeout: Duration) -> RunningPool {
    let pool = start_pool_with_times(
        config,
        never_blocked(),
        no_handler(),
        idle_timeout,
        SHORT_LIFETIME,
        YOUNG_LIFETIME,
    );
    assert!(wait_until(
        || pool.handle.idle() == 8 && hub.active_sockets() == 8,
        Duration::from_secs(5)
    ));
    std::thread::sleep(SHORT_LIFETIME + Duration::from_millis(100));
    pool
}

fn gaps(times: &[Instant]) -> Vec<Duration> {
    times.windows(2).map(|pair| pair[1] - pair[0]).collect()
}

fn assert_spread_refill(end_tunnels: impl Fn(&MockHub)) {
    let cert = make_cert();
    let hub = MockHub::start(&cert, MODE_HOLD);
    let mut config = make_config(&cert, hub.port);
    config.pool_size = 8;
    config.pool_backoff_max = Duration::from_secs(60);
    let pool = start_pool_of_eight(&hub, config, LONG_IDLE);
    end_tunnels(&hub);
    assert!(wait_until(
        || hub.connections() == 16 && pool.handle.idle() == 8,
        Duration::from_secs(20)
    ));
    let gaps = gaps(&hub.connected_at()[8..]);
    assert!(
        gaps.iter().all(|gap| *gap >= Duration::from_millis(70)),
        "gaps: {gaps:?}"
    );
}

#[test]
fn hub_refill_after_lost_tunnels_is_spread() {
    assert_spread_refill(MockHub::drop_all);
}

#[test]
fn hub_broken_tls_records_are_a_loss() {
    assert_spread_refill(MockHub::break_all);
}

#[test]
fn hub_own_idle_timeout_refill_is_spread() {
    let cert = make_cert();
    let hub = MockHub::start(&cert, MODE_HOLD);
    let mut config = make_config(&cert, hub.port);
    config.pool_size = 8;
    let idle_timeout = Duration::from_secs(5);
    let _pool = start_pool_of_eight(&hub, config, idle_timeout);
    assert!(wait_until(
        || hub.connections() >= 16,
        Duration::from_secs(15)
    ));
    let times = hub.connected_at();
    let waited = times[8] - times[0];
    assert!(waited >= idle_timeout, "waited: {waited:?}");
    let gaps = gaps(&times[8..16]);
    assert!(
        gaps.iter()
            .all(|gap| *gap >= Duration::from_millis(70) && *gap <= Duration::from_millis(900)),
        "gaps: {gaps:?}"
    );
}

struct CaptureLogger;

static CAPTURED_LOGS: Mutex<Vec<String>> = Mutex::new(Vec::new());

impl log::Log for CaptureLogger {
    fn enabled(&self, _metadata: &log::Metadata<'_>) -> bool {
        true
    }

    fn log(&self, record: &log::Record<'_>) {
        lock(&CAPTURED_LOGS).push(format!("{} {}", record.level(), record.args()));
    }

    fn flush(&self) {}
}

fn capture_logs() {
    static LOGGER: CaptureLogger = CaptureLogger;
    let _ = log::set_logger(&LOGGER);
    log::set_max_level(log::LevelFilter::Warn);
}

const TOKEN: &str = "pool-test-token";

#[test]
fn hub_that_puts_the_token_into_its_certificate_does_not_get_it_into_the_log() {
    capture_logs();
    let cert = make_cert_for(&[TOKEN]);
    let hub = MockHub::start(&cert, MODE_HOLD);
    let config = make_config(&cert, hub.port);
    assert_eq!(config.token.expose(), TOKEN);
    let _pool = start_pool(config, never_blocked(), no_handler());
    let refusal = || {
        let logs = lock(&CAPTURED_LOGS);
        logs.iter()
            .find(|line| line.contains("certificate is only valid for"))
            .cloned()
    };
    assert!(wait_until(|| refusal().is_some(), Duration::from_secs(60)));
    let refusal = refusal().unwrap();
    assert!(refusal.contains("[redacted]"), "{refusal}");
    assert!(!refusal.contains(TOKEN), "{refusal}");
}

fn run_against_cutting_hub(backoff_max: Duration, young_lifetime: Duration) -> usize {
    capture_logs();
    let cert = make_cert();
    let hub = MockHub::start(&cert, MODE_CUT);
    let mut config = make_config(&cert, hub.port);
    config.pool_size = 1;
    config.pool_backoff_max = backoff_max;
    let _pool = start_pool_with_times(
        config,
        never_blocked(),
        no_handler(),
        LONG_IDLE,
        SHORT_LIFETIME,
        young_lifetime,
    );
    assert!(wait_until(
        || hub.connections() >= 4,
        Duration::from_secs(30)
    ));
    let line = format!("WARN hub keeps closing idle tunnels; waiting up to {backoff_max:?}");
    lock(&CAPTURED_LOGS)
        .iter()
        .filter(|entry| entry.starts_with(&line))
        .count()
}

fn healthy_state(size: usize, now: Instant) -> PoolState {
    let mut state = PoolState::new(
        size,
        Duration::from_millis(100),
        Duration::from_secs(20),
        Duration::from_secs(5),
    );
    connect_all(&mut state, now);
    state
}

fn connect_all(state: &mut PoolState, now: Instant) {
    while let Some(attempt) = try_start_connect(state, now) {
        assert!(state.connect_succeeded(now, attempt));
    }
}

fn judge_command(state: &mut PoolState, now: Instant, lived: Duration, verdict: Verdict) {
    state.command_received(now, NOT_THE_PROBE);
    let held = state.hold_for_answer(now);
    state.command_judged(now, verdict, held, lived, 1.0);
    state.active_finished(now);
}

#[test]
fn pool_state_replaces_the_tunnel_of_one_refused_command_at_once() {
    let now = Instant::now();
    for verdict in [Verdict::Unavailable, Verdict::Malformed] {
        for size in [1, 8] {
            let mut state = healthy_state(size, now);
            judge_command(&mut state, now, Duration::ZERO, verdict);
            assert_eq!(state.wanted(now), 1);
            assert_eq!(state.connect_gap(0.0), Duration::from_millis(30));
        }
    }
}

#[test]
fn pool_state_waits_longer_with_every_malformed_command_in_a_row() {
    let mut now = Instant::now();
    let mut state = healthy_state(1, now);
    judge_command(&mut state, now, Duration::ZERO, Verdict::Malformed);
    connect_all(&mut state, now);
    for seconds in [3, 6, 12, 20, 20] {
        judge_command(&mut state, now, Duration::ZERO, Verdict::Malformed);
        assert_eq!(state.wanted(now), 0);
        let until = now + Duration::from_secs(seconds);
        assert_eq!(state.next_wake(now), Some(until));
        now = until;
        connect_all(&mut state, now);
        assert_eq!(state.idle(), 1);
    }
}

#[test]
fn pool_state_requests_for_a_removed_film_leave_tunnels_for_others() {
    let now = Instant::now();
    for (size, held) in [(1, 0), (2, 1), (3, 1), (8, 4)] {
        let mut state = healthy_state(size, now);
        for _ in 0..8 {
            state.command_received(now, NOT_THE_PROBE);
            let held = state.hold_for_answer(now);
            assert!(state.idle() + state.wanted(now) > 0, "pool of {size}");
            state.command_judged(now, Verdict::Unavailable, held, Duration::ZERO, 1.0);
            state.active_finished(now);
            assert!(state.idle() + state.wanted(now) > 0, "pool of {size}");
            connect_all(&mut state, now);
        }
        assert_eq!(state.idle(), size - held, "pool of {size}");
    }
    let mut state = healthy_state(8, now);
    for _ in 0..8 {
        judge_command(&mut state, now, Duration::ZERO, Verdict::Unavailable);
    }
    assert_eq!((state.idle(), state.wanted(now)), (0, 4));
}

#[test]
fn pool_state_requests_for_a_removed_film_never_wait_longer_than_three_seconds() {
    let mut now = Instant::now();
    let mut state = healthy_state(2, now);
    judge_command(&mut state, now, Duration::ZERO, Verdict::Unavailable);
    connect_all(&mut state, now);
    for _ in 0..6 {
        judge_command(&mut state, now, Duration::ZERO, Verdict::Unavailable);
        assert_eq!(state.wanted(now), 0);
        assert_eq!(state.next_wake(now), Some(now + Duration::from_secs(3)));
        now += Duration::from_secs(3);
        connect_all(&mut state, now);
        assert_eq!(state.idle(), 2);
    }
    assert_eq!(state.take_loss_warning(), None);
}

#[test]
fn pool_state_well_formed_commands_end_the_wait_after_malformed_ones() {
    let now = Instant::now();
    for (verdict, wanted) in [(Verdict::Accepted, 2), (Verdict::Unavailable, 2)] {
        let mut state = healthy_state(8, now);
        judge_command(&mut state, now, Duration::ZERO, Verdict::Malformed);
        connect_all(&mut state, now);
        judge_command(&mut state, now, Duration::ZERO, Verdict::Malformed);
        assert_eq!(state.wanted(now), 0);
        state.command_received(now, NOT_THE_PROBE);
        let held = state.hold_for_answer(now);
        assert!(held);
        assert_eq!(state.wanted(now), 0);
        state.command_judged(now, verdict, held, Duration::ZERO, 1.0);
        assert_eq!(state.wanted(now), wanted);
        assert_eq!(state.connect_gap(1.0), Duration::from_millis(30));
        connect_all(&mut state, now);
        assert_eq!(state.idle(), 8);
    }
}

#[test]
fn pool_state_replaces_used_tunnels_at_once_after_an_accepted_command() {
    let now = Instant::now();
    for refused in [Verdict::Unavailable, Verdict::Malformed] {
        let mut state = healthy_state(8, now);
        judge_command(&mut state, now, Duration::ZERO, refused);
        judge_command(&mut state, now, Duration::ZERO, refused);
        judge_command(&mut state, now, Duration::ZERO, Verdict::Accepted);
        connect_all(&mut state, now);
        assert_eq!(state.idle(), 8);
        state.command_received(now, NOT_THE_PROBE);
        assert!(!state.hold_for_answer(now));
        assert_eq!(state.wanted(now), 1);
    }
}

#[test]
fn pool_state_forgets_refused_commands_that_are_old_or_rare() {
    let now = Instant::now();
    for verdict in [Verdict::Unavailable, Verdict::Malformed] {
        let mut state = healthy_state(4, now);
        for _ in 0..3 {
            judge_command(&mut state, now, OLD, verdict);
            assert_eq!(state.wanted(now), 1);
            connect_all(&mut state, now);
        }
        judge_command(&mut state, now, YOUNG, verdict);
        connect_all(&mut state, now);
        let later = now + Duration::from_secs(120);
        judge_command(&mut state, later, YOUNG, verdict);
        assert_eq!(state.wanted(later), 1);
    }
}

fn connections_with_commands_on_every_tunnel(handler: TunnelHandler) -> usize {
    let cert = make_cert();
    let hub = MockHub::start(&cert, MODE_COMMAND);
    let mut config = make_config(&cert, hub.port);
    config.pool_size = 8;
    config.pool_backoff_max = Duration::from_secs(60);
    let _pool = start_pool(config, never_blocked(), handler);
    std::thread::sleep(Duration::from_secs(5));
    hub.connections()
}

#[test]
fn hub_that_sends_only_malformed_commands_is_not_flooded_with_connects() {
    let refuse: TunnelHandler = Arc::new(|_, _, judge| {
        std::thread::sleep(Duration::from_millis(20));
        judge(Verdict::Malformed);
    });
    let connections = connections_with_commands_on_every_tunnel(refuse);
    assert!((2..=24).contains(&connections), "{connections} connects");
}

#[test]
fn hub_that_asks_only_for_removed_films_keeps_getting_tunnels() {
    let refuse: TunnelHandler = Arc::new(|_, _, judge| judge(Verdict::Unavailable));
    let connections = connections_with_commands_on_every_tunnel(refuse);
    assert!(connections >= 60, "{connections} connects");
}

#[test]
fn hub_used_tunnels_are_replaced_at_once_after_a_refused_command() {
    let cert = make_cert();
    let hub = MockHub::start(&cert, MODE_COMMAND);
    let mut config = make_config(&cert, hub.port);
    config.pool_size = 8;
    config.max_active_transfers = 16;
    let gate = Arc::new(CommandGate::new());
    let refused = AtomicBool::new(false);
    let handler: TunnelHandler = {
        let gate = Arc::clone(&gate);
        Arc::new(move |_, _, judge| {
            if !refused.swap(true, Ordering::AcqRel) {
                judge(Verdict::Malformed);
                return;
            }
            judge(Verdict::Accepted);
            let mut state = lock(&gate.state);
            while !state.release {
                state = gate.changed.wait(state).unwrap();
            }
        })
    };
    let _pool = start_pool(config, never_blocked(), handler);
    let filled = wait_until(|| hub.connections() == 26, Duration::from_secs(10));
    gate.release();
    assert!(filled);
    let times = hub.connected_at();
    let took = times[25] - times[0];
    assert!(took < Duration::from_secs(3), "took {took:?}");
}

#[test]
fn hub_that_sends_good_commands_gets_a_new_tunnel_for_each() {
    let connections = connections_with_commands_on_every_tunnel(no_handler());
    assert!(connections >= 60, "{connections} connects");
}

#[test]
fn hub_cutting_young_tunnels_is_warned_about_once() {
    assert_eq!(
        run_against_cutting_hub(Duration::from_secs(5), YOUNG_LIFETIME),
        1
    );
}

#[test]
fn hub_cutting_old_tunnels_is_no_warning() {
    assert_eq!(
        run_against_cutting_hub(Duration::from_secs(4), CUT_AFTER / 2),
        0
    );
}

#[test]
fn hub_down_after_lost_tunnels_sees_one_connect_per_growing_wait() {
    let cert = make_cert();
    let hub = MockHub::start(&cert, MODE_HOLD);
    let mut config = make_config(&cert, hub.port);
    config.pool_size = 8;
    config.pool_backoff_base = Duration::from_millis(400);
    config.pool_backoff_max = Duration::from_secs(60);
    let pool = start_pool_of_eight(&hub, config, LONG_IDLE);
    hub.set_mode(MODE_DROP);
    hub.drop_all();
    assert!(wait_until(
        || hub.connections() >= 13,
        Duration::from_secs(20)
    ));
    let gaps = gaps(&hub.connected_at()[8..13]);
    for (index, gap) in gaps.iter().enumerate() {
        let longest = Duration::from_millis(400 << index);
        assert!(
            *gap >= longest.mul_f64(0.45) && *gap <= longest + Duration::from_millis(500),
            "gaps: {gaps:?}"
        );
    }
    hub.set_mode(MODE_HOLD);
    assert!(wait_until(
        || pool.handle.idle() == 8,
        Duration::from_secs(25)
    ));
}

fn start_busy_pool(hub: &MockHub, mut config: Config) -> (RunningPool, Arc<CommandGate>) {
    config.pool_size = 8;
    config.max_active_transfers = 16;
    let gate = Arc::new(CommandGate::new());
    let handler: TunnelHandler = {
        let gate = Arc::clone(&gate);
        Arc::new(move |_, _, judge| {
            judge(Verdict::Accepted);
            let mut state = lock(&gate.state);
            while !state.release {
                state = gate.changed.wait(state).unwrap();
            }
        })
    };
    let pool = start_pool_with_times(
        config,
        never_blocked(),
        handler,
        LONG_IDLE,
        SHORT_LIFETIME,
        YOUNG_LIFETIME,
    );
    assert!(wait_until(
        || pool.handle.idle() == 8 && hub.active_sockets() == 8,
        Duration::from_secs(5)
    ));
    std::thread::sleep(SHORT_LIFETIME + Duration::from_millis(100));
    (pool, gate)
}

#[test]
fn hub_used_tunnels_are_replaced_during_a_loss() {
    let cert = make_cert();
    let hub = MockHub::start(&cert, MODE_HOLD);
    let config = make_config(&cert, hub.port);
    let (pool, gate) = start_busy_pool(&hub, config);
    hub.set_next_mode(MODE_STALL);
    hub.drop_one();
    assert!(wait_until(
        || pool.handle.idle() == 7,
        Duration::from_secs(1)
    ));
    hub.send_commands(7);
    let refilled = wait_until(
        || pool.handle.active() == 7 && pool.handle.idle() >= 6,
        Duration::from_secs(2),
    );
    let idle = pool.handle.idle();
    gate.release();
    assert!(refilled, "idle: {idle}");
}

#[test]
fn hub_used_tunnels_are_replaced_while_the_connect_after_a_loss_is_open() {
    let cert = make_cert();
    let hub = MockHub::start(&cert, MODE_HOLD);
    let config = make_config(&cert, hub.port);
    let (pool, gate) = start_busy_pool(&hub, config);
    hub.set_next_mode(MODE_STALL);
    hub.drop_one();
    assert!(wait_until(
        || hub.connections() == 9,
        Duration::from_secs(5)
    ));
    hub.send_commands(5);
    let refilled = wait_until(
        || pool.handle.active() == 5 && pool.handle.idle() == 7,
        Duration::from_secs(2),
    );
    let idle = pool.handle.idle();
    gate.release();
    assert!(refilled, "idle: {idle}");
}

#[test]
fn hub_refused_command_line_does_not_put_the_pool_into_backoff() {
    let cert = make_cert();
    let hub = MockHub::start(&cert, MODE_HOLD);
    hub.set_next_mode(MODE_EMPTY_LINE);
    let mut config = make_config(&cert, hub.port);
    config.pool_size = 2;
    config.pool_backoff_base = Duration::from_secs(20);
    config.pool_backoff_max = Duration::from_secs(60);
    let pool = start_pool(config, never_blocked(), no_handler());
    assert!(wait_until(
        || hub.connections() == 3 && pool.handle.idle() == 2,
        Duration::from_secs(6)
    ));
}

#[test]
fn hub_restart_restores_full_pool_with_short_base() {
    let cert = make_cert();
    let hub = MockHub::start(&cert, MODE_HOLD);
    let config = make_config(&cert, hub.port);
    let pool = start_pool(config, never_blocked(), no_handler());
    assert!(wait_until(
        || pool.handle.idle() == 4,
        Duration::from_secs(1)
    ));

    hub.set_mode(MODE_DROP);
    hub.drop_all();
    std::thread::sleep(Duration::from_millis(250));
    hub.set_mode(MODE_HOLD);
    assert!(wait_until(
        || pool.handle.idle() == 4,
        Duration::from_secs(10)
    ));
}

#[test]
fn hub_short_lived_tunnels_back_off_reconnects() {
    let cert = make_cert();
    let hub = MockHub::start(&cert, MODE_CLOSE);
    let mut config = make_config(&cert, hub.port);
    config.pool_size = 1;
    config.pool_backoff_base = Duration::from_millis(100);
    config.pool_backoff_max = Duration::from_secs(1);
    let _pool = start_pool(config, never_blocked(), no_handler());
    assert!(wait_until(
        || hub.connections() >= 1,
        Duration::from_secs(5)
    ));
    let initial = hub.connections();
    std::thread::sleep(Duration::from_secs(3));
    let reconnected = hub.connections().saturating_sub(initial);
    assert!(
        reconnected <= 12,
        "short-lived tunnels reconnected {reconnected} times in 3 s"
    );
}

#[test]
fn hub_auth_rejection_leaves_idle_tunnels_open() {
    let cert = make_cert();
    let hub = MockHub::start(&cert, MODE_HOLD);
    let mut config = make_config(&cert, hub.port);
    config.pool_size = 1;
    config.auth_revoked_retry = Duration::from_secs(60);
    let pool = start_pool(config, never_blocked(), no_handler());
    assert!(wait_until(
        || pool.handle.idle() == 1 && hub.active_sockets() == 1,
        Duration::from_secs(5)
    ));
    pool.handle.auth_rejected(401);
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(pool.handle.idle(), 1);
    assert_eq!(hub.active_sockets(), 1);
}

#[test]
fn hub_active_excludes_connecting_tunnels() {
    let cert = make_cert();
    let hub = MockHub::start(&cert, MODE_STALL);
    let mut config = make_config(&cert, hub.port);
    config.pool_size = 1;
    let pool = start_pool(config, never_blocked(), no_handler());
    assert!(wait_until(
        || pool.handle.workers() == 1 && hub.connections() >= 1,
        Duration::from_secs(5)
    ));
    assert_eq!(pool.handle.active(), 0);
}

#[test]
fn hub_wait_stopped_waits_for_supervisor_and_workers() {
    const PATIENCE: Duration = Duration::from_secs(60);
    let cert = make_cert();
    let hub = MockHub::start(&cert, MODE_COMMAND);
    let mut config = make_config(&cert, hub.port);
    config.pool_size = 1;
    let gate = Arc::new(CommandGate::new());
    let handler: TunnelHandler = {
        let gate = Arc::clone(&gate);
        Arc::new(move |_, _, judge| {
            judge(Verdict::Accepted);
            let mut state = lock(&gate.state);
            state.active += 1;
            state.maximum = state.maximum.max(state.active);
            gate.changed.notify_all();
            while !state.release {
                let (next, _) = gate
                    .changed
                    .wait_timeout(state, Duration::from_secs(5))
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                state = next;
            }
            state.active = state.active.saturating_sub(1);
        })
    };
    let pool = start_pool(config, never_blocked(), handler);
    // Not == 1: the pool replaces a tunnel that has got a command, and the next one gets one too.
    assert!(wait_until(|| pool.handle.active() >= 1, PATIENCE));
    pool.stop.request();
    pool.handle.notify();
    let stopped_while_active = pool.handle.wait_stopped(Duration::from_secs(1));
    gate.release();
    assert!(!stopped_while_active);
    assert!(pool.handle.wait_stopped(PATIENCE));
    assert_eq!(pool.handle.active(), 0);
    assert!(wait_until(|| pool.handle.workers() == 0, PATIENCE));
}

#[test]
fn hub_wait_stopped_does_not_wait_for_a_hub_that_does_not_answer() {
    let cert = make_cert();
    let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let config = make_config(&cert, silent.local_addr().unwrap().port());
    let pool = start_pool(config, never_blocked(), no_handler());
    assert!(wait_until(
        || pool.handle.workers() == 4,
        Duration::from_secs(5)
    ));
    pool.stop.request();
    assert!(pool.handle.wait_stopped(Duration::from_secs(3)));
    assert_eq!(pool.handle.idle(), 0);
}

#[test]
fn hub_auth_rejection_pauses_connects_until_auth_ok() {
    let cert = make_cert();
    let hub = MockHub::start(&cert, MODE_AUTH);
    let mut config = make_config(&cert, hub.port);
    config.pool_size = 2;
    config.auth_revoked_retry = Duration::from_secs(60);
    let pool = start_pool_with_times(
        config,
        never_blocked(),
        no_handler(),
        LONG_IDLE,
        SHORT_LIFETIME,
        YOUNG_LIFETIME,
    );
    assert!(wait_until(
        || hub.connections() >= 1 && pool.handle.workers() == 0,
        Duration::from_secs(5)
    ));
    let paused_connections = hub.connections();
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(hub.connections(), paused_connections);

    hub.set_mode(MODE_HOLD);
    pool.handle.auth_ok();
    assert!(wait_until(
        || pool.handle.idle() == 2,
        Duration::from_secs(10)
    ));
}

#[test]
fn blocked_closes_idle_tunnels_and_opens_none() {
    let cert = make_cert();
    let hub = MockHub::start(&cert, MODE_HOLD);
    let config = make_config(&cert, hub.port);
    let blocked_flag = Arc::new(AtomicBool::new(false));
    let blocked: BoolCallback = {
        let flag = Arc::clone(&blocked_flag);
        Arc::new(move || flag.load(Ordering::Acquire))
    };
    let pool = start_pool(config, blocked, no_handler());
    assert!(wait_until(
        || pool.handle.idle() == 4,
        Duration::from_secs(5)
    ));
    assert!(wait_until(
        || hub.active_sockets() == 4,
        Duration::from_secs(5)
    ));

    blocked_flag.store(true, Ordering::Release);
    pool.handle.notify();
    assert!(wait_until(
        || hub.active_sockets() == 0,
        Duration::from_secs(5)
    ));
    let connections = hub.connections();
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(hub.connections(), connections);

    blocked_flag.store(false, Ordering::Release);
    pool.handle.notify();
    assert!(wait_until(
        || pool.handle.idle() == 4,
        Duration::from_secs(5)
    ));
}

struct GateState {
    active: usize,
    maximum: usize,
    release: bool,
}

struct CommandGate {
    state: Mutex<GateState>,
    changed: Condvar,
}

impl CommandGate {
    fn new() -> Self {
        Self {
            state: Mutex::new(GateState {
                active: 0,
                maximum: 0,
                release: false,
            }),
            changed: Condvar::new(),
        }
    }

    fn maximum(&self) -> usize {
        lock(&self.state).maximum
    }

    fn active(&self) -> usize {
        lock(&self.state).active
    }

    fn release(&self) {
        let mut state = lock(&self.state);
        state.release = true;
        self.changed.notify_all();
    }
}

#[test]
fn commands_on_every_tunnel_respect_worker_cap() {
    let cert = make_cert();
    let hub = MockHub::start(&cert, MODE_COMMAND);
    let mut config = make_config(&cert, hub.port);
    config.pool_size = 4;
    config.max_active_transfers = 2;
    config.max_sub_extractions = 1;
    let gate = Arc::new(CommandGate::new());
    let handler: TunnelHandler = {
        let gate = Arc::clone(&gate);
        Arc::new(move |_, _, judge| {
            judge(Verdict::Accepted);
            let mut state = lock(&gate.state);
            state.active += 1;
            state.maximum = state.maximum.max(state.active);
            gate.changed.notify_all();
            while !state.release {
                let (next, _) = gate
                    .changed
                    .wait_timeout(state, Duration::from_secs(5))
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                state = next;
            }
            state.active = state.active.saturating_sub(1);
        })
    };
    let pool = start_pool(config, never_blocked(), handler);
    assert!(wait_until(|| gate.maximum() == 7, Duration::from_secs(5)));
    let handlers = gate.active();
    let active = pool.handle.active();
    let workers = pool.handle.workers();
    let connections = hub.connections();
    std::thread::sleep(Duration::from_millis(500));
    let settled_handlers = gate.active();
    let settled_active = pool.handle.active();
    let settled_workers = pool.handle.workers();
    let settled_connections = hub.connections();
    assert_eq!(settled_handlers, handlers);
    assert_eq!(settled_active, active);
    assert_eq!(settled_workers, workers);
    assert_eq!(settled_connections, connections);
    assert!(handlers <= 7);
    assert!(workers <= 7);
    gate.release();
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}
