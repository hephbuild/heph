//! A run with no credentials pays nothing for refresh ahead:
//! `CredentialTeardown::none` and an arm with no qualifying file allocate
//! nothing. The walk for references allocates nothing over a spec that has
//! none. The search of an event's error for secrets allocates nothing while
//! heph knows no secret.
//!
//! This is a separate test binary because it counts allocations through a
//! global allocator, which would otherwise wrap every test of the engine's lib.

use std::cell::Cell;
use std::sync::Arc;

use engine::engine::CredentialTeardown;
use engine::engine::credential_refresh::Timing;

/// Counts allocations per thread, so a test reads only its own.
struct CountingAlloc;

thread_local! {
    static ALLOCS: Cell<usize> = const { Cell::new(0) };
}

// SAFETY: every method forwards to `System`, which upholds the `GlobalAlloc`
// contract; the wrapper adds no assumptions of its own. The counter is a
// const-initialised thread-local `Cell`: it never allocates and has no
// destructor, so bumping it cannot re-enter the allocator.
unsafe impl std::alloc::GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: std::alloc::Layout) -> *mut u8 {
        ALLOCS.with(|c| c.set(c.get() + 1));
        // SAFETY: `layout` is forwarded unchanged from the caller.
        unsafe { std::alloc::System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: std::alloc::Layout) -> *mut u8 {
        ALLOCS.with(|c| c.set(c.get() + 1));
        // SAFETY: `layout` is forwarded unchanged from the caller.
        unsafe { std::alloc::System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: std::alloc::Layout, new_size: usize) -> *mut u8 {
        ALLOCS.with(|c| c.set(c.get() + 1));
        // SAFETY: `ptr`, `layout` and `new_size` are forwarded unchanged.
        unsafe { std::alloc::System.realloc(ptr, layout, new_size) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: std::alloc::Layout) {
        // SAFETY: `ptr` and `layout` are forwarded unchanged from the caller.
        unsafe { std::alloc::System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: CountingAlloc = CountingAlloc;

/// Allocations `f` makes on this thread.
fn allocs_during(f: impl FnOnce()) -> usize {
    let before = ALLOCS.with(Cell::get);
    f();
    ALLOCS.with(Cell::get).saturating_sub(before)
}

#[test]
fn credential_teardown_none_does_not_allocate() {
    assert!(
        allocs_during(|| drop(std::hint::black_box(vec![0u8; 8]))) > 0,
        "the counter counts nothing"
    );
    assert_eq!(
        allocs_during(|| drop(std::hint::black_box(CredentialTeardown::none_for_tests()))),
        0,
        "a run with no credentials must not pay for refresh ahead"
    );
    // Arming a run that kept no rewritable file spawns and allocates
    // nothing either. Every run with credentials calls the arm.
    let dir = hcore::fsutil::tempdir().expect("engine dir");
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let _enter = rt.enter();
    let engine = Arc::new(
        engine::engine::Engine::new(engine::engine::Config::for_tests(dir.path())).expect("engine"),
    );
    let rs = engine.new_state();
    let consumer = hmodel::htaddr::Addr::new(
        hmodel::htpkg::PkgBuf::from("auth"),
        "consumer".to_string(),
        Default::default(),
    );
    let mut teardown = CredentialTeardown::none_for_tests();
    assert_eq!(
        allocs_during(|| teardown.arm_for_tests(&rs, &consumer, Timing::default())),
        0,
        "arming a run with no qualifying file must not pay for refresh ahead"
    );
    assert!(!teardown.is_armed());
}

/// The check for two names of one file runs on every build for each `fs` glob,
/// which is not cached and has an artifact per file. It stays on this thread
/// and allocates nothing for a file. It allocates only the table of the names
/// that case folding changes, as that table grows.
#[test]
fn the_case_check_of_a_glob_allocates_nothing_per_file() {
    use engine::engine::fail_on_clash_for_tests as fail_on_clash;
    use futures::FutureExt as _;
    use hplugin::driver::RunResponse;
    use hplugin::driver::outputartifact::{Content, ContentFile, OutputArtifact, Type};

    let addr = hmodel::htaddr::parse_addr("//a:glob").expect("an address");
    let allocs = |path: fn(usize) -> String| {
        let file = |at| OutputArtifact {
            group: String::new(),
            name: format!("f{at}"),
            r#type: Type::Output,
            content: Content::File(ContentFile {
                source_path: "/source".to_owned(),
                out_path: path(at),
                x: false,
                passthrough: true,
            }),
            hashout: String::new(),
        };
        let made = RunResponse {
            artifacts: (0..10_000).map(file).collect(),
            ..Default::default()
        };
        let mut checked = None;
        let allocs = allocs_during(|| checked = fail_on_clash(&addr, Ok(made)).now_or_never());
        let checked = checked.expect("it waits for no other thread");
        assert_eq!(checked.expect("no clash").artifacts.len(), 10_000);
        allocs
    };

    assert_eq!(allocs(|at| format!("src/d{}/f{at}.rs", at / 100)), 0);
    let few = allocs(|at| match at % 100 {
        0 => format!("src/d{}/BUILD", at / 100),
        _ => format!("src/d{}/f{at}.rs", at / 100),
    });
    let every = allocs(|at| format!("Src/D{}/File{at}.java", at / 100));
    assert!(few < 20 && every < 40, "{few} and {every}");
}

/// The error of an event is neither copied nor searched for secrets while heph
/// knows none. It costs only what its escape and its cap cost. This is the only
/// test here that gives heph a secret.
#[test]
fn an_event_without_a_secret_to_blank_costs_no_copy() {
    let dir = hcore::fsutil::tempdir().expect("engine dir");
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let _enter = rt.enter();
    let engine = Arc::new(
        engine::engine::Engine::new(engine::engine::Config::for_tests(dir.path())).expect("engine"),
    );
    let rs = engine.new_state();
    let text = "the tool said secret-of-an-event ".repeat(20);
    let blank = || std::hint::black_box(rs.data.scrub_event_text_for_tests(&text));
    let cap = hcore::diagnostic::MESSAGE_CAP;
    let shown = || {
        drop(std::hint::black_box(hcore::diagnostic::bound_text(
            &text, cap, &mut false,
        )))
    };
    // The first event of a request finds out that there is no secret.
    assert_eq!(blank(), text);
    let without = allocs_during(shown);
    assert_eq!(allocs_during(|| drop(blank())), without);

    hplugin_runtime::logs::add_log_redaction("event-cost", ["secret-of-an-event"]);
    assert_eq!(blank(), "the tool said [redacted] ".repeat(20));
    assert!(
        allocs_during(|| drop(blank())) > without,
        "a search is not seen in the count"
    );
}

/// The walk for references runs for every target of every build. Over a spec
/// with no `${` in it, it neither copies the spec nor allocates.
#[test]
fn walk_without_reference_allocates_nothing() {
    use engine::engine::{deferred, references};
    use hcore::htvalue::Value;
    use hplugin::driver::sandbox::{Dep, Env, EnvValue, Sandbox};
    use hplugin::provider::TargetSpec;

    let list = |n: usize| Value::List((0..n).map(|i| Value::String(format!("a{i}"))).collect());
    let mut transitive = Sandbox::default();
    transitive.push_dep(Dep::default());
    transitive.env.insert(
        "V".to_owned(),
        Env {
            value: EnvValue::Literal("$V".to_owned()),
            hash: true,
            append: false,
            append_prefix: String::new(),
        },
    );
    let spec = Arc::new(TargetSpec {
        config: [
            ("deps".to_owned(), list(200)),
            (
                "env".to_owned(),
                Value::Map([("X".to_owned(), Value::String("$HOME".to_owned()))].into()),
            ),
        ]
        .into(),
        transitive,
        ..TargetSpec::default()
    });
    let allocs = allocs_during(|| {
        let split = deferred::split_spec(&spec).expect("nothing to refuse").spec;
        assert!(Arc::ptr_eq(&split, &spec));
        references::check_transitive(&spec.transitive, true).expect("nothing to refuse");
    });
    assert_eq!(allocs, 0);
}
