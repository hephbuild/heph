//! A run with no credentials pays nothing for refresh ahead (R-I14):
//! `CredentialTeardown::none` and an arm with no qualifying file allocate
//! nothing.
//!
//! Its own test binary because it counts allocations through a global
//! allocator, which would otherwise wrap every test of the engine's lib.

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
        "a run with no credentials must not pay for refresh ahead (R-I14)"
    );
    // Arming a run that kept no rewritable file spawns and allocates
    // nothing either: the arm runs on every run with credentials.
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
        "arming a run with no qualifying file must not pay for refresh ahead (R-I14)"
    );
    assert!(!teardown.is_armed());
}
