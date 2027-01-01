//! A transparent group a pattern matches, when no files are asked for: its
//! members are cached or built as if the pattern had matched them, and their
//! files are not fetched. The `"inputs"` side of it is in
//! [`hashin_mode`](super::hashin_mode).

#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

use crate::common::drain;
use crate::host_paths::{Knobs, engine, write_pkg};
use crate::run_json::run_json;
use hcore::events::{BuildEventKind as K, EventReceiver};
use heph::engine::request_state::RequestState;
use heph::engine::{BatchResult, EResult, Engine, HomeDir, OutputMatcher, ResultOptions};
use heph::htaddr::parse_addr;
use heph::htmatcher::Matcher;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

/// Each run adds a line to `@STORE@/<name>`. Label `x_direct` is on a member,
/// `x_group` on a group of it: `a_g` is ordered before it, `z_g` after. The
/// text that a target writes is split by quotes here, so a search that finds
/// it on disk has found the target's files, not this BUILD file.
const BUILD: &str = r#"
target(name = "m", driver = "bash", run = "echo ran >> @STORE@/m; echo of'_'m > $OUT",
       out = "m.txt", labels = ["m_direct"])
target(name = "xy", driver = "bash", out = {"x": "x.txt", "y": "y.txt"},
       run = "echo ran >> @STORE@/xy; echo of'_'x > $OUT_X; echo of'_'y > $OUT_Y")
target(name = "a_g", driver = "group", deps = [":m"], labels = ["m_group", "a_group"])
target(name = "z_g", driver = "group", deps = [":m"], labels = ["z_group"])
target(name = "g", driver = "group", deps = [":m", ":xy|y"], labels = ["files"])
target(name = "outer", driver = "group", deps = [":g"], labels = ["files"])
target(name = "dependent", driver = "bash", deps = {"in": [":outer"]}, out = "d.txt",
       run = "cat $SRC_IN > $OUT")
target(name = "uncached", driver = "bash", run = "echo ran >> @STORE@/uncached; echo u > $OUT",
       out = "u.txt", cache = False, labels = ["uncached_direct"])
target(name = "uncached_g", driver = "group", deps = [":uncached"], labels = ["uncached_group"])
target(name = "bad", driver = "bash", run = "echo ran >> @STORE@/bad; exit 3", out = "bad.txt",
       labels = ["bad_direct"])
target(name = "bad_g", driver = "group", deps = [":bad", ":m"], labels = ["bad_group"])
target(name = "copied", driver = "bash", run = "echo ran >> @STORE@/copied; echo made > $OUT",
       out = "gen.txt", codegen = "copy", labels = ["copied_direct"])
target(name = "copied_g", driver = "group", deps = [":copied"], labels = ["copied_group"])
target(name = "upper", driver = "bash", deps = [file("src.txt")], out = "src.txt",
       run = "echo ran >> @STORE@/upper; up=$(tr a-z A-Z < src.txt); printf '%s' \"$up\" > $OUT",
       codegen = "in_place", labels = ["upper_direct"])
target(name = "upper_g", driver = "group", deps = [":upper"], labels = ["upper_group"])
target(name = "helped", driver = "bash", out = "helped.txt", support_files = ["beside.txt"],
       run = "echo ran >> @STORE@/helped; echo of'_'helped > $OUT; echo of'_'beside > beside.txt",
       labels = ["helped_direct"])
target(name = "helped_g", driver = "group", deps = [":helped"], labels = ["helped_group"])
target(name = "aside", driver = "bash", support_files = ["aside.txt"],
       run = "echo ran >> @STORE@/aside; echo of'_'aside > aside.txt", labels = ["aside_direct"])
target(name = "aside_g", driver = "group", deps = [":aside"], labels = ["aside_group"])
"#;

/// A remote cache, and what the targets that ran left beside it.
struct Shared {
    store: tempfile::TempDir,
    remote: hcore::fsutil::TempDir,
}

/// A machine with nothing local.
struct Machine {
    engine: Arc<Engine>,
    root: hcore::fsutil::TempDir,
}

impl Shared {
    fn new() -> anyhow::Result<Self> {
        Ok(Self {
            store: tempfile::tempdir()?,
            remote: hcore::fsutil::tempdir()?,
        })
    }

    fn machine(&self) -> anyhow::Result<Machine> {
        let root = hcore::fsutil::tempdir()?;
        let store = self.store.path().display().to_string();
        write_pkg(root.path(), &BUILD.replace("@STORE@", &store));
        std::fs::write(root.path().join("pkg/src.txt"), "hello")?;
        let engine = engine(root.path(), &Knobs::new(vec![]), Some(self.remote.path()))?;
        Ok(Machine { engine, root })
    }

    /// A cold machine whose remote has what a warm one made of `matcher`.
    async fn cold(&self, matcher: &Matcher) -> anyhow::Result<Machine> {
        self.machine()?.select(matcher).await?.res?;
        self.machine()
    }

    /// How often `name` ran, on any machine.
    fn runs(&self, name: &str) -> usize {
        std::fs::read_to_string(self.store.path().join(name)).map_or(0, |s| s.lines().count())
    }

    /// What a later process on `machine` reads as the files of `addr`, with no
    /// remote to fetch them from. A run to make them is an error.
    async fn offline(&self, machine: &Machine, addr: &str) -> anyhow::Result<String> {
        machine.engine.local_cache_writes_committed().await;
        let ran = || ["m", "xy"].map(|name| self.runs(name));
        let before = ran();
        let later = engine(machine.root.path(), &Knobs::new(vec![]), None)?;
        let (rs, opts) = (later.new_state(), ResultOptions::default());
        let addr = parse_addr(addr)?;
        let files = Arc::clone(&later).result_addr(rs.clone(), &addr, OutputMatcher::All, &opts);
        let files = tokio::time::timeout(Duration::from_secs(60), files).await??;
        let text = text_of(&files)?;
        drop(files);
        drain(rs).await;
        anyhow::ensure!(ran() == before, "{addr} ran again: its files were not here");
        Ok(text)
    }
}

/// What came of a selection.
struct Selected {
    res: anyhow::Result<BatchResult>,
    /// The targets that failed.
    failed: Vec<String>,
    events: Vec<K>,
}

/// Whether a file under `dir` holds `text`. A file that disappears during the
/// search (a database's journal) counts as not holding it.
fn holds(dir: &Path, text: &str) -> bool {
    let entries = std::fs::read_dir(dir).into_iter().flatten().flatten();
    entries.map(|e| e.path()).any(|path| match path.is_dir() {
        true => holds(&path, text),
        false => std::fs::read(&path)
            .is_ok_and(|bytes| bytes.windows(text.len()).any(|w| w == text.as_bytes())),
    })
}

/// What `result` holds, its files one after the other.
fn text_of(result: &EResult) -> anyhow::Result<String> {
    let mut text = String::new();
    for artifact in &result.artifacts {
        for entry in artifact.walk()? {
            if let heph::hartifactcontent::WalkEntryKind::File { mut data, .. } = entry?.kind {
                data.read_to_string(&mut text)?;
            }
        }
    }
    Ok(text)
}

/// How `addr` counts: each outcome announced, and each hit taken back.
fn counted(events: &[K], addr: &str) -> Vec<String> {
    let of = |e: &K| match e {
        K::CacheOutcome {
            addr: a, outcome, ..
        } if a == addr => Some(format!("{outcome:?}")),
        K::CacheHitRebuilt { addr: a, was } if a == addr => Some(format!("not {was:?}")),
        _ => None,
    };
    events.iter().filter_map(of).collect()
}

fn received(rx: &mut EventReceiver) -> Vec<K> {
    std::iter::from_fn(|| rx.try_recv().ok())
        .map(|event| event.kind)
        .collect()
}

impl Machine {
    /// `heph run` of `matcher`, no files asked for.
    async fn select(&self, matcher: &Matcher) -> anyhow::Result<Selected> {
        self.select_each(&[matcher], ResultOptions::default()).await
    }

    /// The same of each matcher in turn, on one request. The result is the
    /// last one's.
    async fn select_each(
        &self,
        matchers: &[&Matcher],
        opts: ResultOptions,
    ) -> anyhow::Result<Selected> {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let rs = self.engine.new_state_with_events(false, Some(tx));
        let mut last = None;
        for matcher in matchers {
            last = Some(self.batch(&rs, matcher, OutputMatcher::None, &opts).await?);
        }
        let failed = rs.take_failures();
        drain(rs).await;
        Ok(Selected {
            res: last.unwrap_or_else(|| Err(anyhow::anyhow!("nothing selected"))),
            failed: failed.iter().map(|f| f.addr.format()).collect(),
            events: received(&mut rx),
        })
    }

    async fn batch(
        &self,
        rs: &Arc<RequestState>,
        matcher: &Matcher,
        outputs: OutputMatcher,
        opts: &ResultOptions,
    ) -> anyhow::Result<anyhow::Result<BatchResult>> {
        let run = Arc::clone(&self.engine).result(Arc::clone(rs), matcher, outputs, opts);
        Ok(tokio::time::timeout(Duration::from_secs(60), run).await?)
    }

    /// No member's files are in the local cache. For files that are to be
    /// there, read them: [`Shared::offline`].
    async fn assert_no_files(&self, at: &str) {
        self.engine.local_cache_writes_committed().await;
        let cache = HomeDir::for_tests(self.root.path()).join("cache");
        for text in ["of_m", "of_x", "of_y", "of_helped", "of_beside"] {
            assert!(!holds(&cache, text), "{at}: {text} is here");
        }
    }

    fn file(&self, name: &str) -> Option<String> {
        std::fs::read_to_string(self.root.path().join("pkg").join(name)).ok()
    }
}

fn label(label: &str) -> Matcher {
    Matcher::Label(label.to_owned())
}

/// Nothing is fetched for a group a pattern matches, nested or not. What reads
/// its files later gets them, on the same request and on one after it.
#[tokio::test(flavor = "multi_thread")]
async fn files_are_fetched_only_when_asked_for() -> anyhow::Result<()> {
    let group = label("files");
    for (case, force) in [
        ("pattern", false),
        ("//pkg:outer", false),
        ("//pkg:outer", true),
        ("//pkg:dependent", false),
    ] {
        for same_request in [true, false] {
            let at = format!("{case}, force: {force}, same request: {same_request}");
            // Its own remote: `dependent` found in one would need no files.
            let shared = Shared::new()?;
            let cold = shared.cold(&group).await?;
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            let rs = cold.engine.new_state_with_events(false, Some(tx));
            let plain = ResultOptions::default();
            let hit = cold
                .batch(&rs, &group, OutputMatcher::None, &plain)
                .await??;
            assert_eq!(hit.ok.len(), 2, "{at}");
            for (_, r) in &hit.ok {
                assert!(r.artifacts.is_empty(), "{at}");
                assert!(!r.artifacts_meta.is_empty(), "{at}");
            }
            let events = received(&mut rx);
            cold.assert_no_files(&at).await;
            for member in ["//pkg:m", "//pkg:xy"] {
                assert_eq!(counted(&events, member), ["RemoteHit"], "{at}: {member}");
            }

            let next = match same_request {
                true => Arc::clone(&rs),
                false => cold.engine.new_state(),
            };
            let opts = ResultOptions {
                force,
                ..Default::default()
            };
            let results: Vec<Arc<EResult>> = match case {
                "pattern" => {
                    let all = OutputMatcher::All;
                    let files = cold.batch(&next, &group, all, &opts).await??.ok;
                    files.into_iter().map(|(_, r)| r).collect()
                }
                addr => {
                    let addr = parse_addr(addr)?;
                    let files = Arc::clone(&cold.engine).result_addr(
                        Arc::clone(&next),
                        &addr,
                        OutputMatcher::All,
                        &opts,
                    );
                    vec![tokio::time::timeout(Duration::from_secs(60), files).await??]
                }
            };
            for r in &results {
                assert_eq!(text_of(r)?, "of_m\nof_y\n", "{at}");
            }
            drop((results, hit));
            drain(rs).await;
            if !same_request {
                drain(next).await;
            }
            let kept = shared.offline(&cold, "//pkg:outer").await;
            let kept = kept.map_err(|e| e.context(at.clone()))?;
            assert_eq!(kept, "of_m\nof_y\n", "{at}");
        }
    }
    Ok(())
}

/// The support files beside a member's outputs are not fetched either. A member
/// that has only support files returns them whatever is asked for, whether the
/// pattern matches it directly or through its group.
#[tokio::test(flavor = "multi_thread")]
async fn support_files_are_fetched_only_when_asked_for() -> anyhow::Result<()> {
    for (name, early, text, support) in [
        ("helped", 0, "of_helped\n", "of_beside\n"),
        ("aside", 1, "", "of_aside\n"),
    ] {
        for through in ["direct", "group"] {
            let at = format!("{name}, {through}");
            let shared = Shared::new()?;
            let matcher = label(&format!("{name}_{through}"));
            let cold = shared.cold(&matcher).await?;
            let (rs, opts) = (cold.engine.new_state(), ResultOptions::default());
            let hit = cold.batch(&rs, &matcher, OutputMatcher::None, &opts);
            let hit = hit.await??;
            let handed_out: Vec<_> = hit
                .ok
                .iter()
                .map(|(_, r)| r.support_artifacts.len())
                .collect();
            assert_eq!(handed_out, [early], "{at}");
            if early == 0 {
                cold.assert_no_files(&at).await;
            }

            let files = cold.batch(&rs, &matcher, OutputMatcher::All, &opts);
            let files = files.await??;
            let [(_, files)] = files.ok.as_slice() else {
                anyhow::bail!("{at}: want one result")
            };
            assert_eq!(text_of(files)?, text, "{at}");
            let beside = EResult {
                artifacts: files.support_artifacts.clone(),
                support_artifacts: Vec::new(),
                artifacts_meta: Arc::default(),
            };
            assert_eq!(text_of(&beside)?, support, "{at}");
            assert_eq!(shared.runs(name), 1, "{at}");
            drain(rs).await;
        }
    }
    Ok(())
}

/// A member that is not cached runs once for a pattern and for its files, asked
/// for later in the same request: the first run has them.
#[tokio::test(flavor = "multi_thread")]
async fn an_uncached_member_has_its_files_later() -> anyhow::Result<()> {
    for through in ["direct", "group"] {
        let shared = Shared::new()?;
        let one = shared.machine()?;
        let matcher = label(&format!("uncached_{through}"));
        let (rs, opts) = (one.engine.new_state(), ResultOptions::default());
        let ran = one.batch(&rs, &matcher, OutputMatcher::None, &opts);
        assert_eq!(ran.await??.ok.len(), 1, "{through}");
        for addr in ["//pkg:uncached_g", "//pkg:uncached"] {
            let addr = parse_addr(addr)?;
            let files = Arc::clone(&one.engine).result_addr(
                Arc::clone(&rs),
                &addr,
                OutputMatcher::All,
                &opts,
            );
            let files = tokio::time::timeout(Duration::from_secs(60), files).await??;
            assert_eq!(text_of(&files)?, "u\n", "{through}: {addr}");
        }
        assert_eq!(shared.runs("uncached"), 1, "{through}");
        drain(rs).await;
    }
    Ok(())
}

/// A group named beside the pattern that matches it has its files.
#[tokio::test(flavor = "multi_thread")]
async fn a_group_named_beside_the_pattern_has_its_files() -> anyhow::Result<()> {
    let shared = Shared::new()?;
    let group = label("files");
    let cold = shared.cold(&group).await?;
    let named = Matcher::Or(vec![group, Matcher::Addr(parse_addr("//pkg:outer")?)]);
    let ok = cold.select(&named).await?.res?.ok;
    // `g` has hashes alone.
    let with_files: Vec<_> = ok.iter().filter(|(_, r)| !r.artifacts.is_empty()).collect();
    let [(_, outer)] = with_files.as_slice() else {
        anyhow::bail!("want the files of one group, not of {}", with_files.len())
    };
    assert_eq!(text_of(outer)?, "of_m\nof_y\n");
    drop(ok);
    assert_eq!(shared.offline(&cold, "//pkg:outer").await?, "of_m\nof_y\n");
    Ok(())
}

/// A forced group has its files too, matched by a pattern or not. `no_scratch`
/// forces.
#[tokio::test(flavor = "multi_thread")]
async fn a_forced_group_has_its_files() -> anyhow::Result<()> {
    for (force, no_scratch) in [(true, false), (false, true)] {
        let at = format!("force: {force}, no_scratch: {no_scratch}");
        let shared = Shared::new()?;
        let group = label("files");
        let cold = shared.cold(&group).await?;
        let opts = ResultOptions {
            force,
            no_scratch,
            ..Default::default()
        };
        let forced = cold.select_each(&[&group], opts).await?.res?.ok;
        assert_eq!(forced.len(), 2, "{at}");
        for (_, r) in &forced {
            assert_eq!(text_of(r)?, "of_m\nof_y\n", "{at}");
        }
    }
    Ok(())
}

/// A member a pattern reaches through its group runs, and fails, as one it
/// matches: the failure is the member's.
#[tokio::test(flavor = "multi_thread")]
async fn members_run_and_fail_as_matched_ones() -> anyhow::Result<()> {
    for through in ["direct", "group"] {
        let shared = Shared::new()?;
        let one = shared.machine()?;
        // A second selection finds the first one's result, unless it is not
        // to be cached.
        for (name, runs) in [("m", [1, 1]), ("uncached", [1, 2]), ("bad", [1, 2])] {
            let matcher = label(&format!("{name}_{through}"));
            for runs in runs {
                let ran = one.select(&matcher).await?;
                let at = format!("{name}, {through}");
                assert_eq!(shared.runs(name), runs, "{at}");
                let fails = name == "bad";
                let errors = ran.res?.errors.len();
                assert_eq!(errors, usize::from(fails), "{at}");
                let blamed = if fails { vec!["//pkg:bad"] } else { vec![] };
                assert_eq!(ran.failed, blamed, "{at}");
            }
        }
    }
    Ok(())
}

/// The tree is written for a member with a codegen output as for one the
/// pattern matches: run, found on the remote cache, and found here once the
/// tree has changed back. A frozen run writes the `copy` output too, and fails
/// where an `in_place` one differs, which it does not write.
#[tokio::test(flavor = "multi_thread")]
async fn codegen_members_write_the_tree() -> anyhow::Result<()> {
    for through in ["direct", "group"] {
        for (name, file, before, after, checked_file, differs) in [
            ("copied", "gen.txt", None, "made\n", "made\n", 0),
            ("upper", "src.txt", Some("hello"), "HELLO", "hello", 1),
        ] {
            let at = format!("{name}, {through}");
            let matcher = label(&format!("{name}_{through}"));
            let frozen = || ResultOptions {
                frozen: true,
                ..Default::default()
            };
            for from in ["run", "remote"] {
                // A remote each: what the frozen run made would be a hit.
                let (checked, shared) = (Shared::new()?, Shared::new()?);
                if from == "remote" {
                    for warm in [&checked, &shared] {
                        warm.machine()?.select(&matcher).await?.res?;
                    }
                }
                let one = checked.machine()?;
                let check = one.select_each(&[&matcher], frozen()).await?;
                assert_eq!(check.res?.errors.len(), differs, "{at}, {from}, frozen");
                assert_eq!(
                    one.file(file).as_deref(),
                    Some(checked_file),
                    "{at}, {from}, frozen"
                );
                assert_eq!(checked.runs(name), 1, "{at}, {from}, frozen");

                let cold = shared.machine()?;
                for again in [false, true] {
                    cold.select(&matcher).await?.res?;
                    if !again {
                        // Here, or on the machine that filled the remote.
                        assert_eq!(shared.runs(name), 1, "{at}, {from}");
                    }
                    assert_eq!(cold.file(file).as_deref(), Some(after), "{at}, {from}");
                    let same = cold.select_each(&[&matcher], frozen()).await?;
                    assert_eq!(same.res?.errors.len(), 0, "{at}, {from}, frozen, same");
                    let path = cold.root.path().join("pkg").join(file);
                    match before {
                        Some(before) => std::fs::write(path, before)?,
                        None => std::fs::remove_file(path)?,
                    }
                }
            }
        }
    }
    Ok(())
}

/// A member that the pattern matches both directly and through its group counts
/// once, whichever comes first, and as it does without the group.
/// `heph run --json` reports the same.
#[tokio::test(flavor = "multi_thread")]
async fn a_member_matched_twice_counts_once() -> anyhow::Result<()> {
    let member = label("m_direct");
    for (warm, want, outcome) in [(false, "Miss", "ran"), (true, "RemoteHit", "cached")] {
        for group in ["a_group", "z_group"] {
            let group = label(group);
            let both = Matcher::Or(vec![member.clone(), group.clone()]);
            for order in [
                vec![&member],
                vec![&member, &group],
                vec![&group, &member],
                vec![&both],
            ] {
                let at = format!("warm: {warm}, {order:?}");
                let shared = Shared::new()?;
                let one = match warm {
                    true => shared.cold(&member).await?,
                    false => shared.machine()?,
                };
                let ran = one.select_each(&order, ResultOptions::default()).await?;
                assert_eq!(counted(&ran.events, "//pkg:m"), [want], "{at}");
                assert_eq!(ran.res?.errors.len(), 0, "{at}");
                match warm {
                    true => one.assert_no_files(&at).await,
                    false => assert_eq!(shared.offline(&one, "//pkg:m").await?, "of_m\n", "{at}"),
                }
                assert_eq!(shared.runs("m"), 1, "{at}");
                // Then it is here.
                let ran = one.select_each(&order, ResultOptions::default()).await?;
                assert_eq!(counted(&ran.events, "//pkg:m"), ["LocalHit"], "{at}");
            }
            for matcher in [&group, &both] {
                let shared = Shared::new()?;
                let one = match warm {
                    true => shared.cold(&member).await?,
                    false => shared.machine()?,
                };
                let ran = run_json(&one.engine, matcher, &["--json"], None).await;
                ran.res?;
                let of = |e: &&serde_json::Value| e["addr"] == "//pkg:m";
                let entries: Vec<_> = ran.entries.iter().filter(of).collect();
                let wanted = usize::from(std::ptr::eq(matcher, &both));
                assert_eq!(entries.len(), wanted, "{:?}", ran.entries);
                for entry in entries {
                    assert_eq!(entry["outcome"], outcome, "{entry}");
                }
            }
        }
    }
    Ok(())
}
