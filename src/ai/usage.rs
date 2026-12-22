//! How much of the ChatGPT, Claude and Gemini plans is used up, for the bars
//! in their tiles. Each is asked the way its own program on this PC does it:
//! Codex and Antigravity by starting their command line for a moment, Claude
//! with the sign-in Claude Code keeps. That sign-in is only read, never
//! renewed, and goes nowhere but to Anthropic.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::channel;
use std::time::{Duration, Instant};

use chrono::{DateTime, Datelike, Local, Timelike, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use windows::Win32::System::Threading::CREATE_NO_WINDOW;

use crate::calendar::dates::Day;
use crate::config::data_dir;
use crate::events::{AppEvent, EventSender};
use crate::net::{self, Net};
use crate::{kept, log};

/// Asked again when the tab opens, but not sooner than this.
const AGAIN: Duration = Duration::from_secs(5 * 60);
/// Turning past the tab takes less, and then nothing is asked.
const OPEN_FIRST: Duration = Duration::from_millis(150);
/// A command line that says nothing for this long is ended.
const PATIENCE: Duration = Duration::from_secs(20);
/// Numbers older than this (s) are shown with their time.
const OLD: i64 = 15 * 60;
const DAY: i64 = 24 * 60 * 60;

const CLAUDE_URL: &str = "https://api.anthropic.com/api/oauth/usage";
const CODEX_ASK: &str = concat!(
    r#"{"id":1,"method":"initialize","params":{"clientInfo":{"name":"pixelperch","title":"PixelPerch","version":""#,
    env!("CARGO_PKG_VERSION"),
    r#""}}}"#,
    "\n",
    r#"{"method":"initialized"}"#,
    "\n",
    r#"{"id":2,"method":"account/rateLimits/read"}"#,
    "\n"
);

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Service {
    ChatGpt,
    Claude,
    Gemini,
}

impl Service {
    const ALL: [Service; 3] = [Service::ChatGpt, Service::Claude, Service::Gemini];

    /// Whose tile `name` is, built in or added.
    pub fn of(name: &str) -> Option<Service> {
        let n = name.to_lowercase();
        let has = |w| super::has_word(&n, w);
        if has("chatgpt") || has("codex") {
            Some(Service::ChatGpt)
        } else if has("claude") {
            Some(Service::Claude)
        } else {
            has("gemini").then_some(Service::Gemini)
        }
    }

    /// What is asked, or read, on this PC.
    fn source(self) -> Option<PathBuf> {
        let (base, rest) = match self {
            Service::ChatGpt => ("LOCALAPPDATA", r"Programs\OpenAI\Codex\bin\codex.exe"),
            Service::Claude => ("USERPROFILE", r".claude\.credentials.json"),
            Service::Gemini => ("LOCALAPPDATA", r"agy\bin\agy.exe"),
        };
        let path = PathBuf::from(std::env::var_os(base)?).join(rest);
        path.is_file().then_some(path)
    }

    fn ask(self) -> Option<Usage> {
        let source = self.source()?;
        match self {
            Service::ChatGpt => run(&source, &["app-server"], CODEX_ASK, codex),
            Service::Claude => claude_now(&source),
            Service::Gemini => run(&source, &["usage", "--json"], "", gemini),
        }
    }
}

/// One limit: how much of it is used (0..=1) and when it starts over.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Limit {
    used: f32,
    /// Unix time (s).
    resets: Option<i64>,
}

impl Limit {
    /// What is used at `now`: not known once it has started over since.
    pub fn used(&self, now: i64) -> Option<f32> {
        self.resets.is_none_or(|t| t > now).then(|| self.used.clamp(0.0, 1.0))
    }

    /// When it starts over, while that is still to come.
    pub fn resets(&self, now: i64) -> Option<String> {
        self.resets.filter(|t| *t > now).and_then(|t| moment(t, now))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Usage {
    pub five_hours: Option<Limit>,
    pub week: Option<Limit>,
    /// When it was asked, Unix time (s).
    at: i64,
}

impl Usage {
    fn new(five_hours: Option<Limit>, week: Option<Limit>) -> Option<Usage> {
        (five_hours.is_some() || week.is_some()).then(|| Usage { five_hours, week, at: now() })
    }

    /// When it was asked, if that is a while ago.
    pub fn old(&self, now: i64) -> Option<String> {
        (now - self.at > OLD).then(|| moment(self.at, now)).flatten()
    }
}

pub fn now() -> i64 {
    Utc::now().timestamp()
}

/// "14:20", or "Mon 14:20" when it is a day or more away.
fn moment(t: i64, now: i64) -> Option<String> {
    let at = DateTime::from_timestamp(t, 0)?.with_timezone(&Local);
    let time = crate::taskbar::clock::time_of((at.hour() * 60 + at.minute()) as u16);
    if (t - now).abs() < DAY {
        return Some(time);
    }
    let day = Day { year: at.year(), month: at.month() as u8, day: at.day() as u8 };
    Some(format!("{} {time}", day.text("ddd")))
}

/// What the tab knows of every plan, from the last time it was asked.
#[derive(Default)]
pub struct Board {
    known: BTreeMap<Service, Usage>,
    /// Those with a program or sign-in on this PC.
    there: Vec<Service>,
    waiting: Vec<Service>,
    asked: BTreeMap<Service, Asked>,
}

struct Asked {
    since: Instant,
    /// Set by whoever comes first: the thread that asks, or the closing tab,
    /// which calls it off.
    settled: Arc<AtomicBool>,
}

/// What a tile shows of its plan.
pub enum Shown {
    Usage(Usage),
    Waiting,
    Failed,
}

impl Board {
    /// Those to ask now: not asked yet, or a while ago.
    fn due(&self) -> Vec<Service> {
        self.there.iter().copied().filter(|s| self.asked.get(s).is_none_or(|a| a.since.elapsed() >= AGAIN)).collect()
    }

    /// The tab opened with tiles for `services`.
    pub fn open(&mut self, services: &[Service], tx: &EventSender) {
        self.there = Service::ALL.into_iter().filter(|s| services.contains(s) && s.source().is_some()).collect();
        let due = self.due();
        if due.is_empty() {
            return;
        }
        if self.asked.is_empty() && self.known.is_empty() {
            self.known = kept::load(&file());
        }
        for service in due {
            let settled = Arc::new(AtomicBool::new(false));
            self.asked.insert(service, Asked { since: Instant::now(), settled: settled.clone() });
            self.waiting.push(service);
            let tx = tx.clone();
            net::spawn("ai-usage", move || {
                std::thread::sleep(OPEN_FIRST);
                if !settled.swap(true, Ordering::Relaxed) {
                    tx.send(AppEvent::AiUsage { service, usage: service.ask() });
                }
            });
        }
    }

    pub fn close(&mut self) {
        let asked = &mut self.asked;
        asked.retain(|_, a| a.settled.swap(true, Ordering::Relaxed));
        self.waiting.retain(|s| asked.contains_key(s));
    }

    /// An answer came; without one, the last numbers stay.
    pub fn heard(&mut self, service: Service, usage: Option<Usage>) {
        self.waiting.retain(|s| *s != service);
        let Some(usage) = usage else { return log::debug(&format!("ai usage: no answer for {service:?}")) };
        self.known.insert(service, usage);
        if let Err(e) = kept::save(&file(), &self.known) {
            log::debug(&format!("ai usage: not kept: {e}"));
        }
    }

    /// `None`: nothing on this PC knows this plan.
    pub fn shown(&self, service: Service) -> Option<Shown> {
        self.there.contains(&service).then(|| match self.known.get(&service) {
            Some(u) => Shown::Usage(*u),
            None if self.waiting.contains(&service) => Shown::Waiting,
            None => Shown::Failed,
        })
    }

    /// (5-hour percent, weekly percent, minutes since it was asked) for
    /// ChatGPT, Claude and Gemini.
    #[cfg(test)]
    pub fn made_up(rows: [Option<(f32, f32, i64)>; 3]) -> Board {
        let now = now();
        let limit = |percent, minutes: i64| Some(Limit { used: percent / 100.0, resets: Some(now + minutes * 60) });
        let known = Service::ALL.into_iter().zip(rows).filter_map(|(s, row)| {
            let (five, week, ago) = row?;
            Some((s, Usage { five_hours: limit(five, 75), week: limit(week, 6000), at: now - ago * 60 }))
        });
        Board { known: known.collect(), there: Service::ALL.to_vec(), ..Default::default() }
    }

    #[cfg(test)]
    pub fn waiting_for(mut self, s: Service) -> Board {
        self.waiting.push(s);
        self
    }
}

fn file() -> PathBuf {
    data_dir().join("ai-usage.json")
}

/// Starts `program`, writes `input` to it, and gives what `pick` makes of the
/// first line it knows. The program is ended then, or when it takes too long.
fn run(program: &Path, args: &[&str], input: &str, pick: fn(&Value) -> Option<Option<Usage>>) -> Option<Usage> {
    let mut child = Command::new(program)
        .args(args)
        .current_dir(std::env::temp_dir())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW.0)
        .spawn()
        .inspect_err(|e| log::debug(&format!("ai usage: {} did not start: {e}", program.display())))
        .ok()?;
    let (mut stdin, stdout) = (child.stdin.take(), child.stdout.take());
    let (tx, rx) = channel();
    if let Some(stdout) = stdout {
        net::spawn("ai-usage-read", move || {
            let lines = BufReader::new(stdout).lines().map_while(Result::ok);
            if let Some(answer) = lines.filter_map(|l| serde_json::from_str(&l).ok()).find_map(|v| pick(&v)) {
                let _ = tx.send(answer);
            }
        });
    }
    if input.is_empty() {
        stdin = None;
    } else if let Some(pipe) = stdin.as_mut() {
        let _ = pipe.write_all(input.as_bytes()).and_then(|()| pipe.flush());
    }
    let answer = rx.recv_timeout(PATIENCE).ok().flatten();
    // Codex' server stays for as long as this end is open.
    drop(stdin);
    let _ = child.kill();
    let _ = child.wait();
    answer
}

/// Codex' answer to `account/rateLimits/read`; other lines are not for us.
fn codex(v: &Value) -> Option<Option<Usage>> {
    if v["id"] != 2 {
        return None;
    }
    let limits = &v["result"]["rateLimits"];
    let (mut five_hours, mut week) = (None, None);
    for l in [&limits["primary"], &limits["secondary"]] {
        let (Some(used), Some(minutes)) = (l["usedPercent"].as_f64(), l["windowDurationMins"].as_i64()) else { continue };
        let limit = Limit { used: used as f32 / 100.0, resets: l["resetsAt"].as_i64() };
        // Any other length has no bar to go to.
        match minutes {
            240..=360 => five_hours = Some(limit),
            8640..=11520 => week = Some(limit),
            _ => {}
        }
    }
    Some(Usage::new(five_hours, week))
}

/// `agy usage --json`: the group with Google's own models.
fn gemini(v: &Value) -> Option<Option<Usage>> {
    let groups = v["command"]["data"]["groups"].as_array()?;
    let buckets = groups.iter().filter_map(|g| g["buckets"].as_array()).flatten();
    let limit = |id: &str| {
        let b = buckets.clone().find(|b| b["id"] == id)?;
        Some(Limit { used: 1.0 - b["remaining_fraction"].as_f64()? as f32, resets: time(&b["reset_time"]) })
    };
    Some(Usage::new(limit("gemini-5h"), limit("gemini-weekly")))
}

fn claude(v: &Value) -> Option<Usage> {
    let limit = |l: &Value| Some(Limit { used: l["utilization"].as_f64()? as f32 / 100.0, resets: time(&l["resets_at"]) });
    Usage::new(limit(&v["five_hour"]), limit(&v["seven_day"]))
}

fn time(v: &Value) -> Option<i64> {
    DateTime::parse_from_rfc3339(v.as_str()?).ok().map(|t| t.timestamp())
}

fn claude_now(sign_in: &Path) -> Option<Usage> {
    let kept: Value = serde_json::from_slice(&std::fs::read(sign_in).ok()?).ok()?;
    let token = still_good(&kept, now())?;
    let headers = [("Authorization", format!("Bearer {token}")), ("anthropic-beta", "oauth-2025-04-20".into())];
    let answer = Net::direct().and_then(|n| n.json_with(CLAUDE_URL, &headers));
    claude(&answer.inspect_err(|e| log::debug(&format!("ai usage: {e}"))).ok()??)
}

/// Claude Code's token, unless it has run out: renewing it is Claude Code's.
fn still_good(kept: &Value, now: i64) -> Option<&str> {
    let o = &kept["claudeAiOauth"];
    (o["expiresAt"].as_i64()? / 1000 > now + 30).then(|| o["accessToken"].as_str()).flatten()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_tile_is_told_by_its_name() {
        assert_eq!(Service::of("ChatGPT"), Some(Service::ChatGpt));
        assert_eq!(Service::of("Claude"), Some(Service::Claude));
        assert_eq!(Service::of("Google Gemini"), Some(Service::Gemini));
        assert_eq!(Service::of("Perplexity"), None);
        assert_eq!(Service::of("Geminize"), None);
    }

    #[test]
    fn codex_limits_are_told_by_their_length() {
        let v = json!({"id": 2, "result": {"rateLimits": {
            "primary": {"usedPercent": 11, "windowDurationMins": 10080, "resetsAt": 2000},
            "secondary": {"usedPercent": 14, "windowDurationMins": 300, "resetsAt": 1000}}}});
        let u = codex(&v).unwrap().unwrap();
        assert_eq!(u.five_hours, Some(Limit { used: 0.14, resets: Some(1000) }));
        assert_eq!(u.week, Some(Limit { used: 0.11, resets: Some(2000) }));
        let month = json!({"id": 2, "result": {"rateLimits": {"primary": {"usedPercent": 11, "windowDurationMins": 43200}}}});
        assert_eq!(codex(&month), Some(None), "a month is no week");
        assert_eq!(codex(&json!({"id": 1, "result": {}})), None, "another answer: read on");
        assert_eq!(codex(&json!({"id": 2, "error": {"code": -1}})), Some(None), "refused: no use waiting");
    }

    #[test]
    fn gemini_says_what_is_left_and_only_googles_own_models_count() {
        let v = json!({"command": {"data": {"groups": [
            {"buckets": [{"id": "gemini-weekly", "remaining_fraction": 0.25, "reset_time": "1970-01-01T01:00:00Z"}, {"id": "gemini-5h", "remaining_fraction": 1}]},
            {"buckets": [{"id": "3p-weekly", "remaining_fraction": 0}]}]}}});
        let u = gemini(&v).unwrap().unwrap();
        assert_eq!(u.week, Some(Limit { used: 0.75, resets: Some(3600) }));
        assert_eq!(u.five_hours, Some(Limit { used: 0.0, resets: None }));
    }

    #[test]
    fn claude_gives_percent_and_a_time_with_its_zone() {
        let u = claude(&json!({"five_hour": {"utilization": 50.0, "resets_at": "1970-01-01T03:00:00+02:00"}, "seven_day": null})).unwrap();
        assert_eq!(u.five_hours, Some(Limit { used: 0.5, resets: Some(3600) }));
        assert_eq!(u.week, None);
        assert_eq!(claude(&json!({"error": "no"})), None);
    }

    #[test]
    fn a_sign_in_that_has_run_out_is_not_sent() {
        let kept = json!({"claudeAiOauth": {"accessToken": "t", "expiresAt": 1_000_000}});
        assert_eq!(still_good(&kept, 900), Some("t"));
        assert_eq!(still_good(&kept, 1000), None);
        assert_eq!(still_good(&json!({}), 0), None);
    }

    #[test]
    fn a_limit_that_has_started_over_is_not_known() {
        let l = Limit { used: 0.8, resets: Some(100) };
        assert_eq!((l.used(99), l.used(100)), (Some(0.8), None));
        assert!(l.resets(99).is_some() && l.resets(100).is_none());
        let far = Limit { used: 0.8, resets: Some(3 * DAY) };
        assert!(far.resets(0).unwrap().len() > far.resets(3 * DAY - 60).unwrap().len(), "the weekday only when it is days away");
    }

    #[test]
    fn each_plan_is_asked_again_only_after_a_while() {
        let mut b = Board { there: vec![Service::ChatGpt, Service::Claude], ..Default::default() };
        assert_eq!(b.due(), b.there);
        let asked = |settled| Asked { since: Instant::now(), settled: Arc::new(AtomicBool::new(settled)) };
        b.asked.insert(Service::Claude, asked(false));
        assert_eq!(b.due(), [Service::ChatGpt], "a tile added since doesn't wait for the others");
        b.waiting = vec![Service::Claude];
        b.close();
        assert!(b.waiting.is_empty() && b.due() == b.there, "turned past: not asked at all");
        b.asked.insert(Service::Claude, asked(true));
        b.waiting = vec![Service::Claude];
        b.close();
        assert_eq!((b.waiting.len(), b.due()), (1, vec![Service::ChatGpt]), "already asking: the answer still comes");
    }

    #[test]
    fn without_an_answer_the_last_numbers_stay() {
        let mut b = Board::made_up([Some((14.0, 11.0, 0)); 3]);
        b.waiting = vec![Service::Claude];
        b.heard(Service::Claude, None);
        assert!(b.waiting.is_empty() && matches!(b.shown(Service::Claude), Some(Shown::Usage(_))));
        b.known.clear();
        assert!(matches!(b.shown(Service::Claude), Some(Shown::Failed)));
        b.there.clear();
        assert!(b.shown(Service::Claude).is_none());
    }

    /// Asks the real services with this PC's sign-ins.
    #[test]
    #[ignore = "goes online"]
    fn live_usage() {
        unsafe {
            let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED);
        }
        for s in Service::ALL {
            let since = Instant::now();
            println!("{s:?} {:?} {:?}", s.ask(), since.elapsed());
        }
    }
}
