//! The real-time sender thread (workstream: real-time).
//!
//! Port of `_Sender._run` in `legacy/python/winpods/raop_live.py`, adapted to the
//! event-driven ring: loop { drain every complete 352-frame packet (with the
//! trim-after-stall branch); stall check; `wait_any([stop, ring_event,
//! hires_timer(4 ms)])` }. Silence only when the ring has had no writes for
//! `max(slack, 40 ms)` AND the timeline has run `slack` ahead, where
//! `slack = clamp(latency − render − 5, 5, 250)` ms; silence fills up to the
//! timeline (max 16 packets per wake); the partial packet a sound ends with (fewer
//! than 352 frames left in the ring once capture is quiet) goes out first, padded
//! with zeros in its own slot, so it is neither lost nor prepended to the next
//! sound; after a stall, trim ring content above packet + 30 ms, up to the silence
//! debt (which includes that padding). After every packet of captured audio the
//! [servo](crate::servo) compares the sent head with the timeline and sets the
//! capture's rate ratio in the ring, so the audio keeps pace with the receiver's clock
//! (it holds while silence is sent). MMCSS "Pro Audio"; no allocation, logging or
//! contended locks in the loop. Optional diagnostic `drop_every`: skip the socket
//! send of every Nth packet (still stored in the backlog).
//!
//! The timeline is the stream's fixed master-clock mapping ([`crate::timeline`]), read
//! at the master's current time (the followed PTP clock, or `mono_ns` with NTP).
//!
//! Why the thresholds: Windows loopback capture delivers in bursts with gaps of up
//! to ~22 ms. Those gaps are ridden out by the receiver's buffer (latency minus its
//! render time), so silence is only inserted once Windows has really stopped
//! producing audio; it keeps the RTP timeline continuous. Audio that piles up during
//! a capture hiccup would add the hiccup to the latency for good, so as much of it
//! as was padded with silence is dropped when capture resumes.
//!
//! Audio can also fall behind the timeline while capture keeps delivering. When the
//! whole PC stops for a moment (Windows writing a live kernel dump halts everything
//! for most of a second), the receiver's clock runs on, the audio of that time is
//! never captured, and afterwards capture and sender carry on as if nothing had
//! happened, most of a second late. The receiver discards late audio and the servo
//! regains a millisecond per second at best, so the sender jumps instead
//! ([`TrailWatch`]): once the audio has trailed by `resync` (what the receiver's
//! buffer can hide, at least 100 ms) for 200 ms without a break, the gap is filled
//! with silence as after a stall, and no audio goes out until the silence has reached
//! the timeline. That decision reads the timeline at the lowest clock offset of the
//! last ten seconds: the PTP estimate at times reads tens of milliseconds high for a
//! few seconds (one badly stamped Sync stays the maximum of its 4 s window), which
//! must not cost a jump. More than ten seconds behind (the PC slept, or the master's
//! clock was replaced), the sender ends the stream and the engine reconnects.

use std::net::UdpSocket;
use std::sync::atomic::Ordering;
use std::time::Duration;

use winpods_rt::{Frame, HiResTimer, RingConsumer, RingShared, mono_ns, wait_any};

use crate::alac::{encode_alac_packet, encode_pcm_packet};
use crate::control::AnchorClock;
use crate::packet::{AudioCipher, MAX_PACKET_BYTES, rtp_header};
use crate::runtime::Shared;
use crate::servo::RateServo;
use crate::timeline::Timeline;
use crate::types::{
    ALAC_FRAME_BYTES, Codec, DEFAULT_RENDER_MS, FRAMES_PER_PACKET, PCM_FRAME_BYTES, SAMPLE_RATE,
};

/// Silence packets sent per wake-up while catching up with the timeline.
pub const MAX_SILENCE_BURST: usize = 16;
/// Never trim more than 1 s of late audio after a stall.
pub const MAX_DEBT_FRAMES: usize = SAMPLE_RATE as usize;
/// Network allowance before a missing packet would be late.
pub const SAFETY_MS: i64 = 5;
/// Windows loopback delivers in bursts with gaps of ~10–25 ms.
pub const MIN_STALL_MS: u32 = 40;
/// Ring content beyond this (after a stall) is piled-up late audio.
pub const NORMAL_BACKLOG_MS: usize = 30;
/// Longest the sender sleeps without new audio before re-checking for a stall.
pub const POLL_INTERVAL: Duration = Duration::from_millis(4);
/// The sender gives up after this many failed socket sends (like the Python sender).
pub const MAX_SEND_ERRORS: u64 = 50;
/// Audio trailing the timeline by less than this is never closed with a jump, however
/// short the latency: capture bursts and clock noise stay far below it.
pub const RESYNC_MIN_MS: i64 = 100;
/// How long the audio must trail without a break before the jump.
pub const RESYNC_HOLD: Duration = Duration::from_millis(200);
/// Audio trailing by more than this (frames) ends the stream.
pub const MAX_BEHIND_FRAMES: f64 = 10.0 * SAMPLE_RATE as f64;
/// Seconds of clock offsets [`OffsetFloor`] looks back over (the current one included).
pub const FLOOR_WINDOW_S: usize = 10;

/// When silence is inserted and how much late audio is trimmed, derived from the
/// stream latency and the receiver's render time.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StallPolicy {
    /// `clamp(latency − render − 5, 5, 250)` ms: how far the timeline may run ahead
    /// of the sent audio before silence is due.
    pub slack_ms: u32,
    /// `slack_ms` in frames (fractional, as in Python).
    pub slack_frames: f64,
    /// `max(slack_ms, 40)` ms without capture writes before silence is due, in ns.
    pub stall_ns: u64,
    /// One packet plus 30 ms, in frames: ring content kept after a stall.
    pub normal_backlog_frames: usize,
    /// `max(latency − render − 5, 100)` ms in frames: audio that trails the timeline
    /// by this much while capture is delivering is late at the receiver and too far
    /// off for the servo; the gap is closed with silence instead.
    pub resync_frames: f64,
}

impl StallPolicy {
    /// `render_ms` of `None` or 0 means the receiver did not report one (70 ms).
    pub fn new(latency_ms: u32, render_ms: Option<u32>) -> Self {
        let render_ms = render_ms.filter(|&r| r > 0).unwrap_or(DEFAULT_RENDER_MS);
        let slack = (i64::from(latency_ms) - i64::from(render_ms) - SAFETY_MS).clamp(5, 250);
        let slack_ms = slack as u32;
        let resync_ms =
            (i64::from(latency_ms) - i64::from(render_ms) - SAFETY_MS).max(RESYNC_MIN_MS);
        Self {
            slack_ms,
            slack_frames: f64::from(slack_ms * SAMPLE_RATE) / 1000.0,
            stall_ns: u64::from(slack_ms.max(MIN_STALL_MS)) * 1_000_000,
            normal_backlog_frames: FRAMES_PER_PACKET
                + NORMAL_BACKLOG_MS * SAMPLE_RATE as usize / 1000,
            resync_frames: resync_ms as f64 * f64::from(SAMPLE_RATE) / 1000.0,
        }
    }
}

/// The lowest offset of the master clock from `rt::mono_ns()` (master − local, ns)
/// seen in the last [`FLOOR_WINDOW_S`] seconds.
///
/// The followed PTP clock's offset is the largest `T1 − t2` of a 4 s window, so one
/// Sync the master stamped late lifts it (77 ms at worst in eleven days with a
/// HomePod) until that sample leaves the window, 4–6 s later; the timeline then reads
/// that much too far ahead. The lowest reading of a longer window does not follow
/// such an excursion, and it follows a drop at once, so it never puts the timeline
/// further ahead than the current estimate does.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct OffsetFloor {
    /// Lowest offset of each second; `i64::MAX` = no reading that second.
    slots: [i64; FLOOR_WINDOW_S],
    /// The second (of `rt::mono_ns()`) of the newest reading.
    newest: u64,
}

impl OffsetFloor {
    pub(crate) const fn new() -> Self {
        Self {
            slots: [i64::MAX; FLOOR_WINDOW_S],
            newest: 0,
        }
    }

    /// Add the reading `offset_ns` taken at `t_ns`; returns the lowest of the window
    /// (never above `offset_ns`). Readings older than the window are forgotten, all
    /// of them after a gap that long (the PC slept).
    pub(crate) fn update(&mut self, t_ns: u64, offset_ns: i64) -> i64 {
        let n = FLOOR_WINDOW_S as u64;
        let second = t_ns / 1_000_000_000;
        if second > self.newest {
            for k in 1..=(second - self.newest).min(n) {
                self.slots[((self.newest + k) % n) as usize] = i64::MAX;
            }
            self.newest = second;
        }
        let slot = &mut self.slots[(second % n) as usize];
        *slot = (*slot).min(offset_ns);
        self.slots.iter().copied().fold(offset_ns, i64::min)
    }
}

/// What a loop pass does about audio that trails the timeline.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Trail {
    /// On the timeline, or near enough for the receiver's buffer and the servo.
    Fine,
    /// Too far behind for too long: fill the gap with silence now.
    Resync,
    /// So far behind (frames) that the stream is not worth continuing.
    Lost(f64),
}

/// Watches how far the sent audio trails the timeline (see the module docs).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct TrailWatch {
    floor: OffsetFloor,
    /// `rt::mono_ns()` since when the audio has trailed by the resync distance.
    since: Option<u64>,
}

impl TrailWatch {
    pub(crate) const fn new() -> Self {
        Self {
            floor: OffsetFloor::new(),
            since: None,
        }
    }

    /// One loop pass at `rt::mono_ns()` value `now_ns`, where the master clock reads
    /// `master_ns` and `rtptime` is the head of everything sent. `in_stall`: silence
    /// is already being filled up to the timeline.
    pub(crate) fn check(
        &mut self,
        now_ns: u64,
        master_ns: u64,
        timeline: &Timeline,
        rtptime: u64,
        in_stall: bool,
        resync_frames: f64,
    ) -> Trail {
        let floor = self
            .floor
            .update(now_ns, master_ns.wrapping_sub(now_ns) as i64);
        let behind = timeline.head_at(now_ns.wrapping_add(floor as u64)) - rtptime as f64;
        if behind > MAX_BEHIND_FRAMES {
            return Trail::Lost(behind);
        }
        if in_stall || behind < resync_frames {
            self.since = None;
            return Trail::Fine;
        }
        let since = *self.since.get_or_insert(now_ns);
        if now_ns.saturating_sub(since) < RESYNC_HOLD.as_nanos() as u64 {
            return Trail::Fine;
        }
        self.since = None;
        Trail::Resync
    }
}

/// Everything the sender needs from the negotiated stream.
pub(crate) struct SenderConfig {
    pub(crate) codec: Codec,
    pub(crate) ssrc: u32,
    pub(crate) first_seq: u16,
    pub(crate) first_ts: u64,
    pub(crate) shk: [u8; 32],
    pub(crate) policy: StallPolicy,
    /// 0 = off.
    pub(crate) drop_every: u32,
}

/// Sender state; lives on the sender thread.
pub(crate) struct Sender {
    socket: UdpSocket,
    cipher: AudioCipher,
    codec: Codec,
    ssrc: u32,
    seq: u16,
    /// Unwrapped RTP time of the next packet (= head of everything sent so far).
    rtptime: u64,
    first: bool,
    /// The stream's timeline (starts at the first timestamp) and the clock it runs on.
    timeline: Timeline,
    clock: AnchorClock,
    servo: RateServo,
    watch: TrailWatch,
    policy: StallPolicy,
    drop_every: u64,
    built: u64,
    send_errors: u64,
}

impl Sender {
    /// `timeline` must start at the stream's first timestamp; `clock` gives the
    /// master time it runs on.
    pub(crate) fn new(
        socket: UdpSocket,
        config: &SenderConfig,
        timeline: Timeline,
        clock: AnchorClock,
    ) -> Self {
        Self {
            socket,
            cipher: AudioCipher::new(&config.shk),
            codec: config.codec,
            ssrc: config.ssrc,
            seq: config.first_seq,
            rtptime: config.first_ts,
            first: true,
            timeline,
            clock,
            servo: RateServo::new(1.0),
            watch: TrailWatch::new(),
            policy: config.policy,
            drop_every: u64::from(config.drop_every),
            built: 0,
            send_errors: 0,
        }
    }

    /// The timeline's head at `rt::mono_ns()` value `t_ns` (`None` while the PTP
    /// master has no offset estimate).
    fn target(&self, t_ns: u64) -> Option<f64> {
        self.clock
            .master_ns(t_ns)
            .map(|master| self.timeline.head_at(master))
    }

    /// After a packet of captured audio: steer the capture rate by how far the sent
    /// head is ahead of the timeline (see [`crate::servo`]).
    fn steer(&mut self, ring: &RingShared, shared: &Shared) {
        let now = mono_ns();
        let Some(target) = self.target(now) else {
            return;
        };
        let ahead = self.rtptime as f64 - target;
        if -ahead >= self.policy.resync_frames {
            // Too far behind for the rate to close: the loop jumps instead (or the
            // clock estimate is off for a moment). Keep what was learned.
            self.servo.hold();
            return;
        }
        let ratio = self.servo.update(now, ahead);
        ring.set_rate_ratio(ratio);
        shared
            .stats
            .rate_adjust_ppb
            .store(((ratio - 1.0) * 1e9).round() as i64, Ordering::Relaxed);
    }

    /// Encode, seal, send (unless withheld), store and account for one packet.
    fn send(&mut self, frames: &[Frame; FRAMES_PER_PACKET], shared: &Shared) -> Result<(), String> {
        let header = rtp_header(self.first, self.seq, self.rtptime, self.ssrc);
        let mut alac = [0u8; ALAC_FRAME_BYTES];
        let mut pcm = [0u8; PCM_FRAME_BYTES];
        let payload: &[u8] = match self.codec {
            Codec::Alac => {
                let len = encode_alac_packet(frames, &mut alac);
                &alac[..len]
            }
            Codec::Pcm => {
                let len = encode_pcm_packet(frames, &mut pcm);
                &pcm[..len]
            }
        };
        let mut packet = [0u8; MAX_PACKET_BYTES];
        let len = self
            .cipher
            .seal(&header, payload, &mut packet)
            .map_err(|e| format!("sender failed: {e}"))?;
        let packet = &packet[..len];
        self.first = false;
        self.built += 1;

        let stats = &shared.stats;
        if self.drop_every != 0 && self.built.is_multiple_of(self.drop_every) {
            stats.withheld.fetch_add(1, Ordering::Relaxed);
        } else if let Err(e) = self.socket.send(packet) {
            self.send_errors += 1;
            stats.send_errors.fetch_add(1, Ordering::Relaxed);
            if self.send_errors > MAX_SEND_ERRORS {
                return Err(format!("sender failed: too many send errors ({e})"));
            }
        }
        shared.backlog.store(self.seq, packet);
        self.seq = self.seq.wrapping_add(1);
        self.rtptime += FRAMES_PER_PACKET as u64;
        stats.packets.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    /// The sender loop; returns when `shared.stop` is set, or with the reason the
    /// stream cannot continue.
    pub(crate) fn run(
        &mut self,
        consumer: &mut RingConsumer,
        shared: &Shared,
        timer: &HiResTimer,
    ) -> Result<(), String> {
        let ring = consumer.shared().clone();
        let handles = [
            shared.sender_wake.handle(),
            ring.event_handle(),
            timer.handle(),
        ];
        let policy = self.policy;
        let silence = [[0i16; 2]; FRAMES_PER_PACKET];
        let mut frames = [[0i16; 2]; FRAMES_PER_PACKET];
        let mut in_stall = false;
        // In a stall whose silence has not reached the timeline yet.
        let mut catching_up = false;
        let mut debt = 0usize; // frames of silence inserted during the current stall
        let stats = &shared.stats;
        // Start from what the previous stream on this ring learned about the clocks.
        self.servo = RateServo::new(ring.rate_ratio());

        loop {
            if shared.stop.load(Ordering::Acquire) {
                return Ok(());
            }

            // Send every complete packet the capture has committed; not while silence
            // is still closing a gap, where the audio would be as late as the gap.
            while !catching_up && consumer.pop_exact(&mut frames) {
                if in_stall {
                    in_stall = false;
                    let excess = consumer
                        .available()
                        .saturating_sub(policy.normal_backlog_frames);
                    if debt > 0 && excess > 0 {
                        let trimmed = consumer.discard(debt.min(excess));
                        stats
                            .frames_trimmed
                            .fetch_add(trimmed as u64, Ordering::Relaxed);
                    }
                    debt = 0;
                }
                self.send(&frames, shared)?;
                self.steer(&ring, shared);
                if shared.stop.load(Ordering::Relaxed) {
                    return Ok(());
                }
            }
            stats
                .ring_frames
                .store(consumer.available() as u64, Ordering::Relaxed);

            // Not enough audio for a packet: has Windows stopped playing? (Without a
            // master time there is no timeline to fill; the control thread ends the
            // stream if that lasts.)
            let now = mono_ns();
            let master = self.clock.master_ns(now);
            let target = master.map_or(f64::NEG_INFINITY, |m| self.timeline.head_at(m));
            let last_write = ring.last_write_ns();
            let quiet = if last_write == 0 {
                u64::MAX
            } else {
                now.saturating_sub(last_write)
            };
            let capture_quiet = quiet >= policy.stall_ns;
            if !in_stall && capture_quiet && target - self.rtptime as f64 >= policy.slack_frames {
                in_stall = true;
                stats.stalls.fetch_add(1, Ordering::Relaxed);
                self.servo.hold();
            }
            // Capture is delivering, but the audio trails the timeline (the PC stood
            // still for a moment): jump back onto it, or give the stream up.
            if let Some(master) = master {
                let resync = policy.resync_frames;
                match self
                    .watch
                    .check(now, master, &self.timeline, self.rtptime, in_stall, resync)
                {
                    Trail::Fine => {}
                    Trail::Resync => {
                        in_stall = true;
                        stats.resyncs.fetch_add(1, Ordering::Relaxed);
                        self.servo.hold();
                    }
                    Trail::Lost(behind) => {
                        return Err(format!(
                            "sender failed: the audio fell {:.0} s behind the speaker's clock",
                            behind / f64::from(SAMPLE_RATE)
                        ));
                    }
                }
            }
            if in_stall {
                // The sound ended part-way through a packet (or a short write came in
                // during the stall): send the rest now, zero-padded in its own slot,
                // instead of holding it back until the next sound. The zeros count as
                // inserted silence. A write after the quiet check (`last_write` moved)
                // cancels this: those frames may be the start of a new sound.
                let remainder = consumer.available();
                if capture_quiet
                    && (1..FRAMES_PER_PACKET).contains(&remainder)
                    && ring.last_write_ns() == last_write
                    && consumer.pop_exact(&mut frames[..remainder])
                {
                    frames[remainder..].fill([0, 0]);
                    self.send(&frames, shared)?;
                    debt = (debt + FRAMES_PER_PACKET - remainder).min(MAX_DEBT_FRAMES);
                }
                let mut burst = 0;
                while (self.rtptime + FRAMES_PER_PACKET as u64) as f64 <= target
                    && burst < MAX_SILENCE_BURST
                {
                    self.send(&silence, shared)?;
                    stats.silence_packets.fetch_add(1, Ordering::Relaxed);
                    debt = (debt + FRAMES_PER_PACKET).min(MAX_DEBT_FRAMES);
                    burst += 1;
                }
            }
            catching_up = in_stall && (self.rtptime + FRAMES_PER_PACKET as u64) as f64 <= target;

            timer
                .arm(POLL_INTERVAL)
                .map_err(|e| format!("sender failed: timer: {e}"))?;
            // The timer bounds the wait; the timeout is only a safety net.
            wait_any(&handles, Some(Duration::from_millis(100)))
                .map_err(|e| format!("sender failed: wait: {e}"))?;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stall_policy_matches_python() {
        // 100 ms on a HomePod (render 69 ms): slack 26 ms, silence after 40 ms.
        let p = StallPolicy::new(100, Some(69));
        assert_eq!(p.slack_ms, 26);
        assert_eq!(p.slack_frames, 1146.6);
        assert_eq!(p.stall_ns, 40_000_000);
        assert_eq!(p.normal_backlog_frames, 352 + 1323);

        // Unknown render time → 70 ms; latency below render clamps to 5 ms.
        let p = StallPolicy::new(75, None);
        assert_eq!(p.slack_ms, 5);
        assert_eq!(p.stall_ns, 40_000_000);
        assert_eq!(StallPolicy::new(75, Some(0)), p);

        // Long latencies cap the slack at 250 ms (and the stall wait with it).
        let p = StallPolicy::new(2000, Some(69));
        assert_eq!(p.slack_ms, 250);
        assert_eq!(p.slack_frames, 11025.0);
        assert_eq!(p.stall_ns, 250_000_000);

        let p = StallPolicy::new(250, Some(69));
        assert_eq!(p.slack_ms, 176);
        assert_eq!(p.stall_ns, 176_000_000);
    }

    #[test]
    fn the_resync_distance_is_the_receivers_headroom_but_at_least_100_ms() {
        assert_eq!(StallPolicy::new(100, Some(69)).resync_frames, 4410.0);
        assert_eq!(StallPolicy::new(75, None).resync_frames, 4410.0);
        assert_eq!(StallPolicy::new(250, Some(69)).resync_frames, 7761.6);
        // Not capped like the slack: at long latencies the receiver hides more.
        assert_eq!(StallPolicy::new(2000, Some(69)).resync_frames, 84936.6);
    }

    const S: u64 = 1_000_000_000;
    const MS: u64 = 1_000_000;
    /// Master − local, like a PTP master that has been up for a while.
    const OFFSET: u64 = 1_000_000_000_000_000;

    /// Readings every 4 ms from `from_ns` up to (not including) `to_ns`; returns the
    /// floor after each.
    fn readings(floor: &mut OffsetFloor, from_ns: u64, to_ns: u64, offset: i64) -> Vec<i64> {
        (from_ns..to_ns)
            .step_by(4 * MS as usize)
            .map(|t| floor.update(t, offset))
            .collect()
    }

    #[test]
    fn offset_floor_does_not_follow_a_reading_that_is_high_for_a_few_seconds() {
        let base = OFFSET as i64;
        let high = base + 77 * MS as i64;
        let mut floor = OffsetFloor::new();
        assert!(
            readings(&mut floor, 100 * S, 110 * S, base)
                .iter()
                .all(|&f| f == base)
        );
        // One late Sync: the estimate is 77 ms high until it leaves the PTP window.
        let during = readings(&mut floor, 110 * S, 110 * S + 6300 * MS, high);
        assert!(during.iter().all(|&f| f == base), "{during:?}");
        let after = readings(&mut floor, 110 * S + 6300 * MS, 130 * S, base);
        assert!(after.iter().all(|&f| f == base));
    }

    #[test]
    fn offset_floor_follows_a_drop_at_once_and_keeps_it_for_the_window() {
        let base = OFFSET as i64;
        let low = base - 3 * MS as i64;
        let mut floor = OffsetFloor::new();
        readings(&mut floor, 100 * S, 120 * S + 500 * MS, base);
        assert_eq!(floor.update(120 * S + 500 * MS, low), low);
        let kept = readings(&mut floor, 120 * S + 504 * MS, 130 * S, base);
        assert!(kept.iter().all(|&f| f == low));
        // Second 120 has left the ten-second window.
        assert_eq!(floor.update(130 * S, base), base);
    }

    #[test]
    fn offset_floor_takes_a_lasting_rise_once_the_old_readings_are_gone() {
        let base = OFFSET as i64;
        let high = base + 300 * MS as i64;
        let mut floor = OffsetFloor::new();
        readings(&mut floor, 100 * S, 103 * S, base);
        let held = readings(&mut floor, 103 * S, 112 * S, high);
        assert!(held.iter().all(|&f| f == base));
        assert_eq!(floor.update(112 * S, high), high);
    }

    #[test]
    fn offset_floor_forgets_everything_after_a_long_gap() {
        let base = OFFSET as i64;
        let mut floor = OffsetFloor::new();
        readings(&mut floor, 100 * S, 105 * S, base);
        // The PC slept: nothing for eleven seconds.
        assert_eq!(
            floor.update(116 * S, base + 40 * MS as i64),
            base + 40 * MS as i64
        );
        // The very first reading of a stream stands alone, too.
        assert_eq!(OffsetFloor::new().update(500 * MS, base), base);
    }

    /// A stream at 75 ms latency that started at local time `T0`, with a clock offset
    /// of exactly [`OFFSET`].
    struct Rig {
        watch: TrailWatch,
        timeline: Timeline,
        resync_frames: f64,
    }

    const T0: u64 = 100 * S;

    impl Rig {
        fn new() -> Self {
            Self {
                watch: TrailWatch::new(),
                timeline: Timeline::new(T0 + OFFSET, 3308),
                resync_frames: StallPolicy::new(75, Some(69)).resync_frames,
            }
        }

        /// One loop pass `ms` after the stream started: the clock estimate reads
        /// `high_ms` too high, and the sent audio trails the true timeline by
        /// `behind_ms`.
        fn pass(&mut self, ms: u64, high_ms: u64, behind_ms: f64, in_stall: bool) -> Trail {
            let now = T0 + ms * MS;
            let on_time = self.timeline.head_at(now + OFFSET);
            let rtptime = (on_time - behind_ms * 44.1) as u64;
            let master = now + OFFSET + high_ms * MS;
            self.watch.check(
                now,
                master,
                &self.timeline,
                rtptime,
                in_stall,
                self.resync_frames,
            )
        }
    }

    #[test]
    fn audio_near_the_timeline_is_left_alone() {
        let mut rig = Rig::new();
        for ms in (20_000..25_000).step_by(4) {
            // A capture burst late, on time, a kept backlog ahead; 90 ms behind is
            // still the servo's business.
            let behind_ms = [22.0, 0.0, -38.0, 90.0][(ms / 4 % 4) as usize];
            assert_eq!(rig.pass(ms, 0, behind_ms, false), Trail::Fine, "{ms}");
        }
    }

    #[test]
    fn a_lasting_shortfall_is_closed_once_after_the_hold() {
        let mut rig = Rig::new();
        for ms in (0..20_000).step_by(4) {
            assert_eq!(rig.pass(ms, 0, 3.0, false), Trail::Fine);
        }
        // The PC stood still for 700 ms; capture and sender carry on that far behind.
        for ms in (20_000..20_200).step_by(4) {
            assert_eq!(rig.pass(ms, 0, 700.0, false), Trail::Fine, "{ms}");
        }
        assert_eq!(rig.pass(20_200, 0, 700.0, false), Trail::Resync);
        // The sender is now filling the gap with silence, then back on the timeline.
        assert_eq!(rig.pass(20_204, 0, 570.0, true), Trail::Fine);
        assert_eq!(rig.pass(20_208, 0, 440.0, true), Trail::Fine);
        for ms in (20_212..22_000).step_by(4) {
            assert_eq!(rig.pass(ms, 0, -30.0, false), Trail::Fine, "{ms}");
        }
        // The second dump of the pair, 35 s later, gets a hold of its own.
        for ms in (55_000..55_200).step_by(4) {
            assert_eq!(rig.pass(ms, 0, 650.0, false), Trail::Fine, "{ms}");
        }
        assert_eq!(rig.pass(55_200, 0, 650.0, false), Trail::Resync);
    }

    #[test]
    fn a_shortfall_that_ends_within_the_hold_starts_the_hold_afresh() {
        let mut rig = Rig::new();
        // Only this process was held up: capture delivers the missing audio in one go.
        for ms in (20_000..20_150).step_by(4) {
            assert_eq!(rig.pass(ms, 0, 300.0, false), Trail::Fine, "{ms}");
        }
        assert_eq!(rig.pass(20_152, 0, 4.0, false), Trail::Fine);
        for ms in (20_156..20_356).step_by(4) {
            assert_eq!(rig.pass(ms, 0, 300.0, false), Trail::Fine, "{ms}");
        }
        assert_eq!(rig.pass(20_356, 0, 300.0, false), Trail::Resync);
    }

    #[test]
    fn a_clock_estimate_that_reads_high_for_seconds_costs_no_jump() {
        let mut rig = Rig::new();
        for ms in (0..40_000).step_by(4) {
            // 300 ms high for 6.3 s: far above the resync distance when taken at
            // face value.
            let high_ms = if (30_000..36_300).contains(&ms) {
                300
            } else {
                0
            };
            assert_eq!(rig.pass(ms, high_ms, 5.0, false), Trail::Fine, "{ms}");
        }
    }

    #[test]
    fn a_lasting_step_of_the_clock_is_followed_after_the_window() {
        let mut rig = Rig::new();
        for ms in (0..30_000).step_by(4) {
            assert_eq!(rig.pass(ms, 0, 5.0, false), Trail::Fine);
        }
        // The master's clock really moved 300 ms ahead: the audio is that late now.
        let jump = (30_000..45_000)
            .step_by(4)
            .find(|&ms| rig.pass(ms, 300, 5.0, false) == Trail::Resync)
            .expect("the step is taken in the end");
        assert!((39_000..=40_300).contains(&jump), "resync at {jump} ms");
    }

    #[test]
    fn audio_more_than_ten_seconds_behind_is_given_up() {
        let mut rig = Rig::new();
        assert_eq!(rig.pass(20_000, 0, 9_000.0, false), Trail::Fine);
        for in_stall in [false, true] {
            match rig.pass(20_004, 0, 11_000.0, in_stall) {
                Trail::Lost(behind) => {
                    assert!((behind / 44_100.0 - 11.0).abs() < 0.01, "{behind}");
                }
                other => panic!("in_stall {in_stall}: {other:?}"),
            }
        }
    }
}
