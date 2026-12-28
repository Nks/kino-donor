#![allow(
    clippy::disallowed_methods,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::todo,
    clippy::unimplemented
)]

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use kino_donor::catalog::state::Publish;
use kino_donor::health::Status;
use kino_donor::heartbeat::{
    CatalogSend, Donor, HeartbeatCtx, HeartbeatSettings, SharedHeartbeat, beats, housekeeping,
    random_fraction,
};
use kino_donor::hub::http::{Heartbeat, HeartbeatReply, HubError};
use kino_donor::shutdown::Stop;
use kino_donor::usage::PauseReason;

type SendClosure =
    dyn Fn(&Heartbeat, Option<&Publish>) -> Result<HeartbeatReply, HubError> + Send + Sync;
type RttClosure = dyn Fn() -> Result<f64, HubError> + Send + Sync;
type PublishClosure = dyn Fn() -> Option<Publish> + Send + Sync;
type BlockedClosure = dyn Fn() -> Vec<PauseReason> + Send + Sync;
type TickClosure = dyn Fn() + Send + Sync;
type ObservedClosure = dyn Fn() -> Option<f64> + Send + Sync;
type RejectedClosure = dyn Fn(u16) + Send + Sync;
type WakeClosure = dyn Fn(Duration) -> bool + Send + Sync;
type StatusClosure = dyn Fn(&Status) + Send + Sync;
type RandomClosure = dyn Fn() -> f64 + Send + Sync;

struct Harness {
    send: Box<SendClosure>,
    rtt: Box<RttClosure>,
    publish: Box<PublishClosure>,
    usage_blocked: Box<BlockedClosure>,
    usage_tick: Box<TickClosure>,
    observed_mbps: Box<ObservedClosure>,
    auth_ok: Box<TickClosure>,
    auth_rejected: Box<RejectedClosure>,
    stop: Stop,
    wake: Box<WakeClosure>,
    status_writer: Box<StatusClosure>,
    random: Box<RandomClosure>,
    shared: SharedHeartbeat,
    settings: HeartbeatSettings,
    started_at: u64,
}

impl Harness {
    fn new(settings: HeartbeatSettings) -> Self {
        Self {
            send: Box::new(|_, _| Ok(reply(false))),
            rtt: Box::new(|| Ok(20.0)),
            publish: Box::new(|| None),
            usage_blocked: Box::new(Vec::new),
            usage_tick: Box::new(|| {}),
            observed_mbps: Box::new(|| None),
            auth_ok: Box::new(|| {}),
            auth_rejected: Box::new(|_| {}),
            stop: Stop::new(),
            wake: Box::new(|timeout| {
                thread::sleep(timeout);
                false
            }),
            status_writer: Box::new(|_| {}),
            random: Box::new(|| 0.0),
            shared: SharedHeartbeat::new(),
            settings,
            started_at: 100,
        }
    }

    fn ctx(&self) -> HeartbeatCtx<'_> {
        HeartbeatCtx {
            donor: self,
            stop: &self.stop,
            shared: &self.shared,
            settings: self.settings,
            started_at: self.started_at,
        }
    }
}

impl Donor for Harness {
    fn send(
        &self,
        heartbeat: &Heartbeat,
        publish: Option<&Publish>,
    ) -> Result<HeartbeatReply, HubError> {
        (self.send)(heartbeat, publish)
    }

    fn rtt(&self) -> Result<f64, HubError> {
        (self.rtt)()
    }

    fn publish(&self) -> Option<Publish> {
        (self.publish)()
    }

    fn usage_blocked(&self) -> Vec<PauseReason> {
        (self.usage_blocked)()
    }

    fn usage_tick(&self) {
        (self.usage_tick)();
    }

    fn active_streams(&self) -> usize {
        0
    }

    fn counts(&self) -> (usize, usize) {
        (0, 0)
    }

    fn observed_mbps(&self) -> Option<f64> {
        (self.observed_mbps)()
    }

    fn auth_ok(&self) {
        (self.auth_ok)();
    }

    fn auth_rejected(&self, code: u16) {
        (self.auth_rejected)(code);
    }

    fn wake(&self, timeout: Duration) -> bool {
        (self.wake)(timeout)
    }

    fn write_status(&self, status: &Status) {
        (self.status_writer)(status);
    }

    fn random(&self) -> f64 {
        (self.random)()
    }
}

fn run_loops(harness: &Harness) {
    let housekeeping_ctx = harness.ctx();
    let beats_ctx = harness.ctx();
    thread::scope(|scope| {
        scope.spawn(move || housekeeping(housekeeping_ctx));
        scope.spawn(move || beats(beats_ctx));
    });
}

#[derive(Default)]
struct Event {
    fired: Mutex<bool>,
    changed: Condvar,
}

impl Event {
    fn notify(&self) {
        *self.fired.lock().unwrap() = true;
        self.changed.notify_all();
    }

    fn wait(&self, timeout: Duration) -> bool {
        let mut fired = self.fired.lock().unwrap();
        if *fired {
            *fired = false;
            return true;
        }
        let (next, _) = self.changed.wait_timeout(fired, timeout).unwrap();
        fired = next;
        if *fired {
            *fired = false;
            true
        } else {
            false
        }
    }
}

fn reply(paused: bool) -> HeartbeatReply {
    HeartbeatReply { paused }
}

fn publish(hash: &str) -> Publish {
    Publish {
        path: PathBuf::from("publish.v1.json"),
        len: 10,
        sha256: hash.to_owned(),
        items: 1,
    }
}

fn settings() -> HeartbeatSettings {
    HeartbeatSettings {
        heartbeat_interval: Duration::from_millis(20),
        catalog_refresh_interval: Duration::from_secs(3_600),
        paused_catalog_retry: Duration::from_millis(40),
        usage_tick_interval: Duration::from_secs(1),
        status_interval: Duration::from_secs(1),
        min_heartbeat_gap: Duration::from_millis(5),
        ..HeartbeatSettings::default()
    }
}

#[test]
fn heartbeat_catalog_send_due_rules() {
    let start = Instant::now();
    let refresh = Duration::from_secs(100);
    let first = publish("first");
    let changed = publish("changed");
    let mut catalog = CatalogSend::new();
    assert!(
        catalog
            .snapshot_for_heartbeat(None, start, refresh)
            .is_none()
    );
    assert_eq!(
        catalog.snapshot_for_heartbeat(Some(&first), start, refresh),
        Some(first.clone())
    );
    catalog.mark_sent("first", start);
    assert!(
        catalog
            .snapshot_for_heartbeat(
                Some(&first),
                start + refresh.saturating_sub(Duration::from_millis(1)),
                refresh,
            )
            .is_none()
    );
    assert_eq!(
        catalog.snapshot_for_heartbeat(Some(&first), start + refresh, refresh),
        Some(first.clone())
    );
    assert_eq!(
        catalog.snapshot_for_heartbeat(Some(&changed), start, refresh),
        Some(changed.clone())
    );
}

#[test]
fn heartbeat_catalog_send_pause_rules() {
    let start = Instant::now();
    let refresh = Duration::from_secs(100);
    let retry = Duration::from_secs(10);
    let accepted = publish("accepted");
    let paused = publish("paused");
    let mut catalog = CatalogSend::new();
    catalog.mark_sent("accepted", start);
    catalog.mark_paused("paused", start, retry, 0.0);
    assert!(
        catalog
            .snapshot_for_heartbeat(
                Some(&paused),
                start + retry.saturating_sub(Duration::from_millis(1)),
                refresh
            )
            .is_none()
    );
    assert_eq!(
        catalog.snapshot_for_heartbeat(Some(&paused), start + retry, refresh),
        Some(paused.clone())
    );
    assert!(catalog.hub_answered(false));
    assert!(!catalog.hub_answered(false));

    let mut catalog = CatalogSend::new();
    catalog.mark_sent("accepted", start);
    catalog.mark_paused("accepted", start, retry, 0.0);
    assert!(
        catalog
            .snapshot_for_heartbeat(
                Some(&accepted),
                start + retry.saturating_sub(Duration::from_millis(1)),
                refresh
            )
            .is_none()
    );
    assert_eq!(
        catalog.snapshot_for_heartbeat(Some(&accepted), start + retry, refresh),
        Some(accepted.clone())
    );

    let mut catalog = CatalogSend::new();
    catalog.mark_sent("accepted", start);
    catalog.mark_paused("paused", start, retry, 0.0);
    assert!(catalog.hub_answered(false));
    assert_eq!(
        catalog.snapshot_for_heartbeat(Some(&paused), start + Duration::from_millis(1), refresh),
        Some(paused)
    );
}

#[test]
fn heartbeat_refused_catalog_waits_double_up_to_a_maximum() {
    let start = Instant::now();
    let refresh = Duration::from_secs(86_400);
    let first = Duration::from_secs(600);
    let list = publish("list");
    let changed = publish("changed");
    for random in [0.0, 1.0] {
        let mut catalog = CatalogSend::new();
        let mut now = start;
        for (index, minutes) in [10, 20, 40, 80, 100, 100].into_iter().enumerate() {
            let wait = Duration::from_secs(minutes * 60).mul_f64(1.0 + 0.2 * random);
            assert_eq!(catalog.mark_failed("list", now, first, random), wait);
            assert!(wait <= Duration::from_secs(2 * 3600));
            assert!(!catalog.hub_answered(false));
            let before = now + wait.saturating_sub(Duration::from_millis(1));
            assert!(!catalog.due(&list, before, refresh));
            assert_eq!(catalog.due(&changed, before, refresh), index == 0);
            now += wait;
            assert!(catalog.due(&list, now, refresh));
            assert!(catalog.due(&changed, now, refresh));
        }
        catalog.mark_sent("list", now);
        assert_eq!(catalog.mark_failed("list", now, first, 0.0), first);
    }
    let longer = Duration::from_secs(7 * 3600);
    let mut catalog = CatalogSend::new();
    for _ in 0..3 {
        assert_eq!(catalog.mark_paused("list", start, longer, 0.0), longer);
    }
}

#[test]
fn heartbeat_failed_catalog_waits_for_a_hub_that_answers() {
    let start = Instant::now();
    let refresh = Duration::from_secs(86_400);
    let mut catalog = CatalogSend::new();
    let wait = catalog.mark_failed("list", start, Duration::from_secs(600), 0.0);
    let later = start + wait * 100;
    assert!(!catalog.due(&publish("list"), later, refresh));
    assert!(!catalog.due(&publish("changed"), later, refresh));
    assert!(!catalog.hub_answered(false));
    assert!(catalog.due(&publish("list"), later, refresh));
}

#[test]
fn heartbeat_run_blocked_ticks_and_resumes() {
    let mut settings = settings();
    settings.heartbeat_interval = Duration::from_secs(5);
    settings.usage_tick_interval = Duration::from_millis(20);
    settings.status_interval = Duration::from_millis(20);
    let mut harness = Harness::new(settings);
    let blocked = Arc::new(AtomicBool::new(false));
    let ticks = Arc::new(AtomicUsize::new(0));
    let blocked_ticks = Arc::new(AtomicUsize::new(0));
    let sends = Arc::new(AtomicUsize::new(0));
    let send_blocked = Arc::new(Mutex::new(Vec::new()));
    let statuses = Arc::new(Mutex::new(Vec::new()));
    let first_send = Arc::new(Event::default());
    let resumed_status = Arc::new(Event::default());
    {
        let blocked = Arc::clone(&blocked);
        harness.usage_blocked = Box::new(move || {
            if blocked.load(Ordering::SeqCst) {
                vec![PauseReason::Owner]
            } else {
                Vec::new()
            }
        });
    }
    {
        let ticks = Arc::clone(&ticks);
        let blocked_ticks = Arc::clone(&blocked_ticks);
        let blocked = Arc::clone(&blocked);
        harness.usage_tick = Box::new(move || {
            ticks.fetch_add(1, Ordering::SeqCst);
            if blocked.load(Ordering::SeqCst) {
                blocked_ticks.fetch_add(1, Ordering::SeqCst);
            }
        });
    }
    {
        let blocked = Arc::clone(&blocked);
        let sends = Arc::clone(&sends);
        let send_blocked = Arc::clone(&send_blocked);
        let first_send = Arc::clone(&first_send);
        let resumed_status = Arc::clone(&resumed_status);
        let stop = harness.stop.clone();
        harness.send = Box::new(move |_, _| {
            send_blocked
                .lock()
                .unwrap()
                .push(blocked.load(Ordering::SeqCst));
            let call = sends.fetch_add(1, Ordering::SeqCst) + 1;
            if call == 1 {
                blocked.store(true, Ordering::SeqCst);
                first_send.notify();
            } else {
                let _ = resumed_status.wait(Duration::from_millis(200));
                stop.request();
            }
            Ok(reply(false))
        });
    }
    {
        let statuses = Arc::clone(&statuses);
        let resumed_status = Arc::clone(&resumed_status);
        let started_at = harness.started_at;
        harness.status_writer = Box::new(move |status| {
            let resumed = status.blocked.is_empty() && status.active_since > started_at;
            statuses.lock().unwrap().push(status.clone());
            if resumed {
                resumed_status.notify();
            }
        });
    }
    let unblock = Arc::clone(&blocked);
    let stop = harness.stop.clone();
    let watcher_first = Arc::clone(&first_send);
    let watcher = thread::spawn(move || {
        if !watcher_first.wait(Duration::from_secs(1)) {
            stop.request();
            return;
        }
        thread::sleep(Duration::from_millis(120));
        unblock.store(false, Ordering::SeqCst);
        thread::sleep(Duration::from_millis(1_500));
        stop.request();
    });
    run_loops(&harness);
    watcher.join().unwrap();
    assert_eq!(sends.load(Ordering::SeqCst), 2);
    assert!(ticks.load(Ordering::SeqCst) >= 1);
    assert!(blocked_ticks.load(Ordering::SeqCst) >= 1);
    assert!(send_blocked.lock().unwrap().iter().all(|value| !value));
    let statuses = statuses.lock().unwrap();
    assert!(statuses.iter().any(|status| !status.blocked.is_empty()));
    let resumed = statuses
        .iter()
        .find(|status| status.blocked.is_empty() && status.active_since > harness.started_at)
        .unwrap();
    assert!(resumed.active_since > harness.started_at);
    assert!(statuses.len() >= 3);
}

#[test]
fn blocked_beats_look_again_only_once_a_second() {
    let mut harness = Harness::new(settings());
    let checks = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&checks);
    harness.usage_blocked = Box::new(move || {
        counted.fetch_add(1, Ordering::SeqCst);
        vec![PauseReason::Owner]
    });
    thread::scope(|scope| {
        scope.spawn(|| beats(harness.ctx()));
        thread::sleep(Duration::from_millis(1_200));
        harness.stop.request();
    });
    let checks = checks.load(Ordering::SeqCst);
    assert!((1..=3).contains(&checks), "{checks}");
}

#[test]
fn heartbeat_run_wake_up_precedes_normal_interval() {
    let mut settings = settings();
    settings.heartbeat_interval = Duration::from_secs(2);
    settings.min_heartbeat_gap = Duration::from_millis(100);
    let mut harness = Harness::new(settings);
    let event = Arc::new(Event::default());
    let sends = Arc::new(AtomicUsize::new(0));
    let finished = Arc::new(Event::default());
    {
        let event = Arc::clone(&event);
        harness.wake = Box::new(move |timeout| event.wait(timeout));
    }
    {
        let sends = Arc::clone(&sends);
        let stop = harness.stop.clone();
        let finished = Arc::clone(&finished);
        harness.send = Box::new(move |_, _| {
            let call = sends.fetch_add(1, Ordering::SeqCst) + 1;
            if call == 1 {
                Err(HubError::Transport("boom".to_owned()))
            } else {
                stop.request();
                finished.notify();
                Ok(reply(false))
            }
        });
    }
    let wake = Arc::clone(&event);
    let watcher_finished = Arc::clone(&finished);
    let watcher_stop = harness.stop.clone();
    let watcher = thread::spawn(move || {
        thread::sleep(Duration::from_millis(40));
        wake.notify();
        if !watcher_finished.wait(Duration::from_millis(500)) {
            watcher_stop.request();
        }
    });
    let started = Instant::now();
    run_loops(&harness);
    watcher.join().unwrap();
    assert_eq!(sends.load(Ordering::SeqCst), 2);
    assert!(started.elapsed() >= Duration::from_millis(80));
    assert!(started.elapsed() < Duration::from_secs(1));
}

#[test]
fn heartbeat_run_auth_rejection_and_recovery() {
    let mut harness = Harness::new(settings());
    let calls = Arc::new(AtomicUsize::new(0));
    let rejected = Arc::new(Mutex::new(Vec::new()));
    let accepted = Arc::new(AtomicUsize::new(0));
    {
        let calls = Arc::clone(&calls);
        let stop = harness.stop.clone();
        harness.send = Box::new(move |_, _| {
            let call = calls.fetch_add(1, Ordering::SeqCst) + 1;
            match call {
                1 => Err(HubError::Auth(401)),
                2 => Err(HubError::Auth(403)),
                _ => {
                    stop.request();
                    Ok(reply(false))
                }
            }
        });
    }
    {
        let rejected = Arc::clone(&rejected);
        harness.auth_rejected = Box::new(move |code| {
            rejected.lock().unwrap().push(code);
        });
    }
    {
        let accepted = Arc::clone(&accepted);
        harness.auth_ok = Box::new(move || {
            accepted.fetch_add(1, Ordering::SeqCst);
        });
    }
    run_loops(&harness);
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    assert_eq!(*rejected.lock().unwrap(), vec![401, 403]);
    assert_eq!(accepted.load(Ordering::SeqCst), 1);
}

#[test]
fn heartbeat_run_endless_errors_do_not_spin() {
    let mut settings = settings();
    settings.heartbeat_interval = Duration::from_millis(300);
    settings.min_heartbeat_gap = Duration::from_millis(20);
    settings.usage_tick_interval = Duration::from_secs(60);
    settings.status_interval = Duration::from_secs(60);
    let mut harness = Harness::new(settings);
    let calls = Arc::new(AtomicUsize::new(0));
    let times = Arc::new(Mutex::new(Vec::new()));
    {
        let calls = Arc::clone(&calls);
        let times = Arc::clone(&times);
        let stop = harness.stop.clone();
        harness.send = Box::new(move |_, _| {
            let call = calls.fetch_add(1, Ordering::SeqCst) + 1;
            times.lock().unwrap().push(Instant::now());
            if call == 4 {
                stop.request();
            }
            Err(HubError::Transport("boom".to_owned()))
        });
    }
    let started = Instant::now();
    run_loops(&harness);
    assert_eq!(calls.load(Ordering::SeqCst), 4);
    let times = times.lock().unwrap();
    assert_eq!(times.len(), 4);
    for pair in times.windows(2) {
        assert!(pair[1].duration_since(pair[0]) >= Duration::from_millis(250));
    }
    assert!(started.elapsed() >= Duration::from_millis(750));
    assert!(started.elapsed() < Duration::from_millis(2_500));
}

#[test]
fn heartbeat_run_publish_change_retries_once_in_same_beat() {
    let mut settings = settings();
    settings.heartbeat_interval = Duration::from_secs(60);
    let mut harness = Harness::new(settings);
    let old = publish("old");
    let new = publish("new");
    harness.shared.finish_scan();
    let publish_calls = Arc::new(AtomicUsize::new(0));
    let sent_hashes = Arc::new(Mutex::new(Vec::new()));
    let finished = Arc::new(Event::default());
    {
        let publish_calls = Arc::clone(&publish_calls);
        let old = old.clone();
        let new = new.clone();
        harness.publish = Box::new(move || {
            let call = publish_calls.fetch_add(1, Ordering::SeqCst);
            if call == 0 {
                Some(old.clone())
            } else {
                Some(new.clone())
            }
        });
    }
    {
        let sent_hashes = Arc::clone(&sent_hashes);
        let stop = harness.stop.clone();
        let finished = Arc::clone(&finished);
        harness.send = Box::new(move |_, publish| {
            let mut sent = sent_hashes.lock().unwrap();
            sent.push(publish.map(|item| item.sha256.clone()));
            let call = sent.len();
            drop(sent);
            if call == 1 {
                Err(HubError::PublishChanged)
            } else {
                stop.request();
                finished.notify();
                Ok(reply(false))
            }
        });
    }
    let stop = harness.stop.clone();
    let watcher_finished = Arc::clone(&finished);
    let watcher = thread::spawn(move || {
        if !watcher_finished.wait(Duration::from_secs(1)) {
            stop.request();
        }
    });
    let started = Instant::now();
    run_loops(&harness);
    watcher.join().unwrap();
    assert_eq!(publish_calls.load(Ordering::SeqCst), 2);
    assert_eq!(
        *sent_hashes.lock().unwrap(),
        vec![Some("old".to_owned()), Some("new".to_owned())]
    );
    assert!(started.elapsed() < Duration::from_secs(2));
}

#[test]
fn heartbeat_run_keeps_rtt_and_caps_observed_speed() {
    let mut settings = settings();
    settings.pledged_mbps = 123.455;
    let mut harness = Harness::new(settings);
    harness.shared.finish_scan();
    let rtt_calls = Arc::new(AtomicUsize::new(0));
    let heartbeats = Arc::new(Mutex::new(Vec::new()));
    let catalog_sent = Arc::new(Mutex::new(Vec::new()));
    {
        let rtt_calls = Arc::clone(&rtt_calls);
        harness.rtt = Box::new(move || {
            if rtt_calls.fetch_add(1, Ordering::SeqCst) == 0 {
                Ok(12.3)
            } else {
                Err(HubError::Transport("health failed".to_owned()))
            }
        });
    }
    harness.publish = Box::new(|| Some(publish("catalog")));
    harness.observed_mbps = Box::new(|| Some(200.0));
    {
        let heartbeats = Arc::clone(&heartbeats);
        let catalog_sent = Arc::clone(&catalog_sent);
        let stop = harness.stop.clone();
        harness.send = Box::new(move |heartbeat, publish| {
            let mut sent = heartbeats.lock().unwrap();
            sent.push(heartbeat.clone());
            catalog_sent.lock().unwrap().push(publish.is_some());
            if sent.len() == 2 {
                stop.request();
            }
            Ok(reply(false))
        });
    }
    run_loops(&harness);
    let heartbeats = heartbeats.lock().unwrap();
    assert_eq!(heartbeats.len(), 2);
    assert_eq!(heartbeats[0].rtt_ms, 12.3);
    assert_eq!(heartbeats[1].rtt_ms, 12.3);
    assert!(!heartbeats[0].scanning);
    assert!(!heartbeats[1].scanning);
    for heartbeat in heartbeats.iter() {
        let observed = heartbeat.observed_mbps.unwrap();
        assert!((observed - 123.45).abs() < 0.0001);
    }
    assert_eq!(*catalog_sent.lock().unwrap(), vec![true, false]);
}

#[test]
fn heartbeat_run_stop_interrupts_wait_within_one_second() {
    let mut settings = settings();
    settings.heartbeat_interval = Duration::from_secs(60);
    settings.usage_tick_interval = Duration::from_secs(60);
    settings.status_interval = Duration::from_secs(60);
    let mut harness = Harness::new(settings);
    harness.usage_blocked = Box::new(|| vec![PauseReason::Owner]);
    let stop = harness.stop.clone();
    let watcher = thread::spawn(move || {
        thread::sleep(Duration::from_millis(50));
        stop.request();
    });
    let started = Instant::now();
    run_loops(&harness);
    watcher.join().unwrap();
    assert!(started.elapsed() < Duration::from_millis(1_500));
}

#[test]
fn heartbeat_housekeeping_continues_while_send_hangs() {
    let mut settings = settings();
    settings.heartbeat_interval = Duration::from_secs(60);
    settings.usage_tick_interval = Duration::from_millis(20);
    settings.status_interval = Duration::from_secs(60);
    let mut harness = Harness::new(settings);
    let blocked = Arc::new(AtomicBool::new(false));
    let ticks = Arc::new(AtomicUsize::new(0));
    let blocked_ticks = Arc::new(AtomicUsize::new(0));
    let send_active = Arc::new(AtomicBool::new(false));
    let send_started = Arc::new(Event::default());
    let saw_blocked_status = Arc::new(AtomicBool::new(false));
    let observed_while_send = Arc::new(AtomicBool::new(false));
    {
        let blocked = Arc::clone(&blocked);
        harness.usage_blocked = Box::new(move || {
            if blocked.load(Ordering::SeqCst) {
                vec![PauseReason::Owner]
            } else {
                Vec::new()
            }
        });
    }
    {
        let ticks = Arc::clone(&ticks);
        let blocked_ticks = Arc::clone(&blocked_ticks);
        let blocked = Arc::clone(&blocked);
        harness.usage_tick = Box::new(move || {
            ticks.fetch_add(1, Ordering::SeqCst);
            if blocked.load(Ordering::SeqCst) {
                blocked_ticks.fetch_add(1, Ordering::SeqCst);
            }
        });
    }
    {
        let send_active = Arc::clone(&send_active);
        let saw_blocked_status = Arc::clone(&saw_blocked_status);
        harness.status_writer = Box::new(move |status| {
            if send_active.load(Ordering::SeqCst) && !status.blocked.is_empty() {
                saw_blocked_status.store(true, Ordering::SeqCst);
            }
        });
    }
    {
        let send_active = Arc::clone(&send_active);
        let send_started = Arc::clone(&send_started);
        let stop = harness.stop.clone();
        harness.send = Box::new(move |_, _| {
            send_active.store(true, Ordering::SeqCst);
            send_started.notify();
            thread::sleep(Duration::from_secs(2));
            send_active.store(false, Ordering::SeqCst);
            stop.request();
            Ok(reply(false))
        });
    }
    let controller_blocked = Arc::clone(&blocked);
    let controller_send_active = Arc::clone(&send_active);
    let controller_saw_status = Arc::clone(&saw_blocked_status);
    let controller_blocked_ticks = Arc::clone(&blocked_ticks);
    let controller_observed = Arc::clone(&observed_while_send);
    let controller_started = Arc::clone(&send_started);
    let controller_stop = harness.stop.clone();
    let controller = thread::spawn(move || {
        if !controller_started.wait(Duration::from_secs(1)) {
            controller_stop.request();
            return;
        }
        thread::sleep(Duration::from_millis(50));
        controller_blocked.store(true, Ordering::SeqCst);
        thread::sleep(Duration::from_millis(300));
        controller_observed.store(
            controller_send_active.load(Ordering::SeqCst)
                && controller_saw_status.load(Ordering::SeqCst)
                && controller_blocked_ticks.load(Ordering::SeqCst) > 0,
            Ordering::SeqCst,
        );
    });
    run_loops(&harness);
    controller.join().unwrap();
    assert!(ticks.load(Ordering::SeqCst) >= 1);
    assert!(blocked_ticks.load(Ordering::SeqCst) >= 1);
    assert!(saw_blocked_status.load(Ordering::SeqCst));
    assert!(observed_while_send.load(Ordering::SeqCst));
}

type SentBeats = Arc<Mutex<Vec<(bool, Option<String>)>>>;

fn wait_for_beats(sent: &SentBeats, count: usize) -> bool {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if sent.lock().unwrap().len() >= count {
            return true;
        }
        thread::sleep(Duration::from_millis(5));
    }
    false
}

fn record_beats(harness: &mut Harness, wake: &Arc<Event>, fail: bool) -> SentBeats {
    let sent: SentBeats = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&sent);
    harness.send = Box::new(move |heartbeat, publish| {
        recorded
            .lock()
            .unwrap()
            .push((heartbeat.scanning, publish.map(|item| item.sha256.clone())));
        if fail {
            Err(HubError::Status(502))
        } else {
            Ok(reply(false))
        }
    });
    let wake = Arc::clone(wake);
    harness.wake = Box::new(move |timeout| wake.wait(timeout));
    sent
}

#[test]
fn heartbeat_run_holds_the_saved_catalog_until_the_first_scan_ends() {
    let mut harness = Harness::new(settings());
    harness.publish = Box::new(|| Some(publish("catalog")));
    let wake = Arc::new(Event::default());
    let sent = record_beats(&mut harness, &wake, false);
    let ctx = harness.ctx();
    thread::scope(|scope| {
        scope.spawn(move || beats(ctx));
        let before = wait_for_beats(&sent, 3);
        harness.shared.finish_scan();
        wake.notify();
        let held = sent.lock().unwrap().len();
        let after = wait_for_beats(&sent, held + 3);
        harness.stop.request();
        assert!(before && after);
    });
    let sent = sent.lock().unwrap();
    let released = sent.iter().position(|(scanning, _)| !scanning).unwrap();
    assert!(released >= 3);
    assert!(
        sent[..released]
            .iter()
            .all(|(scanning, items)| *scanning && items.is_none())
    );
    assert_eq!(sent[released].1.as_deref(), Some("catalog"));
    assert!(
        sent[released + 1..]
            .iter()
            .all(|(scanning, items)| !scanning && items.is_none())
    );
}

const FIRST_CATALOG_WAIT: Duration = Duration::from_millis(200);

fn waits_between_offers(
    publish: impl Fn() -> Option<Publish> + Send + Sync + 'static,
    answer: impl Fn(bool) -> Result<HeartbeatReply, HubError> + Send + Sync + 'static,
) -> Vec<Duration> {
    let mut settings = settings();
    settings.paused_catalog_retry = FIRST_CATALOG_WAIT;
    let mut harness = Harness::new(settings);
    harness.shared.finish_scan();
    harness.publish = Box::new(publish);
    let offers = Arc::new(Mutex::new(Vec::new()));
    let without_list = Arc::new(AtomicUsize::new(0));
    let recorded = Arc::clone(&offers);
    let counted = Arc::clone(&without_list);
    let stop = harness.stop.clone();
    harness.send = Box::new(move |_, publish| {
        if publish.is_some() {
            let mut offers = recorded.lock().unwrap();
            offers.push(Instant::now());
            if offers.len() == 5 {
                stop.request();
            }
        } else {
            counted.fetch_add(1, Ordering::SeqCst);
        }
        answer(publish.is_some())
    });
    beats(harness.ctx());
    assert!(harness.shared.last_heartbeat_ok().is_some());
    assert!(without_list.load(Ordering::SeqCst) >= 4);
    let offers = offers.lock().unwrap();
    offers.windows(2).map(|pair| pair[1] - pair[0]).collect()
}

#[test]
fn heartbeat_run_offers_a_failing_catalog_after_growing_waits() {
    let waits = waits_between_offers(
        || Some(publish("list")),
        |offered| {
            if offered {
                Err(HubError::Status(413))
            } else {
                Ok(reply(false))
            }
        },
    );
    for (index, wait) in waits.iter().enumerate() {
        assert!(*wait >= FIRST_CATALOG_WAIT * (1 << index), "{waits:?}");
    }
}

#[test]
fn heartbeat_run_pause_in_turn_does_not_shorten_the_growing_wait() {
    let waits = waits_between_offers(|| Some(publish("list")), |offered| Ok(reply(offered)));
    assert!(waits[0] < FIRST_CATALOG_WAIT, "{waits:?}");
    for (index, wait) in waits.iter().enumerate().skip(1) {
        assert!(*wait >= FIRST_CATALOG_WAIT * (1 << index), "{waits:?}");
    }
}

#[test]
fn heartbeat_run_a_pause_seen_in_between_does_not_shorten_the_growing_wait() {
    let just_offered = AtomicBool::new(false);
    let waits = waits_between_offers(
        || Some(publish("list")),
        move |offered| {
            let after_an_offer = just_offered.swap(offered, Ordering::SeqCst);
            Ok(reply(offered || after_an_offer))
        },
    );
    for (index, wait) in waits.iter().enumerate().skip(1) {
        assert!(*wait >= FIRST_CATALOG_WAIT * (1 << index), "{waits:?}");
    }
}

#[test]
fn heartbeat_run_offers_the_catalog_at_once_after_a_pause_of_any_length() {
    for (minutes, offers_in_the_pause) in [(12, 2), (180, 5)] {
        let mut settings = settings();
        settings.paused_catalog_retry = FIRST_CATALOG_WAIT;
        let mut harness = Harness::new(settings);
        harness.shared.finish_scan();
        harness.publish = Box::new(|| Some(publish("list")));
        let beats_after_the_pause = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&beats_after_the_pause);
        let offers = AtomicUsize::new(0);
        let stop = harness.stop.clone();
        harness.send = Box::new(move |_, publish| {
            if publish.is_some() {
                offers.fetch_add(1, Ordering::SeqCst);
            } else if offers.load(Ordering::SeqCst) == offers_in_the_pause {
                recorded.lock().unwrap().push(false);
            }
            let mut after = recorded.lock().unwrap();
            if after.len() < 3 {
                return Ok(reply(true));
            }
            if publish.is_some() {
                after.push(true);
                stop.request();
            }
            Ok(reply(false))
        });
        beats(harness.ctx());
        assert_eq!(
            *beats_after_the_pause.lock().unwrap(),
            [false, false, false, true],
            "{minutes} minutes"
        );
    }
}

#[test]
fn heartbeat_run_offers_the_catalog_at_once_when_the_hub_accepts_the_token() {
    let mut harness = Harness::new(settings());
    harness.settings.paused_catalog_retry = Duration::from_secs(600);
    harness.shared.finish_scan();
    harness.publish = Box::new(|| Some(publish("list")));
    let sent = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&sent);
    let stop = harness.stop.clone();
    harness.send = Box::new(move |_, publish| {
        let mut sent = recorded.lock().unwrap();
        sent.push(publish.is_some());
        match sent.len() {
            1..=3 => return Err(HubError::Auth(401)),
            6 => stop.request(),
            _ => {}
        }
        Ok(reply(false))
    });
    beats(harness.ctx());
    assert_eq!(
        *sent.lock().unwrap(),
        [true, false, false, false, true, false]
    );
}

#[test]
fn heartbeat_run_token_refused_only_with_the_catalog_does_not_stop_the_growing_wait() {
    let waits = waits_between_offers(
        || Some(publish("list")),
        |offered| {
            if offered {
                Err(HubError::Auth(401))
            } else {
                Ok(reply(false))
            }
        },
    );
    for (index, wait) in waits.iter().skip(1).enumerate() {
        assert!(*wait >= FIRST_CATALOG_WAIT * (1 << index), "{waits:?}");
    }
}

#[test]
fn heartbeat_run_new_catalogs_do_not_shorten_the_growing_wait() {
    let scans = AtomicUsize::new(0);
    let waits = waits_between_offers(
        move || {
            Some(publish(&format!(
                "list {}",
                scans.fetch_add(1, Ordering::SeqCst)
            )))
        },
        |offered| {
            if offered {
                Err(HubError::Transport("connection reset".to_owned()))
            } else {
                Ok(reply(false))
            }
        },
    );
    for (index, wait) in waits.iter().enumerate().skip(1) {
        assert!(*wait >= FIRST_CATALOG_WAIT * (1 << index), "{waits:?}");
    }
}

#[test]
fn heartbeat_run_keeps_offering_a_catalog_that_never_left() {
    let mut harness = Harness::new(settings());
    harness.shared.finish_scan();
    harness.publish = Box::new(|| Some(publish("list")));
    let sent = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&sent);
    let stop = harness.stop.clone();
    harness.send = Box::new(move |_, publish| {
        let mut sent = recorded.lock().unwrap();
        sent.push(publish.is_some());
        if sent.len() == 4 {
            stop.request();
            return Ok(reply(false));
        }
        Err(HubError::NotOffered("connection refused".to_owned()))
    });
    beats(harness.ctx());
    assert_eq!(*sent.lock().unwrap(), [true; 4]);
}

#[test]
fn heartbeat_run_failing_hub_gets_one_early_beat_per_scan() {
    let mut settings = settings();
    settings.heartbeat_interval = Duration::from_secs(60);
    let mut harness = Harness::new(settings);
    harness.publish = Box::new(|| Some(publish("catalog")));
    harness.shared.finish_scan();
    let wake = Arc::new(Event::default());
    let sent = record_beats(&mut harness, &wake, true);
    let ctx = harness.ctx();
    thread::scope(|scope| {
        scope.spawn(move || beats(ctx));
        let mut counts = Vec::new();
        for scan in 0..4 {
            if scan > 0 {
                wake.notify();
            }
            let arrived = wait_for_beats(&sent, scan + 1);
            thread::sleep(Duration::from_millis(300));
            counts.push((arrived, sent.lock().unwrap().len()));
        }
        harness.stop.request();
        assert_eq!(counts, vec![(true, 1), (true, 2), (true, 3), (true, 4)]);
    });
}

#[test]
fn heartbeat_run_spreads_only_failed_beats() {
    let mut settings = settings();
    settings.heartbeat_interval = Duration::from_millis(500);
    let mut harness = Harness::new(settings);
    harness.random = Box::new(|| 1.0);
    let times = Arc::new(Mutex::new(Vec::new()));
    {
        let times = Arc::clone(&times);
        let stop = harness.stop.clone();
        harness.send = Box::new(move |_, _| {
            let mut times = times.lock().unwrap();
            times.push(Instant::now());
            match times.len() {
                1 | 2 => Err(HubError::Status(502)),
                3 => Ok(reply(false)),
                _ => {
                    stop.request();
                    Ok(reply(false))
                }
            }
        });
    }
    run_loops(&harness);
    let times = times.lock().unwrap();
    let gaps = times
        .windows(2)
        .map(|pair| pair[1].duration_since(pair[0]))
        .collect::<Vec<_>>();
    assert_eq!(gaps.len(), 3);
    assert!(gaps[0] >= Duration::from_millis(600), "{gaps:?}");
    assert!(gaps[1] >= Duration::from_millis(600), "{gaps:?}");
    assert!(gaps[2] >= Duration::from_millis(500), "{gaps:?}");
    assert!(gaps[2] < Duration::from_millis(600), "{gaps:?}");
}

#[test]
fn heartbeat_random_fractions_cover_the_range() {
    let values = (0..1_000).map(|_| random_fraction()).collect::<Vec<_>>();
    assert!(values.iter().all(|value| (0.0..1.0).contains(value)));
    assert!(values.iter().any(|value| *value < 0.1));
    assert!(values.iter().any(|value| *value > 0.9));
}

#[test]
fn heartbeat_success_and_every_new_reason_reach_the_status_at_once() {
    let mut settings = settings();
    settings.heartbeat_interval = Duration::from_secs(60);
    settings.usage_tick_interval = Duration::from_millis(20);
    settings.status_interval = Duration::from_secs(60);
    let mut harness = Harness::new(settings);
    let heard = Arc::new(AtomicBool::new(false));
    let statuses = Arc::new(Mutex::new(Vec::new()));
    let first_status = Arc::new(Event::default());
    {
        let first_status = Arc::clone(&first_status);
        harness.send = Box::new(move |_, _| {
            assert!(first_status.wait(Duration::from_secs(5)));
            Ok(reply(false))
        });
    }
    {
        let heard = Arc::clone(&heard);
        let calls = AtomicUsize::new(0);
        harness.usage_blocked = Box::new(move || {
            if !heard.load(Ordering::SeqCst) {
                return Vec::new();
            }
            match calls.fetch_add(1, Ordering::SeqCst) {
                0..5 => vec![PauseReason::Owner],
                _ => vec![PauseReason::Owner, PauseReason::StateUnwritable],
            }
        });
    }
    {
        let statuses = Arc::clone(&statuses);
        let stop = harness.stop.clone();
        harness.status_writer = Box::new(move |status| {
            if status.last_heartbeat_ok.is_some() {
                heard.store(true, Ordering::SeqCst);
            }
            if status.blocked.len() == 2 {
                stop.request();
            }
            statuses.lock().unwrap().push(status.clone());
            first_status.notify();
        });
    }
    let stop = harness.stop.clone();
    let finished = Arc::new(Event::default());
    let watched = Arc::clone(&finished);
    let watcher = thread::spawn(move || {
        watched.wait(Duration::from_secs(5));
        stop.request();
    });
    run_loops(&harness);
    finished.notify();
    watcher.join().unwrap();
    let statuses = statuses.lock().unwrap();
    assert!(statuses[0].last_heartbeat_ok.is_none());
    let last = statuses.last().unwrap();
    assert!(last.last_heartbeat_ok.is_some());
    assert_eq!(
        last.blocked,
        [PauseReason::Owner, PauseReason::StateUnwritable]
    );
}
