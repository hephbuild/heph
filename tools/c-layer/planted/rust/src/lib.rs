//! One error for each Rust pass. Neither test fails by itself: only the checker
//! can turn it red.

#[cfg(test)]
mod tests {
    use std::hint::{black_box, spin_loop};
    use std::sync::atomic::{AtomicU32, Ordering};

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
    #[test]
    fn writes_from_two_threads() {
        static mut SHARED: Apart<u32> = Apart(0);
        static TURN: Apart<AtomicU32> = Apart(AtomicU32::new(0));
        // SAFETY: none, on purpose.
        let write = || unsafe { (&raw mut SHARED.0).write(black_box(1)) };
        let wait_for = |turn| {
            while TURN.0.load(Ordering::Relaxed) != turn {
                spin_loop();
            }
        };
        let other = std::thread::spawn(move || {
            write();
            TURN.0.store(1, Ordering::Relaxed);
            wait_for(2);
        });
        wait_for(1);
        write();
        TURN.0.store(2, Ordering::Relaxed);
        other.join().expect("join");
    }
}
