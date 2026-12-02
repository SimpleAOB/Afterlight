//! Auto quality: picks resolution, frame rate and bitrate while live, from the
//! viewers alone (nothing is measured through the relay).
//!
//! Every viewer connection runs WebRTC bandwidth estimation (TWCC): the
//! browser reports when each packet arrived, and the estimator works out how
//! much that path carries. When a viewer connects, the estimator probes above
//! the current rate (short bursts of padding, Auto's "ceiling"), which acts as
//! a speed test between the two peers. Other uploads on the connection show
//! up as delay, so the estimates drop and the stream makes room.
//!
//! The bitrate target is `auto_pct` of the weakest viewer's estimate. The PC
//! encodes once for everyone, so the weakest connection sets the quality.
//! The bitrate follows every second (down at once, up gently); the picture
//! size only changes when the target stays outside the current step for a
//! while, since a change restarts the encoder (a short pause).

use std::time::{Duration, Instant};

/// Auto never goes above this height: 4K60 in a browser tab costs viewers a
/// lot of decoding for little gain. Custom still allows Native.
pub const MAX_AUTO_HEIGHT: u32 = 1440;

/// Bits per pixel per frame for the lowest and highest useful bitrate of a step
/// (H.264, game content).
const BPP_MIN: f64 = 0.045;
const BPP_MAX: f64 = 0.1;

#[derive(Clone, Debug, PartialEq)]
pub struct Step {
    /// Settings::height value (0 = the monitor's own).
    pub height: u32,
    pub fps: u32,
    pub min_kbps: u32,
    pub max_kbps: u32,
}

/// Steps from best to worst for a monitor of this size.
pub fn steps(native_w: u32, native_h: u32) -> Vec<Step> {
    let (nw, nh) = (native_w.max(1) as f64, native_h.max(1));
    let mut list: Vec<(u32, u32)> = Vec::new();
    let top = if native_h <= MAX_AUTO_HEIGHT { 0 } else { MAX_AUTO_HEIGHT };
    list.push((top, 60));
    for h in [1080, 720] {
        let real = if top == 0 { native_h } else { top };
        if h < real && (real - h) * 20 > real {
            list.push((h, 60));
        }
    }
    list.push((720.min(native_h), 30));
    list.push((540.min(native_h), 30));
    list.dedup();
    let n = list.len();
    list.into_iter()
        .enumerate()
        .map(|(i, (height, fps))| {
            let h = (if height == 0 { nh } else { height.min(nh) }) as f64;
            let w = nw * h / nh as f64;
            let px = w * h * fps as f64;
            Step {
                height: if height >= nh { 0 } else { height },
                fps,
                min_kbps: if i + 1 == n { 0 } else { (px * BPP_MIN / 1000.0) as u32 },
                max_kbps: ((px * BPP_MAX / 1000.0) as u32).clamp(1500, 50_000),
            }
        })
        .collect()
}

/// Best step a bitrate can carry.
pub fn pick(steps: &[Step], kbps: u32) -> usize {
    steps.iter().position(|s| s.min_kbps <= kbps).unwrap_or(steps.len() - 1)
}

/// How long the target must stay above the next step up (or below the
/// current one) before the picture changes, and the least time between changes.
const UP_AFTER: Duration = Duration::from_secs(10);
const DOWN_AFTER: Duration = Duration::from_secs(3);
const MIN_GAP_UP: Duration = Duration::from_secs(20);
const MIN_GAP_DOWN: Duration = Duration::from_secs(5);

pub struct Auto {
    pub steps: Vec<Step>,
    pub cur: usize,
    pub kbps: u32,
    /// Step the target points at, and since when.
    leaning: Option<(usize, Instant)>,
    last_switch: Instant,
}

/// Where Auto starts before any viewer has been measured (about 1080p60).
pub const START_KBPS: u32 = 8000;

impl Auto {
    pub fn new(native_w: u32, native_h: u32) -> Auto {
        let steps = steps(native_w, native_h);
        let cur = pick(&steps, START_KBPS);
        let kbps = START_KBPS.min(steps[cur].max_kbps);
        // The first step up may come as soon as it has held for UP_AFTER.
        let last_switch = Instant::now().checked_sub(MIN_GAP_UP).unwrap_or_else(Instant::now);
        Auto { steps, cur, kbps, leaning: None, last_switch }
    }

    pub fn step(&self) -> &Step {
        &self.steps[self.cur]
    }

    /// How far each viewer's estimator probes: well above the best step, so
    /// the estimate shows what the path can carry, not just what we send.
    pub fn ceiling(&self) -> u32 {
        (self.steps[0].max_kbps * 2).min(100_000)
    }

    /// One tick (about every second). `weakest`: lowest bandwidth estimate
    /// among watching viewers (None: nobody measured yet, keep going as is);
    /// `pct`: share of it to use. Returns a new step index when the picture
    /// should change.
    pub fn tick(&mut self, now: Instant, weakest: Option<u32>, pct: u32) -> Option<usize> {
        let Some(est) = weakest else {
            self.leaning = None;
            return None;
        };
        let target = ((est as u64 * pct as u64 / 100) as u32).max(500);

        let want = pick(&self.steps, target);
        let mut switched = None;
        if want == self.cur {
            self.leaning = None;
        } else {
            let since = match self.leaning {
                Some((w, t)) if w == want => t,
                _ => {
                    self.leaning = Some((want, now));
                    now
                }
            };
            let held = now.duration_since(since);
            let gap = now.duration_since(self.last_switch);
            let go = if want > self.cur {
                held >= DOWN_AFTER && gap >= MIN_GAP_DOWN
            } else {
                // Up only with some margin over the step's floor.
                target >= self.steps[want].min_kbps * 115 / 100 && held >= UP_AFTER && gap >= MIN_GAP_UP
            };
            if go {
                // Going up: one step at a time.
                self.cur = if want < self.cur { self.cur - 1 } else { want };
                self.leaning = None;
                self.last_switch = now;
                switched = Some(self.cur);
            }
        }

        let goal = target.min(self.steps[self.cur].max_kbps);
        // Down at once, up by at most 15 % a tick (the estimator probes ahead).
        self.kbps = if goal <= self.kbps { goal } else { goal.min(self.kbps + (self.kbps * 15 / 100).max(250)) }.max(500);
        switched
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn steps_4k() {
        let s = steps(3840, 2160);
        let hs: Vec<(u32, u32)> = s.iter().map(|x| (x.height, x.fps)).collect();
        assert_eq!(hs, vec![(1440, 60), (1080, 60), (720, 60), (720, 30), (540, 30)]);
        assert!(s.windows(2).all(|w| w[0].min_kbps > w[1].min_kbps));
        assert_eq!(s.last().unwrap().min_kbps, 0);
        // 1440p60 needs ~10 Mbps, tops out ~22.
        assert!((9000..11000).contains(&s[0].min_kbps), "{:?}", s[0]);
        assert!((20000..24000).contains(&s[0].max_kbps), "{:?}", s[0]);
    }

    #[test]
    fn steps_1080() {
        let s = steps(1920, 1080);
        let hs: Vec<(u32, u32)> = s.iter().map(|x| (x.height, x.fps)).collect();
        assert_eq!(hs, vec![(0, 60), (720, 60), (720, 30), (540, 30)]);
    }

    #[test]
    fn climbs_on_a_fast_viewer() {
        let t0 = Instant::now();
        let mut a = Auto::new(3840, 2160);
        assert_eq!(a.step().height, 1080);
        assert_eq!(a.tick(t0, None, 80), None);
        let mut t = t0;
        for _ in 0..40 {
            a.tick(t, Some(150_000), 80);
            t += Duration::from_secs(1);
        }
        assert_eq!(a.cur, 0);
        assert_eq!(a.kbps, a.steps[0].max_kbps);
    }

    #[test]
    fn follows_weak_viewer_down_then_up() {
        let t0 = Instant::now();
        let mut a = Auto::new(2560, 1440);
        for i in 0..15 {
            a.tick(t0 + Duration::from_secs(i), Some(60_000), 85);
        }
        assert_eq!(a.cur, 0);
        let t0 = t0 + Duration::from_secs(40);
        // A viewer on ~5 Mbps: bitrate drops at once, picture after 3 s.
        assert_eq!(a.tick(t0, Some(5000), 85), None);
        assert!(a.kbps <= 4250);
        assert_eq!(a.tick(t0 + Duration::from_secs(1), Some(5000), 85), None);
        let down = a.tick(t0 + Duration::from_secs(6), Some(5000), 85);
        assert!(down.is_some());
        assert_eq!(a.step().height, 720);
        // They leave: back up one step at a time, not before 20 s.
        let mut t = t0 + Duration::from_secs(7);
        let mut ups = vec![];
        for _ in 0..120 {
            if let Some(i) = a.tick(t, Some(60_000), 85) {
                ups.push((i, t.duration_since(t0).as_secs()));
            }
            t += Duration::from_secs(1);
        }
        assert_eq!(ups.first().map(|u| u.0), Some(1));
        assert!(ups[0].1 >= 26);
        assert_eq!(a.cur, 0);
    }
}
