//! The line's spotlight: the one target worth knowing about right now.
//!
//! Each frame takes the first rule with something to show, from what
//! [`BuildState`] already folds:
//!
//! 1. a pending approval (the view's, not the fold's: it is not an event);
//! 2. the newest root failure — the first one, until a newer one replaces it;
//! 3. a plugin asset's download that no target waits for, past a second (no
//!    row shows it), else the longest-running target, past
//!    [`LONG_RUNNING_THRESHOLD_MS`];
//! 4. only while nothing runs, the longest wait: result lock or scratch lock,
//!    a plugin asset's download past a second, or a cache credential's past
//!    [`LONG_RUNNING_THRESHOLD_MS`] (these two are announced at once, where a
//!    lock's is only once it is long).
//!
//! An admission (pool) wait never takes the spotlight: it is the build
//! working through its own pools, which the cpu segment already shows, not
//! something it is stuck on.
//!
//! Rules 3 and 4 read the front of a set kept ordered by start time as each
//! event is folded, so a frame does constant work however many targets wait
//! (I7). A target rules 3 and 4 picked keeps the spotlight for at least
//! [`HOLD_MS`] unless a higher rule takes over or it stops waiting or running;
//! the hold is decided while folding, from event times alone, so every view of
//! one event stream — the run's own, an attached one that started late —
//! spotlights the same target at the same moment.

use std::borrow::Cow;
use std::collections::BTreeSet;

use ratatui::style::{Color, Modifier, Style};

use super::{BuildState, LONG_RUNNING_THRESHOLD_MS, LockHolder};
use crate::tui::text::clean_inline;

/// The least time rules 3 and 4 keep a target in the spotlight.
pub const HOLD_MS: u64 = 2_000;

/// Widest a root failure's reason is kept; the line cuts it further.
const REASON_MAX: usize = 120;

/// What the spotlight orders by start time, kept as events fold.
#[derive(Debug, Default)]
pub(super) struct SpotIndex {
    /// `(since, addr)` of every result-lock wait.
    pub(super) lock: BTreeSet<(u64, String)>,
    /// `(since, addr)` of every wait for a cache credential.
    pub(super) credential: BTreeSet<(u64, String)>,
    /// Those waits per credential, `(since, waiting addr)`: the group a
    /// credential spotlight names and its oldest wait.
    pub(super) by_credential: std::collections::HashMap<String, BTreeSet<(u64, String)>>,
    /// `(since, consumer addr)` of every scratch-lock wait.
    pub(super) scratch: BTreeSet<(u64, String)>,
    /// Scratch waits per cache, `(since, consumer addr)`: the group a
    /// scratch spotlight names and its oldest wait.
    pub(super) by_cache: std::collections::HashMap<String, BTreeSet<(u64, String)>>,
    /// `(active op start, addr)` of every target with an op open.
    pub(super) running: BTreeSet<(u64, String)>,
    /// The root failure rule 2 shows.
    pub(super) root_failure: Option<RootFailure>,
    /// What rules 3 and 4 picked, and since when.
    hold: Option<Held>,
}

/// A failure no dependency caused, as the spotlight shows it.
#[derive(Debug, Clone)]
pub(super) struct RootFailure {
    pub(super) at_ms: u64,
    pub(super) addr: String,
    /// Why, in a few words: `exit 101`, `timed out 10m`, or the error's first
    /// line. Control bytes already removed.
    pub(super) reason: String,
}

impl RootFailure {
    /// The spotlight's reason for a failed `ResultEnd`: its exit, its
    /// timeout, or else its error's first line, with heph's home redacted
    /// (I9).
    pub(super) fn reason(
        error: &str,
        exit_status: Option<&str>,
        timed_out: Option<&hcore::events::TimedOutData>,
        redact: &crate::tui::text::Redact,
    ) -> String {
        if let Some(t) = timed_out {
            return format!(
                "timed out {}",
                hcore::units::human_duration(std::time::Duration::from_millis(t.timeout_ms))
            );
        }
        let text = match exit_status {
            Some(s) => match s.strip_prefix("exit status: ") {
                Some(code) => Cow::Owned(format!("exit {code}")),
                None => Cow::Borrowed(s),
            },
            None => redact.apply(error.lines().next().unwrap_or("")),
        };
        let clean = clean_inline(&text);
        crate::tui::text::cut_right(&clean, REASON_MAX).into_owned()
    }

    /// Whether this failure, at `at_ms` on `addr`, replaces `self`: it is
    /// newer, or as new and first by address.
    pub(super) fn is_replaced_by(&self, at_ms: u64, addr: &str) -> bool {
        at_ms > self.at_ms || (at_ms == self.at_ms && addr < self.addr.as_str())
    }
}

/// What rules 3 and 4 hold.
#[derive(Debug, Clone, PartialEq, Eq)]
enum SpotKey {
    Lock(String),
    /// By credential: the waits for one are grouped.
    Credential(String),
    /// By cache: scratch waits are grouped.
    Scratch(String),
    /// By target: its wait for a plugin asset's download.
    Asset(String),
    /// By id: a download no target waits for.
    Download(u64),
    Run(String),
}

/// A [`SpotKey`] borrowed from the fold, so a frame allocates no key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SpotRef<'a> {
    Lock(&'a str),
    Credential(&'a str),
    Scratch(&'a str),
    Asset(&'a str),
    Download(u64),
    Run(&'a str),
}

impl SpotRef<'_> {
    /// The rule: lower is higher priority.
    fn rule(self) -> u8 {
        match self {
            Self::Run(_) | Self::Download(_) => 3,
            Self::Lock(_) | Self::Credential(_) | Self::Scratch(_) | Self::Asset(_) => 4,
        }
    }

    fn owned(self) -> SpotKey {
        match self {
            Self::Lock(a) => SpotKey::Lock(a.to_owned()),
            Self::Credential(c) => SpotKey::Credential(c.to_owned()),
            Self::Scratch(c) => SpotKey::Scratch(c.to_owned()),
            Self::Asset(a) => SpotKey::Asset(a.to_owned()),
            Self::Download(id) => SpotKey::Download(id),
            Self::Run(a) => SpotKey::Run(a.to_owned()),
        }
    }
}

impl SpotKey {
    fn as_ref(&self) -> SpotRef<'_> {
        match self {
            Self::Lock(a) => SpotRef::Lock(a),
            Self::Credential(c) => SpotRef::Credential(c),
            Self::Scratch(c) => SpotRef::Scratch(c),
            Self::Asset(a) => SpotRef::Asset(a),
            Self::Download(id) => SpotRef::Download(*id),
            Self::Run(a) => SpotRef::Run(a),
        }
    }
}

#[derive(Debug, Clone)]
struct Held {
    key: SpotKey,
    since_ms: u64,
}

/// What the spotlight shows, ready for the line to lay out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Spot {
    /// One glyph: `✦` approval, `✗` failure, `⧗` wait, `▶` run.
    pub icon: &'static str,
    pub style: Style,
    /// What it is about: a target, a scratch cache or a credential. Control bytes removed. The
    /// line shortens this, from the left, before it drops the spotlight.
    pub name: String,
    /// The rest: `exit 101`, `7 queued 31s`, `42s`. May be empty.
    pub detail: String,
}

impl Spot {
    /// A spotlit pending approval: `addr`, with `N pending` when `pending`
    /// counts more than this one.
    pub fn approval(addr: &str, pending: u64) -> Self {
        Self {
            icon: "✦",
            style: Style::default()
                .fg(Color::Magenta)
                .add_modifier(Modifier::BOLD),
            name: clean_inline(addr).into_owned(),
            detail: if pending > 1 {
                format!("{pending} pending")
            } else {
                String::new()
            },
        }
    }

    /// The whole text, as the line draws it when nothing is shortened.
    pub fn text(&self) -> String {
        if self.detail.is_empty() {
            format!("{} {}", self.icon, self.name)
        } else {
            format!("{} {} {}", self.icon, self.name, self.detail)
        }
    }
}

fn wait_style() -> Style {
    Style::default().fg(Color::Yellow)
}

fn elapsed(ms: u64) -> String {
    hcore::units::human_duration(std::time::Duration::from_millis(ms))
}

#[cfg(test)]
thread_local! {
    /// Ordered-set fronts a pick has read, for `spotlight_cost_and_hold`.
    pub(super) static FRONTS_READ: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The front of an ordered wait set.
fn front(set: &BTreeSet<(u64, String)>) -> Option<&(u64, String)> {
    #[cfg(test)]
    FRONTS_READ.with(|n| n.set(n.get() + 1));
    set.first()
}

/// The dashboard's blocked rows read the same wait maps, in the same words:
/// an admission wait's are `admission_wait_text`'s pieces
/// (`AdmissionWaitWords`), a lock's name the
/// holder's session as the spotlight does.
impl crate::tui::dashboard::Waits for BuildState {
    fn wait_words(&self, addr: &str, now_ms: u64) -> Option<crate::tui::dashboard::WaitWords> {
        use crate::tui::dashboard::WaitWords;
        if let Some(w) = self.admission_waits.get(addr) {
            let words = hcore::events::AdmissionWaitWords {
                pool: &w.pool,
                unit: self.unit_of(&w.pool),
                need: w.need,
                free: w.free,
                yielding_to: w
                    .yielding_to
                    .as_ref()
                    .map(|to| (to, self.unit_of(&to.pool))),
                removals_pending: w.removals_pending,
            };
            // PHASE is `waits <pool> <need>` (`waits sandbox`, whose need is
            // always one slot), LAST LINE the rest.
            let phase = if w.pool == hcore::capacity::SANDBOX {
                format!("waits {}", w.pool)
            } else {
                format!("waits {}", words.wants())
            };
            let waited_ms = now_ms.saturating_sub(w.since_ms);
            let detail = words.detail(Some(&elapsed(waited_ms))).to_string();
            // The row's TIME column already says how long: its LAST LINE
            // leaves the waited time out.
            let row_detail = words.detail(None).to_string();
            return Some(WaitWords {
                phase,
                detail,
                row_detail,
                waited_ms,
            });
        }
        if let Some((holder, since)) = self.lock_waits.get(addr) {
            let (phase, detail) = match holder {
                LockHolder::Pid(pid) => match self.holders.get(*pid) {
                    Some(id) => (
                        format!("locked: {id}"),
                        format!("held by session {id} (pid {pid})"),
                    ),
                    None => ("locked".to_owned(), format!("held by pid {pid}")),
                },
                LockHolder::Readers => ("locked".to_owned(), "in use by readers".to_owned()),
                LockHolder::Unknown => ("locked".to_owned(), "holder unknown".to_owned()),
            };
            return Some(WaitWords {
                phase,
                row_detail: detail.clone(),
                detail,
                waited_ms: now_ms.saturating_sub(*since),
            });
        }
        if let Some((credential, since)) = self.credential_waits.get(addr) {
            // PHASE is 18 columns; LAST LINE says the rest.
            let detail = format!("waiting for the cache credential {credential}");
            return Some(WaitWords {
                phase: "waits credential".to_owned(),
                row_detail: detail.clone(),
                detail,
                waited_ms: now_ms.saturating_sub(*since),
            });
        }
        if let Some(words) = self.dash.downloads().wait_words(addr, now_ms) {
            return Some(words);
        }
        let w = self.scratch_waits.get(addr)?;
        let detail = match w.holder_pid {
            Some(pid) => format!("held by {}", self.holder(pid)),
            None => "queued".to_owned(),
        };
        Some(WaitWords {
            phase: format!("waits {}", w.scratch),
            row_detail: detail.clone(),
            detail,
            waited_ms: now_ms.saturating_sub(w.since_ms),
        })
    }
}

impl BuildState {
    /// Rule 2: the root failure on show, if any.
    pub(super) fn spot_failure(&self) -> Option<Spot> {
        let f = self.spot.root_failure.as_ref()?;
        Some(Spot {
            icon: "✗",
            style: Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
            name: clean_inline(&f.addr).into_owned(),
            detail: f.reason.clone(),
        })
    }

    /// Rules 3 and 4 without the hold: the target whose open op started first
    /// once it is past the long-running threshold; while nothing runs, the
    /// oldest lock or scratch wait. Ties on start break on address.
    fn spot_raw(&self, now_ms: u64) -> Option<SpotRef<'_>> {
        let i = &self.spot;
        if let Some(id) = self.dash.downloads().spot_alone(now_ms) {
            return Some(SpotRef::Download(id));
        }
        if let Some((start, addr)) = front(&i.running) {
            return (now_ms.saturating_sub(*start) > LONG_RUNNING_THRESHOLD_MS)
                .then_some(SpotRef::Run(addr));
        }
        let lock = front(&i.lock).map(|(t, a)| (*t, a.as_str(), SpotRef::Lock(a)));
        let scratch = front(&i.scratch).and_then(|(t, a)| {
            let w = self.scratch_waits.get(a)?;
            Some((*t, a.as_str(), SpotRef::Scratch(w.scratch.as_str())))
        });
        let credential = front(&i.credential)
            .filter(|(t, _)| now_ms.saturating_sub(*t) > LONG_RUNNING_THRESHOLD_MS)
            .and_then(|(t, a)| {
                let (credential, _) = self.credential_waits.get(a)?;
                Some((*t, a.as_str(), SpotRef::Credential(credential)))
            });
        let asset = self.dash.downloads().spot_wait(now_ms);
        let asset = asset.map(|(t, a)| (t, a, SpotRef::Asset(a)));
        let (_, _, key) = [lock, scratch, credential, asset]
            .into_iter()
            .flatten()
            .min_by(|x, y| (x.0, x.1).cmp(&(y.0, y.1)))?;
        Some(key)
    }

    /// Whether `key` still waits or runs: a held target that stopped hands
    /// over at once.
    fn spot_alive(&self, key: SpotRef<'_>) -> bool {
        match key {
            SpotRef::Lock(a) => self.lock_waits.contains_key(a),
            SpotRef::Credential(c) => self
                .spot
                .by_credential
                .get(c)
                .is_some_and(|s| !s.is_empty()),
            SpotRef::Scratch(c) => self.spot.by_cache.get(c).is_some_and(|s| !s.is_empty()),
            SpotRef::Asset(a) => self.dash.downloads().is_waiting(a),
            SpotRef::Download(id) => self.dash.downloads().get(id).is_some(),
            SpotRef::Run(a) => self.dash.open_since(a).is_some(),
        }
    }

    /// Rules 3 and 4 with the hold, at `now_ms`.
    fn spot_pick(&self, now_ms: u64) -> Option<SpotRef<'_>> {
        let raw = self.spot_raw(now_ms);
        let held = self
            .spot
            .hold
            .as_ref()
            .filter(|h| self.spot_alive(h.key.as_ref()));
        match (held, raw) {
            (Some(h), Some(r)) if r.rule() < h.key.as_ref().rule() => Some(r),
            (Some(h), _) if now_ms < h.since_ms.saturating_add(HOLD_MS) => Some(h.key.as_ref()),
            (_, r) => r,
        }
    }

    /// Carry the hold across one folded event at `at_ms`. Called once per
    /// event, after it is applied: a change of pick starts a new hold at the
    /// event's time, so the hold never depends on which frames were drawn.
    pub(super) fn fold_spotlight(&mut self, at_ms: u64) {
        let pick = self.spot_pick(at_ms);
        let same = match (pick, &self.spot.hold) {
            (Some(p), Some(h)) => p == h.key.as_ref(),
            (None, None) => true,
            _ => false,
        };
        if !same {
            self.spot.hold = pick.map(|p| Held {
                key: p.owned(),
                since_ms: at_ms,
            });
        }
    }

    /// Rules 2 to 4 at `now_ms`, as the line shows them. Rule 1 is the view's:
    /// an approval is not an event.
    pub fn spotlight(&self, now_ms: u64) -> Option<Spot> {
        if let Some(f) = self.spot_failure() {
            return Some(f);
        }
        match self.spot_pick(now_ms)? {
            SpotRef::Lock(addr) => {
                let (holder, since) = self.lock_waits.get(addr)?;
                let waited = elapsed(now_ms.saturating_sub(*since));
                let by = match holder {
                    LockHolder::Pid(pid) => match self.holders.get(*pid) {
                        Some(id) => format!("locked by session {id}"),
                        None => format!("locked by pid {pid}"),
                    },
                    LockHolder::Readers => "locked, in use".to_owned(),
                    LockHolder::Unknown => "locked, holder unknown".to_owned(),
                };
                Some(Spot {
                    icon: "⧗",
                    style: wait_style(),
                    name: clean_inline(addr).into_owned(),
                    detail: format!("{by} {waited}"),
                })
            }
            SpotRef::Credential(credential) => {
                let waits = self.spot.by_credential.get(credential)?;
                let (since, _) = waits.first()?;
                let waited = elapsed(now_ms.saturating_sub(*since));
                let n = waits.len();
                let targets = if n == 1 { "target" } else { "targets" };
                Some(Spot {
                    icon: "⧗",
                    style: wait_style(),
                    name: clean_inline(credential).into_owned(),
                    detail: format!("cache credential, {n} {targets} waiting {waited}"),
                })
            }
            SpotRef::Scratch(cache) => {
                let waits = self.spot.by_cache.get(cache)?;
                let (since, _) = waits.first()?;
                let waited = elapsed(now_ms.saturating_sub(*since));
                // Any waiter that named a holder speaks for the group, as the
                // box's scratch row does; only the oldest is read here.
                let holder = waits
                    .first()
                    .and_then(|(_, a)| self.scratch_waits.get(a))
                    .and_then(|w| w.holder_pid)
                    .map(|pid| match self.holders.get(pid) {
                        Some(id) => format!(", held by session {id}"),
                        None => format!(", held by pid {pid}"),
                    })
                    .unwrap_or_default();
                Some(Spot {
                    icon: "⧗",
                    style: wait_style(),
                    name: clean_inline(cache).into_owned(),
                    detail: format!("{} queued{holder} {waited}", waits.len()),
                })
            }
            SpotRef::Asset(addr) => {
                let words = self.dash.downloads().wait_words(addr, now_ms)?;
                Some(Spot {
                    icon: "⧗",
                    style: wait_style(),
                    name: clean_inline(addr).into_owned(),
                    detail: format!("{} {}", words.phase, words.detail),
                })
            }
            SpotRef::Download(id) => {
                let d = self.dash.downloads().get(id)?;
                Some(Spot {
                    icon: "⧗",
                    style: wait_style(),
                    name: d.name(),
                    detail: format!("downloading{}", d.progress()),
                })
            }
            SpotRef::Run(addr) => {
                let start = self.dash.open_since(addr)?;
                Some(Spot {
                    icon: "▶",
                    style: Style::default().fg(Color::Cyan),
                    name: clean_inline(addr).into_owned(),
                    detail: elapsed(now_ms.saturating_sub(start)),
                })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use hcore::capacity::Unit;
    use hcore::events::{BuildEvent, BuildEventKind, YieldingToData};

    use super::super::test_events::{
        T0, admission, at, credential, credential_end, end, exec, fold, lock, lock_end, scratch,
        start,
    };
    use super::*;
    use crate::tui::app::TUIAppView;
    use crate::tui::approval::ApprovalCenter;
    use crate::tui::progress::TuiProgressView;
    use crate::tui::session::{HolderNames, Session, SessionRoot, SessionStart};

    fn shown(s: &BuildState, ms: u64) -> Option<String> {
        s.spotlight(T0 + ms).map(|s| s.text())
    }

    /// The events behind rules 2 to 4; rule 1 is the view's.
    fn rule_events(rule: usize) -> Vec<BuildEvent> {
        match rule {
            2 => vec![
                at(0, start("//r:fail")),
                at(10, end("//r:fail", Some("boom"), None)),
            ],
            3 => vec![at(0, start("//r:run")), at(30, exec("//r:run"))],
            4 => vec![at(0, start("//r:wait")), at(20, lock("//r:wait", None))],
            _ => Vec::new(),
        }
    }

    const ICONS: [&str; 4] = ["✦", "✗", "▶", "⧗"];

    /// Approval > root failure > longest run > longest lock or scratch wait,
    /// for each pair, as the line shows it.
    #[test]
    fn spotlight_priority() {
        for hi in 1..=4 {
            for lo in hi + 1..=4 {
                let center = ApprovalCenter::new();
                let mut v = TuiProgressView::new("L").with_approval(center.clone());
                for e in rule_events(hi).into_iter().chain(rule_events(lo)) {
                    v.apply(&e);
                }
                let build = center.build();
                let _ticket =
                    (hi == 1).then(|| center.request(&build, "//r:gate".into(), Vec::new()));
                let lines = v.render("⠋", T0 + 20_000, 300, 24);
                let line: String = lines
                    .last()
                    .expect("the line")
                    .spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect();
                let (want, not) = (ICONS[hi - 1], ICONS[lo - 1]);
                assert!(
                    line.contains(want) && !line.contains(not),
                    "rule {hi} over rule {lo}: {line}"
                );
            }
        }
    }

    fn cache_write(addr: &str) -> BuildEventKind {
        BuildEventKind::LocalCacheWriteStart { addr: addr.into() }
    }

    #[test]
    fn spotlight_cost_and_hold() {
        // Rule 4 reads the fronts of the ordered sets: as many at 100k
        // waiters as at 10.
        let reads = |n: u64| {
            let events: Vec<_> = (0..n)
                .map(|i| at(i, lock(&format!("//w:{i}"), None)))
                .collect();
            let s = fold(&events);
            FRONTS_READ.with(|c| c.set(0));
            let spot = s.spotlight(T0 + 200_000).expect("a wait");
            assert_eq!(spot.name, "//w:0", "the oldest wait");
            FRONTS_READ.with(std::cell::Cell::get)
        };
        let few = reads(10);
        assert!(few <= 4, "{few} fronts read");
        assert_eq!(reads(100_000), few, "constant work at 100k waiters");

        // The hold, from event times alone. `w`'s wait never shows, since
        // targets run. `r1` is picked at the first event past the
        // long-running threshold, 9s; at 10s it moves on to its cache write,
        // so its op now starts after `r2`'s, and the hold keeps it until 11s.
        let events = vec![
            at(0, start("//h:r1")),
            at(0, exec("//h:r1")),
            at(100, start("//h:w")),
            at(100, lock("//h:w", None)),
            at(1_000, start("//h:r2")),
            at(1_000, exec("//h:r2")),
            at(9_000, lock_end("//h:w")),
            at(10_000, cache_write("//h:r1")),
        ];
        // A view that ran from the start, drawing frames as it went...
        let mut live = BuildState::new();
        for e in &events {
            live.apply(e);
            for frame in [0, 400, 800] {
                drop(live.spotlight(e.at_unix_ms + frame));
            }
        }
        // ...and one that attached at 10.6s and folded it all at once.
        let late = fold(&events);
        for s in [&live, &late] {
            assert_eq!(shown(s, 10_600).as_deref(), Some("▶ //h:r1 0s"));
            assert_eq!(shown(s, 11_100).as_deref(), Some("▶ //h:r2 10s"));
        }
        // A held target that finishes inside its hold hands over at once.
        let mut ended = events.clone();
        ended.push(at(10_300, end("//h:r1", None, None)));
        assert_eq!(shown(&fold(&ended), 10_400).as_deref(), Some("▶ //h:r2 9s"));

        // A root failure stays until a newer root replaces it; a failure
        // caused by a dependency is never spotlit.
        let mut failures = vec![
            at(0, start("//f:a")),
            at(1_000, end("//f:a", Some("first\nmore"), None)),
            at(1_500, start("//f:b")),
            at(2_000, end("//f:b", Some("dep failed"), Some("//f:a"))),
        ];
        assert_eq!(
            shown(&fold(&failures), 60_000).as_deref(),
            Some("✗ //f:a first")
        );
        failures.push(at(3_000, end("//f:c", Some("second"), None)));
        assert_eq!(
            shown(&fold(&failures), 60_000).as_deref(),
            Some("✗ //f:c second")
        );

        // No wait event, no wait: the engine sends one past its notice
        // threshold. A target that has run for less than the long-running
        // threshold is not spotlit either, and an empty build shows nothing.
        let started = fold(&[at(0, start("//q:a")), at(0, exec("//q:a"))]);
        assert_eq!(shown(&started, LONG_RUNNING_THRESHOLD_MS - 1), None);
        assert_eq!(shown(&BuildState::new(), 60_000), None);
        // A lock wait shows only while nothing runs: a running target keeps
        // it off the line even before that target is spotlit itself.
        let wait_and_run = fold(&[
            at(0, lock("//q:w", None)),
            at(0, start("//q:a")),
            at(0, exec("//q:a")),
        ]);
        assert_eq!(shown(&wait_and_run, LONG_RUNNING_THRESHOLD_MS - 1), None);
        assert_eq!(
            shown(&fold(&[at(0, lock("//q:w", None))]), 31_000).as_deref(),
            Some("⧗ //q:w locked, holder unknown 31s")
        );

        // Scratch waits group by cache.
        let grouped = fold(&[
            at(0, scratch("//s:a", "//build:gocache")),
            at(1_000, scratch("//s:b", "//build:gocache")),
        ]);
        assert_eq!(
            shown(&grouped, 31_000).as_deref(),
            Some("⧗ //build:gocache 2 queued 31s")
        );

        // Waits for a cache credential group by credential, timed from the
        // oldest; a waiter that leaves takes only itself out of the group,
        // and one that starts over on another credential changes groups.
        let mut events = vec![
            at(0, credential("//c:a", "//auth:cache")),
            at(1_000, credential("//c:b", "//auth:cache")),
            at(2_000, credential("//c:c", "//auth:other")),
        ];
        assert_eq!(
            shown(&fold(&events), 8_000).as_deref(),
            Some("⧗ //auth:cache cache credential, 2 targets waiting 8s")
        );
        events.push(at(3_000, credential_end("//c:a", "//auth:cache")));
        assert_eq!(
            shown(&fold(&events), 8_000).as_deref(),
            Some("⧗ //auth:cache cache credential, 1 target waiting 7s")
        );
        events.push(at(4_000, credential("//c:b", "//auth:other")));
        assert_eq!(
            shown(&fold(&events), 8_000).as_deref(),
            Some("⧗ //auth:other cache credential, 2 targets waiting 6s")
        );

        // A lock held by another session names it.
        let root = tempfile::tempdir().expect("tempdir");
        let sessions = SessionRoot::new(root.path());
        let holder = Session::open(&sessions, SessionStart::default()).expect("holder");
        let own = Session::open(&sessions, SessionStart::default()).expect("own");
        let names = HolderNames::new(Some(sessions.clone()), Some(own.id()));
        names.resolve_blocking(std::process::id());
        let mut locked = BuildState::new();
        locked.name_lock_holders(names);
        locked.apply(&at(0, lock("//l:a", Some(std::process::id()))));
        assert_eq!(
            shown(&locked, 39_000),
            Some(format!("⧗ //l:a locked by session {} 39s", holder.id()))
        );
        holder.finish(Some(0), false);
        own.finish(Some(0), false);

        // "N pending" counts the requests queued with the one on show.
        assert_eq!(Spot::approval("//a:g", 3).text(), "✦ //a:g 3 pending");
        assert_eq!(Spot::approval("//a:g", 1).text(), "✦ //a:g");
    }

    /// An admission (pool) wait never takes the spotlight, of any pool,
    /// however long it waits and whether or not anything runs; a lock wait
    /// that started later still shows once nothing runs.
    #[test]
    fn admission_waits_never_take_the_spotlight() {
        let yielding = YieldingToData {
            pool: "memory".into(),
            need: 1 << 30,
        };
        for (pool, removals, yields) in [
            ("cpu", None, None),
            ("cpu", None, Some(yielding)),
            ("sandbox", Some(2), None),
        ] {
            let alone = fold(&[at(0, admission("//w:a", pool, removals, yields.clone()))]);
            assert_eq!(shown(&alone, 600_000), None, "{pool}");
            let with_lock = fold(&[
                at(0, admission("//w:a", pool, removals, yields)),
                at(1_000, lock("//w:b", None)),
            ]);
            let spot = with_lock.spotlight(T0 + 41_000).expect("the lock wait");
            assert_eq!(spot.name, "//w:b", "{pool}");
        }
    }
}
