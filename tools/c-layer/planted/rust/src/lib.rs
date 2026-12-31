//! One error for each Rust pass. Neither test fails by itself: only the checker
//! can turn it red.

#[cfg(test)]
mod tests {
    use std::hint::{black_box, spin_loop};
    use std::sync::atomic::{AtomicBool, Ordering};

    /// `miri` must stop it.
    #[test]
    fn reads_freed_memory() {
        let gone: *const u8 = {
            let one = Box::new(1u8);
            &raw const *one
        };
        // SAFETY: none, on purpose.
        black_box(unsafe { gone.read() });
    }

    /// Apart from its neighbours: see `race.c`.
    #[repr(align(64))]
    struct Apart<T>(T);

    /// `rust-tsan` must stop it, every time. As in `race.c`: one write after the other, with only a
    /// relaxed flag between them, which orders nothing.
    ///
    /// The first thread must not wait for the second write. TSan remembers only the last events of a
    /// thread, and each function call is an event. It does not report a race whose first write it has
    /// forgotten.
    #[test]
    fn writes_from_two_threads() {
        static mut SHARED: Apart<u32> = Apart(0);
        static WRITTEN: Apart<AtomicBool> = Apart(AtomicBool::new(false));
        // SAFETY: none, on purpose.
        let write = || unsafe { (&raw mut SHARED.0).write(black_box(1)) };
        let other = std::thread::spawn(move || {
            write();
            WRITTEN.0.store(true, Ordering::Relaxed);
        });
        while !WRITTEN.0.load(Ordering::Relaxed) {
            spin_loop();
        }
        write();
        other.join().expect("join");
    }
}
