//! One error for each Rust pass. Neither test fails by itself: only the checker
//! can turn it red.

#[cfg(test)]
mod tests {
    use std::hint::black_box;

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

    /// `rust-tsan` must stop it.
    #[test]
    fn writes_from_two_threads() {
        static mut SHARED: u32 = 0;
        // SAFETY: none, on purpose.
        let write = || unsafe { (&raw mut SHARED).write(black_box(1)) };
        let other = std::thread::spawn(write);
        write();
        other.join().expect("join");
    }
}
