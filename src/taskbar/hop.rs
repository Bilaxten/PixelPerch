//! An app's icon jumping for a new notification: which apps jump, how high,
//! and the frames of it. A tucked dock comes out for it as for a flashing
//! window (see `hide`).

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use windows::Win32::UI::WindowsAndMessaging::{KillTimer, SetTimer};

use super::hide::Place;
use super::Host;
use crate::notifications::store::{NotifItem, is_muted};

/// One frame.
pub const FRAME_MS: u32 = 15;
/// How high the first hop goes (DIP), where the dock has the room.
const HEIGHT: f32 = 12.0;
/// Each hop: how long (s) and how high next to the first.
const ARCS: [(f32, f32); 3] = [(0.6, 1.0), (0.5, 0.5), (0.4, 0.25)];
/// A dock that has to come out first is about there after this.
const SLIDE: Duration = Duration::from_millis(250);

/// How high an icon is `t` seconds into its jump, 0 to 1 of the first hop.
pub fn curve(t: f32) -> f32 {
    let mut left = t;
    for (long, high) in ARCS {
        if left < 0.0 {
            break;
        }
        if left < long {
            let u = left / long;
            return high * 4.0 * u * (1.0 - u);
        }
        left -= long;
    }
    0.0
}

fn length() -> f32 {
    ARCS.iter().map(|(long, _)| long).sum()
}

/// When the first hop is at height `h` on its way up: a jump started again
/// goes on from where the icon is, without a snap.
fn rise_to(h: f32) -> f32 {
    ARCS[0].0 * (1.0 - (1.0 - h.clamp(0.0, 1.0)).sqrt()) / 2.0
}

/// The lift (DIP) at height `h` with `room` above the icon and its badge.
pub fn lift(h: f32, room: f32) -> f32 {
    h * HEIGHT.min(room).max(0.0)
}

/// The jumps under way, by the button's key. A `pace` over 1 takes longer
/// (see `BarSpeed`).
#[derive(Default)]
pub struct Hops(HashMap<String, Instant>);

impl Hops {
    /// The app of button `key` jumps, `wait` from now.
    pub fn jump(&mut self, key: &str, now: Instant, wait: Duration, pace: f32) {
        let start = match self.0.get(key) {
            // Not begun yet: it will.
            Some(&s) if s > now => s,
            Some(&s) if elapsed(s, now, pace) < length() => {
                let back = Duration::from_secs_f32(rise_to(curve(elapsed(s, now, pace))) * pace);
                now.checked_sub(back).unwrap_or(now)
            }
            _ => now + wait,
        };
        self.0.insert(key.to_string(), start);
    }

    pub fn height(&self, key: &str, now: Instant, pace: f32) -> f32 {
        self.0.get(key).map_or(0.0, |&s| curve(elapsed(s, now, pace)))
    }

    pub fn jumping(&self, key: &str) -> bool {
        self.0.contains_key(key)
    }

    /// Forgets the jumps that are over.
    pub fn prune(&mut self, now: Instant, pace: f32) {
        self.0.retain(|_, s| elapsed(*s, now, pace) < length());
    }
}

/// Seconds into a jump that started at `start`; 0 while it waits to.
fn elapsed(start: Instant, now: Instant, pace: f32) -> f32 {
    now.saturating_duration_since(start).as_secs_f32() / pace.max(0.1)
}

/// What tells one notification from another: Windows uses ids again.
pub type Known = HashSet<(u32, String)>;

pub fn known(all: &[NotifItem]) -> Known {
    all.iter().map(|n| (n.id, n.aumid.to_lowercase())).collect()
}

/// The notifications that weren't in the last list. None of the first list:
/// what was already there at start isn't news.
pub fn fresh(before: Option<&Known>, all: &[NotifItem]) -> Vec<NotifItem> {
    let Some(before) = before else { return Vec::new() };
    all.iter().filter(|n| !before.contains(&(n.id, n.aumid.to_lowercase()))).cloned().collect()
}

/// The buttons that jump for `fresh`, each once. A button is its app ids
/// (lower case, as for the badge) and whether its app is in front.
pub fn jumpers(buttons: &[(Vec<String>, bool)], fresh: &[NotifItem], muted: &[String]) -> Vec<usize> {
    let apps: HashSet<String> = fresh.iter().filter(|n| !n.aumid.is_empty() && !is_muted(&n.app, muted)).map(|n| n.aumid.to_lowercase()).collect();
    let jumps = |(ids, front): &(Vec<String>, bool)| !front && ids.iter().any(|id| apps.contains(id));
    buttons.iter().enumerate().filter(|(_, b)| jumps(b)).map(|(i, _)| i).collect()
}

impl Host {
    /// New notifications: their apps' icons jump, and a tucked dock comes out
    /// to show it, as for a flashing window. With Windows' animations off it
    /// only comes out.
    pub(super) fn jump_for(&mut self, fresh: &[NotifItem]) {
        if !self.cfg.bounce || fresh.is_empty() {
            return;
        }
        let (now, pace) = (Instant::now(), self.cfg.speed.pace());
        let animate = crate::ui::hover::animations_on();
        let active = self.tasks.active();
        for i in 0..self.bars.len() {
            let groups = self.bar_groups(i);
            let buttons: Vec<_> = groups.iter().map(|g| (self.app_ids(g), active.is_some_and(|a| g.windows.contains(&a)))).collect();
            let parts = &self.bars[i].parts;
            // Apps under "more" have no icon to jump.
            let shown = if parts.more.is_some() { parts.tasks.len() } else { usize::MAX };
            let jumping: Vec<usize> = jumpers(&buttons, fresh, &self.muted).into_iter().filter(|&k| k < shown).collect();
            let next = self.bars[i].hiding.flash();
            // Not over a fullscreen app.
            if jumping.is_empty() || next.place() != Place::Out {
                continue;
            }
            if animate {
                let wait = if self.bars[i].hiding.place() == Place::Out { Duration::ZERO } else { SLIDE };
                for k in jumping {
                    self.hops.jump(&groups[k].key, now, wait, pace);
                }
            }
            self.apply_hiding(i, next);
            // Also starts the frames (see `arm_hops`).
            self.redraw(i);
        }
    }

    /// Runs dock `i`'s frames while one of its apps jumps; asked on every
    /// draw, so a dock made or brought out mid-jump finishes it.
    pub(super) fn arm_hops(&self, i: usize) {
        if self.bar_groups(i).iter().any(|g| self.hops.jumping(&g.key)) {
            unsafe {
                SetTimer(Some(self.bars[i].hwnd), super::TIMER_HOP, FRAME_MS, None);
            }
        }
    }

    pub(super) fn on_hop_timer(&mut self, i: usize) {
        let (now, pace) = (Instant::now(), self.cfg.speed.pace());
        self.hops.prune(now, pace);
        let out = self.bars[i].hiding.place() == Place::Out;
        let groups = self.bar_groups(i);
        if out {
            let heights: Vec<f32> = groups.iter().map(|g| self.hops.height(&g.key, now, pace)).collect();
            self.bars[i].draw_hops(&self.dev, &self.text, &self.theme, &heights);
        }
        if !out || !groups.iter().any(|g| self.hops.jumping(&g.key)) {
            unsafe {
                let _ = KillTimer(Some(self.bars[i].hwnd), super::TIMER_HOP);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn note(id: u32, aumid: &str, app: &str) -> NotifItem {
        NotifItem { id, aumid: aumid.into(), app: app.into(), title: String::new(), body: String::new(), at_ms: 0 }
    }

    #[test]
    fn three_hops_each_lower_end_on_the_ground_after_a_second_and_a_half() {
        assert!((length() - 1.5).abs() < 1e-6);
        let peaks = [curve(0.3), curve(0.85), curve(1.3)];
        assert!(peaks.iter().zip([1.0, 0.5, 0.25]).all(|(a, b)| (a - b).abs() < 1e-5), "{peaks:?}");
        for t in [-1.0, 0.0, 0.6, 1.1, 1.5, 9.0] {
            assert!(curve(t).abs() < 1e-5, "{t}");
        }
        assert!((0..1500).all(|ms| (curve(ms as f32 / 1000.0) - curve((ms + 1) as f32 / 1000.0)).abs() < 0.01), "no jumps in the curve");
    }

    #[test]
    fn the_lift_stays_within_the_room_there_is() {
        assert_eq!((lift(1.0, 40.0), lift(1.0, 7.0), lift(0.5, 40.0), lift(1.0, -3.0)), (HEIGHT, 7.0, HEIGHT / 2.0, 0.0));
    }

    #[test]
    fn a_new_notification_during_a_jump_goes_on_from_where_the_icon_is() {
        let t0 = Instant::now();
        for ms in [100, 300, 450, 700, 1200, 1499] {
            let mut h = Hops::default();
            h.jump("a", t0, Duration::ZERO, 1.0);
            let later = t0 + Duration::from_millis(ms);
            let before = h.height("a", later, 1.0);
            h.jump("a", later, Duration::ZERO, 1.0);
            assert!((h.height("a", later, 1.0) - before).abs() < 1e-3, "{ms}");
            // The whole first hop is still to come.
            h.prune(later + Duration::from_millis(1100), 1.0);
            assert!(h.jumping("a"), "{ms}");
        }
    }

    #[test]
    fn a_jump_waits_for_the_dock_and_is_forgotten_when_over() {
        let t0 = Instant::now();
        let mut h = Hops::default();
        h.jump("a", t0, SLIDE, 1.0);
        h.jump("a", t0 + Duration::from_millis(100), Duration::ZERO, 1.0);
        assert_eq!(h.height("a", t0 + Duration::from_millis(200), 1.0), 0.0);
        assert!(h.height("a", t0 + SLIDE + Duration::from_millis(300), 1.0) > 0.99);
        // A calm dock takes longer.
        h.prune(t0 + SLIDE + Duration::from_millis(1600), 1.5);
        assert!(h.jumping("a"));
        h.prune(t0 + SLIDE + Duration::from_millis(1600), 1.0);
        assert!(!h.jumping("a"));
    }

    #[test]
    fn what_was_there_at_start_is_not_new() {
        let first = [note(1, "Mail", "Mail")];
        assert!(fresh(None, &first).is_empty());
        let before = known(&first);
        let now = [note(1, "MAIL", "Mail"), note(2, "mail", "Mail")];
        assert_eq!(fresh(Some(&before), &now).iter().map(|n| n.id).collect::<Vec<_>>(), [2]);
        // An empty first list counts too, and a reused id is another app's news.
        assert_eq!(fresh(Some(&Known::new()), &first).len(), 1);
        assert_eq!(fresh(Some(&before), &[note(1, "chat", "Chat")]).len(), 1);
    }

    #[test]
    fn each_app_with_news_jumps_once_unless_in_front_muted_or_not_on_the_dock() {
        let button = |id: &str, front| (vec![id.to_string()], front);
        let buttons = [button("mail", false), button("chat", true), button("news", false), button("idle", false)];
        let fresh = [note(1, "Mail", "Mail"), note(2, "MAIL", "Mail"), note(3, "chat", "Chat"), note(4, "news", "News"), note(5, "gone", "Gone"), note(6, "", "?")];
        assert_eq!(jumpers(&buttons, &fresh, &[]), [0, 2]);
        assert_eq!(jumpers(&buttons, &fresh, &["news".into()]), [0]);
        assert!(jumpers(&buttons, &[], &[]).is_empty());
    }
}
