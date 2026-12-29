//! Credential material that lapsed before the run it was acquired for
//! started, and why.
//!
//! A run is handed no material that is expired or inside its skew margin
//! ([`Material::usable_at`](hplugin::credential::Material::usable_at)). It
//! acquires its credentials before it takes its execute lock and admission
//! (`Engine::admit_with_credentials`), so material can lapse while it waits,
//! and is then acquired again. Three things look alike from there, and each
//! has a different fix:
//!
//! - the source handed back material already lapsed when its acquisition
//!   returned, before any wait ([`LapseCause::LapsedWhenGot`]): a source that
//!   serves cached material until it expires hands back the same when run
//!   again, so no number of rounds helps;
//! - acquired again after it lapsed, the source handed back the same expiry
//!   ([`LapseCause::SameAgain`]): the same thing, found one round later;
//! - material usable when acquired, outlived by the wait for the run's turn
//!   [`MAX_ROUNDS`] times in a row ([`LapseCause::OutlivedByWait`]).
//!
//! The first two fail at once, naming the source; only the third is retried.
//! The cause travels typed in [`CredentialLapsed`], never read back from its
//! text.
//!
//! `heph auth login` asks the same question of a chosen source before it
//! decides the source works here ([`Engine::acquire_credential_usable`]),
//! with the same check ([`Got::lapsed_when_got`]): a source a run would
//! fail on is never one login leaves alone.

use super::{Acquired, Chain, HeldCredential, HeldCredentials, ResolvedCredential};
use crate::engine::Engine;
use crate::engine::request_state::RequestState;
use hbuiltins::plugincredential::CredentialDef;
use hcore::diagnostic::{Hint, HintKind};
use hmodel::htaddr::Addr;
use hplugin::diagnostic::{Boundary, StageContext as _};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

/// Acquisitions before a run whose material keeps being outlived by its wait
/// fails.
pub(crate) const MAX_ROUNDS: usize = 3;

/// Why a run's material lapsed before the run started.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LapseCause {
    /// No longer usable when its acquisition returned, before any wait.
    LapsedWhenGot,
    /// Acquired again after it lapsed, it came back with the expiry that
    /// had just lapsed.
    SameAgain,
    /// Usable when acquired, and outlived by the wait for the run's turn,
    /// `rounds` times in a row.
    OutlivedByWait { rounds: usize },
}

/// A run's credential material lapsed before the run started: which
/// credential, which of its sources handed it back, what was measured, and
/// why ([`LapseCause`]). Raised by `admit_with_credentials` and by an
/// invocation; found with `hcore::hmemoizer::find`.
#[derive(Debug, Clone)]
pub struct CredentialLapsed {
    pub credential: Addr,
    /// The target whose run the material was acquired for.
    pub consumer: Addr,
    /// The winning source's index in the credential's chain.
    pub source_index: usize,
    /// The winning source's label, e.g. `exec(tool)`.
    pub source: String,
    /// The `hint` the source's declaration gives, when it gives one: the
    /// plugin's or the author's words for what the source is.
    pub source_hint: Option<String>,
    /// The material's life left when its acquisition returned; `None` when
    /// it had already expired.
    pub left: Option<Duration>,
    /// From the acquisition returning to the check that found it lapsed.
    pub waited: Duration,
    pub cause: LapseCause,
    /// The winning source has a sign-in (`Engine::has_sign_in`): `heph auth
    /// login <credential>` renews the session it serves from, so
    /// [`sign_in_hint`](Self::sign_in_hint) offers it.
    pub sign_in: bool,
}

impl CredentialLapsed {
    /// The command that renews the source's session, when the source has a
    /// sign-in and the cause is one a sign-in repairs: material handed back
    /// lapsed, at once or again. Material its wait outlived is no session's
    /// fault, and no sign-in shortens the wait.
    pub fn sign_in_hint(&self) -> Option<Hint> {
        let repairs = match self.cause {
            LapseCause::LapsedWhenGot | LapseCause::SameAgain => true,
            LapseCause::OutlivedByWait { .. } => false,
        };
        (self.sign_in && repairs).then(|| super::sign_in_hint(&self.credential))
    }

    /// What to do about it, in the order to say it. With the sign-in
    /// offered ([`sign_in_hint`](Self::sign_in_hint)) the command comes
    /// first, and the advice after it only says why: the command is the
    /// renewal. Otherwise [`hint`](Self::hint) alone.
    pub fn hints(&self) -> Vec<Hint> {
        let Some(sign_in) = self.sign_in_hint() else {
            return vec![self.hint()];
        };
        let why = match self.cause {
            LapseCause::LapsedWhenGot => {
                "that renews the source's session: a run is handed no material this close to its \
                 expiry, and the source hands back the same until it is renewed"
            }
            // `sign_in_hint` offers nothing for a wait.
            LapseCause::SameAgain | LapseCause::OutlivedByWait { .. } => {
                "that renews the source's session: running the source again hands back the same \
                 material"
            }
        };
        vec![sign_in, Hint::new(HintKind::Other, why)]
    }

    /// What to do about it, without the sign-in: the advice alone.
    pub fn hint(&self) -> Hint {
        let text = match self.cause {
            LapseCause::LapsedWhenGot => {
                "a run is handed no material this close to its expiry, and a source that serves \
                 cached material until it expires hands back the same when run again: renew the \
                 source's own session, or have it renew material that is near its expiry"
            }
            LapseCause::SameAgain => {
                "the source serves cached material until it expires, so running it again does not \
                 help: renew the source's own session, or have it renew material that is near its \
                 expiry"
            }
            LapseCause::OutlivedByWait { .. } => {
                "give the material a longer lifetime (`ttl`, or what its source reports), or build \
                 fewer targets at once"
            }
        };
        Hint::new(HintKind::Other, text)
    }

    /// `source 2 ("hint")`, or `source 2 (label)` without a hint: numbered
    /// from 1, as `heph auth explain` numbers a chain.
    fn source_named(&self) -> String {
        let n = self.source_index.saturating_add(1);
        match &self.source_hint {
            Some(hint) => format!("source {n} (\"{hint}\")"),
            None => format!("source {n} ({})", self.source),
        }
    }
}

/// `d` as a person reads it, `under a second` rather than `0s`.
fn duration(d: Duration) -> String {
    if d < Duration::from_secs(1) {
        "under a second".to_owned()
    } else {
        hcore::units::human_duration(d)
    }
}

impl std::fmt::Display for CredentialLapsed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let credential = &self.credential;
        let source = self.source_named();
        let expires = match self.left {
            Some(left) => format!("expires in {}", duration(left)),
            None => "had already expired".to_owned(),
        };
        match self.cause {
            LapseCause::LapsedWhenGot => write!(
                f,
                "credential {credential}: {source} handed back material that {expires}"
            ),
            LapseCause::SameAgain => write!(
                f,
                "credential {credential}: acquired again after its material lapsed, {source} \
                 handed back the same material, which {expires}"
            ),
            LapseCause::OutlivedByWait { rounds } => {
                let left = match self.left {
                    Some(left) => format!("had {} left", duration(left)),
                    None => "had already expired".to_owned(),
                };
                write!(
                    f,
                    "credential {credential} lapsed while the run waited to start, {rounds} times \
                     in a row: its material {left} when acquired, and the run waited {}",
                    duration(self.waited)
                )
            }
        }
    }
}

impl std::error::Error for CredentialLapsed {}

/// One credential's material as its acquisition returned it: what a run
/// holds across its wait ([`HeldCredential`]), or what `heph auth login`
/// acquired to ask whether the source works. Both are judged here, by the
/// same code.
struct Got<'a> {
    credential: &'a Addr,
    def: &'a CredentialDef,
    acquired: &'a Acquired,
    /// When its acquisition returned, on the engine's wall clock.
    got_at: SystemTime,
}

impl Got<'_> {
    /// Whether its material is usable at `now`: not expired, and not inside
    /// its skew margin.
    fn usable_at(&self, now: SystemTime) -> bool {
        self.acquired
            .material
            .usable_at(now, self.acquired.acquired_at)
    }

    /// The lapse that fails at once ([`LapseCause::LapsedWhenGot`]), when
    /// the material was no longer usable when its acquisition returned;
    /// measured at `now`.
    fn lapsed_when_got(&self, consumer: &Addr, now: SystemTime) -> Option<CredentialLapsed> {
        (!self.usable_at(self.got_at)).then(|| self.lapse(consumer, now, LapseCause::LapsedWhenGot))
    }

    /// This credential's lapse, as measured at `now`. `sign_in` is the
    /// engine's to fill ([`Engine::with_sign_in`]).
    fn lapse(&self, consumer: &Addr, now: SystemTime, cause: LapseCause) -> CredentialLapsed {
        let source_index = self.acquired.source_index;
        CredentialLapsed {
            credential: self.credential.clone(),
            consumer: consumer.clone(),
            source_index,
            source: self.acquired.source.clone(),
            source_hint: self
                .def
                .sources
                .get(source_index)
                .and_then(|s| s.hint.clone()),
            left: self
                .acquired
                .material
                .expiry()
                .and_then(|e| e.duration_since(self.got_at).ok()),
            waited: now.duration_since(self.got_at).unwrap_or(Duration::ZERO),
            cause,
            sign_in: false,
        }
    }
}

impl HeldCredential {
    fn got(&self) -> Got<'_> {
        Got {
            credential: &self.rc.addr,
            def: &self.rc.def,
            acquired: &self.acquired,
            got_at: self.got_at,
        }
    }
}

impl HeldCredentials {
    /// The declaration `credential` was held under.
    fn def_of(&self, credential: &Addr) -> Option<&CredentialDef> {
        self.held
            .iter()
            .find(|h| h.rc.addr == *credential)
            .map(|h| &h.rc.def)
    }
}

/// What [`LapseWatch::check`] found.
#[derive(Debug)]
pub(crate) enum LapseVerdict {
    /// Every credential's material is usable: the run may start.
    Usable,
    /// `credential`'s material was outlived by the wait: hand everything
    /// back and acquire again.
    AcquireAgain { credential: Addr },
    /// Stop: acquiring again would not help, or the rounds are spent.
    Failed(Box<CredentialLapsed>),
}

/// The rounds of one run's "acquire, wait for its turn, check": what tells a
/// source serving cached material from a wait that outlives the material.
#[derive(Debug, Default)]
pub(crate) struct LapseWatch {
    rounds: usize,
    /// The credential that lapsed last round, and its expiry then.
    last: Option<(Addr, Option<u64>)>,
}

impl LapseWatch {
    /// One round: `held`, acquired for `consumer`, checked at `now`, when
    /// the run is about to start.
    pub(crate) fn check(
        &mut self,
        consumer: &Addr,
        held: &HeldCredentials,
        now: SystemTime,
    ) -> LapseVerdict {
        self.rounds = self.rounds.saturating_add(1);
        if let Some(e) = held
            .held
            .iter()
            .find_map(|h| h.got().lapsed_when_got(consumer, now))
        {
            return LapseVerdict::Failed(Box::new(e));
        }
        let Some(h) = held.held.iter().find(|h| !h.got().usable_at(now)) else {
            return LapseVerdict::Usable;
        };
        let expires_at = h.acquired.material.expires_at;
        let same_again = self
            .last
            .as_ref()
            .is_some_and(|(addr, last)| *addr == h.rc.addr && *last == expires_at);
        let cause = if same_again {
            LapseCause::SameAgain
        } else if self.rounds >= MAX_ROUNDS {
            LapseCause::OutlivedByWait {
                rounds: self.rounds,
            }
        } else {
            self.last = Some((h.rc.addr.clone(), expires_at));
            return LapseVerdict::AcquireAgain {
                credential: h.rc.addr.clone(),
            };
        };
        LapseVerdict::Failed(Box::new(h.got().lapse(consumer, now, cause)))
    }
}

impl Engine {
    /// Acquire `resolved` for `consumer`, then take what `wait` takes before
    /// the run can start (its execute lock and admission; nothing, for an
    /// invocation), and check the material once that is in hand
    /// ([`LapseWatch`]). Material the wait outlived is refreshed in place,
    /// keeping what `wait` took ([`Engine::refresh_lapsed`]); only material
    /// that cannot be refreshed in place is acquired again, with what `wait`
    /// took handed back first: acquiring can build a producer that needs it.
    ///
    /// An acquisition's failure carries the [`Boundary::Credentials`] stage
    /// of `consumer`, and a failure of `wait` is returned as it is. A lapse
    /// that fails the run is the inner `Err`, typed and unframed: a caller
    /// frames it as its place in the chain wants. A producer's run is
    /// already named by the frame its consumer's acquisition adds over it,
    /// so a stage naming it again would only repeat the address.
    ///
    /// `wait` is a closure returning a `Send` future rather than an async
    /// closure: the callers sit under `async_recursion`, whose `Send` bound
    /// an async closure's future does not prove.
    pub(crate) async fn acquire_usable<T, F, Fut>(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        consumer: &Addr,
        resolved: Vec<ResolvedCredential>,
        mut wait: F,
    ) -> anyhow::Result<Result<(HeldCredentials, T), Box<CredentialLapsed>>>
    where
        F: FnMut() -> Fut + Send,
        Fut: std::future::Future<Output = anyhow::Result<T>> + Send,
        T: Send,
    {
        let mut resolved = resolved;
        let mut watch = LapseWatch::default();
        loop {
            hcore::hmemoizer::set_phase("execute:credential_acquire");
            let credentials = self
                .acquire_credentials(rs, consumer, resolved)
                .await
                .stage(Boundary::Credentials, consumer)?;
            let held = wait().await?;
            let mut credentials = credentials;
            loop {
                // The engine's wall clock, which the cell and the store age
                // material by: one clock decides whether material is still
                // good. Each check after a refresh is a round of its own.
                let lapsed = match watch.check(consumer, &credentials, self.wall_clock.now()) {
                    LapseVerdict::Usable => return Ok(Ok((credentials, held))),
                    LapseVerdict::Failed(e) => {
                        let def = credentials.def_of(&e.credential);
                        return Ok(Err(self.with_sign_in(e, def)));
                    }
                    LapseVerdict::AcquireAgain { credential } => credential,
                };
                tracing::debug!(
                    addr = %consumer,
                    credential = %lapsed,
                    "credential material lapsed while the run waited to start; refreshing it \
                     in place"
                );
                // In place, keeping what `wait` took (D-W17): a refresh walks
                // nothing and builds nothing, so nothing it waits on waits
                // for what is held here. Only a refresh that cannot run in
                // place hands it all back; any other error is the source's,
                // and the run fails rather than running a failing command a
                // second time.
                hcore::hmemoizer::set_phase("execute:credential_refresh");
                match self.refresh_lapsed(rs, consumer, &mut credentials).await {
                    // A refresh is an acquisition: the next check counts it
                    // as a round.
                    Ok(()) => {}
                    // A3: a refresh that gave up on another process's lock
                    // at `W` (D33) is handled as one that cannot run in
                    // place. The flight it detached from runs on; this run
                    // hands its slots back rather than hold them behind a
                    // sign-in in another terminal.
                    Err(e)
                        if hcore::hmemoizer::find::<super::RefreshCannot>(&e).is_some()
                            || hcore::hmemoizer::find::<super::CredentialLockBusy>(&e)
                                .is_some() =>
                    {
                        tracing::debug!(
                            addr = %consumer,
                            credential = %lapsed,
                            error = %e,
                            "credential cannot be refreshed in place now; acquiring it again \
                             with everything handed back"
                        );
                        break;
                    }
                    Err(e) => return Err(e).stage(Boundary::Credentials, consumer),
                }
            }
            drop(held);
            resolved = credentials.into_resolved();
        }
    }

    /// Acquire credential `addr`, declared as `def`, on its own, and judge
    /// what it hands back as a run of a consumer judges it the moment its
    /// acquisition returns ([`Got::lapsed_when_got`]): material already
    /// expired or inside its skew margin is the inner `Err`, the
    /// [`CredentialLapsed`] ([`LapseCause::LapsedWhenGot`]) a run would fail
    /// with, `sign_in` filled. Nothing waits here, so nothing else can lapse.
    ///
    /// `heph auth login` asks this whether the chosen source works here:
    /// an acquisition that succeeds with material no run would be handed (a
    /// CLI that exits 0 with its cached token, already expired) does not. The
    /// lapse names `addr` as its own
    /// consumer: nothing else consumes it here.
    pub async fn acquire_credential_usable(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        addr: &Addr,
        def: &CredentialDef,
    ) -> anyhow::Result<Result<Acquired, Box<CredentialLapsed>>> {
        let acquired = self.acquire_credential(rs, addr, &Chain::root()).await?;
        Ok(self.judge_got(addr, def, acquired, self.wall_clock.now()))
    }

    /// `acquired`, `addr`'s material (declared as `def`) whose acquisition
    /// returned at `got_at`, or why no run would be handed it: the check of
    /// [`acquire_credential_usable`](Self::acquire_credential_usable), for a
    /// caller that acquired by another path (a sign-in's re-check).
    pub(crate) fn judge_got(
        &self,
        addr: &Addr,
        def: &CredentialDef,
        acquired: Acquired,
        got_at: SystemTime,
    ) -> Result<Acquired, Box<CredentialLapsed>> {
        let got = Got {
            credential: addr,
            def,
            acquired: &acquired,
            got_at,
        };
        match got.lapsed_when_got(addr, got_at) {
            None => Ok(acquired),
            Some(e) => Err(self.with_sign_in(Box::new(e), Some(def))),
        }
    }

    /// `e`, with whether its source has a sign-in: a fact of the source
    /// `def` declares, which only the engine can answer. It is known by now
    /// (the declaration was checked before anything was acquired), so
    /// nothing is asked and nothing waits here: a run may hold its result's
    /// lock and its slots.
    fn with_sign_in(
        &self,
        mut e: Box<CredentialLapsed>,
        def: Option<&CredentialDef>,
    ) -> Box<CredentialLapsed> {
        e.sign_in = def
            .and_then(|d| d.sources.get(e.source_index))
            .is_some_and(|src| self.known_sign_in(src));
        e
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::credential::{Acquired, Material, ResolvedCredential};
    use hbuiltins::plugincredential::{CredentialDef, SourceDecl, SourceKind};
    use std::time::UNIX_EPOCH;

    const HINT: &str = "local session (tool login)";

    fn addr(name: &str) -> Addr {
        Addr::new(
            hmodel::htpkg::PkgBuf::from("auth"),
            name.to_string(),
            Default::default(),
        )
    }

    fn source(hint: Option<&str>) -> SourceDecl {
        SourceDecl {
            kind: SourceKind::Env {
                fields: Default::default(),
                names: vec!["X".to_string()],
                yields: None,
            },
            when: None,
            credentials: vec![],
            present: None,
            hint: hint.map(str::to_owned),
        }
    }

    /// `//auth:c`, whose second source (hinted) won.
    fn rc() -> ResolvedCredential {
        ResolvedCredential {
            addr: addr("c"),
            def: CredentialDef {
                sources: vec![source(None), source(Some(HINT))],
                present: None,
                ttl: None,
                persist: true,
            },
            deferred: vec![],
        }
    }

    fn at(secs: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(secs)
    }

    /// `//auth:c` held: its source started at `started`, it was got at
    /// `got`, and it expires at `expires` (all unix seconds).
    fn held(started: u64, got: u64, expires: u64) -> HeldCredentials {
        let acquired = Acquired {
            memory_only: false,
            material: Material {
                fields: [("token".to_string(), "t".to_string())].into(),
                expires_at: Some(expires),
                ..Material::default()
            },
            source: "env(X)".to_string(),
            source_index: 1,
            acquired_at: at(started),
            key: "k".to_string(),
            flight_key: "k".to_string(),
            from_disk: false,
            env_derived: false,
            kept: None,
            derived_from: Vec::new().into(),
        };
        HeldCredentials::got_at_for_tests(vec![(rc(), acquired, at(got))])
    }

    fn failed(v: LapseVerdict) -> CredentialLapsed {
        match v {
            LapseVerdict::Failed(e) => *e,
            other => panic!("expected a failure, got {other:?}"),
        }
    }

    const T0: u64 = 1_000_000;

    /// Material its source handed back already inside its skew margin (a
    /// cached token with 4s left, from a command that took 6s): the run
    /// fails at once, before any wait, naming the source by its hint, and
    /// says how long the material had left.
    #[test]
    fn material_lapsed_when_got_fails_at_once_naming_its_source() {
        // Life 10s from the source's start, margin 5s: usable until T0+5,
        // got at T0+6.
        let held = held(T0, T0 + 6, T0 + 10);
        let mut watch = LapseWatch::default();
        let e = failed(watch.check(&addr("consumer"), &held, at(T0 + 6)));
        assert_eq!(e.cause, LapseCause::LapsedWhenGot);
        assert_eq!(e.source_index, 1);
        assert_eq!(e.source_hint.as_deref(), Some(HINT));
        assert_eq!(e.left, Some(Duration::from_secs(4)));
        assert_eq!(
            e.to_string(),
            format!(
                "credential //auth:c: source 2 (\"{HINT}\") handed back material that expires in 4s"
            )
        );
        assert!(e.hint().text.contains("renew the source's own session"));
    }

    /// Material that had expired when handed back says so.
    #[test]
    fn material_expired_when_got_says_so() {
        let e = failed(LapseWatch::default().check(
            &addr("consumer"),
            &held(T0, T0 + 2, T0 + 1),
            at(T0 + 2),
        ));
        assert_eq!(e.cause, LapseCause::LapsedWhenGot);
        assert_eq!(e.left, None);
        assert!(
            e.to_string()
                .ends_with("handed back material that had already expired")
        );
    }

    /// Outlived by its wait, the material is acquired again; when the
    /// source then hands back the expiry that just lapsed, it is serving a
    /// cache, and the run stops there rather than spend its rounds.
    #[test]
    fn the_same_expiry_again_after_a_lapse_stops() {
        let consumer = addr("consumer");
        let mut watch = LapseWatch::default();
        // Life 100s, margin 50s: lapsed by T0+80.
        let first = watch.check(&consumer, &held(T0, T0, T0 + 100), at(T0 + 80));
        assert!(
            matches!(&first, LapseVerdict::AcquireAgain { credential } if *credential == addr("c")),
            "{first:?}"
        );
        // The same expiry, 19s left (margin 9.5s), usable when got and
        // lapsed by T0+95.
        let e = failed(watch.check(&consumer, &held(T0 + 81, T0 + 81, T0 + 100), at(T0 + 95)));
        assert_eq!(e.cause, LapseCause::SameAgain);
        assert_eq!(e.left, Some(Duration::from_secs(19)));
        assert_eq!(e.waited, Duration::from_secs(14));
        assert_eq!(
            e.to_string(),
            format!(
                "credential //auth:c: acquired again after its material lapsed, source 2 \
                 (\"{HINT}\") handed back the same material, which expires in 19s"
            )
        );
    }

    /// Material with a fresh expiry each round, each outlived by the wait:
    /// acquired again until the rounds are spent, then a failure with the
    /// numbers measured and the advice that fits a wait.
    #[test]
    fn material_outlived_by_its_wait_is_acquired_again_then_fails_with_the_numbers() {
        let consumer = addr("consumer");
        let mut watch = LapseWatch::default();
        let mut verdicts = Vec::new();
        for round in 0..MAX_ROUNDS as u64 {
            let got = T0 + round * 1_000;
            // Life 100s, margin 50s, checked 80s after it was got.
            verdicts.push(watch.check(&consumer, &held(got, got, got + 100), at(got + 80)));
        }
        let last = verdicts.pop().expect("a verdict per round");
        assert!(
            verdicts
                .iter()
                .all(|v| matches!(v, LapseVerdict::AcquireAgain { .. })),
            "{verdicts:?}"
        );
        let e = failed(last);
        assert_eq!(e.cause, LapseCause::OutlivedByWait { rounds: MAX_ROUNDS });
        assert_eq!(
            e.to_string(),
            "credential //auth:c lapsed while the run waited to start, 3 times in a row: its \
             material had 1m40s left when acquired, and the run waited 1m20s"
        );
        assert!(e.hint().text.contains("`ttl`"));
    }

    /// A source with a sign-in is offered `heph auth login` for the lapsed
    /// credential when a sign-in can repair the cause: material handed back
    /// lapsed, at once or again. A wait that outlived the material is not
    /// the session's doing, and a source with no sign-in has no command.
    /// Offered, the command comes first and the advice after it only says
    /// why; not offered, the advice alone, the wait's unchanged.
    #[test]
    fn a_lapse_offers_the_sign_in_only_when_one_repairs_it() {
        let texts = |e: &CredentialLapsed| -> Vec<String> {
            e.hints().into_iter().map(|h| h.text).collect()
        };
        let consumer = addr("consumer");
        let mut e =
            failed(LapseWatch::default().check(&consumer, &held(T0, T0 + 2, T0 + 1), at(T0 + 2)));
        assert!(!e.sign_in, "the engine fills it, not the check");
        assert_eq!(e.sign_in_hint(), None);
        assert_eq!(texts(&e), [e.hint().text]);
        e.sign_in = true;
        assert_eq!(
            e.sign_in_hint().map(|h| h.text),
            Some("run `heph auth login //auth:c`".to_owned())
        );
        assert_eq!(
            texts(&e),
            [
                "run `heph auth login //auth:c`",
                "that renews the source's session: a run is handed no material this close to \
                 its expiry, and the source hands back the same until it is renewed",
            ]
        );
        e.cause = LapseCause::SameAgain;
        assert!(e.sign_in_hint().is_some());
        assert_eq!(
            texts(&e),
            [
                "run `heph auth login //auth:c`",
                "that renews the source's session: running the source again hands back the \
                 same material",
            ]
        );
        e.cause = LapseCause::OutlivedByWait { rounds: MAX_ROUNDS };
        assert_eq!(e.sign_in_hint(), None);
        assert_eq!(texts(&e), [e.hint().text]);
        assert!(texts(&e)[0].contains("`ttl`"), "{:?}", texts(&e));
    }

    /// Material still usable when the run is about to start lets it start,
    /// whatever lapsed before.
    #[test]
    fn usable_material_lets_the_run_start() {
        let consumer = addr("consumer");
        let mut watch = LapseWatch::default();
        assert!(matches!(
            watch.check(&consumer, &held(T0, T0, T0 + 100), at(T0 + 80)),
            LapseVerdict::AcquireAgain { .. }
        ));
        assert!(matches!(
            watch.check(&consumer, &held(T0 + 81, T0 + 81, T0 + 3_700), at(T0 + 90)),
            LapseVerdict::Usable
        ));
    }
}
