//! A process whose threads still allocate while it exits keeps its exit code.

allocator::install!();

const CHILD: &str = "HEPH_ALLOCATOR_EXIT_CHILD";

/// Registered before `main`, so on macOS it runs after mimalloc's own exit
/// handler and holds the process there: the window is microseconds wide
/// otherwise. glibc runs it before, but Linux never had the abort: mimalloc has
/// no key to delete there.
#[used]
#[cfg_attr(target_os = "linux", unsafe(link_section = ".init_array"))]
#[cfg_attr(target_os = "macos", unsafe(link_section = "__DATA,__mod_init_func"))]
static REGISTER: extern "C" fn() = register;

extern "C" fn register() {
    // SAFETY: `linger` is a plain function that lives as long as the process.
    unsafe { libc::atexit(linger) };
}

extern "C" fn linger() {
    // SAFETY: no preconditions.
    unsafe { libc::usleep(20_000) };
}

#[test]
fn allocating_while_the_process_exits_is_not_an_abort() {
    if std::env::var_os(CHILD).is_some() {
        for _ in 0..8 {
            std::thread::spawn(|| {
                let mut size = 0usize;
                loop {
                    size = (size + 97) % 40_000;
                    std::hint::black_box(vec![0u8; 16 + size]);
                }
            });
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
        std::process::exit(7);
    }
    let me = std::env::current_exe().expect("current exe");
    for _ in 0..5 {
        let out = std::process::Command::new(&me)
            .env(CHILD, "1")
            .output()
            .expect("run the child");
        assert_eq!(
            out.status.code(),
            Some(7),
            "{}: {}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );
    }
}
