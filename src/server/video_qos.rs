use super::*;
use scrap::codec::{Quality, BR_BALANCED, BR_BEST, BR_SPEED};
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

/*
FPS adjust:
a. new user connected => set to INIT_FPS
b. TestDelay reply => update the user's fps from the excess delay, the reply's delay
   above the baseline this connection has shown so far:
     startup: two consecutive replies with excess < 50 ms permit doubling toward
       the viewer's cap; a higher excess or a brake ends this acceleration;
     excess < DELAY_THRESHOLD_150MS: a good reply; grows the fps, and after a
       reduction returns to the level held before it after two good replies;
     excess >= DELAY_THRESHOLD_150MS: a bad reply; nothing happens until three in a
       row confirm congestion, including after each reduction. FPS drops by a
       fifth at most; a second of excess cannot wait and halves it immediately.
       A recent fast restore also permits halving at 600 ms of excess.
   While the bitrate can still be reduced (ABR) it is reduced first and the fps keeps
   a floor: bitrate-targeted encoders do not send fewer bytes at fewer frames.
c. probe outstanding for more than two seconds => halve the fps for every further
   second, down to MIN_AUTO_FPS and never above the target it found; the late
   reply does not reduce again. Automatic reductions respect this floor unless
   the viewer requested a lower FPS cap.
d. second timeout / TestDelay reply => real fps is the minimum over all users;
   every user starts at INIT_FPS, adapts from its own target and is capped by its
   own limit, never by that minimum or by another user's limit

ratio adjust:
a. user set image quality => update to the maximum ratio of the latest quality
b. 3 seconds timeout => update ratio according to network delay
    When network delay < DELAY_THRESHOLD_150MS, increase ratio, max 150kbps;
    When a user calls for a reduction (two bad replies in a row, or a probe still
    out at the second tick past two seconds), decrease ratio by the step that user's
    own delay and confirmation call for, the most conservative step over all users;
    one slow reply or one short stall does not, and one user's spike is never paired
    with another user's confirmation.
c. confirmed congestion => decrease ratio at once, when the 3 seconds cooldown allows

delay:
    TestDelay shares the video stream, so it measures the queue in front of it rather
    than the path RTT. The baseline starts at the first reply and follows lower
    delays immediately. Old minima expire after 20 fresh replies; a higher window
    minimum is learned gradually only when the recent floor is no longer rising.
    Outstanding-probe checks and their late replies do not age this window.

private session:
    One account's own devices behind one relay.  The picture stays at 60 fps and only
    the bitrate answers a slow link.  It opens at PRIVATE_START_RATIO: the first
    key frame of a higher rate fills seconds of a slow link before the first reply
    comes back.  It grows by PRIVATE_RAMP once a second while the replies stay
    clean and the level is unknown.  A probe waits behind the video it measures, so
    twenty go out every second and are answered in their turn: the queue is read
    twenty times a second while it is still growing.  The path's own round trip is
    the baseline, the same window as above fed one sample a second.  A reply 80 ms
    over it is a bad reply.  One that is 300 ms deep is cut at once, by its depth.
    Any other is cut by the second bad reply in a row: to the rate the replies
    show the link carrying while the queue is still rising, and otherwise only as
    far as it takes to empty a queue that is no longer rising within a second and
    a half.  The bitrate comes back to the level, the rate the replies last showed
    the link carrying less a margin: 20 percent a second up to seven tenths of it,
    5 percent up to nine.  Beyond it the bitrate is probed 10 percent a second
    once half a minute has passed without congestion, twice as long after each
    probe that fails at the level, up to two minutes, and only while the screen
    moves.  A queue already coming down faster than that is left to finish: a
    burst that is over.  Every further second of a probe that stays unanswered
    costs 70 percent.

    The level is a ratio, and an encoder sends less than it is asked for whenever
    the picture does not need it.  Where the picture fills the link is therefore
    the ratio cut from, times what the stream sent of what it was asked for, over
    how much faster it was than the link, and the bitrate never lands above nine
    tenths of that level.  A picture that sent less than half of what it was
    asked for in the second that passed is not held back by the bitrate, and its
    replies say nothing about the link above it.  For such a picture the bitrate
    comes back to nine tenths of the level and no further, and goes up by no
    step at all where no level is known: a higher one would be spent in one
    burst the moment the picture turns busy.

    That reading is low whenever the encoder sends in bursts, as VideoToolbox does
    within the second its rate limit spans, at every key frame and on the frame
    after its rate limit is raised: the steepest rise of the queue shows a burst,
    not the stream.  A scroll frame that has already landed is flat on the latest
    reply.  The steep pair is still that frame, and a reading under the minimum
    is not the level: taking it pins the picture there for the hold, and the
    next scroll smears.  A second of a moving picture that passes
    without one bad reply is the other end of what is known: the link carried what
    the stream sent in it.  When the bitrate has gone up since, or the stream now sends half again
    more than it did then, the level is held at the mean of the two rates, and
    the bitrate never lands above nine tenths of that.  At the same bitrate and
    the same rate the second says nothing: the link may have got worse since.  A
    second that is not clean leaves the last clean one in place, for the cut that
    the burst in it calls for.  A reply deep enough to be cut at once says how
    deep the queue is and not how much faster the stream is: from such a cut the
    clean second is all there is.
*/

// Constants
pub const FPS: u32 = 30;
pub const MIN_FPS: u32 = 1;
pub const MAX_FPS: u32 = 120;
pub const INIT_FPS: u32 = 15;
const MIN_AUTO_FPS: u32 = 5;
const PRIVATE_FPS: u32 = 60;
// A private desktop session is tuned for interactive use. A transient decode
// estimate must not reopen the encoder at 15 or 30 FPS and make the low-FPS
// state persist after the receiver has recovered.
const PRIVATE_MIN_FPS: u32 = 45;
// Private session: the queue over the path's own round trip that counts against
// the link, and the first reply this deep that is answered without a second one.
const PRIVATE_BAD_DELAY_MS: u32 = 80;
const PRIVATE_DEEP_DELAY_MS: u32 = 300;
// Replies to probes sent within this span before a reply tell how fast the queue
// is rising; a hundred milliseconds of them is the shortest run that can.
const PRIVATE_REPLY_WINDOW: Duration = Duration::from_millis(300);
const PRIVATE_GROWTH_SPAN_MS: u128 = 100;
// The stream has to run this much faster than the link before a rising queue is
// cut without a confirmation.
const PRIVATE_MIN_OVER: f32 = 1.3;
// A growing queue is cut down to `PRIVATE_LAND` of the link's rate, never by less
// than the floor nor more than the ceiling here, as a factor of the bitrate.
const PRIVATE_LAND: f32 = 0.6;
const PRIVATE_CUT_FLOOR: f32 = 0.1;
const PRIVATE_CUT_MAX: f32 = 0.6;
// The level is the rate before the cut over the stream's excess over the link,
// with a margin for the bursts a picture has.
const PRIVATE_LEVEL_MARGIN: f32 = 1.1;
// A draining queue is emptied within this time, and no faster.
const PRIVATE_DRAIN_TARGET_MS: u32 = 1500;
// The bitrate comes back by these factors a second, below these shares of the level.
const PRIVATE_GROW_FAST: f32 = 1.2;
const PRIVATE_GROW_SLOW: f32 = 1.05;
const PRIVATE_GROW_FAST_BELOW: f32 = 0.7;
const PRIVATE_GROW_SLOW_BELOW: f32 = 0.9;
// Above the level the bitrate is probed faster than it grows towards it: a step
// that congests is cut back at once, so what limits the probing is the wait
// before the next step, not the size of this one.
const PRIVATE_PROBE: f32 = 1.10;
// Probing above the level waits this long, twice as long after each probe that
// congests at or near the level, up to the maximum.  Only such a probe says the
// level is real: a cut from further under it, a link that got worse, starts the
// wait over.
const PRIVATE_HOLD: Duration = Duration::from_secs(30);
const PRIVATE_HOLD_MAX: Duration = Duration::from_secs(120);
const PRIVATE_PROBE_LEVEL: f32 = 0.95;
const PRIVATE_PROBE_STALL_MS: u128 = 2000;
// The rate a private session opens at, and what it grows by each second while
// no level is known and the replies stay clean.
const PRIVATE_START_RATIO: f32 = BR_MIN_HIGH_RESOLUTION;
// The picture a starved private link is given.  Half the pixels take a quarter
// of the bits to keep sharp, so a scroll that smears at the full size stays
// clean at half, and the rate the link carries is unchanged: the encoder is
// asked for four times the ratio it would be asked for at the full size.
const PRIVATE_SCALE_DOWN: f32 = 0.35;
const PRIVATE_SCALE_UP: f32 = 0.6;
// How long the rate has to stay under the first, or over the second, before the
// picture changes: switching reopens the capturer and the encoder, so it must
// not follow every second of a busy picture.
const PRIVATE_SCALE_SECONDS: u32 = 3;
const PRIVATE_SCALE_BACK_SECONDS: u32 = 15;
// A step is answered with a burst of a tenth of a second's worth of data, and
// one that crosses the link is cut from as far over it as this is: a gentler
// ramp crosses with a shorter queue.
const PRIVATE_RAMP: f32 = 1.4;
// A cut never lands above this share of the level it estimates.
const PRIVATE_CUT_TO_LEVEL: f32 = 0.9;
// A cut that measured nothing about the link lands at the level's share for
// this many cuts in a row, and only then at the floor.  One bad second with no
// fresh reading is the common case, and pinning the picture at the minimum for
// the whole hold smears the next scroll.
const PRIVATE_BLIND_CUTS: u32 = 2;
// The bitrate only goes up while the picture sent at least this share of what
// it was asked for in the last second.
const PRIVATE_BUSY_SHARE: f32 = 0.5;
// The stream bursts when it now sends this much more than in the clean second
// before: the steepest rise of the queue then shows the burst and not the
// stream, and the clean second is what says where the link is.
const PRIVATE_BURST: f32 = 1.25;
// The level a private session measured, kept for the next one.  A session opens
// at the floor and only grows while the picture moves, so the first scroll of
// every session is sent at a rate the link carried many times over.  The link
// is the same link when the viewer comes back, so the session opens at what it
// last carried instead.  A level older than this is not the link any more.
const REMEMBERED_LEVEL_MAX_AGE: Duration = Duration::from_secs(60 * 60);
const REMEMBERED_LEVEL_OPTION: &str = "private-link-level";
// The level is written again only when it has moved by a tenth, and at most
// once a minute: a busy picture cuts and recovers many times a minute.
const REMEMBERED_LEVEL_MIN_WRITE: Duration = Duration::from_secs(60);

fn private_session() -> bool {
    crate::common::private_server_enabled()
}

lazy_static::lazy_static! {
    // The level the last private session measured, and when it was written.
    // The flag says whether the config has been read for this process, so that
    // a restart starts from what the link carried before it.
    static ref REMEMBERED_LEVEL: Mutex<Option<(f32, Instant)>> = Mutex::new(None);
    static ref REMEMBERED_LEVEL_READ: Mutex<bool> = Mutex::new(false);
}

// Parallel tests simulate independent links, including a first connection.
#[cfg(test)]
thread_local! {
    static TEST_LINK: std::cell::Cell<Option<(f32, Instant)>> = const { std::cell::Cell::new(None) };
}

fn remembered_level(now: Instant) -> Option<f32> {
    #[cfg(test)]
    let kept = TEST_LINK.with(|link| link.get());
    #[cfg(not(test))]
    let kept = load_remembered_level(now);
    kept.filter(|(_, at)| now.saturating_duration_since(*at) <= REMEMBERED_LEVEL_MAX_AGE)
        .map(|(level, _)| level)
}

#[cfg(not(test))]
fn load_remembered_level(now: Instant) -> Option<(f32, Instant)> {
    let mut kept = REMEMBERED_LEVEL.lock().unwrap();
    let mut read = REMEMBERED_LEVEL_READ.lock().unwrap();
    if !*read {
        *read = true;
        *kept = Config::get_option(REMEMBERED_LEVEL_OPTION)
            .split_once(' ')
            .and_then(|(level, at)| Some((level.parse::<f32>().ok()?, at.parse::<i64>().ok()?)))
            .filter(|(level, at)| {
                let age = hbb_common::get_time() - at;
                level.is_finite()
                    && *level > 0.0
                    && age >= 0
                    && age <= REMEMBERED_LEVEL_MAX_AGE.as_millis() as i64
            })
            .map(|(level, _)| (level, now));
    }
    *kept
}

fn remember_level(level: f32, now: Instant) {
    // A test's link is not the machine's link: nothing a test measures is kept.
    if cfg!(test) || !level.is_finite() || level <= 0.0 {
        return;
    }
    let mut kept = REMEMBERED_LEVEL.lock().unwrap();
    if kept.is_some_and(|(kept_level, at)| {
        (kept_level - level).abs() <= kept_level * 0.1
            && now.saturating_duration_since(at) < REMEMBERED_LEVEL_MIN_WRITE
    }) {
        return;
    }
    *kept = Some((level, now));
    Config::set_option(
        REMEMBERED_LEVEL_OPTION.to_owned(),
        format!("{level} {}", hbb_common::get_time()),
    );
}

fn default_fps(private_session: bool) -> u32 {
    if private_session {
        PRIVATE_FPS
    } else {
        FPS
    }
}

// The rate an encoder is opened at.  It follows `fps_cap_for`, so the encoder is
// never opened at a rate the stream then does not run at: a hardware encoder
// sizes its frames for the rate it is opened at.
fn encoder_fps(private_session: bool, custom_fps: Option<u32>) -> u32 {
    if private_session {
        custom_fps.unwrap_or(PRIVATE_FPS).clamp(MIN_FPS, PRIVATE_FPS)
    } else {
        custom_fps.unwrap_or(FPS).clamp(MIN_FPS, MAX_FPS)
    }
}

/// The rate a new private session starts at, and the ceiling an old viewer
/// must not pull down just because its default auto-adjust value is 30.
fn stream_fps_before_reply(private_session: bool, cap: u32) -> u32 {
    if private_session {
        cap
    } else {
        INIT_FPS
    }
}

fn fps_cap_for(
    private_session: bool,
    custom_fps: Option<u32>,
    auto_adjust_fps: Option<u32>,
) -> u32 {
    if private_session {
        // A decoder capacity estimate is separate from the user's chosen cap,
        // but it still has to bound the stream. Ignoring this value lets a
        // private session keep encoding at 60 FPS after the viewer reports a
        // lower decode rate, which fills the receive queue and makes input and
        // scrolling arrive late.
        let requested = encoder_fps(true, custom_fps);
        return auto_adjust_fps
            .filter(|value| *value > 0)
            .map_or(requested, |value| requested.min(value))
            .clamp(PRIVATE_MIN_FPS.min(requested), PRIVATE_FPS);
    }
    let mut fps = custom_fps.filter(|value| *value > 0).unwrap_or(FPS);
    if let Some(auto_adjust_fps) = auto_adjust_fps {
        if auto_adjust_fps < fps {
            fps = auto_adjust_fps;
        }
    }
    fps.clamp(MIN_FPS, MAX_FPS)
}

fn quality_fps_band(target_ratio: f32) -> (u32, u32) {
    if target_ratio >= BR_BEST {
        (8, 16)
    } else if target_ratio >= BR_BALANCED {
        (10, 20)
    } else {
        (12, 24)
    }
}

// Bitrate ratio constants for different quality levels
const BR_MAX: f32 = 40.0; // 2000 * 2 / 100
const BR_MIN: f32 = 0.2;
const BR_MIN_HIGH_RESOLUTION: f32 = 0.1; // For high resolution, BR_MIN is still too high, so we set a lower limit
const MAX_BR_MULTIPLE: f32 = 1.0;

const HISTORY_DELAY_LEN: usize = 2;
const ADJUST_RATIO_INTERVAL: usize = 3; // Adjust quality ratio every 3 seconds
const DYNAMIC_SCREEN_THRESHOLD: usize = 2; // Allow increase quality ratio if encode more than 2 times in one second
const DELAY_THRESHOLD_150MS: u32 = 150; // 150ms is the threshold for good network condition
const RESTORE_GUARD_SAMPLES: u8 = 5; // A restored level that congests this soon is lowered

#[derive(Default, Debug, Clone)]
struct UserDelay {
    stall_ticks: u8, // timer ticks the outstanding probe has been out beyond two seconds
    delay_history: VecDeque<u32>,
    fps: Option<u32>,
    rtt_calculator: RttCalculator,
    quick_increase_fps_count: usize,
    increase_fps_count: usize,
    consecutive_bad_samples: usize,
    fps_bad_samples: u8, // fresh bad replies since the last FPS reduction
    good_samples: usize, // since the last reduction, capped at 3
    replies_after_bitrate_reduction: Option<u8>,
    fps_before_congestion: Option<u32>, // level to return to once replies are good again
    samples_since_restore: Option<u8>,  // set by a restore, cleared once it proved stable
    stall_reference_fps: Option<u32>,   // fps when the outstanding probe passed two seconds
    startup_good_samples: u8,           // u8::MAX permanently ends startup acceleration
}

impl UserDelay {
    fn add_delay(&mut self, delay: u32) {
        if self.delay_history.len() >= HISTORY_DELAY_LEN {
            self.delay_history.pop_front();
        }
        self.delay_history.push_back(delay);
    }

    fn limit_fps_change(
        &mut self,
        current_fps: u32,
        fps: u32,
        delay: u32,
        bitrate_first: bool,
        braked: bool,
    ) -> u32 {
        // A spike stays in the average for several samples; confirm congestion with fresh samples.
        let delay = delay.saturating_sub(self.rtt_calculator.get_rtt().unwrap_or_default());
        if let Some(samples) = self.samples_since_restore.as_mut() {
            *samples = samples.saturating_add(1);
        }
        if delay < DELAY_THRESHOLD_150MS {
            self.consecutive_bad_samples = 0;
            self.fps_bad_samples = 0;
            self.replies_after_bitrate_reduction = None;
            self.good_samples = (self.good_samples + 1).min(3);
            return self.recover(current_fps, fps);
        }
        self.consecutive_bad_samples = (self.consecutive_bad_samples + 1).min(3);
        self.fps_bad_samples = (self.fps_bad_samples + 1).min(3);
        if let Some(replies) = self.replies_after_bitrate_reduction.as_mut() {
            *replies = (*replies + 1).min(2);
        }
        let failed_restore = delay >= 600
            && self
                .samples_since_restore
                .is_some_and(|samples| samples <= RESTORE_GUARD_SAMPLES);
        // A level that congests right after being restored is not the level to return to.
        if self
            .samples_since_restore
            .is_some_and(|samples| samples <= RESTORE_GUARD_SAMPLES)
            && (failed_restore || self.consecutive_bad_samples >= 3)
        {
            self.fps_before_congestion = Some(current_fps - current_fps / 4);
            self.samples_since_restore = None;
        }
        // The timeout brake already reduced for the probe this reply answers.
        if fps >= current_fps || braked {
            return current_fps;
        }
        // An extra second of delay cannot wait for another confirmation.
        if !failed_restore
            && delay < 1000
            && (self.fps_bad_samples < 3
                || (bitrate_first && self.replies_after_bitrate_reduction.unwrap_or_default() < 2))
        {
            return current_fps;
        }
        // A fast restore probes capacity. Roll it back promptly if the queue grows
        // again, rather than waiting through another ordinary confirmation window.
        let divisor = if delay >= 1000 || failed_restore {
            2
        } else {
            5
        };
        self.on_reduction(current_fps);
        fps.max(current_fps.saturating_sub((current_fps / divisor).max(1)))
    }

    // Fresh low-delay replies permit recovery even while the average contains a spike:
    // a little at first, then back to the level held before congestion.
    fn recover(&mut self, current_fps: u32, fps: u32) -> u32 {
        let gradual = current_fps + (current_fps / 10).max(1);
        let level = self
            .fps_before_congestion
            .filter(|level| *level > current_fps);
        match (self.good_samples, level) {
            (2 | 3, Some(level)) => {
                self.fps_before_congestion = None;
                self.samples_since_restore = Some(0);
                fps.max(level)
            }
            (3, None) => {
                self.fps_before_congestion = None;
                fps.max(current_fps + (current_fps / 5).max(2))
            }
            _ => gradual,
        }
    }

    fn accelerate_startup(
        &mut self,
        current_fps: u32,
        fps: u32,
        cap: u32,
        delay: u32,
        braked: bool,
    ) -> u32 {
        if self.startup_good_samples == u8::MAX {
            return fps;
        }
        let excess = delay.saturating_sub(self.rtt_calculator.get_rtt().unwrap_or_default());
        // A low-load sample does not establish capacity: require two clean replies
        // per step and abandon startup probing on the first sign of queue growth.
        if braked || excess >= 50 || current_fps >= cap {
            self.startup_good_samples = u8::MAX;
            return fps;
        }
        self.startup_good_samples += 1;
        if self.startup_good_samples < 2 {
            return fps;
        }
        self.startup_good_samples = 0;
        let accelerated = fps.max(current_fps.saturating_mul(2)).min(cap);
        if accelerated >= cap {
            self.startup_good_samples = u8::MAX;
        }
        accelerated
    }

    // The first reduction of an episode remembers the level to return to.
    fn on_reduction(&mut self, current_fps: u32) {
        self.startup_good_samples = u8::MAX;
        self.good_samples = 0;
        self.fps_bad_samples = 0;
        if self.fps_before_congestion.is_none() {
            self.fps_before_congestion = Some(current_fps);
        }
    }

    // Bitrate is cut on confirmation only: two bad replies in a row, or a probe still
    // outstanding at the second tick past two seconds.  One slow reply or one short
    // stall is jitter, and a static screen would never earn the cut back.
    fn needs_bitrate_reduction(&self) -> bool {
        self.consecutive_bad_samples >= 2 || self.stall_ticks >= 2
    }

    // The bitrate step this viewer's own evidence calls for, None when it calls for
    // none.  Severity and confirmation come from the same viewer; the controller
    // never pairs one viewer's spike with another viewer's confirmation.
    fn ratio_reduction(&self) -> Option<f32> {
        if !self.needs_bitrate_reduction() {
            return None;
        }
        let excess = self.avg_delay();
        let confirmed = self.consecutive_bad_samples >= 3;
        Some(if excess < 200 {
            0.95
        } else if excess < 300 {
            0.9
        } else if excess < 500 {
            if confirmed {
                0.7
            } else {
                0.85
            }
        } else if confirmed {
            0.5
        } else {
            0.8
        })
    }

    // Average delay above the baseline: what the queue adds on top of the path itself.
    fn avg_delay(&self) -> u32 {
        if self.delay_history.is_empty() {
            return DELAY_THRESHOLD_150MS;
        }
        let avg_delay = self.delay_history.iter().sum::<u32>() / self.delay_history.len() as u32;
        avg_delay.saturating_sub(self.rtt_calculator.get_rtt().unwrap_or_default())
    }
}

// A cut the private session's replies call for: the factor to multiply the bitrate
// by, and the stream's rate over the link's when the replies show it.
#[derive(Debug, Clone, Copy, PartialEq)]
struct PrivateCut {
    factor: f32,
    over: Option<f32>,
}

/// What the private controller keeps for one viewer.  The public controller reads
/// one reply a second; this one keeps twenty probes in flight, because a probe
/// waits behind the video it measures.
#[derive(Default, Debug, Clone)]
struct PrivateDelay {
    // Replies to probes sent since the last cut, oldest first: when the probe went
    // out, and how far over the path's round trip its reply came back.
    replies: VecDeque<(Instant, u32)>,
    consecutive_bad: usize,
    // Every bad reply of the session, stalled seconds included: whether a second
    // went by without one is read off its count.
    bad_replies: u32,
    // The second of the stall in progress that was last answered with a cut.
    stall_second: Option<u128>,
    // When the round-trip window was last given a sample.
    round_trip_fed_at: Option<Instant>,
    // The replies of the second being logged.
    logged: RepliesThisSecond,
}

// A second of a private session that passed with the picture moving and without
// a bad reply or a cut.
#[derive(Debug, Clone, Copy, PartialEq)]
struct CleanSecond {
    // What the stream sent, as a ratio: the rate the link was seen to carry.
    sent: f32,
    // The ratio the stream was asked for.
    asked: f32,
}

// What one second of replies looked like, for the line the controller logs.
#[derive(Default, Debug, Clone)]
struct RepliesThisSecond {
    since: Option<Instant>,
    count: u32,
    shortest: u32,
    longest: u32,
    total: u64,
}

impl RepliesThisSecond {
    // Notes a reply.  `Some` with the count and the shortest, average and longest
    // delay once the second is over.
    fn note(&mut self, delay: u32, now: Instant) -> Option<(u32, u32, u32, u32)> {
        let since = *self.since.get_or_insert(now);
        if self.count > 0 && now.saturating_duration_since(since) >= Duration::from_secs(1) {
            let second = (
                self.count,
                self.shortest,
                (self.total / self.count as u64) as u32,
                self.longest,
            );
            *self = Default::default();
            return Some(second);
        }
        self.count += 1;
        self.shortest = if self.count == 1 {
            delay
        } else {
            self.shortest.min(delay)
        };
        self.longest = self.longest.max(delay);
        self.total += delay as u64;
        None
    }
}

// The cut a reply this deep calls for on its own: it says how deep the queue is,
// not how much faster the stream is than the link.
fn cut_by_depth(excess: u32) -> f32 {
    if excess < 400 {
        0.4
    } else {
        0.25
    }
}

impl PrivateDelay {
    /// Reads the reply that came `delay` ms after its probe went out, at `now`.
    /// `Some` when the bitrate has to come down.
    fn reply(
        &mut self,
        round_trip: &mut RttCalculator,
        delay: u32,
        now: Instant,
        last_cut: Option<Instant>,
    ) -> Option<PrivateCut> {
        self.stall_second = None;
        // One sample a second keeps the window at the public path's twenty
        // seconds: at twenty a second, its minimum would follow the queue up.
        if self.round_trip_fed_at.map_or(true, |fed| {
            now.saturating_duration_since(fed) >= Duration::from_secs(1)
        }) {
            self.round_trip_fed_at = Some(now);
            round_trip.update(delay);
        }
        let base = round_trip.get_rtt().unwrap_or(delay);
        let excess = delay.saturating_sub(base);
        let sent = now
            .checked_sub(Duration::from_millis(delay as u64))
            .unwrap_or(now);
        if last_cut.is_some_and(|cut| sent < cut) {
            // Sent before the cut took effect, so it answers the rate that was in
            // effect then and cannot judge the cut.  A bad one still counts: the
            // cut has not been seen to work.
            if excess >= PRIVATE_BAD_DELAY_MS {
                self.consecutive_bad += 1;
                self.bad_replies += 1;
            }
            return None;
        }
        self.replies.push_back((sent, excess));
        while self
            .replies
            .front()
            .is_some_and(|(at, _)| sent.saturating_duration_since(*at) > PRIVATE_REPLY_WINDOW)
        {
            self.replies.pop_front();
        }
        if excess < PRIVATE_BAD_DELAY_MS {
            self.consecutive_bad = 0;
            return None;
        }
        self.bad_replies += 1;
        if self.consecutive_bad == 0 {
            self.consecutive_bad = 1;
            // One reply may be a burst or a hiccup; the next ones tell, unless
            // the queue is too deep to wait for them.
            return (excess >= PRIVATE_DEEP_DELAY_MS).then(|| PrivateCut {
                factor: cut_by_depth(excess),
                over: None,
            });
        }
        self.consecutive_bad += 1;
        let (growing, over) = self.growth();
        // The replies since the last cut do not show its effect yet.
        let over = over?;
        let land = |over: f32| (PRIVATE_LAND / over).clamp(PRIVATE_CUT_FLOOR, PRIVATE_CUT_MAX);
        let factor = if growing {
            land(over)
        } else if self.emptying(excess) {
            // Nothing to add to a queue already draining within the target.
            return None;
        } else {
            // Draining: only as far as it takes to empty within the target.
            let factor = (1.0 - excess as f32 / PRIVATE_DRAIN_TARGET_MS as f32) / over;
            if factor >= 0.9 {
                return None;
            }
            factor.clamp(PRIVATE_CUT_FLOOR, 0.9)
        };
        Some(PrivateCut {
            factor,
            over: Some(over),
        })
    }

    // Whether the queue is going down fast enough to empty within the target on
    // its own, between the last two replies.
    fn emptying(&self, excess: u32) -> bool {
        let Some((sent, _)) = self.replies.back() else {
            return false;
        };
        let Some((previous_sent, previous_excess)) = self.replies.iter().rev().nth(1) else {
            return false;
        };
        let fall = previous_excess.saturating_sub(excess);
        let span_ms = sent.saturating_duration_since(*previous_sent).as_millis();
        span_ms > 0
            && fall as f32 / span_ms as f32 >= excess as f32 / PRIVATE_DRAIN_TARGET_MS as f32
    }

    // Whether the queue is still rising between the replies at hand, and how much
    // faster the stream is than the link: one plus the steepest rise over any
    // hundred milliseconds of them.  `None` without a hundred milliseconds of
    // replies.
    fn growth(&self) -> (bool, Option<f32>) {
        let mut over: Option<f32> = None;
        for (older, (sent, excess)) in self.replies.iter().enumerate() {
            for (later, later_excess) in self.replies.iter().skip(older + 1) {
                let span_ms = later.saturating_duration_since(*sent).as_millis();
                if span_ms < PRIVATE_GROWTH_SPAN_MS {
                    continue;
                }
                let rise = 1.0 + (*later_excess as f32 - *excess as f32) / span_ms as f32;
                over = Some(over.map_or(rise, |steepest| steepest.max(rise)));
            }
        }
        let mut latest = self.replies.iter().rev();
        let rising = matches!(
            (latest.next(), latest.next()),
            (Some((_, last)), Some((_, previous))) if last.saturating_add(10) >= *previous
        );
        (
            rising && over.is_some_and(|over| over >= PRIVATE_MIN_OVER),
            over,
        )
    }

    // A probe still out this long shows that nothing else is getting through
    // either: every further second of it is answered with a cut.
    fn stalled(&mut self, elapsed_ms: u128) -> bool {
        if elapsed_ms <= PRIVATE_PROBE_STALL_MS {
            return false;
        }
        let second = elapsed_ms / 1000;
        if self.stall_second == Some(second) {
            return false;
        }
        self.stall_second = Some(second);
        self.consecutive_bad = self.consecutive_bad.max(1);
        self.bad_replies += 1;
        true
    }
}

// User session data structure
#[derive(Default, Debug, Clone)]
struct UserData {
    auto_adjust_fps: Option<u32>, // reserve for compatibility
    custom_fps: Option<u32>,
    quality: Option<(i64, Quality)>, // (time, quality)
    delay: UserDelay,
    private: PrivateDelay,
    record: bool,
    joined_at: Option<Instant>, // set by on_connection_open; the start-up guard's clock
}

impl UserData {
    // The frame rate this viewer asked for, from its custom or auto-adjust limit.
    fn fps_cap(&self, private_session: bool) -> u32 {
        fps_cap_for(private_session, self.custom_fps, self.auto_adjust_fps)
    }
}

#[derive(Default, Debug, Clone)]
struct DisplayData {
    send_counter: usize, // Number of times encode during period
    sent_bytes: usize,   // Bytes of what was encoded during the period
    support_changing_quality: bool,
}

// Main QoS controller structure
pub struct VideoQoS {
    fps: u32,
    ratio: f32,
    users: HashMap<i32, UserData>,
    displays: HashMap<String, DisplayData>,
    bitrate_store: u32,
    adjust_ratio_instant: Instant,
    abr_config: bool,
    // The kind of session never changes while it lasts, so it is read once.
    private_session: bool,
    // The private session's estimate of the link: the bitrate the replies last
    // showed it carrying, as a ratio, when probing above it is allowed again, and
    // the last cut and the last change of bitrate.
    private_level: Option<f32>,
    private_hold: Duration,
    private_probe_after: Option<Instant>,
    private_last_cut: Option<Instant>,
    private_last_change: Option<Instant>,
    // What the private session's stream sent in the last second, in kbps, and
    // when that second started.
    private_sent_kbps: u32,
    private_second_at: Option<Instant>,
    // The last second that passed with the picture moving and no bad reply or
    // cut: what the stream sent in it as a ratio, the rate the link was seen to
    // carry, and the ratio it was asked for.  It lasts until the next second
    // closes, or the next cut.
    private_clean: Option<CleanSecond>,
    // The viewers' bad replies when the second being measured began.
    private_second_bad: u32,
    // Cuts in a row that measured nothing about where the link is.
    private_blind_cuts: u32,
    // The divisor the picture is captured and encoded at, and how long the
    // rate has held under the threshold for it, or over the one for leaving it.
    private_scale: usize,
    private_scale_low: u32,
    private_scale_high: u32,
    first_reply_adjusts_ratio: bool, // false on Linux, where it can create vaapi twice
    #[cfg(test)]
    test_now: Option<Instant>,
}

impl Default for VideoQoS {
    fn default() -> Self {
        VideoQoS {
            fps: FPS,
            ratio: BR_BALANCED,
            users: Default::default(),
            displays: Default::default(),
            bitrate_store: 0,
            adjust_ratio_instant: Instant::now(),
            abr_config: true,
            private_session: private_session(),
            private_level: None,
            private_hold: PRIVATE_HOLD,
            private_probe_after: None,
            private_last_cut: None,
            private_last_change: None,
            private_sent_kbps: 0,
            private_second_at: None,
            private_clean: None,
            private_second_bad: 0,
            private_blind_cuts: 0,
            private_scale: 1,
            private_scale_low: 0,
            private_scale_high: 0,
            first_reply_adjusts_ratio: !cfg!(target_os = "linux"),
            #[cfg(test)]
            test_now: None,
        }
    }
}

// Clock; tests drive a virtual clock so timing is deterministic.
impl VideoQoS {
    fn now(&self) -> Instant {
        #[cfg(test)]
        if let Some(now) = self.test_now {
            return now;
        }
        Instant::now()
    }

    fn since(&self, instant: Instant) -> Duration {
        self.now().saturating_duration_since(instant)
    }

    #[cfg(test)]
    fn advance_ms(&mut self, ms: u64) {
        self.test_now = Some(self.now() + Duration::from_millis(ms));
    }
}

// Basic functionality
impl VideoQoS {
    // Calculate seconds per frame based on current FPS
    pub fn spf(&self) -> Duration {
        Duration::from_secs_f32(1. / (self.fps() as f32))
    }

    // Get current FPS within valid range
    pub fn fps(&self) -> u32 {
        let fps = self.fps;
        if fps >= MIN_FPS && fps <= MAX_FPS {
            fps
        } else {
            FPS
        }
    }

    // Store bitrate for later use
    pub fn store_bitrate(&mut self, bitrate: u32) {
        self.bitrate_store = bitrate;
    }

    // Get stored bitrate
    pub fn bitrate(&self) -> u32 {
        self.bitrate_store
    }

    // Get current bitrate ratio with bounds checking
    pub fn ratio(&mut self) -> f32 {
        if self.ratio < BR_MIN_HIGH_RESOLUTION || self.ratio > BR_MAX {
            self.ratio = BR_BALANCED;
        }
        self.ratio
    }

    // Check if any user is in recording mode
    pub fn record(&self) -> bool {
        self.users.iter().any(|u| u.1.record)
    }

    pub fn set_support_changing_quality(&mut self, video_service_name: &str, support: bool) {
        if let Some(display) = self.displays.get_mut(video_service_name) {
            display.support_changing_quality = support;
        }
    }

    // Check if variable bitrate encoding is supported and enabled
    pub fn in_vbr_state(&self) -> bool {
        self.abr_config && self.displays.iter().all(|e| e.1.support_changing_quality)
    }
}

// User session management
impl VideoQoS {
    // Initialize new user session
    pub fn on_connection_open(&mut self, id: i32) {
        let user = UserData {
            joined_at: Some(self.now()),
            ..Default::default()
        };
        self.users.insert(id, user);
        self.abr_config = Config::get_option("enable-abr") != "N";
        if self.private_session {
            self.adjust_fps();
        }
    }

    // Clean up user session
    pub fn on_connection_close(&mut self, id: i32) {
        self.users.remove(&id);
        if self.users.is_empty() {
            *self = Default::default();
            return;
        }
        // The stream follows the remaining viewers at once; a departed viewer's
        // start-up guard left with its entry.
        self.adjust_fps();
    }

    pub fn user_custom_fps(&mut self, id: i32, fps: u32) {
        if fps < MIN_FPS || fps > MAX_FPS {
            return;
        }
        if let Some(user) = self.users.get_mut(&id) {
            user.custom_fps = Some(fps);
            if self.private_session {
                self.adjust_fps();
            }
        }
    }

    pub fn user_auto_adjust_fps(&mut self, id: i32, fps: u32) {
        if fps < MIN_FPS || fps > MAX_FPS {
            return;
        }
        if let Some(user) = self.users.get_mut(&id) {
            user.auto_adjust_fps = Some(fps);
        }
    }

    /// The rate the viewer asked for. `auto_adjust_fps` is the client's decode
    /// backpressure and is applied later, inside `fps_cap`, as a ceiling on the
    /// running rate. Hardware encoders are opened from this value so that
    /// backpressure does not reopen them.
    pub fn user_fps_limit(&self) -> u32 {
        self.users
            .values()
            .map(|u| encoder_fps(self.private_session, u.custom_fps))
            .min()
            .unwrap_or(default_fps(self.private_session))
    }

    pub fn user_image_quality(&mut self, id: i32, image_quality: i32) {
        let convert_quality = |q: i32| -> Quality {
            if q == ImageQuality::Balanced.value() {
                Quality::Balanced
            } else if q == ImageQuality::Low.value() {
                Quality::Low
            } else if q == ImageQuality::Best.value() {
                Quality::Best
            } else {
                let b = ((q >> 8 & 0xFFF) * 2) as f32 / 100.0;
                Quality::Custom(b.clamp(BR_MIN, BR_MAX))
            }
        };

        let quality = Some((hbb_common::get_time(), convert_quality(image_quality)));
        // The first quality of a private session only sets the ceiling: the
        // stream opens low and grows while the replies stay clean.
        let opens = self.users.values().all(|u| u.quality.is_none());
        if let Some(user) = self.users.get_mut(&id) {
            user.quality = quality;
            // update ratio directly
            self.ratio = self.latest_quality().ratio();
        }
        if self.private_session && opens {
            // What the viewer asked for is the ceiling the stream may grow to.
            let max = self.ratio;
            self.ratio = max.min(PRIVATE_START_RATIO);
            // The link is the same link the last session measured, so the
            // stream opens at what that session saw it carry instead of at the
            // floor: the first scroll of a session that opens at the floor is
            // sent at a rate the link carried many times over, and it smears.
            // A link that has got worse since is measured by the first cut, and
            // that cut is what moves the level the next session opens at.
            if let Some(level) = remembered_level(self.now()) {
                let level = level.clamp(BR_MIN_HIGH_RESOLUTION, max);
                self.private_level = Some(level);
                self.ratio = (level * PRIVATE_CUT_TO_LEVEL).clamp(BR_MIN_HIGH_RESOLUTION, max);
                self.private_hold = PRIVATE_HOLD;
                self.private_probe_after = Some(self.now() + PRIVATE_HOLD);
                log::info!(
                    "private qos: opening at {level:.3}, the level the link last carried"
                );
            }
        }
    }

    pub fn user_record(&mut self, id: i32, v: bool) {
        if let Some(user) = self.users.get_mut(&id) {
            user.record = v;
        }
    }

    pub fn user_network_delay(&mut self, id: i32, delay: u32) {
        if self.private_session {
            let now = self.now();
            let last_cut = self.private_last_cut;
            let mut second = None;
            let cut = self.users.get_mut(&id).and_then(|user| {
                second = user.private.logged.note(delay, now);
                user.private
                    .reply(&mut user.delay.rtt_calculator, delay, now, last_cut)
            });
            if let Some(cut) = cut {
                self.private_cut(id, cut.factor, cut.over);
            }
            // One line a second, as the video service reports its frames.
            if let Some((count, shortest, average, longest)) = second {
                let path = self
                    .users
                    .get(&id)
                    .and_then(|user| user.delay.rtt_calculator.get_rtt())
                    .unwrap_or_default();
                log::debug!(
                    "private qos: viewer {id} {count} replies this second, round trip {shortest}/{average}/{longest} ms, the path's own {path} ms, ratio {:.3}, level {}",
                    self.ratio,
                    self.private_level
                        .map_or("-".to_owned(), |level| format!("{level:.3}")),
                );
            }
            return;
        }
        let target_ratio = self.latest_quality().ratio();
        // Fewer frames only save bytes with encoders that size frames for a fixed rate;
        // bitrate-targeted encoders keep the bitrate, so the bitrate has to come down first.
        let bitrate_first = self.can_reduce_bitrate();

        // For bad network, small fps means quick reaction and high quality
        let (min_fps, normal_fps) = quality_fps_band(target_ratio);

        // Calculate minimum acceptable delay-fps product
        let dividend_ms = DELAY_THRESHOLD_150MS * min_fps;

        let mut adjust_ratio = false;
        let mut reduce_bitrate = false;
        if let Some(user) = self.users.get_mut(&id) {
            let delay = delay.max(10);
            // The reply closes the outstanding probe, braked or not.
            user.delay.stall_ticks = 0;
            let braked = user.delay.stall_reference_fps.take().is_some();
            let old_avg_delay = user.delay.avg_delay();
            if !braked {
                user.delay.rtt_calculator.update(delay);
            }
            user.delay.add_delay(delay);
            let mut avg_delay = user.delay.avg_delay();
            avg_delay = avg_delay.max(10);
            // Each viewer adapts from its own target, starts at INIT_FPS and is capped
            // by its own limit.  The stream follows the slowest viewer in adjust_fps;
            // neither that minimum nor another viewer's limit feeds back into it.
            let user_cap = user.fps_cap(self.private_session);
            let current_fps = user.delay.fps.unwrap_or(INIT_FPS.min(user_cap));
            let mut fps = current_fps;

            // Adaptive FPS adjustment based on network delay:
            if avg_delay < 50 {
                user.delay.quick_increase_fps_count += 1;
                let mut step = if fps < normal_fps { 1 } else { 0 };
                if user.delay.quick_increase_fps_count >= 3 {
                    // After 3 consecutive good samples, increase more aggressively
                    user.delay.quick_increase_fps_count = 0;
                    step = 5;
                }
                fps = min_fps.max(fps + step);
            } else if avg_delay < 100 {
                let step = if avg_delay < old_avg_delay {
                    if fps < normal_fps {
                        1
                    } else {
                        0
                    }
                } else {
                    0
                };
                fps = min_fps.max(fps + step);
            } else if avg_delay < DELAY_THRESHOLD_150MS {
                fps = min_fps.max(fps);
            } else {
                let devide_fps = ((fps as f32) / (avg_delay as f32 / DELAY_THRESHOLD_150MS as f32))
                    .ceil() as u32;
                if avg_delay < 200 {
                    fps = min_fps.max(devide_fps);
                } else if avg_delay < 300 {
                    fps = min_fps.min(devide_fps);
                } else if avg_delay < 600 {
                    fps = dividend_ms / avg_delay;
                } else {
                    fps = (dividend_ms / avg_delay).min(devide_fps);
                }
            }

            if avg_delay < DELAY_THRESHOLD_150MS {
                user.delay.increase_fps_count += 1;
            } else {
                user.delay.increase_fps_count = 0;
            }
            if user.delay.increase_fps_count >= 3 {
                // After 3 stable samples, try increasing FPS
                user.delay.increase_fps_count = 0;
                fps += 1;
            }

            // Reset quick increase counter if network condition worsens
            if avg_delay > 50 {
                user.delay.quick_increase_fps_count = 0;
            }

            if bitrate_first {
                // While the bitrate can still come down, the frame rate keeps its floor.
                fps = fps.max(min_fps);
            }
            fps = fps.max(MIN_AUTO_FPS.min(user_cap));
            fps = user
                .delay
                .limit_fps_change(current_fps, fps, delay, bitrate_first, braked);
            fps = user
                .delay
                .accelerate_startup(current_fps, fps, user_cap, delay, braked);
            reduce_bitrate = bitrate_first
                && user.delay.needs_bitrate_reduction()
                && user.delay.replies_after_bitrate_reduction.is_none();
            fps = fps.clamp(MIN_FPS, user_cap);
            // first network delay message
            adjust_ratio = user.delay.fps.is_none();
            user.delay.fps = Some(fps);
            let base = user.delay.rtt_calculator.get_rtt().unwrap_or_default();
            log::trace!(
                "qos_trace t={} id={id} delay={delay} base={base} excess={} avg={avg_delay} bad={} good={} braked={braked} fps={fps} ratio={:.3} reduce_bitrate={reduce_bitrate}",
                hbb_common::get_time(),
                delay.saturating_sub(base),
                user.delay.consecutive_bad_samples,
                user.delay.good_samples,
                self.ratio,
            );
        }
        self.adjust_fps();
        // A viewer's first reply is one more trigger of the periodic adjustment and
        // keeps its cooldown: a viewer joining right after a cut must not spend the
        // other viewers' evidence a second time.
        if adjust_ratio
            && self.first_reply_adjusts_ratio
            && self.since(self.adjust_ratio_instant).as_secs() >= ADJUST_RATIO_INTERVAL as u64
        {
            self.adjust_ratio(false);
        }
        if reduce_bitrate
            && self.since(self.adjust_ratio_instant).as_secs() >= ADJUST_RATIO_INTERVAL as u64
        {
            self.adjust_ratio(false);
        }
    }

    pub fn user_delay_response_elapsed(&mut self, id: i32, elapsed: u128) {
        if self.private_session {
            let stalled = self
                .users
                .get_mut(&id)
                .is_some_and(|user| user.private.stalled(elapsed));
            if stalled {
                self.private_cut(id, 0.3, None);
            }
            return;
        }
        let Some(user) = self.users.get_mut(&id) else {
            return;
        };
        if elapsed <= 2000 {
            return;
        }
        user.delay.stall_ticks = user.delay.stall_ticks.saturating_add(1);
        user.delay.add_delay(elapsed as u32);
        // Halve for every second the probe stays out beyond the first: two seconds
        // halve, three quarter, and so on down to the floor.
        let reference = match user.delay.stall_reference_fps {
            Some(reference) => reference,
            None => {
                let reference = user
                    .delay
                    .fps
                    .unwrap_or(INIT_FPS.min(user.fps_cap(self.private_session)));
                user.delay.stall_reference_fps = Some(reference);
                user.delay.on_reduction(reference);
                reference
            }
        };
        let divisor = 1u32 << ((elapsed / 1000) as u32).saturating_sub(1).min(5);
        let user_cap = user.fps_cap(self.private_session);
        // The floor is a floor, not a lift: a target already below it stays.
        let current = user.delay.fps.unwrap_or(reference);
        let fps = (reference / divisor)
            .clamp(MIN_AUTO_FPS.min(user_cap), user_cap)
            .min(current);
        user.delay.fps = Some(fps);
        log::trace!(
            "qos_trace t={} id={id} timeout={elapsed} fps={fps}",
            hbb_common::get_time()
        );
        self.adjust_fps();
    }
}

// Private session: 60 fps whatever the link, and only the bitrate answers it.
impl VideoQoS {
    // Brings the bitrate down by `factor`.  A cut the replies show to come from
    // the stream running faster than the link also moves the level to the rate
    // they show the link carrying, and lengthens the wait before the bitrate may
    // go above it again when it started at or near the level.
    fn private_cut(&mut self, id: i32, factor: f32, over: Option<f32>) {
        if !self.in_vbr_state() {
            return;
        }
        let before = self.ratio;
        let min = self.min_ratio();
        let max = self.latest_quality().ratio();
        if before <= min * 1.02 {
            return;
        }
        let now = self.now();
        let sent = self.sent_share();
        // A clean second says the link carried at least what the stream sent in
        // it.  Where it congests now is above that and at most what the stream
        // sends now: between the two, nearer neither.  That is read when the
        // bitrate has gone up since, and when the stream now sends a quarter again
        // more than it did: a burst, a key frame or the frame after the screen
        // stood still, whose one jump the steepest rise reads as a rate the
        // stream never ran at.  At the same bitrate and the same rate the
        // second says nothing: the link may have got worse since.
        // What the stream runs at now is the other end, when it has run long
        // enough at this bitrate to say: a step taken just before the cut is
        // asked for, not yet seen.
        // The steepest hundred milliseconds of a scroll is one fat frame, not
        // the rate.  Compared with the clean second it is a burst from a rise
        // of a quarter, not of half.
        let spike = over
            .filter(|over| *over >= PRIVATE_MIN_OVER)
            .map(|over| before * sent / (over * PRIVATE_LEVEL_MARGIN));
        let clean = self
            .private_clean
            .filter(|clean| clean.asked < before || before * sent > clean.sent * PRIVATE_BURST);
        let from_clean = clean.map(|clean| {
            (clean.sent * (before * sent).max(clean.sent)).sqrt() / PRIVATE_LEVEL_MARGIN
        });
        let level_estimate = match spike {
            Some(spike) => Some(match from_clean {
                Some(from_clean) => spike.max(from_clean),
                None => spike,
            }),
            // Without the stream's excess over the link the replies say no more
            // than a clean second does about where the level is: the queue may
            // just have been deep.
            None => from_clean,
        };
        // A scroll frame that has already landed still shows a steep pair, and
        // with a picture that was not filling the bitrate that pair reads as
        // less than the minimum.  Taking it as the level pins the picture there
        // for the hold, and the rest of the scroll smears.  The ratio still
        // comes down, so a queue that is actually deep drains.  A step that is
        // still adding delay is the link, and it does set the level.
        let landed = match self.users.get(&id).and_then(|user| {
            let mut latest = user.private.replies.iter().rev();
            match (latest.next(), latest.next()) {
                (Some((_, last)), Some((_, previous))) => {
                    Some(last.saturating_sub(*previous) <= 10)
                }
                _ => None,
            }
        }) {
            Some(landed) => landed,
            None => false,
        };
        let level_estimate = match level_estimate {
            Some(estimate) if landed && estimate < min && self.private_level.is_some() => None,
            other => other,
        };
        match level_estimate {
            Some(estimate) => match self.private_level {
                None => {
                    self.private_level = Some(estimate);
                    self.private_hold = PRIVATE_HOLD;
                }
                Some(level) => {
                    // A cut from the level itself shows that probing above it
                    // has to wait longer; one from under it only shows that
                    // the link got worse.
                    if before >= level * PRIVATE_PROBE_LEVEL {
                        self.private_hold = (self.private_hold * 2).min(PRIVATE_HOLD_MAX);
                    } else {
                        self.private_hold = PRIVATE_HOLD;
                    }
                    // The latest cut says the most about the link: it has just
                    // shown the rate it carries, whether lower or higher than before.
                    self.private_level = Some(estimate);
                }
            },
            None => {}
        }
        self.private_clean = None;
        self.private_level = self.private_level.map(|level| level.clamp(min, max));
        if let Some(level) = self.private_level {
            remember_level(level, now);
        }
        self.ratio = (before * factor).clamp(min, max);
        // An encoder that sends less than it is asked for keeps doing so until
        // it is asked for less than the link carries: only under the level does
        // the cut reach the stream.  When the clean second, not the steepest
        // rise, is what the level rests on, the rise is a scroll's one fat
        // frame.  Landing on that rise pins the picture at the minimum and the
        // next scroll smears.  The bitrate lands at nine tenths of the level.
        if let Some(level) = level_estimate {
            let level = level.clamp(min, max);
            let ceiling = (level * PRIVATE_CUT_TO_LEVEL).clamp(min, max);
            // A deep reply with no measured rise still cuts by its depth, so a
            // queue that is already long drains.  A rise the clean second stands
            // above is one fat frame, and the bitrate stays at the level.
            let rise_was_one_frame =
                from_clean.is_some_and(|from_clean| spike.is_some_and(|spike| from_clean >= spike));
            self.ratio = if rise_was_one_frame {
                ceiling.min(before)
            } else {
                self.ratio.min(ceiling)
            };
        }
        // A cut that measured nothing says only that the queue has to drain: it
        // has no reading of where the link is.  The level the replies last
        // showed the link carrying still stands, so the bitrate comes down to
        // the level's share and not to the floor.  Landing on the floor pins
        // the picture at the minimum for the whole hold, and the next scroll
        // smears.  A link that really has got worse is measured by the next
        // cuts, and after PRIVATE_BLIND_CUTS of them the floor is allowed.
        self.private_blind_cuts = if level_estimate.is_some() {
            0
        } else {
            self.private_blind_cuts.saturating_add(1)
        };
        if level_estimate.is_none() && self.private_blind_cuts <= PRIVATE_BLIND_CUTS {
            if let Some(level) = self.private_level {
                let landing = (level * PRIVATE_CUT_TO_LEVEL).clamp(min, max);
                self.ratio = self.ratio.max(landing.min(before));
            }
        }
        self.private_last_cut = Some(now);
        self.private_last_change = Some(now);
        self.private_probe_after = Some(now + self.private_hold);
        if let Some(user) = self.users.get_mut(&id) {
            user.private.replies.clear();
        }
        self.reset_send_counters();
        hbb_common::throttled_log!(
            Duration::from_secs(1),
            debug,
            "private qos: viewer {id} cut the bitrate {:.3} -> {:.3} (x{:.2}, stream over link {}, sent {} of what it was asked), level {}, probe again in {} s",
            before,
            self.ratio,
            factor,
            over.map_or("-".to_owned(), |over| format!("{over:.2}")),
            sent,
            self.private_level.map_or("-".to_owned(), |level| format!("{level:.3}")),
            self.private_hold.as_secs(),
        );
    }

    // The rate of what the displays have sent since the last report, in kbps,
    // over `ran`.
    fn sent_this_second(&self, ran: Duration) -> u32 {
        let sent: usize = self.displays.values().map(|d| d.sent_bytes).sum();
        (sent as u128 * 8_000 / ran.as_micros().max(1)) as u32
    }

    // The stream's rate: the last whole second, or the part of this one that
    // has run when it was the faster.  A burst that has just begun is what is
    // being cut.
    fn stream_kbps(&self) -> u32 {
        let part = self
            .private_second_at
            .filter(|at| self.since(*at) >= Duration::from_millis(200))
            .map_or(0, |at| self.sent_this_second(self.since(at)));
        self.private_sent_kbps.max(part)
    }

    // The share of the rate it is asked for that the stream sent.  All of it
    // when nothing was sent or nothing was asked: a stream that is not running
    // says nothing about where the link is.
    fn sent_share(&self) -> f32 {
        let sent = self.stream_kbps();
        if sent == 0 || self.bitrate_store == 0 {
            return 1.0;
        }
        (sent as f32 / self.bitrate_store as f32).min(1.0)
    }

    // Whether the picture used the bitrate it was asked for in the second that
    // passed: the stream sent at least half of it.  A stream that sent nothing
    // did not.  Nothing asked counts as used: the encoder has not reported a
    // bitrate yet, so there is nothing to hold the ratio under.
    fn private_picture_busy(&self) -> bool {
        self.bitrate_store == 0
            || self.stream_kbps() >= (PRIVATE_BUSY_SHARE * self.bitrate_store as f32) as u32
    }

    /// The divisor the picture is captured and encoded at.  A link that carries
    /// a third of what the screen needs is given half the pixels: the same rate
    /// then buys four times the bits for each of them, and a scroll that smears
    /// at the full size stays sharp.  A session that is not private never
    /// scales.
    pub fn private_scale(&self) -> usize {
        if self.private_session {
            self.private_scale
        } else {
            1
        }
    }

    // Called once a second with the rate the link is known to carry.
    fn private_update_scale(&mut self) {
        // The initial bitrate is a conservative probe. Only a measured link
        // limit is evidence that the full picture costs too much to send.
        let Some(rate) = self.private_level else { return };
        if self.private_scale > 1 {
            self.private_scale_low = 0;
            self.private_scale_high = if rate >= PRIVATE_SCALE_UP {
                self.private_scale_high.saturating_add(1)
            } else {
                0
            };
            if self.private_scale_high >= PRIVATE_SCALE_BACK_SECONDS {
                self.private_scale = 1;
                self.private_scale_high = 0;
                log::info!("private qos: the link carries {rate:.3} of the screen again, full picture");
            }
        } else {
            self.private_scale_high = 0;
            self.private_scale_low = if rate < PRIVATE_SCALE_DOWN {
                self.private_scale_low.saturating_add(1)
            } else {
                0
            };
            if self.private_scale_low >= PRIVATE_SCALE_SECONDS {
                self.private_scale = 2;
                self.private_scale_low = 0;
                log::info!("private qos: the link carries {rate:.3} of the screen, half the picture");
            }
        }
    }

    fn private_bad_replies(&self) -> u32 {
        self.users
            .values()
            .map(|user| user.private.bad_replies)
            .sum()
    }

    // Called once a second: the bitrate goes back up while the screen moves and
    // no viewer has a bad reply at hand: a fifth a second up to seven tenths of
    // the level, five percent up to nine, and a tenth beyond once the hold has
    // passed.  Where no level is known it ramps two fifths a second.
    fn private_display_data(&mut self) {
        let dynamic_screen = self
            .displays
            .values()
            .any(|d| d.send_counter >= ADJUST_RATIO_INTERVAL * DYNAMIC_SCREEN_THRESHOLD);
        let now = self.now();
        self.private_update_scale();
        // What the stream sent in the second being closed.  A part of a second
        // too short to say is not a second.
        if let Some(at) = self.private_second_at {
            let ran = self.since(at);
            if ran >= Duration::from_millis(200) {
                self.private_sent_kbps = self.sent_this_second(ran);
                // The second passed clean when the picture moved all through it,
                // the bitrate stood still, and no reply was bad and none was cut.
                let unmoved = self
                    .private_last_change
                    .map_or(true, |changed| changed <= at);
                let clean = dynamic_screen
                    && unmoved
                    && self.private_bad_replies() == self.private_second_bad
                    && self.private_sent_kbps > 0;
                // A second that was not clean leaves the last clean one in
                // place: a burst's own replies make the second they fall in
                // unclean, and that is the second the cut for it comes in.
                if clean {
                    let carried = self.ratio * self.sent_share();
                    self.private_clean = Some(CleanSecond {
                        sent: carried,
                        asked: self.ratio,
                    });
                    // A second the queue did not complain about is a rate the
                    // link carried.  Remembering only the floor, while the
                    // picture has since been sent faster without a bad reply,
                    // makes the next scroll look like the link can do no more
                    // than the minimum.
                    if let Some(level) = self.private_level {
                        if carried > level {
                            self.private_level = Some(carried);
                            remember_level(carried, now);
                        }
                    }
                }
            }
        }
        self.private_second_bad = self.private_bad_replies();
        self.private_second_at = Some(now);
        self.reset_send_counters();
        if !self.in_vbr_state() {
            self.ratio = self.latest_quality().ratio();
            return;
        }
        let settled = self.private_last_change.map_or(true, |at| {
            now.saturating_duration_since(at) >= Duration::from_secs(1)
        });
        if !dynamic_screen || !settled || self.users.values().any(|u| u.private.consecutive_bad > 0)
        {
            return;
        }
        // Up to nine tenths of a known level the bitrate comes back whatever
        // the picture sends: the link carried that rate.  Above the level, and
        // anywhere at all where none is known, it goes up only for a picture
        // that used the bitrate it was asked for.  A picture that sent less is
        // not held back, and its replies say nothing about the link: a higher
        // bitrate would go unused until the picture turns busy, and then be
        // spent all at once, into a queue that no reply has warned about.
        let busy = self.private_picture_busy();
        let ceiling = self.private_level.unwrap_or(f32::INFINITY);
        let rate = if self.private_level.is_none() {
            if !busy {
                return;
            }
            PRIVATE_RAMP
        } else if self.ratio < ceiling * PRIVATE_GROW_FAST_BELOW {
            PRIVATE_GROW_FAST
        } else if self.ratio < ceiling * PRIVATE_GROW_SLOW_BELOW {
            PRIVATE_GROW_SLOW
        } else if busy && self.private_probe_after.is_some_and(|after| now >= after) {
            PRIVATE_PROBE
        } else {
            return;
        };
        let max = self.latest_quality().ratio();
        self.ratio = (self.ratio * rate).clamp(self.min_ratio(), max);
        self.private_last_change = Some(now);
    }
}

// Common adjust functions
impl VideoQoS {
    pub fn new_display(&mut self, video_service_name: String) {
        self.displays
            .insert(video_service_name, DisplayData::default());
    }

    pub fn remove_display(&mut self, video_service_name: &str) {
        self.displays.remove(video_service_name);
    }

    pub fn update_display_data(
        &mut self,
        video_service_name: &str,
        send_counter: usize,
        sent_bytes: usize,
    ) {
        if let Some(display) = self.displays.get_mut(video_service_name) {
            display.send_counter += send_counter;
            display.sent_bytes += sent_bytes;
        }
        self.adjust_fps();
        if self.private_session {
            self.private_display_data();
            return;
        }
        let abr_enabled = self.in_vbr_state();
        if abr_enabled {
            if self.since(self.adjust_ratio_instant).as_secs() >= ADJUST_RATIO_INTERVAL as u64 {
                let dynamic_screen = self
                    .displays
                    .iter()
                    .any(|d| d.1.send_counter >= ADJUST_RATIO_INTERVAL * DYNAMIC_SCREEN_THRESHOLD);
                self.adjust_ratio(dynamic_screen);
            }
        } else {
            self.ratio = self.latest_quality().ratio();
        }
    }

    #[inline]
    fn highest_fps(&self) -> u32 {
        self.users
            .values()
            .map(|u| u.fps_cap(self.private_session))
            .min()
            .unwrap_or(FPS)
            .clamp(MIN_FPS, MAX_FPS)
    }

    // Get latest quality settings from all users
    pub fn latest_quality(&self) -> Quality {
        self.users
            .iter()
            .map(|(_, u)| u.quality)
            .filter(|q| *q != None)
            .max_by(|a, b| a.unwrap_or_default().0.cmp(&b.unwrap_or_default().0))
            .flatten()
            .unwrap_or((0, Quality::Balanced))
            .1
    }

    // Lowest ratio the latest quality allows: keeps about 1Mbps at high resolutions.
    fn min_ratio(&self) -> f32 {
        let current_bitrate = self.bitrate();
        let ratio_1mbps = if current_bitrate > 0 {
            Some((self.ratio * 1000.0 / current_bitrate as f32).max(BR_MIN_HIGH_RESOLUTION))
        } else {
            None
        };
        match self.latest_quality() {
            Quality::Best => {
                let mut min = BR_BEST / 2.5;
                if let Some(ratio_1mbps) = ratio_1mbps {
                    if min > ratio_1mbps {
                        min = ratio_1mbps;
                    }
                }
                min.max(BR_MIN)
            }
            Quality::Balanced => {
                let mut min = (BR_BALANCED / 2.0).min(0.4);
                if let Some(ratio_1mbps) = ratio_1mbps {
                    if min > ratio_1mbps {
                        min = ratio_1mbps;
                    }
                }
                min.max(BR_MIN_HIGH_RESOLUTION)
            }
            Quality::Low | Quality::Custom(_) => BR_MIN_HIGH_RESOLUTION,
        }
    }

    // Whether congestion can still be answered with a lower bitrate.  Within two
    // percent of the floor another step is not worth waiting a cooldown for.
    fn can_reduce_bitrate(&self) -> bool {
        self.in_vbr_state() && !self.displays.is_empty() && self.ratio > self.min_ratio() * 1.02
    }

    // Every ratio adjustment starts a new window for the dynamic screen counters.
    fn reset_send_counters(&mut self) {
        self.displays
            .values_mut()
            .for_each(|d| (d.send_counter, d.sent_bytes) = (0, 0));
    }

    // Adjust quality ratio based on network delay and screen changes
    fn adjust_ratio(&mut self, dynamic_screen: bool) {
        if !self.in_vbr_state() {
            return;
        }
        // Get maximum delay from all users
        let max_delay = self.users.iter().map(|u| u.1.delay.avg_delay()).max();
        let Some(max_delay) = max_delay else {
            return;
        };
        // Each viewer judges its own delay; the stream takes the most conservative
        // step any viewer asks for.
        let reduction = self
            .users
            .values()
            .filter_map(|u| u.delay.ratio_reduction())
            .reduce(f32::min);
        if reduction.is_none() && max_delay >= DELAY_THRESHOLD_150MS {
            // Elevated but unconfirmed: no change, and no cooldown either, so a
            // confirmation on the next reply is acted on at once.
            self.reset_send_counters();
            return;
        }

        let target_ratio = self.latest_quality().ratio();
        let current_ratio = self.ratio;
        let current_bitrate = self.bitrate();

        // Calculate ratio for adding 150kbps bandwidth
        let ratio_add_150kbps = if current_bitrate > 0 {
            Some((current_bitrate + 150) as f32 * current_ratio / current_bitrate as f32)
        } else {
            None
        };

        let min = self.min_ratio();
        let max = target_ratio * MAX_BR_MULTIPLE;

        let mut v = current_ratio;

        // Three bad replies in a row confirm congestion; with a bitrate-targeted
        // encoder the bitrate is then the only thing that drains the queue, so it
        // comes down hard.  Increases need every viewer below the threshold.
        if let Some(factor) = reduction {
            v = current_ratio * factor;
        } else if max_delay < 50 {
            if dynamic_screen {
                v = current_ratio * 1.15;
            }
        } else if max_delay < 100 {
            if dynamic_screen {
                v = current_ratio * 1.1;
            }
        } else if dynamic_screen {
            v = current_ratio * 1.05;
        }

        // Limit quality increase rate for better stability
        if let Some(ratio_add_150kbps) = ratio_add_150kbps {
            if v > ratio_add_150kbps
                && ratio_add_150kbps > current_ratio
                && current_ratio >= BR_SPEED
            {
                v = ratio_add_150kbps;
            }
        }

        if reduction.is_some() {
            for user in self.users.values_mut() {
                if user.delay.needs_bitrate_reduction()
                    && user.delay.replies_after_bitrate_reduction.is_none()
                {
                    // One outstanding probe may have started before the bitrate change.
                    user.delay.replies_after_bitrate_reduction =
                        Some(if v.clamp(min, max) < current_ratio {
                            0
                        } else {
                            2
                        });
                }
            }
        }
        self.ratio = v.clamp(min, max);
        self.reset_send_counters();
        self.adjust_ratio_instant = self.now();
    }

    // Adjust fps based on network delay and user response time
    fn adjust_fps(&mut self) {
        let highest_fps = self.highest_fps();
        // Get minimum fps from all users
        let mut fps = self
            .users
            .iter()
            .map(|u| {
                u.1.delay.fps.unwrap_or(stream_fps_before_reply(
                    self.private_session,
                    u.1.fps_cap(self.private_session),
                ))
            })
            .min()
            .unwrap_or(stream_fps_before_reply(self.private_session, highest_fps));

        // Every viewer inside its first second keeps the stream at INIT_FPS to
        // ensure stability; each viewer carries its own start-up clock.
        // A private session starts at its 60 fps cap instead of that 15 fps floor.
        if !self.private_session
            && self.users.values().any(|u| {
                u.joined_at
                    .is_some_and(|joined| self.since(joined).as_secs() < 1)
            })
        {
            fps = fps.min(INIT_FPS);
        }

        // A private session is the production interactive path. A transient
        // decoder estimate must not leave the stream at the public 15 FPS
        // startup floor after the session has opened. Keep the requested
        // private rate at or above the interactive floor unless the user set a
        // lower manual cap.
        if self.private_session && self.users.iter().all(|(_, user)| user.custom_fps.is_none()) {
            fps = fps.max(PRIVATE_MIN_FPS.min(highest_fps));
        }

        // Ensure fps stays within valid range
        self.fps = fps.clamp(MIN_FPS, highest_fps);
    }
}

#[derive(Default, Debug, Clone)]
struct RttCalculator {
    baseline: Option<u32>,
    samples: VecDeque<u32>,
}

impl RttCalculator {
    const WINDOW_SAMPLES: usize = 20;
    const MAX_INCREASE_MS: u32 = 50;

    pub fn update(&mut self, delay: u32) {
        if self.samples.len() >= Self::WINDOW_SAMPLES {
            self.samples.pop_front();
        }
        self.samples.push_back(delay);
        let baseline = self.baseline.unwrap_or(delay).min(delay);
        self.baseline = Some(baseline);

        if self.samples.len() < Self::WINDOW_SAMPLES {
            return;
        }
        let half = Self::WINDOW_SAMPLES / 2;
        let older_min = self.samples.iter().take(half).min().copied();
        let recent_min = self.samples.iter().skip(half).min().copied();
        let (Some(older_min), Some(recent_min)) = (older_min, recent_min) else {
            return;
        };
        // A rising floor can be a growing queue. Allow 10 ms of probe granularity,
        // but wait for it to settle before forgetting the old baseline.
        if recent_min > older_min.saturating_add(10) {
            return;
        }
        let rise = older_min.min(recent_min).saturating_sub(baseline);
        if rise > 0 {
            self.baseline = Some(baseline + (rise / 2).clamp(1, Self::MAX_INCREASE_MS));
        }
    }

    pub fn get_rtt(&self) -> Option<u32> {
        self.baseline
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stable_qos() -> VideoQoS {
        let mut qos = VideoQoS::default();
        qos.advance_ms(2000);
        qos.users.insert(1, UserData::default());
        for _ in 0..12 {
            qos.user_network_delay(1, 10);
        }
        assert_eq!(qos.fps(), FPS);
        qos
    }

    #[test]
    fn occasional_spikes_do_not_accumulate_congestion() {
        let mut qos = stable_qos();
        for delay in [800, 10, 10].repeat(20) {
            qos.user_network_delay(1, delay);
            assert_eq!(qos.fps(), FPS);
        }
    }

    #[test]
    fn delay_history_keeps_two_samples() {
        let mut delay = UserDelay::default();
        for sample in [1, 2, 3] {
            delay.add_delay(sample);
        }
        assert_eq!(delay.delay_history.len(), HISTORY_DELAY_LEN);
    }

    #[test]
    fn private_session_uses_the_viewer_cap_and_decode_limit() {
        assert_eq!(fps_cap_for(true, None, None), 60);
        assert_eq!(fps_cap_for(true, None, Some(30)), 45);
        assert_eq!(fps_cap_for(true, None, Some(15)), 45);
        assert_eq!(fps_cap_for(true, Some(30), Some(30)), 30);
        assert_eq!(fps_cap_for(true, Some(120), Some(15)), 45);
        assert_eq!(fps_cap_for(true, Some(45), Some(60)), 45);
        assert_eq!(fps_cap_for(false, None, Some(30)), 30);
        assert_eq!(stream_fps_before_reply(true, 60), 60);
        assert_eq!(stream_fps_before_reply(false, 60), INIT_FPS);
        // The encoder is opened at the rate the stream runs at: a hardware encoder
        // sizes its frames for that rate whatever the capture sends later.
        assert_eq!(encoder_fps(true, None), 60);
        assert_eq!(encoder_fps(true, Some(30)), 30);
        assert_eq!(encoder_fps(true, Some(120)), 60);
        assert_eq!(encoder_fps(false, None), FPS);
        assert_eq!(encoder_fps(false, Some(120)), 120);
        assert_eq!(quality_fps_band(BR_BEST), (8, 16));
    }

    // A private session with variable bitrate available, as the controller sets it
    // up for a connection.
    fn private_qos() -> VideoQoS {
        let mut qos = VideoQoS {
            private_session: true,
            fps: PRIVATE_FPS,
            ..smoke::session(PRIVATE_FPS, Quality::Custom(1.0))
        };
        qos.abr_config = true;
        qos.new_display("test".to_owned());
        qos.set_support_changing_quality("test", true);
        qos.user_image_quality(1, 50 << 8);
        qos
    }

    #[test]
    fn a_low_starting_bitrate_only_halves_the_picture_after_a_measured_limit() {
        let mut qos = private_qos();
        qos.private_level = None;
        qos.ratio = PRIVATE_START_RATIO;
        for _ in 0..PRIVATE_SCALE_SECONDS {
            qos.private_update_scale();
        }
        assert_eq!(qos.private_scale(), 1);
        qos.private_level = Some(0.2);
        for _ in 0..PRIVATE_SCALE_SECONDS {
            qos.private_update_scale();
        }
        assert_eq!(qos.private_scale(), 2);
    }

    fn close(a: f32, b: f32) -> bool {
        (a - b).abs() < 1e-6
    }

    #[test]
    fn private_session_uses_requested_fps_for_capture_and_encoding() {
        let mut qos = private_qos();
        assert_eq!(qos.user_fps_limit(), 60);
        qos.user_custom_fps(1, 45);
        qos.user_auto_adjust_fps(1, 15);
        assert_eq!(qos.user_fps_limit(), 45);
        assert_eq!(qos.fps(), 45);
        // A stalled probe used to halve the frame rate every second.  It costs the
        // bitrate 70 percent a second instead, and only once a second.
        qos.user_delay_response_elapsed(1, 3000);
        assert_eq!(qos.fps(), 45);
        assert!(close(qos.ratio(), 0.3), "{}", qos.ratio());
        qos.user_delay_response_elapsed(1, 3500);
        assert!(close(qos.ratio(), 0.3), "{}", qos.ratio());
        qos.user_delay_response_elapsed(1, 4000);
        assert_eq!(qos.fps(), 45);
        assert!(
            close(qos.ratio(), BR_MIN_HIGH_RESOLUTION),
            "down to the floor: {}",
            qos.ratio()
        );
        qos.user_network_delay(1, 4000);
        assert_eq!(qos.fps(), 45);
    }

    #[test]
    fn private_session_cuts_a_rising_queue_at_the_second_reply_that_shows_its_rate() {
        let mut qos = private_qos();
        assert_eq!(qos.ratio(), 1.0);
        // Probes go out every fifty milliseconds and the path's own round trip is
        // twenty.  From the probe sent at 150 ms the stream runs three times the
        // link: every reply then waits a hundred milliseconds longer than the
        // last.  The first bad reply is waited out, the second shows the rise.
        let mut clock = 0;
        for (at, delay, ratio) in [
            (20, 20, 1.0),
            (70, 20, 1.0),
            (120, 20, 1.0),
            (170, 20, 1.0),
            (320, 120, 1.0),
            (470, 220, 0.2),
            // The reply to a probe sent before the cut cannot judge it.
            (620, 320, 0.2),
            (670, 20, 0.2),
        ] {
            qos.advance_ms(at - clock);
            clock = at;
            qos.user_network_delay(1, delay);
            assert!(
                close(qos.ratio(), ratio),
                "at {at} ms, after a reply {delay} ms long: {}",
                qos.ratio()
            );
        }
        assert_eq!(qos.fps(), 60);
        // The bitrate comes back to the level that congested, the stream's rate
        // over the link with a margin, and waits there for the hold to pass.
        let mut ratios = Vec::new();
        for _ in 0..8 {
            qos.advance_ms(1000);
            clock += 1000;
            qos.user_network_delay(1, 20);
            qos.update_display_data("test", 60, 0);
            ratios.push(qos.ratio());
        }
        let level = 1.0 / (3.0 * PRIVATE_LEVEL_MARGIN);
        assert!(
            close(
                ratios[3],
                0.2 * PRIVATE_GROW_FAST * PRIVATE_GROW_SLOW * PRIVATE_GROW_SLOW * PRIVATE_GROW_SLOW
            ),
            "{ratios:?}"
        );
        assert!(
            ratios[4..].iter().all(|ratio| close(*ratio, ratios[3])),
            "no probing above the level before the hold: {ratios:?}"
        );
        assert!(
            ratios[3] >= level * PRIVATE_GROW_SLOW_BELOW
                && ratios[2] < level * PRIVATE_GROW_SLOW_BELOW,
            "it stops as soon as it reaches nine tenths of the level: {ratios:?}"
        );
        // A static screen does not earn the bitrate back.
        qos.advance_ms(1000);
        clock += 1000;
        qos.user_network_delay(1, 20);
        qos.update_display_data("test", 2, 0);
        assert_eq!(qos.ratio(), ratios[3]);
        // The hold ran out thirty seconds after the cut.  Once it has passed the
        // bitrate probes above the level.
        qos.advance_ms(30_670 - clock);
        clock = 30_670;
        qos.user_network_delay(1, 20);
        qos.update_display_data("test", 60, 0);
        let probed = ratios[3] * PRIVATE_PROBE;
        assert!(close(qos.ratio(), probed), "{}", qos.ratio());
        assert!(probed > level, "the probe is above the level");
        // This one fails: the stream now runs one and a half times the link, so
        // the queue grows half as fast as before and every reply waits fifty
        // milliseconds longer than the last.
        for (at, delay) in [
            (30_720, 20),
            (30_795, 45),
            (30_870, 70),
            (30_945, 95),
            (31_020, 120),
            (31_100, 145),
        ] {
            qos.advance_ms(at - clock);
            clock = at;
            qos.user_network_delay(1, delay);
        }
        assert!(close(qos.ratio(), probed * 0.4), "{}", qos.ratio());
        // A probe that fails at the level makes the next one wait twice as long.
        assert_eq!(qos.private_hold, PRIVATE_HOLD * 2);
        assert_eq!(qos.private_probe_after, Some(qos.now() + PRIVATE_HOLD * 2));
    }

    #[test]
    fn private_session_answers_one_deep_reply_at_once_and_never_one_shallow_reply() {
        let mut qos = private_qos();
        // A burst that is over: a reply 100 ms over the path, then one 80 ms
        // over.  The queue is coming down faster than the target asks, and the
        // next reply is good.
        let mut answered_at = 0;
        for (at, delay, ratio) in [
            (20, 20, 1.0),
            (70, 20, 1.0),
            (120, 20, 1.0),
            (170, 20, 1.0),
            (320, 120, 1.0),
            (350, 100, 1.0),
            (360, 60, 1.0),
            // A reply 500 ms over the path is answered at once.
            (870, 520, 0.25),
            (920, 520, 0.25),
            (1_420, 520, 0.25),
            (1_470, 520, 0.25),
            (1_520, 520, 0.25 * 2.0 / 3.0),
            (1_670, 120, 0.25 * 2.0 / 3.0),
            (1_720, 120, 0.25 * 2.0 / 3.0),
            (1_770, 120, 0.25 * 2.0 / 3.0),
        ] {
            qos.advance_ms(at - answered_at);
            answered_at = at;
            qos.user_network_delay(1, delay);
            assert!(
                close(qos.ratio(), ratio),
                "at {at} ms, after a reply {delay} ms long: {}",
                qos.ratio()
            );
        }
        assert_eq!(
            qos.private_level, None,
            "it does not say where the level is"
        );
    }

    #[test]
    fn private_session_starts_the_wait_over_when_the_link_drops_under_the_level() {
        let mut qos = private_qos();
        qos.private_level = Some(0.5);
        qos.private_hold = PRIVATE_HOLD * 2;
        qos.ratio = 0.3;
        // The stream runs three times the link from under the level: the cut
        // says the link got worse, and does not make the next probe wait longer.
        let mut answered_at = 0;
        for (at, delay) in [
            (20, 20),
            (70, 20),
            (120, 20),
            (170, 20),
            (320, 120),
            (470, 220),
        ] {
            qos.advance_ms(at - answered_at);
            answered_at = at;
            qos.user_network_delay(1, delay);
        }
        assert!(
            close(qos.ratio(), BR_MIN_HIGH_RESOLUTION),
            "{}",
            qos.ratio()
        );
        assert_eq!(qos.private_hold, PRIVATE_HOLD);
        assert_eq!(qos.private_probe_after, Some(qos.now() + PRIVATE_HOLD));
    }

    #[test]
    fn private_session_opens_low_and_ramps_while_no_level_is_known() {
        let mut qos = private_qos();
        qos.users.get_mut(&1).unwrap().quality = None;
        qos.user_image_quality(1, 50 << 8);
        assert_eq!(qos.ratio(), PRIVATE_START_RATIO);
        // A static screen earns no step.
        qos.advance_ms(1000);
        qos.user_network_delay(1, 20);
        qos.update_display_data("test", 2, 0);
        assert_eq!(qos.ratio(), PRIVATE_START_RATIO);
        let mut ratios = Vec::new();
        for _ in 0..4 {
            qos.advance_ms(1000);
            qos.user_network_delay(1, 20);
            qos.update_display_data("test", 60, 0);
            ratios.push(qos.ratio());
        }
        let step = |steps: u32| (PRIVATE_START_RATIO * PRIVATE_RAMP.powi(steps as i32)).min(1.0);
        for (ratio, expected) in ratios.iter().zip([step(1), step(2), step(3), step(4)]) {
            assert!(close(*ratio, expected), "{ratios:?}");
        }
        assert_eq!(qos.private_level, None);
        assert_eq!(qos.fps(), 60);
    }

    #[cfg(test)]
    fn set_remembered_level(level: Option<(f32, Instant)>) {
        TEST_LINK.with(|link| link.set(level));
    }

    #[test]
    fn private_session_opens_at_the_level_the_link_last_carried() {
        // A session that opens at the floor sends the first scroll of the
        // session at a rate the link carried many times over, and that scroll
        // smears.  The link is the same link, so it opens at what it carried.
        let mut qos = private_qos();
        qos.users.get_mut(&1).unwrap().quality = None;
        set_remembered_level(Some((0.8, qos.now())));
        qos.user_image_quality(1, 50 << 8);
        set_remembered_level(None);
        assert_eq!(qos.private_level, Some(0.8));
        assert!(
            close(qos.ratio(), 0.8 * PRIVATE_CUT_TO_LEVEL),
            "{}",
            qos.ratio()
        );
        // It is the level the link was seen to carry, so the bitrate does not
        // probe above it before the hold has passed.
        assert_eq!(qos.private_probe_after, Some(qos.now() + PRIVATE_HOLD));
        qos.advance_ms(1000);
        qos.user_network_delay(1, 20);
        qos.update_display_data("test", 60, 0);
        assert!(
            close(qos.ratio(), 0.8 * PRIVATE_CUT_TO_LEVEL),
            "a busy picture stays at nine tenths of the level: {}",
            qos.ratio()
        );
        // A level the picture's own ceiling does not allow is not opened at.
        let mut qos = private_qos();
        qos.users.get_mut(&1).unwrap().quality = None;
        set_remembered_level(Some((1.4, qos.now())));
        qos.user_image_quality(1, 20 << 8);
        set_remembered_level(None);
        assert_eq!(qos.private_level, Some(0.4));
        assert!(close(qos.ratio(), 0.4 * PRIVATE_CUT_TO_LEVEL), "{}", qos.ratio());
        // A level from a link that is no longer this link is not opened at.
        if let Some(at) = Instant::now().checked_sub(REMEMBERED_LEVEL_MAX_AGE * 2) {
            let mut qos = private_qos();
            qos.users.get_mut(&1).unwrap().quality = None;
            set_remembered_level(Some((0.8, at)));
            qos.user_image_quality(1, 50 << 8);
            set_remembered_level(None);
            assert_eq!(qos.ratio(), PRIVATE_START_RATIO);
            assert_eq!(qos.private_level, None);
        }
    }

    // Answers the probes sent every fifty milliseconds from `at`, the path's own
    // round trip being twenty: good ones until a burst holds its first reply
    // `first` ms over the path and the next one 370 ms longer still, a hundred
    // milliseconds after it, as a burst of 4.7 times the link would.
    fn burst(qos: &mut VideoQoS, at: u64, first: u64) {
        let mut clock = at;
        for (sent, delay) in [
            (at, 20),
            (at + 50, 20),
            (at + 100, 20),
            (at + 150, 20),
            (at + 300, first + 20),
            (at + 400, first + 390),
        ] {
            qos.advance_ms(sent + delay - clock);
            clock = sent + delay;
            qos.user_network_delay(1, delay as u32);
        }
    }

    #[test]
    fn private_session_takes_the_level_from_a_clean_second_when_a_burst_exaggerates_the_rise() {
        let mut qos = private_qos();
        qos.ratio = 0.2;
        // Asked for 4000 kbps, the picture sends all of it for a second.
        qos.store_bitrate(4000);
        qos.update_display_data("test", 0, 0);
        qos.advance_ms(1000);
        qos.user_network_delay(1, 20);
        qos.update_display_data("test", 60, 500_000);
        assert_eq!(
            qos.private_clean,
            Some(CleanSecond {
                sent: 0.2,
                asked: 0.2
            })
        );
        // The second having passed clean, the bitrate takes a step up.
        assert!(close(qos.ratio(), 0.2 * PRIVATE_RAMP), "{}", qos.ratio());
        burst(&mut qos, 1000, 230);
        // The rise alone would put the level at a fifth of what the link carried
        // for a whole second.  The level is held between the two rates.
        assert!(
            close(
                qos.private_level.unwrap(),
                (0.2 * 0.2 * PRIVATE_RAMP).sqrt() / PRIVATE_LEVEL_MARGIN
            ),
            "{:?}",
            qos.private_level
        );
        assert_eq!(qos.private_clean, None, "a cut spends the clean second");
        assert_eq!(qos.fps(), 60);
    }

    #[test]
    fn private_session_takes_the_level_from_a_clean_second_when_the_first_bad_reply_is_deep() {
        let mut qos = private_qos();
        qos.ratio = 0.2;
        qos.store_bitrate(4000);
        qos.update_display_data("test", 0, 0);
        qos.advance_ms(1000);
        qos.user_network_delay(1, 20);
        qos.update_display_data("test", 60, 500_000);
        assert!(close(qos.ratio(), 0.2 * PRIVATE_RAMP), "{}", qos.ratio());
        // A reply 400 ms over the path is cut at once, by its depth: that says
        // how deep the queue is and not how much faster the stream is, so the
        // clean second is all the cut has.
        qos.advance_ms(50);
        qos.user_network_delay(1, 420);
        assert!(
            close(
                qos.private_level.unwrap(),
                0.2 * PRIVATE_RAMP.sqrt() / PRIVATE_LEVEL_MARGIN
            ),
            "{:?}",
            qos.private_level
        );
        assert!(
            close(qos.ratio(), BR_MIN_HIGH_RESOLUTION),
            "{}",
            qos.ratio()
        );
        assert_eq!(qos.fps(), 60);
    }

    #[test]
    fn private_session_learns_from_a_clean_second_only_above_the_bitrate_it_ran_at() {
        let mut qos = private_qos();
        qos.ratio = 0.2;
        qos.store_bitrate(4000);
        // The level being known, the clean second earns no step: the cut comes
        // from the bitrate the second ran at, and says the link got worse.
        qos.private_level = Some(0.2);
        qos.update_display_data("test", 0, 0);
        qos.advance_ms(1000);
        qos.user_network_delay(1, 20);
        qos.update_display_data("test", 60, 500_000);
        assert!(close(qos.ratio(), 0.2), "{}", qos.ratio());
        burst(&mut qos, 1000, 230);
        assert_eq!(qos.private_level, Some(BR_MIN_HIGH_RESOLUTION));

        // A second with one bad reply in it is not clean.  The path's own round
        // trip is twenty, and a reply 200 ms long is the first bad one.
        let mut qos = private_qos();
        qos.ratio = 0.2;
        qos.private_level = Some(0.2);
        qos.store_bitrate(4000);
        qos.update_display_data("test", 0, 0);
        qos.advance_ms(100);
        qos.user_network_delay(1, 20);
        qos.advance_ms(400);
        qos.user_network_delay(1, 200);
        qos.advance_ms(500);
        qos.user_network_delay(1, 20);
        qos.update_display_data("test", 60, 500_000);
        assert_eq!(qos.private_clean, None);

        // Nor is one in which the bitrate changed.
        qos.update_display_data("test", 0, 0);
        qos.advance_ms(500);
        qos.user_network_delay(1, 20);
        qos.ratio = 0.3;
        qos.private_last_change = Some(qos.now());
        qos.advance_ms(500);
        qos.user_network_delay(1, 20);
        qos.update_display_data("test", 60, 250_000);
        assert_eq!(qos.private_clean, None);
        qos.advance_ms(1000);
        qos.user_network_delay(1, 20);
        qos.update_display_data("test", 60, 500_000);
        assert_eq!(
            qos.private_clean,
            Some(CleanSecond {
                sent: 0.3,
                asked: 0.3
            })
        );
    }

    #[test]
    fn private_session_does_not_take_the_floor_as_the_level_when_a_scroll_frame_has_landed() {
        let mut qos = private_qos();
        qos.ratio = 0.46;
        qos.private_level = Some(0.24);
        qos.store_bitrate(9200);
        // Under a third of the bitrate, then one frame 140 ms over the path,
        // and the next reply no later.  The steep pair is the frame.  It must
        // not be remembered as a link that can carry only the minimum.
        qos.update_display_data("test", 0, 0);
        qos.advance_ms(1000);
        qos.user_network_delay(1, 20);
        let bytes = (9200.0 * 0.315 * 1000.0 / 8.0) as usize;
        qos.update_display_data("test", 60, bytes);
        let mut clock = 1000;
        for (at, delay) in [
            (1020, 20),
            (1070, 20),
            (1120, 20),
            (1170, 20),
            (1320, 160),
            (1470, 160),
        ] {
            qos.advance_ms(at - clock);
            clock = at;
            qos.user_network_delay(1, delay);
        }
        assert!(
            close(qos.private_level.unwrap(), 0.24),
            "{:?}",
            qos.private_level
        );
        assert!(qos.ratio() > BR_MIN_HIGH_RESOLUTION, "{}", qos.ratio());
        assert_eq!(qos.fps(), 60);
    }

    #[test]
    fn private_session_keeps_a_cut_that_measured_nothing_at_the_level() {
        let mut qos = private_qos();
        qos.ratio = 0.2;
        qos.private_level = Some(0.19);
        qos.store_bitrate(4000);
        // A cut with no reading of the link: nothing was measured, the queue
        // only has to drain.  The level the replies last showed the link
        // carrying still stands, so the bitrate lands on its share and not on
        // the floor, which would pin the picture at the minimum for the whole
        // hold and smear the next scroll.
        qos.private_cut(1, 0.36, None);
        assert!(
            close(qos.ratio(), 0.19 * PRIVATE_CUT_TO_LEVEL),
            "{}",
            qos.ratio()
        );
        assert_eq!(qos.private_level, Some(0.19));
        // A link that really has got worse is measured by the next cuts, and
        // after two of them without a reading the floor is allowed again.
        qos.private_cut(1, 0.36, None);
        assert!(qos.ratio() > BR_MIN_HIGH_RESOLUTION, "{}", qos.ratio());
        qos.private_cut(1, 0.36, None);
        assert!(
            close(qos.ratio(), BR_MIN_HIGH_RESOLUTION),
            "{}",
            qos.ratio()
        );
    }

    #[test]
    fn private_session_raises_the_level_when_a_faster_second_stays_clean() {
        let mut qos = private_qos();
        qos.private_level = Some(BR_MIN_HIGH_RESOLUTION);
        qos.private_probe_after = Some(qos.now());
        qos.ratio = BR_MIN_HIGH_RESOLUTION;
        qos.store_bitrate((qos.ratio * 20_000.0) as u32);
        qos.update_display_data("test", 0, 0);
        for _ in 0..4 {
            qos.advance_ms(1000);
            qos.user_network_delay(1, 20);
            let bytes = (qos.ratio * 20_000.0 * 125.0) as usize;
            qos.update_display_data("test", 60, bytes);
            qos.store_bitrate((qos.ratio * 20_000.0) as u32);
        }
        let level = qos.private_level.unwrap();
        assert!(
            level > BR_MIN_HIGH_RESOLUTION * 1.2,
            "a second sent faster than the floor, with no bad reply, raises the level: {level}"
        );
        assert!(qos.ratio() > BR_MIN_HIGH_RESOLUTION, "{}", qos.ratio());
    }

    #[test]
    fn private_session_takes_the_level_from_a_clean_second_when_the_stream_bursts_at_the_same_bitrate(
    ) {
        let mut qos = private_qos();
        // Asked for 20 Mbps, the picture sends a quarter of it for a second.
        qos.ratio = 1.0;
        qos.store_bitrate(20_000);
        qos.private_level = Some(0.8);
        qos.update_display_data("test", 0, 0);
        qos.advance_ms(1000);
        qos.user_network_delay(1, 20);
        qos.update_display_data("test", 60, 625_000);
        let clean_second = Some(CleanSecond {
            sent: 0.25,
            asked: 1.0,
        });
        assert_eq!(qos.private_clean, clean_second);
        // Then a key frame: the picture sends everything it is asked for.  The
        // burst's first reply comes back 230 ms over the path, half a second
        // into the second, and the second closes on it before the next reply.
        qos.advance_ms(550);
        qos.user_network_delay(1, 250);
        qos.advance_ms(150);
        qos.update_display_data("test", 42, 1_750_000);
        assert_eq!(
            qos.private_clean, clean_second,
            "the second the burst's reply falls in leaves the clean one before it"
        );
        // The next reply, sent a hundred milliseconds after the first, is 370 ms
        // longer still: a burst of 4.7 times the link.  From that rise alone the
        // level would be a fifth of the bitrate, less the margin.  The link
        // carried a quarter a second ago, so the level is held between the two.
        qos.advance_ms(320);
        qos.user_network_delay(1, 620);
        assert!(
            close(
                qos.private_level.unwrap(),
                0.25f32.sqrt() / PRIVATE_LEVEL_MARGIN
            ),
            "{:?}",
            qos.private_level
        );
        assert!(1.0 / (4.7 * PRIVATE_LEVEL_MARGIN) < 0.2);
        assert_eq!(qos.private_clean, None, "the cut spends the clean second");
        // The rise of 4.7 is one frame.  The bitrate lands at nine tenths of
        // the level the clean second gives, not at that rise.
        let landed = 0.25f32.sqrt() / PRIVATE_LEVEL_MARGIN * PRIVATE_CUT_TO_LEVEL;
        assert!(landed > (PRIVATE_LAND / 4.7).clamp(PRIVATE_CUT_FLOOR, PRIVATE_CUT_MAX));
        assert!(close(qos.ratio(), landed), "{}", qos.ratio());
    }

    #[test]
    fn private_session_raises_the_bitrate_only_while_the_picture_uses_it() {
        let mut qos = private_qos();
        // Asked for a tenth of 20 Mbps.  The picture changes every frame but
        // needs a tenth of that: a blinking cursor, a spinner, a clock.
        qos.ratio = BR_MIN_HIGH_RESOLUTION;
        qos.store_bitrate(2000);
        qos.update_display_data("test", 0, 0);
        for _ in 0..5 {
            qos.advance_ms(1000);
            qos.user_network_delay(1, 20);
            qos.update_display_data("test", 60, 25_000);
        }
        assert_eq!(
            qos.ratio, BR_MIN_HIGH_RESOLUTION,
            "a picture that sends a tenth of what it is asked for earns no step"
        );
        assert_eq!(qos.private_level, None);
        // The picture turns busy and takes everything it is asked for.  The
        // bitrate ramps, as the video loop stores each new one, until the
        // picture no longer uses half of it.
        let mut ratios = Vec::new();
        for _ in 0..6 {
            qos.advance_ms(1000);
            qos.user_network_delay(1, 20);
            qos.update_display_data("test", 60, 250_000);
            qos.store_bitrate((qos.ratio * 20_000.0) as u32);
            ratios.push(qos.ratio);
        }
        let step = |steps: u32| (BR_MIN_HIGH_RESOLUTION * PRIVATE_RAMP.powi(steps as i32)).min(1.0);
        for (ratio, expected) in ratios.iter().zip([step(1), step(2), step(3)]) {
            assert!(close(*ratio, expected), "{ratios:?}");
        }
        // Asked for 5.5 Mbps, the picture goes on sending 2 Mbps, and the
        // bitrate stops there: 2 of 5.5 is under the half.
        assert!(
            ratios[3..].iter().all(|ratio| close(*ratio, step(3))),
            "no step for a picture that uses less than half: {ratios:?}"
        );
        assert!(step(3) * 20_000.0 > 4000.0, "{}", step(3));
    }

    #[test]
    fn private_session_comes_back_to_the_level_for_a_light_picture_and_probes_no_further() {
        let mut qos = private_qos();
        // The link congested at 2 Mbps of 20: the level is known, the bitrate
        // was cut to the least, and the hold before probing has passed.  The
        // picture moves every frame and needs 300 kbps however much it is
        // asked for.
        qos.private_level = Some(0.2);
        qos.private_probe_after = Some(qos.now());
        qos.ratio = BR_MIN_HIGH_RESOLUTION;
        qos.store_bitrate((qos.ratio * 20_000.0) as u32);
        qos.update_display_data("test", 0, 0);
        let mut ratios = Vec::new();
        for _ in 0..8 {
            qos.advance_ms(1000);
            qos.user_network_delay(1, 20);
            qos.update_display_data("test", 60, 300_000 / 8);
            qos.store_bitrate((qos.ratio * 20_000.0) as u32);
            ratios.push(qos.ratio);
        }
        let level = 0.2;
        // The link carried up to the level: the bitrate comes back to nine
        // tenths of it, a fifth a second to seven tenths and five percent to
        // nine.
        let expected = [
            BR_MIN_HIGH_RESOLUTION * PRIVATE_GROW_FAST,
            BR_MIN_HIGH_RESOLUTION * PRIVATE_GROW_FAST * PRIVATE_GROW_FAST,
            BR_MIN_HIGH_RESOLUTION * PRIVATE_GROW_FAST * PRIVATE_GROW_FAST * PRIVATE_GROW_SLOW,
            BR_MIN_HIGH_RESOLUTION
                * PRIVATE_GROW_FAST
                * PRIVATE_GROW_FAST
                * PRIVATE_GROW_SLOW.powi(2),
            BR_MIN_HIGH_RESOLUTION
                * PRIVATE_GROW_FAST
                * PRIVATE_GROW_FAST
                * PRIVATE_GROW_SLOW.powi(3),
            BR_MIN_HIGH_RESOLUTION
                * PRIVATE_GROW_FAST
                * PRIVATE_GROW_FAST
                * PRIVATE_GROW_SLOW.powi(4),
            BR_MIN_HIGH_RESOLUTION
                * PRIVATE_GROW_FAST
                * PRIVATE_GROW_FAST
                * PRIVATE_GROW_SLOW.powi(5),
        ];
        for (ratio, expected) in ratios.iter().zip(expected) {
            assert!(close(*ratio, expected), "{ratios:?}");
        }
        assert!(
            ratios[5] < level * PRIVATE_GROW_SLOW_BELOW,
            "still under nine tenths of the level a step earlier: {ratios:?}"
        );
        assert!(
            ratios[6] >= level * PRIVATE_GROW_SLOW_BELOW,
            "nine tenths of the level are reached: {ratios:?}"
        );
        assert!(
            ratios[7..].iter().all(|ratio| close(*ratio, ratios[6])),
            "a light picture probes no further: {ratios:?}"
        );
        // The picture turns busy and takes everything it is asked for: the
        // probe past the level is earned again.
        qos.advance_ms(1000);
        qos.user_network_delay(1, 20);
        qos.update_display_data("test", 60, (ratios[6] * 20_000.0 * 125.0) as usize);
        let probed = ratios[6] * PRIVATE_PROBE;
        assert!(close(qos.ratio(), probed), "{}", qos.ratio());
        assert!(probed > level, "the probe is above the level");
    }

    #[test]
    fn private_session_finds_the_level_from_what_the_stream_sent() {
        let mut qos = private_qos();
        // Asked for 6000 kbps, the picture sends 3000.
        qos.update_display_data("test", 0, 0);
        qos.advance_ms(1000);
        qos.store_bitrate(6000);
        qos.update_display_data("test", 0, 3_000_000 / 8);
        let mut clock = 1000;
        for (at, delay) in [
            (1020, 20),
            (1070, 20),
            (1120, 20),
            (1170, 20),
            (1320, 120),
            (1470, 220),
        ] {
            qos.advance_ms(at - clock);
            clock = at;
            qos.user_network_delay(1, delay);
        }
        // The stream ran three times the link, so the cut lands at a fifth of
        // the bitrate. The level is half of what the ratio alone says, since the
        // picture needed half, and the cut does not land above nine tenths of it.
        let level = 1.0 * 0.5 / (3.0 * PRIVATE_LEVEL_MARGIN);
        assert!(
            close(qos.private_level.unwrap(), level),
            "{:?}",
            qos.private_level
        );
        assert!(
            close(qos.ratio(), level * PRIVATE_CUT_TO_LEVEL),
            "{}",
            qos.ratio()
        );
    }

    #[test]
    fn user_fps_limit_keeps_the_request_apart_from_decode_backpressure() {
        let mut qos = stable_qos();
        assert_eq!(qos.user_fps_limit(), FPS);
        qos.user_custom_fps(1, 120);
        assert_eq!(qos.user_fps_limit(), 120);
        qos.user_auto_adjust_fps(1, 15);
        assert_eq!(qos.user_fps_limit(), 120);
    }

    #[test]
    fn response_timeout_recovers_in_two_good_replies() {
        let mut qos = stable_qos();
        qos.user_delay_response_elapsed(1, 3000);
        assert_eq!(qos.fps(), 7);
        qos.user_network_delay(1, 3200);
        assert_eq!(
            qos.fps(),
            7,
            "the late reply belongs to the stall that was braked"
        );
        qos.user_delay_response_elapsed(1, 0);
        qos.user_network_delay(1, 10);
        assert_eq!(
            qos.fps(),
            8,
            "one good reply must not restore the full frame rate"
        );
        qos.user_network_delay(1, 10);
        assert_eq!(
            qos.fps(),
            FPS,
            "the second good reply restores the frame rate"
        );
        qos.user_network_delay(1, 10);
        assert_eq!(qos.fps(), FPS, "the third keeps the restored frame rate");
    }

    #[test]
    fn restore_aims_lower_after_a_restore_that_congested() {
        let mut qos = stable_qos();
        for _ in 0..2 {
            qos.user_network_delay(1, 1200);
        }
        assert_eq!(qos.fps(), 8);
        qos.user_network_delay(1, 10);
        qos.user_network_delay(1, 10);
        assert_eq!(qos.fps(), FPS);
        // The restored level congests at once, so the next restore aims lower.
        for _ in 0..3 {
            qos.user_network_delay(1, 400);
        }
        assert!(qos.fps() < FPS);
        qos.user_network_delay(1, 10);
        qos.user_network_delay(1, 10);
        assert!(
            qos.fps() < FPS,
            "no return to the level that failed: {}",
            qos.fps()
        );
        qos.user_network_delay(1, 10);
        assert_eq!(qos.fps(), FPS, "ordinary recovery can still reach the cap");
    }

    mod adaptation;
    mod baseline;
    mod jitter;
    mod recovery;
    mod sim;
    mod smoke;
    mod startup;
}
