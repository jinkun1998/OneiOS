// SPDX-License-Identifier: MIT
//! test_xnuhost.c's test_input_filter: which touchscreen is taken; one device's filter, what reaches the guest (through
//! the real virtio-input device and a guest driver), the scan time, SYN_DROPPED, the gesture's timing, the keys.
use std::cell::Cell;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;

use xh_core::mmio::MmioDevice;
use xh_core::virtio::testing::{self, Driver, GuestRam};

use super::*;
use crate::virtio_input::{self, InputDev};

/// A guest with the input device up and 8 event buffers posted.
pub(crate) struct Guest {
    pub ram: GuestRam,
    pub d: Driver,
    pub dev: InputDev,
}

impl Guest {
    pub fn new(spi: u32) -> Guest {
        testing::install();
        let ram = GuestRam::new(1 << 20);
        let dev = virtio_input::create(0, spi).unwrap();
        let mut d = Driver::up(dev.clone() as Arc<dyn MmioDevice>, 0, 2, 8, ram.pa(0x10000)).unwrap();
        for i in 0..8 {
            d.send(0, &[(ram.pa(0x50000 + i * 8), 8, true)], false);
        }
        d.kick(0);
        Guest { ram, d, dev }
    }

    /// The events the device wrote since the last call, in order; each buffer is posted again (8 in the queue).
    pub fn take(&mut self) -> Vec<(u16, u16, i32)> {
        let mut out = Vec::new();
        loop {
            let mut more = false;
            while let Some((id, _)) = self.d.reap(0) {
                let addr = self.d.desc_addr(0, id);
                let b = self.ram.read((addr - self.ram.pa(0)) as usize, 8);
                out.push((
                    u16::from_le_bytes([b[0], b[1]]),
                    u16::from_le_bytes([b[2], b[3]]),
                    i32::from_le_bytes([b[4], b[5], b[6], b[7]]),
                ));
                self.d.send(0, &[(addr, 8, true)], false);
                more = true;
            }
            self.d.kick(0); // the kick hands over what waited
            if !more {
                return out;
            }
        }
    }
}

thread_local! {
    static FAKE: Cell<State> = Cell::new(State::default());
}

fn fake_read_state<S>(_: &Source<S>) -> Option<State> {
    Some(FAKE.with(|f| f.get()))
}

static POWER_PRESSES: AtomicU32 = AtomicU32::new(0);
fn count_power_press() {
    POWER_PRESSES.fetch_add(1, Ordering::Relaxed);
}

const fn ev(t: i64, kind: u16, code: u16, value: i32) -> Event {
    Event::new(t, kind, code, value)
}

#[test]
fn which_touchscreen() {
    // S26 Ultra: both the internal sec_touchscreen and a connected HUAWEI Band advertise INPUT_PROP_DIRECT. Native input
    // wins even if event IDs change.
    assert!(accept_touch(Some("sec_touchscreen"), true, false, true));
    assert!(!accept_touch(Some("HUAWEI Band 11-F88"), true, false, true));
    assert!(!accept_touch(Some("sec_touchpad"), false, false, true));
    assert!(!accept_touch(Some("sec_touchscreen"), true, true, true));
    assert!(accept_touch(Some("generic touchscreen"), true, false, false));
    assert!(!accept_touch(Some("generic touchscreen"), false, false, false));
    // The bench SHM exclusive grab cannot silently select a wearable or pointer.
    assert!(exclusive_touch_allowed(Some("sec_touchscreen"), true, false));
    assert!(!exclusive_touch_allowed(Some("HUAWEI Band 11-F88"), true, false));
    assert!(!exclusive_touch_allowed(Some("sec_touchpad"), true, false));
    assert!(!exclusive_touch_allowed(Some("sec_touchscreen"), false, false));
    assert!(!exclusive_touch_allowed(Some("sec_touchscreen"), true, true));
    assert!(!exclusive_touch_allowed(None, true, false));
}

#[test]
fn fold4_cover_panel_and_hinge() {
    // The cover panel is taken only beside the native panel; the S24 Ultra rules above are unchanged.
    assert!(accept_cover_touch(Some("sec_touchscreen2"), true, true));
    assert!(!accept_cover_touch(Some("sec_touchscreen2"), true, false));
    assert!(!accept_cover_touch(Some("sec_touchscreen2"), false, true));
    assert!(!accept_cover_touch(Some("sec_touchscreen"), true, true));
    assert!(!accept_cover_touch(Some("HUAWEI Band 11-F88"), true, true));
    assert!(!accept_cover_touch(None, true, true));
    assert!(!accept_touch(Some("sec_touchscreen2"), true, false, true)); // as before: not the primary panel
    assert!(source_active(false, true, false));
    assert!(!source_active(false, true, true));
    assert!(source_active(true, true, true));
    assert!(!source_active(true, true, false));
    // Side-key devices (power, volume / return chord) stay active regardless of fold state.
    assert!(source_active(false, false, false));
    assert!(source_active(true, false, false));
    assert!(is_lid_device(Some("flip"), true));
    assert!(!is_lid_device(Some("flip"), false));
    assert!(!is_lid_device(Some("gpio-keys"), true));
    // The cover panel's range onto the inner panel's: ends, middle, clamped, and a bad range left as read.
    let r = Remap { x: ((0, 903), (0, 1811)), y: ((0, 2315), (0, 2175)) };
    assert_eq!((r.apply(ABS_MT_POSITION_X, 0), r.apply(ABS_MT_POSITION_X, 903)), (0, 1811));
    assert_eq!(r.apply(ABS_MT_POSITION_Y, 2315), 2175);
    assert_eq!(r.apply(ABS_MT_POSITION_X, 5000), 1811);
    assert_eq!(r.apply(ABS_MT_POSITION_X, -4), 0);
    assert_eq!(r.apply(ABS_MT_TRACKING_ID, 7), 7);
    assert_eq!(Remap { x: ((5, 5), (0, 9)), y: ((0, 1), (0, 1)) }.apply(ABS_MT_POSITION_X, 5), 5);
    // A source with a remap scales what it sends; one finger down and a hinge move lifts it, once.
    let mut g = Guest::new(47);
    let (hz, counter, now) = (19_200_000u64, 1_000_000_000u64, 100_000_000_000i64);
    let mut s = Source::new(g.dev.clone(), "touch", true);
    s.read_state = Some(fake_read_state);
    s.remap = Some(Remap { x: ((0, 100), (0, 1000)), y: ((0, 100), (0, 2000)) });
    let t = now - 1_000_000;
    s.feed(
        &[ev(t, 3, 0x39, 3), ev(t, 3, 0x35, 50), ev(t, 3, 0x36, 10), ev(t, 1, 0x14a, 1), ev(t, 0, 0, 0)],
        now,
        counter,
        hz,
    );
    let got = g.take();
    assert!(got[1].1 == 0x35 && got[1].2 == 500 && got[2].1 == 0x36 && got[2].2 == 200, "{got:?}");
    assert!(s.lift_all(now, counter, hz));
    let got = g.take();
    assert!(
        got[0] == (3, 0x2f, 0) && got[1] == (3, 0x39, -1) && got[2] == (1, 0x14a, 0) && got.last() == Some(&(0, 0, 0)),
        "{got:?}"
    );
    assert_eq!(s.sent_id[0], -1);
    assert!(!s.lift_all(now, counter, hz)); // nothing down: nothing sent
}

#[test]
fn the_grab_lines_and_one_release() {
    assert_eq!(
        grabbed_line(false),
        "input: touch-exclusive: sec_touchscreen grabbed for the bench preview; Android input hidden until release"
    );
    assert_eq!(
        grabbed_line(true),
        "input: touch-exclusive: sec_touchscreen grabbed (session-mode=takeover; the side keys are read, never grabbed); Android input hidden until release"
    );
    // The release runs once, whichever of stop() and the devices' drop comes first: a descriptor that is no evdev device
    // (the release fails and says so), then nothing more; a stop with no reader changes nothing.
    let (a, b) = xh_core::fd::socket_pair(libc::SOCK_SEQPACKET).expect("a socket pair");
    EXCLUSIVE.store(a.as_raw_fd(), Ordering::Release);
    EXCLUSIVE_COVER.store(b.as_raw_fd(), Ordering::Release);
    drop(Devices { sources: Vec::new(), pen: None, lid: None, lid_closed: false, cover_active: false });
    assert_eq!(EXCLUSIVE.load(Ordering::Acquire), -1);
    assert_eq!(EXCLUSIVE_COVER.load(Ordering::Acquire), -1);
    release_exclusive();
    stop();
    assert_eq!(EXCLUSIVE.load(Ordering::Acquire), -1);
    assert_eq!(EXCLUSIVE_COVER.load(Ordering::Acquire), -1);
}

#[test]
fn filter() {
    let mut g = Guest::new(45);
    let (hz, counter, now) = (19_200_000u64, 1_000_000_000u64, 100_000_000_000i64);
    let mut s = Source::new(g.dev.clone(), "touch", true);
    s.read_state = Some(fake_read_state);
    // A touch-down, read 2 ms after its scan: the frame and then its scan time, 38400 ticks before the counter now.
    let t = now - 2_000_000;
    let down = [
        ev(t, 3, 0x2f, 0),
        ev(t, 3, 0x39, 5),
        ev(t, 3, 0x35, 700),
        ev(t, 3, 0x36, 1500),
        ev(t, 1, 0x14a, 1),
        ev(t, 4, 5, 77),
        ev(t, 0, 0, 0),
    ];
    s.feed(&down, now, counter, hz);
    let got = g.take();
    assert_eq!(got.len(), 7);
    assert!(got[0].1 == 0x2f && got[1].1 == 0x39 && got[1].2 == 5 && got[2].2 == 700 && got[3].2 == 1500);
    assert_eq!(got[4], (1, 0x14a, 1)); // the device's own MSC is not passed on
    assert!(got[5].0 == 4 && got[5].1 == 5 && got[5].2 as u32 == (counter - 38400) as u32 && got[6] == (0, 0, 0));
    assert!(s.timing.frames == 1 && s.timing.began == 1 && s.sent_id[0] == 5 && s.timing.read_min_ns == 2_000_000);
    // A move 8 ms later: only what changed.
    s.feed(&[ev(now + 6_000_000, 3, 0x35, 710), ev(now + 6_000_000, 0, 0, 0)], now + 6_500_000, counter, hz);
    let got = g.take();
    assert!(got.len() == 3 && got[0].2 == 710 && got[1].0 == 4 && got[2].0 == 0);
    assert!(s.timing.frames == 2 && s.timing.gap_min_ns == 8_000_000);
    // Dropped events: the rest of that frame is ignored, the state is read again. Slot 0's finger lifted in the drop,
    // slot 1 holds a new one: a frame of the lift (the gesture ends there), then a frame with the new contact.
    let mut st = State::default();
    (st.id[1], st.x[1], st.y[1], st.slot) = (9, 100, 200, 1);
    FAKE.with(|f| f.set(st));
    s.feed(
        &[ev(now, 0, 3, 0), ev(now, 3, 0x35, 720), ev(now, 3, 0x39, -1), ev(now, 0, 0, 0)],
        now + 20_000_000,
        counter,
        hz,
    );
    let got = g.take();
    assert_eq!(got.len(), 5 + 8);
    assert!(
        got[0] == (3, 0x2f, 0) && got[1] == (3, 0x39, -1) && got[2] == (1, 0x14a, 0) && got[3].0 == 4 && got[4].0 == 0
    );
    assert!(got[5] == (3, 0x2f, 1) && got[6] == (3, 0x39, 9) && got[7].2 == 100 && got[8].2 == 200);
    assert!(got[9] == (3, 0x2f, 1) && got[10] == (1, 0x14a, 1) && got[11].0 == 4 && got[12].0 == 0);
    assert!(
        s.drops == 1
            && !s.dropping
            && s.sent_id[0] == -1
            && s.sent_id[1] == 9
            && s.timing.frames == 1
            && s.timing.began == 1
    );
    // The lift: the gesture is logged and the counts start again; a frame with nothing down is no gesture.
    let lift = [
        ev(now + 30_000_000, 3, 0x39, -1),
        ev(now + 30_000_000, 1, 0x14a, 0),
        ev(now + 30_000_000, 0, 0, 0),
        ev(now + 40_000_000, 1, 0x14a, 0),
        ev(now + 40_000_000, 0, 0, 0),
    ];
    s.feed(&lift, now + 41_000_000, counter, hz);
    let got = g.take();
    assert!(got.len() == 4 + 3 && got[0] == (3, 0x39, -1) && s.timing.frames == 0 && s.sent_id[1] == -1);
    // A touch-down on a still screen (no guest frame for 120 ms) is timed to the next frame shown.
    frame_shown();
    std::thread::sleep(std::time::Duration::from_millis(120));
    let real = monotonic_ns();
    s.feed(&[ev(real, 3, 0x39, 11), ev(real, 3, 0x35, 5), ev(real, 0, 0, 0)], real, counter, hz);
    assert!(s.timing.still && s.timing.frames == 1);
    frame_shown();
    s.feed(&[ev(real + 1, 3, 0x39, -1), ev(real + 1, 0, 0, 0)], real + 2, counter, hz);
    assert_eq!(s.timing.frames, 0);
    g.take();
    // A key device: the side keys pass, other keys and touch codes do not; after a drop the keys are read again.
    let mut k = Source::new(g.dev.clone(), "keys", false);
    k.read_state = Some(fake_read_state);
    POWER_PRESSES.store(0, Ordering::Relaxed);
    set_power_key(Some(count_power_press)); // the brightness bridge's touch wake
    k.feed(
        &[ev(now, 1, 116, 1), ev(now, 1, 30, 1), ev(now, 3, 0x35, 3), ev(now, 1, 172, 1), ev(now, 0, 0, 0)],
        now,
        counter,
        hz,
    );
    assert_eq!(POWER_PRESSES.load(Ordering::Relaxed), 1); // the press, not the release below
    let got = g.take();
    assert!(got.len() == 3 && got[0] == (1, 116, 1) && got[1].1 == 172 && got[2].0 == 0 && k.sent_keys == 4);
    FAKE.with(|f| f.set(State { keys: 2, ..State::default() })); // power up, volume up down: both changed
    k.feed(&[ev(now, 0, 3, 0), ev(now, 1, 116, 0), ev(now, 0, 0, 0)], now, counter, hz);
    let got = g.take();
    assert!(got.len() == 3 && got[0] == (1, 115, 1) && got[1] == (1, 116, 0) && got[2].0 == 0 && k.sent_keys == 2);
    assert_eq!(POWER_PRESSES.load(Ordering::Relaxed), 1); // a release (and a resync) is no press
    set_power_key(None);
}

#[test]
fn power_key_autorepeat_dropped() {
    let mut g = Guest::new(46);
    let (hz, counter, now) = (19_200_000u64, 1_000_000_000u64, 100_000_000_000i64);
    let mut k = Source::new(g.dev.clone(), "keys", false);
    POWER_PRESSES.store(0, Ordering::Relaxed);
    set_power_key(Some(count_power_press));
    k.feed(
        &[
            ev(now, EV_KEY, KEY_POWER, 1),
            ev(now, EV_SYN, SYN_REPORT, 0),
            ev(now + 10_000_000, EV_KEY, KEY_POWER, 2),
            ev(now + 10_000_000, EV_SYN, SYN_REPORT, 0),
            ev(now + 20_000_000, EV_KEY, KEY_POWER, 2),
            ev(now + 20_000_000, EV_SYN, SYN_REPORT, 0),
            ev(now + 30_000_000, EV_KEY, KEY_POWER, 0),
            ev(now + 30_000_000, EV_SYN, SYN_REPORT, 0),
        ],
        now + 30_000_000,
        counter,
        hz,
    );
    assert_eq!(POWER_PRESSES.load(Ordering::Relaxed), 1);
    assert_eq!(k.sent_keys, 0);
    let got = g.take();
    assert!(!got.contains(&(EV_KEY, KEY_POWER, 2)), "power autorepeat must be dropped: {got:?}");
    let keys: Vec<_> = got.iter().copied().filter(|e| e.0 == EV_KEY).collect();
    assert_eq!(keys, vec![(EV_KEY, KEY_POWER, 1), (EV_KEY, KEY_POWER, 0)]);
    // Volume key autorepeat continues to pass unchanged.
    k.feed(
        &[ev(now + 40_000_000, EV_KEY, KEY_VOLUMEUP, 2), ev(now + 40_000_000, EV_SYN, SYN_REPORT, 0)],
        now,
        counter,
        hz,
    );
    let got = g.take();
    assert!(got.contains(&(EV_KEY, KEY_VOLUMEUP, 2)), "volume autorepeat stays forwarded: {got:?}");
    set_power_key(None);
}

#[test]
fn touch_log_reports_merged_counter() {
    testing::install();
    let ram = GuestRam::new(1 << 20);
    let dev = virtio_input::create(0, 47).unwrap();
    // Guest has no posted buffers yet, so queued motion reports coalesce while keeping the swipe-start sample.
    let _d = Driver::up(dev.clone() as Arc<dyn MmioDevice>, 0, 2, 16, ram.pa(0x10000)).unwrap();
    let (hz, counter, now) = (19_200_000u64, 1_000_000_000u64, 100_000_000_000i64);
    let mut s = Source::new(dev.clone(), "touch", true);
    let ((), lines) = xh_core::log::capture(|| {
        s.feed(
            &[
                ev(now, EV_ABS, ABS_MT_TRACKING_ID, 7),
                ev(now, EV_ABS, ABS_MT_POSITION_X, 100),
                ev(now, EV_ABS, ABS_MT_POSITION_Y, 200),
                ev(now, EV_KEY, BTN_TOUCH, 1),
                ev(now, EV_SYN, SYN_REPORT, 0),
                // First motion (preserved for edge-swipe start)
                ev(now + 8_000_000, EV_ABS, ABS_MT_POSITION_X, 110),
                ev(now + 8_000_000, EV_ABS, ABS_MT_POSITION_Y, 205),
                ev(now + 8_000_000, EV_SYN, SYN_REPORT, 0),
                // Three subsequent motion reports: 120 and 130 coalesce into 140 (2 merged)
                ev(now + 16_000_000, EV_ABS, ABS_MT_POSITION_X, 120),
                ev(now + 16_000_000, EV_ABS, ABS_MT_POSITION_Y, 210),
                ev(now + 16_000_000, EV_SYN, SYN_REPORT, 0),
                ev(now + 24_000_000, EV_ABS, ABS_MT_POSITION_X, 130),
                ev(now + 24_000_000, EV_ABS, ABS_MT_POSITION_Y, 215),
                ev(now + 24_000_000, EV_SYN, SYN_REPORT, 0),
                ev(now + 32_000_000, EV_ABS, ABS_MT_POSITION_X, 140),
                ev(now + 32_000_000, EV_ABS, ABS_MT_POSITION_Y, 220),
                ev(now + 32_000_000, EV_SYN, SYN_REPORT, 0),
                // Lift
                ev(now + 40_000_000, EV_ABS, ABS_MT_TRACKING_ID, -1),
                ev(now + 40_000_000, EV_KEY, BTN_TOUCH, 0),
                ev(now + 40_000_000, EV_SYN, SYN_REPORT, 0),
            ],
            now + 40_500_000,
            counter,
            hz,
        );
    });
    assert!(
        lines.iter().any(|(_, l)| l.starts_with("input: touch: 6 frames") && l.contains("; merged 2")),
        "expected input: touch: line with merged 2, got: {lines:?}"
    );
}

#[test]
fn input_poll_unwatches_disconnected_fd_and_keeps_live_source() {
    use std::os::fd::AsRawFd;

    let stop = stop_event().expect("stop eventfd");
    let (dead_r, dead_w) = xh_core::fd::pipe(libc::O_CLOEXEC | libc::O_NONBLOCK).expect("dead pipe");
    let (live_r, live_w) = xh_core::fd::pipe(libc::O_CLOEXEC | libc::O_NONBLOCK).expect("live pipe");
    let dead_raw = dead_r.as_raw_fd();
    let live_raw = live_r.as_raw_fd();
    drop(dead_w);

    let mut fds = [
        libc::pollfd { fd: stop.as_raw_fd(), events: libc::POLLIN, revents: 0 },
        libc::pollfd { fd: dead_raw, events: libc::POLLIN, revents: 0 },
        libc::pollfd { fd: live_raw, events: libc::POLLIN, revents: 0 },
    ];
    let (res, lines) = xh_core::log::capture(|| poll_input(&mut fds, -1));
    assert_eq!(res.expect("poll_input"), PollInput::Continue);
    assert_eq!(fds[1].fd, -1);
    assert_eq!(fds[1].revents, 0);
    assert_eq!(fds[2].fd, live_raw);
    assert!(
        lines.iter().any(|(_, l)| {
            l == &format!("input: event descriptor {dead_raw} disconnected; no longer watched in this session")
        }),
        "expected disconnect log for fd {dead_raw}, got: {lines:?}"
    );

    // Unwatched disconnected fd is ignored on subsequent polls while the live source continues delivering POLLIN.
    assert_eq!(poll_input(&mut fds, 0).expect("idle poll"), PollInput::Continue);
    assert_eq!(fds[1].fd, -1);
    assert_eq!(fds[2].revents, 0);

    let byte = 0x5au8;
    // SAFETY: writing one byte into our own live pipe write descriptor.
    assert_eq!(unsafe { libc::write(live_w.as_raw_fd(), (&byte as *const u8).cast(), 1) }, 1);
    assert_eq!(poll_input(&mut fds, -1).expect("live poll"), PollInput::Continue);
    assert_eq!(fds[1].fd, -1);
    assert_ne!(fds[2].revents & libc::POLLIN, 0);
    drop(dead_r);
    drop(live_w);
    drop(live_r);
}

#[test]
fn input_stop_wakes_indefinite_poll_with_no_events() {
    use std::os::fd::AsRawFd;
    use std::time::Duration;

    let stop = Arc::new(stop_event().expect("stop eventfd"));
    let (idle_r, _idle_w) = xh_core::fd::pipe(libc::O_CLOEXEC | libc::O_NONBLOCK).expect("idle pipe");
    let stop_worker = Arc::clone(&stop);
    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let handle = std::thread::spawn(move || {
        let mut fds = [
            libc::pollfd { fd: stop_worker.as_raw_fd(), events: libc::POLLIN, revents: 0 },
            libc::pollfd { fd: idle_r.as_raw_fd(), events: libc::POLLIN, revents: 0 },
        ];
        ready_tx.send(()).expect("signal ready");
        let res = poll_input(&mut fds, -1).expect("indefinite poll");
        let _ = done_tx.send((res, fds[0].revents, fds[1].revents));
    });
    ready_rx.recv().expect("worker ready");
    std::thread::yield_now();
    signal_stop(&stop).expect("signal_stop");
    let (res, stop_revents, idle_revents) = done_rx.recv_timeout(Duration::from_secs(2)).expect("poll woke on stop");
    assert_eq!(res, PollInput::Stop);
    assert_ne!(stop_revents & libc::POLLIN, 0);
    assert_eq!(idle_revents, 0);
    handle.join().expect("join worker");
}
