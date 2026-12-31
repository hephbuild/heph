//! The text of a caught panic.

use std::any::Any;

/// The text of `panic`, what `catch_unwind` caught, or that it has none.
pub fn panic_text(panic: &(dyn Any + Send)) -> &str {
    let text = panic.downcast_ref::<&'static str>().copied();
    let text = text.or_else(|| panic.downcast_ref::<String>().map(String::as_str));
    text.unwrap_or("<non-string panic payload>")
}

#[cfg(test)]
mod tests {
    use super::panic_text;
    use std::panic::{catch_unwind, panic_any};

    #[test]
    fn a_panic_says_its_text() {
        let text = |body: fn()| {
            let panic = catch_unwind(body).expect_err("it panics");
            panic_text(&*panic).to_owned()
        };
        assert_eq!(text(|| panic!("no luck")), "no luck");
        assert_eq!(text(|| panic!("no luck {}", 7)), "no luck 7");
        assert_eq!(text(|| panic_any(7)), "<non-string panic payload>");
    }
}
