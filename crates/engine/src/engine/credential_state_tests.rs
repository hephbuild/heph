//! The sign-in state against real directories:
//!
//! - Digests stay inside the root.
//! - A source's paths are checked and walked without links.
//! - Files are capped and written atomically.
//! - Host-owned files refuse an unknown format.
//! - The choice policy answers in its order, with a fake terminal.
//! - Logout removes states under their locks.

use super::*;
use hcore::hasync::StdCancellationToken;
use std::collections::VecDeque;
use std::os::unix::fs::PermissionsExt as _;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

fn parts(p: &[&str]) -> Vec<String> {
    p.iter().map(|s| (*s).to_owned()).collect()
}

fn refusal(err: &anyhow::Error) -> &HostRefusal {
    err.downcast_ref::<HostRefusal>()
        .unwrap_or_else(|| panic!("not a host refusal: {err:#}"))
}

fn is_state_refusal(err: &anyhow::Error) -> bool {
    matches!(
        err.downcast_ref::<HostRefusal>(),
        Some(HostRefusal::State { .. })
    )
}

/// A state under a fresh HOME.
fn fresh() -> (hcore::fsutil::TempDir, SignInState) {
    let home = hcore::fsutil::tempdir().unwrap();
    let root = state_root(Some(home.path().as_os_str())).unwrap();
    let state = SignInState::new(&root, "vendor.account", &parts(&["https://x", "1"])).unwrap();
    (home, state)
}

fn set_mode(path: &Path, mode: u32) {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

fn is_root() -> bool {
    rustix::process::geteuid().is_root()
}

#[test]
fn state_dir_digest_is_stable_and_confined() {
    assert_eq!(
        state_digest("vendor.account", &parts(&["https://x", "1"])),
        // hex(sha256(u64le(4) ‖ u32le(1) ‖ u64le(14) ‖ "vendor.account" ‖
        // u64le(9) ‖ "https://x" ‖ u64le(1) ‖ "1"))[..32]
        "5eba33ac15ef3bd9aa267f380c9e7883"
    );
    // Length-prefixed: moving a byte between fields changes the digest.
    assert_ne!(
        state_digest("a", &parts(&["bc"])),
        state_digest("ab", &parts(&["c"]))
    );
    assert_ne!(
        state_digest("a", &parts(&["b", ""])),
        state_digest("a", &parts(&["b"]))
    );

    let root = Path::new("/r/auth-state");
    let long = "x".repeat(8 * 1024);
    for part in [
        "../../etc",
        "/abs",
        "a\0b",
        "%2e%2e",
        long.as_str(),
        "ünï/cødé",
    ] {
        let state = SignInState::new(root, "c", &parts(&[part])).unwrap();
        assert_eq!(state.dir().parent(), Some(root), "{part:?}");
        assert!(is_digest(state.digest()), "{part:?}");
        assert_eq!(state.dir().file_name().unwrap(), state.digest());
    }
}

#[test]
fn state_rel_paths_refused() {
    let long = "a".repeat(256);
    let too_long = ["a"; 600].join("/");
    for rel in [
        "..",
        ".",
        "a/../b",
        "a/./b",
        "/abs",
        "a//b",
        "a/",
        "",
        "a\\b",
        "ünï",
        long.as_str(),
        too_long.as_str(),
        "a b",
        "a\nb",
        "meta.json",
        "choices.json",
        "generation",
    ] {
        assert!(
            matches!(validate_rel(rel), Err(HostRefusal::State { .. })),
            "{rel:?} was accepted"
        );
    }
    for rel in ["home/generation", "config/a.b-c_d", "tmp", "A/b/.hidden"] {
        validate_rel(rel).unwrap_or_else(|e| panic!("{rel:?}: {e}"));
    }

    let (home, state) = fresh();
    state.write("f", b"x").unwrap();
    let outside = home.path().join("outside");
    std::fs::create_dir(&outside).unwrap();
    std::fs::write(outside.join("secret"), b"s").unwrap();
    // A link at the final component.
    std::os::unix::fs::symlink(outside.join("secret"), state.dir().join("lnk")).unwrap();
    assert!(is_state_refusal(&state.read("lnk").unwrap_err()));
    assert!(is_state_refusal(&state.write("lnk", b"new").unwrap_err()));
    assert_eq!(std::fs::read(outside.join("secret")).unwrap(), b"s");
    // A link at a middle component.
    std::os::unix::fs::symlink(&outside, state.dir().join("mid")).unwrap();
    assert!(is_state_refusal(&state.read("mid/secret").unwrap_err()));
    assert!(is_state_refusal(&state.write("mid/new", b"n").unwrap_err()));
    assert!(is_state_refusal(&state.remove("mid/secret").unwrap_err()));
    assert!(!outside.join("new").exists());
    assert!(outside.join("secret").exists());

    // Accepted: a symlinked heph directory, under a temp HOME (on macOS,
    // under /var, which is itself a link to /private/var).
    let real = home.path().join("real-heph");
    std::fs::create_dir(&real).unwrap();
    let linked_home = home.path().join("linked");
    std::fs::create_dir(&linked_home).unwrap();
    std::os::unix::fs::symlink(&real, linked_home.join(".heph")).unwrap();
    let root = state_root(Some(linked_home.as_os_str())).unwrap();
    let linked = SignInState::new(&root, "c", &parts(&["p"])).unwrap();
    linked.write("config/x", b"via link").unwrap();
    assert_eq!(linked.read("config/x").unwrap().unwrap(), b"via link");
    assert!(
        real.join("auth-state")
            .join(linked.digest())
            .join("config/x")
            .exists()
    );
}

/// The sign-in state root carries Time Machine's exclusion once a state under
/// it is written: the bytes `tmutil addexclusion` writes. A root that exists
/// without the mark is marked when it is next opened.
#[cfg(target_os = "macos")]
#[test]
fn state_root_is_excluded_from_time_machine() {
    const NAME: &str = "com.apple.metadata:com_apple_backup_excludeItem";
    let tmutil = b"bplist00\x5f\x10\x11com.apple.backupd\x08\0\0\0\0\0\0\x01\x01\0\0\0\0\0\0\0\x01\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\x1c";
    let (_home, state) = fresh();
    state.write("meta", b"{}").unwrap();
    let read = || xattr::get(state.root(), NAME).unwrap();
    assert_eq!(read().as_deref(), Some(&tmutil[..]));

    xattr::remove(state.root(), NAME).unwrap();
    assert!(state.read("meta").unwrap().is_some());
    assert_eq!(read().as_deref(), Some(&tmutil[..]));
}

/// A write tags the root with a standard `CACHEDIR.TAG` (both OSes). It keeps
/// a tag already there, replaces one without the signature, and never fails
/// on one it cannot write. A logout neither counts nor removes the tag.
#[tokio::test]
async fn state_root_carries_a_cachedir_tag() {
    let (home, state) = fresh();
    let tag = state.root().join("CACHEDIR.TAG");
    // A read writes nothing.
    assert!(state.read("meta").unwrap().is_none());
    assert!(!tag.exists());

    state.write("meta", b"{}").unwrap();
    let body = std::fs::read(&tag).unwrap();
    assert!(body.starts_with(b"Signature: 8a477f597d28d172789f06886806bc55\n"));
    assert!(
        String::from_utf8(body)
            .unwrap()
            .contains("#\thttps://bford.info/cachedir/\n")
    );
    assert_eq!(
        std::fs::metadata(&tag).unwrap().permissions().mode() & 0o777,
        0o600
    );

    // Kept when it starts with the signature, whatever follows.
    std::fs::write(&tag, b"Signature: 8a477f597d28d172789f06886806bc55\nmine\n").unwrap();
    state.write("meta", b"{}").unwrap();
    assert_eq!(
        std::fs::read(&tag).unwrap(),
        b"Signature: 8a477f597d28d172789f06886806bc55\nmine\n"
    );
    // Replaced when it does not.
    std::fs::write(&tag, b"not a tag").unwrap();
    state.write("meta", b"{}").unwrap();
    assert!(std::fs::read(&tag).unwrap().starts_with(b"Signature: "));

    // One it cannot write (a directory in its place) fails nothing.
    std::fs::remove_file(&tag).unwrap();
    std::fs::create_dir(&tag).unwrap();
    state.write("meta", b"{}").unwrap();
    assert!(tag.is_dir());
    std::fs::remove_dir(&tag).unwrap();
    state.write("meta", b"{}").unwrap();

    // Logout removes a temporary file that a crashed write left. The tag
    // stays, and is not counted as a state.
    let stray = state.root().join(".heph-tmp-0123456789abcdef");
    std::fs::write(&stray, b"x").unwrap();
    let ct = StdCancellationToken::new();
    let out = logout_states(state.root(), &locks_for(home.path()), |_| {}, &ct)
        .await
        .unwrap();
    assert_eq!(out.removed, 1);
    assert!(tag.is_file());
    assert!(!stray.exists());
    assert!(!state.dir().exists());
}

#[test]
fn state_io_capped() {
    let (_home, state) = fresh();
    let full = vec![7u8; STATE_FILE_CAP];
    state.write("big", &full).unwrap();
    assert_eq!(state.read("big").unwrap().unwrap().len(), STATE_FILE_CAP);
    let over = vec![7u8; STATE_FILE_CAP + 1];
    assert!(is_state_refusal(&state.write("over", &over).unwrap_err()));
    assert!(state.read("over").unwrap().is_none());
    // A file something else wrote over the cap is refused on read.
    std::fs::write(state.dir().join("planted"), &over).unwrap();
    assert!(is_state_refusal(&state.read("planted").unwrap_err()));
    // A directory is not a file.
    state.write("d/x", b"x").unwrap();
    assert!(is_state_refusal(&state.read("d").unwrap_err()));
    // Missing, at the end or on the way, is none.
    assert!(state.read("nope").unwrap().is_none());
    assert!(state.read("no/such/dir").unwrap().is_none());
    // Written files and created directories are the user's only.
    let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&state.dir().join("big")), 0o600);
    assert_eq!(mode(&state.dir().join("d")), 0o700);
    assert_eq!(mode(state.dir()), 0o700);
}

#[test]
fn concurrent_state_write_same_rel_is_atomic() {
    let (_home, state) = fresh();
    const LEN: usize = 64 * 1024;
    state.write("same/file", &[0u8; LEN]).unwrap();
    let done = std::sync::atomic::AtomicBool::new(false);
    let (state_ref, done_ref) = (&state, &done);
    std::thread::scope(|s| {
        let writers: Vec<_> = (1..=6u8)
            .map(|t| {
                s.spawn(move || {
                    for _ in 0..40 {
                        state_ref.write("same/file", &[t; LEN]).unwrap();
                    }
                })
            })
            .collect();
        let reader = s.spawn(move || {
            let mut reads = 0;
            while !done_ref.load(Ordering::Acquire) || reads == 0 {
                let bytes = state_ref.read("same/file").unwrap().unwrap();
                assert_eq!(bytes.len(), LEN);
                let first = bytes[0];
                assert!(bytes.iter().all(|b| *b == first), "a torn read");
                reads += 1;
            }
        });
        for w in writers {
            w.join().unwrap();
        }
        done.store(true, Ordering::Release);
        reader.join().unwrap();
    });
    // No temporary file is left behind.
    let names: Vec<_> = std::fs::read_dir(state.dir().join("same"))
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(names, vec![std::ffi::OsString::from("file")]);
}

#[test]
fn state_remove_subtree_no_follow() {
    let (home, state) = fresh();
    let outside = home.path().join("outside");
    std::fs::create_dir(&outside).unwrap();
    std::fs::write(outside.join("keep"), b"k").unwrap();
    state.write("a/b/c", b"c").unwrap();
    state.write("a/d", b"d").unwrap();
    std::os::unix::fs::symlink(&outside, state.dir().join("a/link")).unwrap();
    // A read-only subtree, as a vendor CLI may leave one.
    set_mode(&state.dir().join("a/b"), 0o555);
    set_mode(&state.dir().join("a"), 0o555);
    state.remove("a").unwrap();
    assert!(!state.dir().join("a").exists());
    assert_eq!(std::fs::read(outside.join("keep")).unwrap(), b"k");
    // A single file, and something missing.
    state.write("f", b"f").unwrap();
    state.remove("f").unwrap();
    assert!(!state.dir().join("f").exists());
    state.remove("f").unwrap();
    state.remove("no/such").unwrap();
    // A link at the end is removed itself; its target stays.
    std::os::unix::fs::symlink(&outside, state.dir().join("l")).unwrap();
    state.remove("l").unwrap();
    assert!(std::fs::symlink_metadata(state.dir().join("l")).is_err());
    assert!(outside.join("keep").exists());
    // tmp/ is emptied by empty_tmp.
    state.write("tmp/x/y", b"y").unwrap();
    state.empty_tmp().unwrap();
    assert!(!state.dir().join("tmp").exists());
}

#[test]
fn state_format_unknown_refused() {
    let (_home, state) = fresh();
    state.write("x", b"x").unwrap();
    std::fs::write(
        state.dir().join("choices.json"),
        br#"{"format": 2, "choices": {}}"#,
    )
    .unwrap();
    let err = state.stored_choice("role", "1").unwrap_err();
    assert!(format!("{err:#}").contains("format 2"), "{err:#}");
    let chosen = Chosen {
        value: "a".into(),
        from: ChoiceFrom::Prompt,
    };
    assert!(state.store_choice("role", "1", &chosen).is_err());
    assert!(
        std::fs::read_to_string(state.dir().join("choices.json"))
            .unwrap()
            .contains("\"format\": 2"),
        "a newer heph's file was overwritten"
    );
    std::fs::write(state.dir().join("meta.json"), br#"{"format": 2}"#).unwrap();
    let err = state.read_meta().unwrap_err();
    assert!(format!("{err:#}").contains("format 2"), "{err:#}");
    std::fs::write(state.dir().join("generation"), br#"{"generation": "x"}"#).unwrap();
    assert!(state.generation().is_err());

    // The current format round-trips.
    let (_home, state) = fresh();
    let report = SignInReport {
        subject: "account 1".into(),
        selections: vec![("role".into(), chosen.clone())],
        session_expires: None,
        refreshable: true,
        token_expires: Some("2026-12-17T10:55:38+00:00".into()),
    };
    state.write_meta(&report).unwrap();
    let meta = state.read_meta().unwrap().unwrap();
    assert_eq!(meta.report, report);
    assert_eq!(meta.component, "vendor.account");
    assert_eq!(meta.parts, parts(&["https://x", "1"]));
}

/// `ChoiceFrom` in an older heph, without `Other`: it reads no other word.
#[derive(Debug, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
enum FirstChoiceFrom {
    Declared,
    Env,
    Stored,
    Only,
    Prompt,
}

/// The files have format 1, so an older heph without `ChoiceFrom::Other`
/// reads them too. Each word that is written must be one it knows.
#[test]
fn an_older_heph_reads_every_choice_origin_that_is_written() {
    let (_home, state) = fresh();
    for (from, read) in [
        (ChoiceFrom::Declared, FirstChoiceFrom::Declared),
        (ChoiceFrom::Env, FirstChoiceFrom::Env),
        (ChoiceFrom::Stored, FirstChoiceFrom::Stored),
        (ChoiceFrom::Only, FirstChoiceFrom::Only),
        (ChoiceFrom::Prompt, FirstChoiceFrom::Prompt),
        (ChoiceFrom::Other, FirstChoiceFrom::Stored),
    ] {
        let chosen = Chosen {
            value: "ops".into(),
            from,
        };
        state.store_choice("role", "1", &chosen).unwrap();
        let report = SignInReport {
            selections: vec![("role".into(), chosen)],
            ..SignInReport::default()
        };
        state.write_meta(&report).unwrap();

        let json = |file: &str| -> serde_json::Value {
            let bytes = std::fs::read(state.dir().join(file)).unwrap();
            serde_json::from_slice(&bytes).unwrap()
        };
        let (choices, meta) = (json("choices.json"), json("meta.json"));
        assert_eq!(
            (&choices["format"], &meta["format"]),
            (&1.into(), &1.into())
        );
        for word in [
            choices.pointer("/choices/role~11/from"),
            meta.pointer("/report/selections/0/1/from"),
        ] {
            let word = word.unwrap_or_else(|| panic!("{choices} {meta}")).clone();
            let was: FirstChoiceFrom = serde_json::from_value(word).unwrap();
            assert_eq!(was, read, "{from:?}");
        }
    }
}

/// An origin word that only a newer heph knows does not make the choice or
/// the report unreadable: the session stays usable.
#[test]
fn an_unknown_choice_origin_is_read() {
    let (_home, state) = fresh();
    let chosen = Chosen {
        value: "ops".into(),
        from: ChoiceFrom::Prompt,
    };
    state.store_choice("role", "1", &chosen).unwrap();
    let report = SignInReport {
        selections: vec![("role".into(), chosen)],
        ..SignInReport::default()
    };
    state.write_meta(&report).unwrap();
    for file in ["choices.json", "meta.json"] {
        let path = state.dir().join(file);
        let text = std::fs::read_to_string(&path).unwrap();
        let newer = text.replace("\"prompt\"", "\"from_the_future\"");
        assert_ne!(newer, text, "{file}");
        std::fs::write(&path, newer).unwrap();
    }
    let stored = state.stored_choice("role", "1").unwrap().unwrap();
    assert_eq!(
        (stored.value.as_str(), stored.from),
        ("ops", ChoiceFrom::Other)
    );
    let meta = state.read_meta().unwrap().unwrap();
    assert_eq!(meta.report.selections[0].1.from, ChoiceFrom::Other);
}

#[test]
fn home_unset_refused() {
    for home in [None, Some(OsStr::new(""))] {
        let err = state_root(home).unwrap_err();
        assert!(format!("{err:#}").contains("HOME"), "{err:#}");
        assert!(state_lock_dir(home).is_err());
    }
    assert_eq!(
        state_root(Some(OsStr::new("/u/me"))).unwrap(),
        Path::new("/u/me/.heph/auth-state")
    );
    assert_eq!(
        state_lock_dir(Some(OsStr::new("/u/me"))).unwrap(),
        Path::new("/u/me/.heph/lock/auth-state")
    );
}

#[test]
fn generation_read_error_is_error() {
    let (_home, state) = fresh();
    assert_eq!(state.generation().unwrap(), None);
    let first = state.bump_generation().unwrap();
    assert_eq!(first.len(), 16);
    assert!(first.bytes().all(|b| b.is_ascii_hexdigit()));
    assert_eq!(state.generation().unwrap(), Some(first.clone()));
    let second = state.bump_generation().unwrap();
    assert_ne!(first, second);
    if is_root() {
        return;
    }
    set_mode(&state.dir().join("generation"), 0o000);
    assert!(state.generation().is_err(), "EACCES read as signed out");
    set_mode(&state.dir().join("generation"), 0o600);
    // wipe_contents leaves an empty dir: signed out.
    state.wipe_contents().unwrap();
    assert!(state.dir().is_dir());
    assert_eq!(std::fs::read_dir(state.dir()).unwrap().count(), 0);
    assert_eq!(state.generation().unwrap(), None);
}

/// A login moves the generations of its own scopes and, only when asked, the
/// session's. It keeps the other scopes' generations, and so does a bump of
/// the session.
#[test]
fn bump_moves_only_what_it_names() {
    let (_home, state) = fresh();
    let scopes = |s: &[&str]| s.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
    // Signed out: even a scope-only bump starts a session.
    let session = state.bump(false, &scopes(&["a"])).unwrap();
    let g1 = state.generations().unwrap().expect("signed in");
    assert_eq!(g1.session, session);
    assert_eq!(g1.scopes.keys().collect::<Vec<_>>(), ["a"]);

    state.bump(false, &scopes(&["b"])).unwrap();
    let g2 = state.generations().unwrap().expect("signed in");
    assert_eq!(
        g2.session, g1.session,
        "a scope's login keeps the session's"
    );
    assert_eq!(
        g2.scopes.get("a"),
        g1.scopes.get("a"),
        "and the other scopes'"
    );
    assert!(g2.scopes.contains_key("b"));

    state.bump(false, &scopes(&["a"])).unwrap();
    let g3 = state.generations().unwrap().expect("signed in");
    assert_ne!(g3.scopes.get("a"), g2.scopes.get("a"));
    assert_eq!(g3.scopes.get("b"), g2.scopes.get("b"));

    let moved = state.bump_generation().unwrap();
    let g4 = state.generations().unwrap().expect("signed in");
    assert_ne!(moved, g3.session);
    assert_eq!(g4.scopes, g3.scopes, "a session bump keeps the scopes'");
}

/// A `generation` file from an older heph has no scopes. It reads as "no
/// scope moved yet", with its session generation intact.
#[test]
fn generation_without_scopes_reads() {
    let (_home, state) = fresh();
    let session = state.bump_generation().unwrap();
    let text = std::fs::read_to_string(state.dir().join("generation")).unwrap();
    assert!(!text.contains("scopes"), "{text}");
    let g = state.generations().unwrap().expect("signed in");
    assert_eq!(g.session, session);
    assert!(g.scopes.is_empty());
}

// ---- the choice policy ----

#[derive(Default)]
struct FakeTerm {
    tty: bool,
    /// `ask` never answers.
    hang: bool,
    answers: Mutex<VecDeque<Answer>>,
    prompts: Mutex<Vec<ChoicePrompt>>,
    notices: Mutex<Vec<String>>,
    active: Arc<AtomicUsize>,
    max_active: Arc<AtomicUsize>,
    holds: Mutex<Vec<Hold>>,
}

struct HeldGuard(Arc<AtomicUsize>);

impl Drop for HeldGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl FakeTerm {
    fn tty(answers: &[&str]) -> Self {
        Self {
            tty: true,
            answers: Mutex::new(
                answers
                    .iter()
                    .map(|a| Answer::Line((*a).to_owned()))
                    .collect(),
            ),
            ..Self::default()
        }
    }

    fn notices(&self) -> Vec<String> {
        self.notices.lock().unwrap().clone()
    }
}

#[async_trait::async_trait]
impl LoginTerminal for FakeTerm {
    fn is_terminal(&self) -> bool {
        self.tty
    }

    async fn hold(&self, why: Hold) -> Box<dyn Send> {
        self.holds.lock().unwrap().push(why);
        let now = self.active.fetch_add(1, Ordering::SeqCst) + 1;
        self.max_active.fetch_max(now, Ordering::SeqCst);
        Box::new(HeldGuard(Arc::clone(&self.active)))
    }

    async fn ask(&self, prompt: ChoicePrompt) -> anyhow::Result<Answer> {
        self.prompts.lock().unwrap().push(prompt);
        if self.hang {
            std::future::pending::<()>().await;
        }
        Ok(self
            .answers
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(Answer::Eof))
    }

    fn notice(&self, line: &str) {
        self.notices.lock().unwrap().push(line.to_owned());
    }
}

fn request(options: &[&str]) -> ChoiceRequest {
    ChoiceRequest {
        id: "role".into(),
        scope: "123".into(),
        subject: "account 123".into(),
        options: parts(options),
        hint: Some("set `role = \"<role>\"` on the declaration".into()),
    }
}

const VAR: &str = "HEPH_VENDOR_ROLE_123";

type Env = dyn Fn(&str) -> Option<OsString> + Send + Sync;

fn no_env() -> Box<Env> {
    Box::new(|_| None)
}

fn env_of(value: &str) -> Box<Env> {
    let value = OsString::from(value);
    Box::new(move |k| (k == VAR).then(|| value.clone()))
}

async fn run_choose(
    state: &SignInState,
    term: &FakeTerm,
    env: &Env,
    rechoose: bool,
    req: &ChoiceRequest,
) -> anyhow::Result<Chosen> {
    let ct = StdCancellationToken::new();
    let mutex = TerminalMutex::new();
    let turn = mutex.turn().await;
    let cx = ChoiceContext {
        addr: "//auth:x",
        plugin: "vendor",
        state,
        rechoose,
        env,
        terminal: term,
        ctoken: &ct,
    };
    choose(&cx, &turn, req).await
}

#[tokio::test]
async fn choose_one_option_no_prompt() {
    let (_home, state) = fresh();
    let term = FakeTerm::tty(&[]);
    let chosen = run_choose(&state, &term, &*no_env(), false, &request(&["ReadOnly"]))
        .await
        .unwrap();
    assert_eq!(chosen.value, "ReadOnly");
    assert_eq!(chosen.from, ChoiceFrom::Only);
    assert!(term.prompts.lock().unwrap().is_empty());
    assert_eq!(
        term.notices(),
        vec!["//auth:x: using the only role, ReadOnly"]
    );
    // Printed under an output hold, released when the choice ends.
    assert_eq!(*term.holds.lock().unwrap(), vec![Hold::Output]);
    assert_eq!(term.active.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn choose_env_overrides_stored() {
    let (_home, state) = fresh();
    state
        .store_choice(
            "role",
            "123",
            &Chosen {
                value: "Admin".into(),
                from: ChoiceFrom::Prompt,
            },
        )
        .unwrap();
    let term = FakeTerm::default();
    let chosen = run_choose(
        &state,
        &term,
        &*env_of("Dev"),
        false,
        &request(&["Admin", "Dev"]),
    )
    .await
    .unwrap();
    assert_eq!(
        chosen,
        Chosen {
            value: "Dev".into(),
            from: ChoiceFrom::Env
        }
    );
    // The variable's answer is stored, so a later login without it keeps it.
    assert_eq!(
        state.stored_choice("role", "123").unwrap().unwrap().value,
        "Dev"
    );
    // An empty variable is unset.
    let chosen = run_choose(
        &state,
        &term,
        &*env_of(""),
        false,
        &request(&["Admin", "Dev"]),
    )
    .await
    .unwrap();
    assert_eq!(chosen.from, ChoiceFrom::Stored);
}

#[tokio::test]
async fn choose_env_value_not_offered_refused() {
    let (_home, state) = fresh();
    let term = FakeTerm::tty(&["1"]);
    for value in ["dev", "Dev ", "Ops"] {
        let err = run_choose(
            &state,
            &term,
            &*env_of(value),
            false,
            &request(&["Admin", "Dev"]),
        )
        .await
        .unwrap_err();
        let HostRefusal::Choice { reason } = refusal(&err) else {
            panic!("{err:#}")
        };
        assert!(reason.contains(VAR), "{reason}");
        assert!(reason.contains("Admin, Dev"), "{reason}");
    }
    assert!(term.prompts.lock().unwrap().is_empty());
    assert!(state.stored_choice("role", "123").unwrap().is_none());
}

#[tokio::test]
async fn choose_stale_stored_dropped() {
    let (_home, state) = fresh();
    state
        .store_choice(
            "role",
            "123",
            &Chosen {
                value: "Gone".into(),
                from: ChoiceFrom::Prompt,
            },
        )
        .unwrap();
    let term = FakeTerm::default();
    let err = run_choose(
        &state,
        &term,
        &*no_env(),
        false,
        &request(&["Admin", "Dev"]),
    )
    .await
    .unwrap_err();
    assert!(matches!(refusal(&err), HostRefusal::ChoiceUnavailable(_)));
    assert!(term.notices()[0].contains("the stored role Gone is no longer offered"));
    assert!(state.stored_choice("role", "123").unwrap().is_none());
}

#[tokio::test]
async fn choose_rechoose_ignores_stored() {
    let (_home, state) = fresh();
    state
        .store_choice(
            "role",
            "123",
            &Chosen {
                value: "Admin".into(),
                from: ChoiceFrom::Prompt,
            },
        )
        .unwrap();
    let term = FakeTerm::tty(&["2"]);
    let req = request(&["Admin", "Dev"]);
    let chosen = run_choose(&state, &term, &*no_env(), true, &req)
        .await
        .unwrap();
    assert_eq!(chosen.value, "Dev");
    assert_eq!(term.prompts.lock().unwrap().len(), 1);
    // Without rechoose the new answer is the stored one.
    let chosen = run_choose(&state, &FakeTerm::default(), &*no_env(), false, &req)
        .await
        .unwrap();
    assert_eq!(
        chosen,
        Chosen {
            value: "Dev".into(),
            from: ChoiceFrom::Stored
        }
    );
}

#[tokio::test]
async fn choose_zero_options_refused() {
    let (_home, state) = fresh();
    let err = run_choose(
        &state,
        &FakeTerm::tty(&[]),
        &*no_env(),
        false,
        &request(&[]),
    )
    .await
    .unwrap_err();
    assert!(
        matches!(refusal(&err), HostRefusal::Choice { .. }),
        "{err:#}"
    );
    let err = run_choose(
        &state,
        &FakeTerm::tty(&[]),
        &*no_env(),
        false,
        &request(&["a", ""]),
    )
    .await
    .unwrap_err();
    assert!(
        matches!(refusal(&err), HostRefusal::Choice { .. }),
        "{err:#}"
    );
}

#[tokio::test]
async fn choose_duplicates_refused() {
    let (_home, state) = fresh();
    let err = run_choose(
        &state,
        &FakeTerm::tty(&[]),
        &*env_of("a"),
        false,
        &request(&["a", "b", "a"]),
    )
    .await
    .unwrap_err();
    let HostRefusal::Choice { reason } = refusal(&err) else {
        panic!("{err:#}")
    };
    assert!(reason.contains("twice"), "{reason}");
    // Byte-exact: case and normalisation differ, so these are distinct.
    let chosen = run_choose(
        &state,
        &FakeTerm::tty(&["é"]),
        &*no_env(),
        false,
        &request(&["A", "a", "e\u{301}", "é"]),
    )
    .await
    .unwrap();
    assert_eq!(chosen.value, "é");
}

#[tokio::test]
async fn choose_escape_in_label_escaped() {
    let (_home, state) = fresh();
    let term = FakeTerm::tty(&["\u{1b}[2Jx", "1"]);
    let mut req = request(&["evil\u{1b}[31m", "ok\u{9b}"]);
    req.subject = "acct\u{7}".into();
    let chosen = run_choose(&state, &term, &*no_env(), false, &req)
        .await
        .unwrap();
    // Compared and stored as sent.
    assert_eq!(chosen.value, "evil\u{1b}[31m");
    let prompts = term.prompts.lock().unwrap().clone();
    let notices = term.notices();
    let printed: Vec<&String> = prompts
        .iter()
        .flat_map(|p| p.lines.iter().chain(std::iter::once(&p.question)))
        .chain(notices.iter())
        .collect();
    for line in &printed {
        assert!(!line.chars().any(char::is_control), "unescaped: {line:?}");
    }
    let all = format!("{printed:?}");
    assert!(all.contains("evil\\\\u{1b}[31m"), "{all}");
    // The no-terminal refusal escapes too.
    let err = run_choose(&state, &FakeTerm::default(), &*no_env(), true, &req)
        .await
        .unwrap_err();
    assert!(!err.to_string().contains('\u{1b}'));
}

#[tokio::test]
async fn choose_bad_id_or_scope_refused() {
    let (_home, state) = fresh();
    let long_id = "a".repeat(33);
    let long_scope = "1".repeat(65);
    for (id, scope) in [
        ("", "1"),
        ("Role", "1"),
        ("ro_le", "1"),
        ("role", "1_2"),
        ("role", "AB"),
        ("role", ""),
        (long_id.as_str(), "1"),
        ("role", long_scope.as_str()),
        ("rôle", "1"),
    ] {
        let mut req = request(&["a"]);
        req.id = id.into();
        req.scope = scope.into();
        let err = run_choose(&state, &FakeTerm::tty(&[]), &*no_env(), false, &req)
            .await
            .unwrap_err();
        assert!(
            matches!(refusal(&err), HostRefusal::Choice { .. }),
            "({id:?}, {scope:?}): {err:#}"
        );
    }
}

#[tokio::test]
async fn choose_no_tty_typed_refusal_names_var_and_options() {
    let (_home, state) = fresh();
    let req = request(&["Admin", "Dev", "ReadOnly"]);
    let err = run_choose(&state, &FakeTerm::default(), &*no_env(), false, &req)
        .await
        .unwrap_err();
    let HostRefusal::ChoiceUnavailable(c) = refusal(&err) else {
        panic!("{err:#}")
    };
    assert_eq!(c.var, VAR);
    assert_eq!(c.options, parts(&["Admin", "Dev", "ReadOnly"]));
    assert_eq!(c.addr, "//auth:x");
    assert_eq!(c.id, "role");
    assert_eq!(c.hint, req.hint);
    let text = err.to_string();
    assert!(
        text.contains("HEPH_VENDOR_ROLE_123=<role> heph auth login //auth:x"),
        "{text}"
    );
    assert!(state.stored_choice("role", "123").unwrap().is_none());
}

#[tokio::test]
async fn choose_from_recorded() {
    let (_home, state) = fresh();
    let req = request(&["Admin", "Dev"]);
    let term = FakeTerm::tty(&["nope", "Dev"]);
    let chosen = run_choose(&state, &term, &*no_env(), false, &req)
        .await
        .unwrap();
    assert_eq!(chosen.value, "Dev");
    let stored = state.stored_choice("role", "123").unwrap().unwrap();
    assert_eq!(stored.from, ChoiceFrom::Prompt);
    chrono::DateTime::parse_from_rfc3339(&stored.at).unwrap();
    // The second prompt said why the first answer failed.
    let prompts = term.prompts.lock().unwrap().clone();
    assert_eq!(prompts.len(), 2);
    assert!(prompts[0].lines.iter().any(|l| l == "  2) Dev"));
    assert!(prompts[1].lines[0].contains("not one of the 2 options for role: nope"));
    // And how to make it permanent.
    let last = term.notices().pop().unwrap();
    assert!(last.contains(&format!("{VAR}=Dev")), "{last}");
    assert!(last.contains("set `role = \"<role>\"`"), "{last}");

    run_choose(&state, &FakeTerm::default(), &*env_of("Admin"), false, &req)
        .await
        .unwrap();
    assert_eq!(
        state.stored_choice("role", "123").unwrap().unwrap().from,
        ChoiceFrom::Env
    );

    // Three invalid answers fail, and so does end of input.
    let err = run_choose(
        &state,
        &FakeTerm::tty(&["x", "9", "0"]),
        &*no_env(),
        true,
        &req,
    )
    .await
    .unwrap_err();
    assert!(format!("{err:#}").contains("3 invalid answers"), "{err:#}");
    let err = run_choose(&state, &FakeTerm::tty(&[]), &*no_env(), true, &req)
        .await
        .unwrap_err();
    assert!(format!("{err:#}").contains("end of input"), "{err:#}");
}

#[test]
fn choice_var_names_do_not_alias() {
    let a = choice_var("vendor_x", "role", "1").unwrap();
    let b = choice_var("vendor", "xrole", "1").unwrap();
    assert_eq!(a, "HEPH_VENDOR_X_ROLE_1");
    assert_eq!(b, "HEPH_VENDOR_XROLE_1");
    assert_ne!(a, b);
    assert!(choice_var("vendor", "x_role", "1").is_err());
    assert!(choice_var("vendor", "role", "a_1").is_err());
    assert!(choice_var("vendor", "Role", "1").is_err());
    assert!(choice_var("vendor", "role", "Ab").is_err());
    assert!(choice_var("Vendor", "role", "1").is_err());
    assert!(choice_var("", "role", "1").is_err());
    assert!(choice_var("resource", "cpu", "1").is_err());
    assert!(choice_var("resource_x", "cpu", "1").is_err());
    choice_var("resources", "role", "1").unwrap();
    // Every triple of a small alphabet maps to a distinct name.
    let words = ["a", "b", "ab", "a1"];
    let plugins = ["a", "a_b", "ab", "a_", "_a"];
    let mut seen = std::collections::BTreeMap::new();
    for p in plugins {
        for i in words {
            for s in words {
                let var = choice_var(p, i, s).unwrap();
                if let Some(prev) = seen.insert(var.clone(), (p, i, s)) {
                    panic!("{var} from {prev:?} and {:?}", (p, i, s));
                }
            }
        }
    }
}

#[tokio::test]
async fn choose_cancel_releases() {
    let (_home, state) = fresh();
    let term = FakeTerm {
        tty: true,
        hang: true,
        ..FakeTerm::default()
    };
    let ct = StdCancellationToken::new();
    let mutex = TerminalMutex::new();
    let env = no_env();
    let req = request(&["a", "b"]);
    {
        let turn = mutex.turn().await;
        let cx = ChoiceContext {
            addr: "//auth:x",
            plugin: "vendor",
            state: &state,
            rechoose: false,
            env: &*env,
            terminal: &term,
            ctoken: &ct,
        };
        let cancel = async {
            tokio::time::sleep(Duration::from_millis(20)).await;
            ct.cancel();
        };
        let (res, ()) = tokio::join!(choose(&cx, &turn, &req), cancel);
        let err = res.unwrap_err();
        assert!(err.downcast_ref::<CancelledError>().is_some(), "{err:#}");
        assert_eq!(term.active.load(Ordering::SeqCst), 0, "the hold leaked");
    }
    // The turn is free again.
    tokio::time::timeout(Duration::from_secs(5), mutex.turn())
        .await
        .unwrap();
    assert!(state.stored_choice("role", "123").unwrap().is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn terminal_mutex_serialises_holds() {
    let term = Arc::new(FakeTerm::default());
    let mutex = Arc::new(TerminalMutex::new());
    let tasks: Vec<_> = (0..8)
        .map(|i| {
            let (term, mutex) = (Arc::clone(&term), Arc::clone(&mutex));
            tokio::spawn(async move {
                let _turn = mutex.turn().await;
                let why = if i % 2 == 0 {
                    Hold::Input
                } else {
                    Hold::Output
                };
                let _held = term.hold(why).await;
                tokio::time::sleep(Duration::from_millis(5)).await;
            })
        })
        .collect();
    for t in tasks {
        t.await.unwrap();
    }
    assert_eq!(term.holds.lock().unwrap().len(), 8);
    assert_eq!(
        term.max_active.load(Ordering::SeqCst),
        1,
        "two holds overlapped"
    );
    assert_eq!(term.active.load(Ordering::SeqCst), 0);
}

// ---- logout ----

fn locks_for(home: &Path) -> StateLocks {
    StateLocks::new(state_lock_dir(Some(home.as_os_str())).unwrap())
}

#[tokio::test]
async fn logout_state_missing_ok() {
    let home = hcore::fsutil::tempdir().unwrap();
    let root = state_root(Some(home.path().as_os_str())).unwrap();
    let ct = StdCancellationToken::new();
    let out = logout_states(&root, &locks_for(home.path()), |_| {}, &ct)
        .await
        .unwrap();
    assert_eq!(
        out,
        LoggedOutStates {
            root: root.clone(),
            removed: 0
        }
    );
}

#[tokio::test]
async fn logout_does_not_follow_symlinked_root() {
    let home = hcore::fsutil::tempdir().unwrap();
    let root = state_root(Some(home.path().as_os_str())).unwrap();
    let elsewhere = home.path().join("elsewhere");
    let digest = state_digest("c", &parts(&["p"]));
    std::fs::create_dir_all(elsewhere.join(&digest)).unwrap();
    std::fs::write(elsewhere.join(&digest).join("generation"), b"{}").unwrap();
    std::fs::create_dir_all(root.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(&elsewhere, &root).unwrap();
    let ct = StdCancellationToken::new();
    // Refused, naming the link and its target. It must not say "signed out of
    // 0" while sessions still exist in the target.
    let e = logout_states(&root, &locks_for(home.path()), |_| {}, &ct)
        .await
        .unwrap_err();
    assert!(is_state_refusal(&e), "{e:#}");
    let msg = format!("{e:#}");
    assert!(
        msg.contains(&root.display().to_string()) && msg.contains(&elsewhere.display().to_string()),
        "{msg}"
    );
    assert!(std::fs::symlink_metadata(&root).is_ok(), "the link stays");
    assert!(elsewhere.join(&digest).join("generation").exists());

    // Login refuses it too: nothing is written through the link.
    let state = SignInState::new(&root, "c", &parts(&["q"])).unwrap();
    assert!(is_state_refusal(&state.write("x", b"x").unwrap_err()));
    assert!(is_state_refusal(&state.bump_generation().unwrap_err()));
    assert!(is_state_refusal(&state.generation().unwrap_err()));
    assert!(!elsewhere.join(state.digest()).exists());
}

/// A link at a state's own directory is not followed either.
#[test]
fn state_dir_link_refused() {
    let (home, state) = fresh();
    let elsewhere = home.path().join("elsewhere");
    std::fs::create_dir_all(&elsewhere).unwrap();
    std::fs::create_dir_all(state.root()).unwrap();
    std::os::unix::fs::symlink(&elsewhere, state.dir()).unwrap();
    assert!(is_state_refusal(&state.write("x", b"x").unwrap_err()));
    assert!(!elsewhere.join("x").exists());
}

#[tokio::test]
async fn logout_read_only_subtree() {
    let (home, state) = fresh();
    state.bump_generation().unwrap();
    state.write("home/cache/token.json", b"{}").unwrap();
    set_mode(&state.dir().join("home/cache"), 0o555);
    set_mode(&state.dir().join("home"), 0o555);
    let other = SignInState::new(state.root(), "c", &parts(&["q"])).unwrap();
    other.write("x", b"x").unwrap();
    // What an interrupted logout left is removed too.
    std::fs::create_dir_all(state.root().join(".gone-0123/d")).unwrap();
    set_mode(&state.root().join(".gone-0123/d"), 0o555);
    let ct = StdCancellationToken::new();
    let out = logout_states(state.root(), &locks_for(home.path()), |_| {}, &ct)
        .await
        .unwrap();
    assert_eq!(out.removed, 2);
    let left: Vec<_> = std::fs::read_dir(state.root())
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(left, ["CACHEDIR.TAG"], "only the root's tag stays");
    assert_eq!(state.generation().unwrap(), None);
}

/// `logout <addr>` removes the one state, under its lock, and leaves every
/// other state alone; a state that is not there is "already signed out".
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn logout_one_state_leaves_the_others() {
    let (home, state) = fresh();
    state.bump_generation().unwrap();
    let other = SignInState::new(state.root(), "c", &parts(&["q"])).unwrap();
    other.bump_generation().unwrap();
    let ct = StdCancellationToken::new();
    let login_locks = locks_for(home.path());
    let guard = state
        .lock(&login_locks, || panic!("free"), &ct)
        .await
        .unwrap();
    let waited = Arc::new(AtomicUsize::new(0));
    let logout = {
        let (state, home, waited) = (
            state.clone(),
            home.path().to_path_buf(),
            Arc::clone(&waited),
        );
        tokio::spawn(async move {
            let ct = StdCancellationToken::new();
            logout_state(
                &state,
                &locks_for(&home),
                move || {
                    waited.fetch_add(1, Ordering::SeqCst);
                },
                &ct,
            )
            .await
        })
    };
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(waited.load(Ordering::SeqCst), 1, "told it waits");
    assert!(state.dir().exists(), "removed under a held lock");
    drop(guard);
    let removed = tokio::time::timeout(Duration::from_secs(10), logout)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(removed);
    assert_eq!(state.generation().unwrap(), None, "signed out");
    assert!(
        other.generation().unwrap().is_some(),
        "another session is kept"
    );
    let again = logout_state(&state, &locks_for(home.path()), || {}, &ct)
        .await
        .unwrap();
    assert!(!again, "signed out already");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn logout_waits_for_lock() {
    let (home, state) = fresh();
    state.bump_generation().unwrap();
    let ct = StdCancellationToken::new();
    // A login in another process: its own lock table over the same files.
    let login_locks = locks_for(home.path());
    let guard = state
        .lock(&login_locks, || panic!("free"), &ct)
        .await
        .unwrap();

    let waited = Arc::new(Mutex::new(Vec::<String>::new()));
    let logout = {
        let (root, home, waited) = (
            state.root().to_path_buf(),
            home.path().to_path_buf(),
            Arc::clone(&waited),
        );
        tokio::spawn(async move {
            let ct = StdCancellationToken::new();
            logout_states(
                &root,
                &locks_for(&home),
                move |d| waited.lock().unwrap().push(d.to_owned()),
                &ct,
            )
            .await
        })
    };
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(*waited.lock().unwrap(), vec![state.digest().to_owned()]);
    assert!(state.dir().exists(), "removed under a held lock");
    assert!(!logout.is_finished());
    drop(guard);
    let out = tokio::time::timeout(Duration::from_secs(10), logout)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(out.removed, 1);
    assert!(!state.dir().exists());

    // A cancelled wait holds nothing: the next taker gets it at once.
    let guard = state
        .lock(&login_locks, || panic!("free"), &ct)
        .await
        .unwrap();
    let cancelled = StdCancellationToken::new();
    cancelled.cancel();
    let other = locks_for(home.path());
    let err = state.lock(&other, || {}, &cancelled).await.unwrap_err();
    assert!(
        err.chain()
            .any(|e| e.downcast_ref::<CancelledError>().is_some())
    );
    drop(guard);
    state.lock(&other, || panic!("free"), &ct).await.unwrap();
}

// ---- format migrations ----

/// Format 1 → 2: `generation` renamed to `value`; any other file unchanged.
fn rename_generation(
    name: &str,
    mut file: serde_json::Value,
) -> anyhow::Result<Option<serde_json::Value>> {
    if name == "generation"
        && let Some(obj) = file.as_object_mut()
        && let Some(g) = obj.remove("generation")
    {
        obj.insert("value".into(), g);
    }
    Ok(Some(file))
}

/// Format 2 → 3: `choices.json` dropped, `meta.json` refused, others
/// gain `seen`.
fn drop_choices(
    name: &str,
    mut file: serde_json::Value,
) -> anyhow::Result<Option<serde_json::Value>> {
    match name {
        "choices.json" => Ok(None),
        "meta.json" => anyhow::bail!("meta.json cannot be upgraded"),
        _ => {
            file.as_object_mut()
                .expect("an object")
                .insert("seen".into(), true.into());
            Ok(Some(file))
        }
    }
}

fn not_an_object(_: &str, _: serde_json::Value) -> anyhow::Result<Option<serde_json::Value>> {
    Ok(Some(serde_json::Value::Null))
}

static TEST_STEPS: [Migration; 2] = [
    Migration {
        from: 1,
        step: rename_generation,
    },
    Migration {
        from: 2,
        step: drop_choices,
    },
];

const TEST_CHAIN: Chain = Chain {
    current: 3,
    steps: &TEST_STEPS,
};

#[test]
fn host_chain_is_contiguous() {
    let steps = HOST_CHAIN.steps;
    for pair in steps.windows(2) {
        assert_eq!(pair[1].from, pair[0].from + 1, "a gap in MIGRATIONS");
    }
    if let Some(last) = steps.last() {
        assert_eq!(last.from + 1, STATE_FORMAT, "MIGRATIONS stops short");
    }
    assert_eq!(HOST_CHAIN.current, STATE_FORMAT);
}

#[test]
fn migration_chain_upgrades_in_order() {
    use serde_json::json;
    // From the oldest format, every step runs, in order, and the format is
    // stamped by the runner.
    let got = TEST_CHAIN
        .upgrade("generation", json!({"format": 1, "generation": "g"}))
        .unwrap();
    assert_eq!(
        got,
        Upgraded::Migrated(Some(json!({"format": 3, "value": "g", "seen": true})))
    );
    // From the middle, only the later steps.
    let got = TEST_CHAIN
        .upgrade("generation", json!({"format": 2, "generation": "g"}))
        .unwrap();
    assert_eq!(
        got,
        Upgraded::Migrated(Some(json!({"format": 3, "generation": "g", "seen": true})))
    );
    // Current: untouched, nothing to write.
    let current = json!({"format": 3, "x": 1});
    assert_eq!(
        TEST_CHAIN.upgrade("generation", current.clone()).unwrap(),
        Upgraded::Current(current)
    );
    // A step that removes the file.
    assert_eq!(
        TEST_CHAIN
            .upgrade("choices.json", json!({"format": 1, "choices": {}}))
            .unwrap(),
        Upgraded::Migrated(None)
    );
    // Refused: newer (never downgraded), older than any step, no format, a
    // failing step, a step that returns a non-object.
    for (file, want) in [
        (json!({"format": 4}), "format 4"),
        (json!({"format": 0}), "older than any"),
        (json!({"generation": "g"}), "no format"),
        (json!([1]), "not a JSON object"),
        (json!({"format": "1"}), "parsing its format"),
    ] {
        let err = TEST_CHAIN.upgrade("generation", file).unwrap_err();
        assert!(format!("{err:#}").contains(want), "{want}: {err:#}");
    }
    let err = TEST_CHAIN
        .upgrade("meta.json", json!({"format": 2}))
        .unwrap_err();
    assert!(format!("{err:#}").contains("from format 2"), "{err:#}");
    static BAD: [Migration; 1] = [Migration {
        from: 1,
        step: not_an_object,
    }];
    let bad = Chain {
        current: 2,
        steps: &BAD,
    };
    let err = bad.upgrade("generation", json!({"format": 1})).unwrap_err();
    assert!(format!("{err:#}").contains("not an object"), "{err:#}");
    // A chain with no steps refuses every older format.
    let none = Chain {
        current: 1,
        steps: &[],
    };
    let err = none
        .upgrade("generation", json!({"format": 0}))
        .unwrap_err();
    assert!(format!("{err:#}").contains("older than any"), "{err:#}");
}

#[test]
fn migrate_host_files_writes_upgrades_and_leaves_the_rest() {
    let (_home, state) = fresh();
    state.write("tmp/keep", b"source's").unwrap();
    let dir = state.dir().to_path_buf();
    std::fs::write(dir.join("generation"), br#"{"format":1,"generation":"g"}"#).unwrap();
    std::fs::write(dir.join("choices.json"), br#"{"format":1,"choices":{}}"#).unwrap();
    // A step fails on it: left as it was.
    let meta = br#"{"format":2,"component":"c"}"#;
    std::fs::write(dir.join("meta.json"), meta).unwrap();

    state.migrate_host_files(&TEST_CHAIN).unwrap();

    let generation: serde_json::Value =
        serde_json::from_slice(&std::fs::read(dir.join("generation")).unwrap()).unwrap();
    assert_eq!(
        generation,
        serde_json::json!({"format": 3, "value": "g", "seen": true})
    );
    assert_eq!(
        std::fs::metadata(dir.join("generation"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    assert!(
        !dir.join("choices.json").exists(),
        "a removing step kept it"
    );
    assert_eq!(std::fs::read(dir.join("meta.json")).unwrap(), meta);
    assert_eq!(std::fs::read(dir.join("tmp/keep")).unwrap(), b"source's");
    let stray: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with(TEMP_PREFIX))
        .collect();
    assert!(stray.is_empty(), "temp files left: {stray:?}");

    // A second run finds everything current or refused: nothing changes.
    let before = std::fs::read(dir.join("generation")).unwrap();
    state.migrate_host_files(&TEST_CHAIN).unwrap();
    assert_eq!(std::fs::read(dir.join("generation")).unwrap(), before);

    // No state at all is nothing to do.
    let (_home, empty) = fresh();
    empty.migrate_host_files(&TEST_CHAIN).unwrap();
    assert!(!empty.dir().exists());
}

#[tokio::test]
async fn lock_upgrades_nothing_current_or_newer() {
    let (home, state) = fresh();
    state.bump_generation().unwrap();
    let dir = state.dir().to_path_buf();
    let current = std::fs::read(dir.join("generation")).unwrap();
    let newer = br#"{"format":99,"choices":{}}"#;
    std::fs::write(dir.join("choices.json"), newer).unwrap();
    let ct = StdCancellationToken::new();
    let guard = state
        .lock(&locks_for(home.path()), || {}, &ct)
        .await
        .unwrap();
    assert_eq!(std::fs::read(dir.join("generation")).unwrap(), current);
    assert_eq!(
        std::fs::read(dir.join("choices.json")).unwrap(),
        newer,
        "a newer heph's file was rewritten"
    );
    // Its reader still refuses it.
    let err = state.stored_choice("role", "1").unwrap_err();
    assert!(format!("{err:#}").contains("format 99"), "{err:#}");
    drop(guard);
}

/// The migration runner works on the file's JSON, so a step that knows
/// nothing of the scopes' generations still keeps them. The upgrade that runs
/// when the lock is taken leaves them unchanged in a current state.
#[tokio::test]
async fn migrations_keep_scope_generations() {
    let (home, state) = fresh();
    state.write("tmp/keep", b"source's").unwrap();
    let dir = state.dir().to_path_buf();
    std::fs::write(
        dir.join("generation"),
        br#"{"format":2,"generation":"g","scopes":{"111":"s1","222":"s2"}}"#,
    )
    .unwrap();
    state.migrate_host_files(&TEST_CHAIN).unwrap();
    let generation: serde_json::Value =
        serde_json::from_slice(&std::fs::read(dir.join("generation")).unwrap()).unwrap();
    assert_eq!(
        generation,
        serde_json::json!({
            "format": 3,
            "generation": "g",
            "scopes": {"111": "s1", "222": "s2"},
            "seen": true,
        })
    );

    drop(home);

    let (home, state) = fresh();
    state
        .bump(true, &["111".to_owned(), "222".to_owned()])
        .unwrap();
    let before = state.generations().unwrap().expect("signed in");
    assert_eq!(before.scopes.len(), 2);
    let bytes = std::fs::read(state.dir().join("generation")).unwrap();
    let ct = StdCancellationToken::new();
    let guard = state
        .lock(&locks_for(home.path()), || {}, &ct)
        .await
        .unwrap();
    assert_eq!(
        std::fs::read(state.dir().join("generation")).unwrap(),
        bytes
    );
    assert_eq!(state.generations().unwrap(), Some(before));
    drop(guard);
}
