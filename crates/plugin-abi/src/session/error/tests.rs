//! Where in a chain a typed error is found, and how the texts around it are cut and escaped.

use super::*;
use anyhow::{Context, anyhow};

/// A zero-sized error. Its address inside another error is also the start or the end of something
/// else.
#[derive(Debug)]
struct Empty;

#[derive(Debug)]
struct Sized(u32);

/// This type does not implement `std::error::Error`.
#[derive(Debug)]
struct Words(&'static str);

#[derive(Debug)]
struct Outer<T>(T);

impl Display for Empty {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("empty")
    }
}
impl Display for Sized {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "sized {}", self.0)
    }
}
impl Display for Words {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}
impl<T> Display for Outer<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("outer")
    }
}
impl StdError for Empty {}
impl StdError for Sized {}
impl<T: StdError + 'static> StdError for Outer<T> {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        Some(&self.0)
    }
}

/// The first place in the chain where `is` is true. The writer asks in the same order.
fn place(error: &anyhow::Error, is: impl Fn(&Link<'_>) -> bool) -> Option<usize> {
    error.chain().position(|item| is(&Link::new(error, item)))
}

/// An error of any type is found where it is, however it came into the chain.
fn is_found_in_its_place<T: StdError + Send + Sync + 'static>(make: fn() -> T) {
    let find = |error: &anyhow::Error| place(error, |link| link.downcast_ref::<T>().is_some());

    assert_eq!(find(&anyhow!(make())), Some(0), "raised");
    assert_eq!(find(&anyhow::Error::msg(make())), Some(0), "a message");
    let context = anyhow!("a").context(make()).context("b");
    assert_eq!(find(&context), Some(1), "a context");
    let below = Err::<(), T>(make()).context("a").context("b");
    let below = below.expect_err("fails");
    assert_eq!(find(&below), Some(2), "below a context, in one object");
    let above = Err::<(), _>(std::io::Error::other("a")).context(make());
    let above = above.expect_err("fails");
    assert_eq!(find(&above), Some(0), "a context, in one object");
    let source = anyhow!(Outer(make())).context("a");
    assert_eq!(find(&source), Some(2), "a source");
    assert_eq!(find(&anyhow!("a").context("b")), None, "none");
    let twice = anyhow!("a").context(make()).context("b").context(make());
    assert_eq!(find(&twice), Some(0), "the outermost of two contexts");
}

#[test]
fn an_error_is_found_in_its_place() {
    is_found_in_its_place(|| Empty);
    is_found_in_its_place(|| Sized(7));
}

#[test]
fn what_is_no_error_is_found_in_its_place() {
    let find = |error: &anyhow::Error| place(error, |link| link.context_ref::<Words>().is_some());
    let message = anyhow::Error::msg(Words("w")).context("a").context("b");
    assert_eq!(find(&message), Some(2));
    let context = anyhow!("a").context(Words("w")).context("b");
    assert_eq!(find(&context), Some(1));
    let above = Err::<(), _>(Empty).context(Words("w")).context("a");
    assert_eq!(find(&above.expect_err("fails")), Some(1));
    assert_eq!(find(&anyhow!("w")), None);
}

#[test]
fn a_text_that_fails_halfway_is_kept_so_far() {
    #[derive(Debug)]
    struct Fails;
    impl Display for Fails {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("half")?;
            Err(std::fmt::Error)
        }
    }
    let error = anyhow::Error::msg(Fails);
    let link = Link::new(&error, error.root_cause());
    assert_eq!(link.text(), "half…");
}

/// The bytes that a short text does not use go to the longer texts.
#[test]
fn only_long_texts_are_cut() {
    let max = ERROR_TEXT_MAX_BYTES;
    let mut all = ["short".to_owned(), "x".repeat(2 * max), "é".repeat(max)];
    let whole = 1000;
    let cut = |all: &mut [String]| {
        let texts = all.iter_mut().collect();
        cut_together(super::Words { texts, whole });
    };
    cut(&mut all);
    let [short, long @ ..] = &all;
    assert_eq!(short, "short");
    for text in long {
        let share = (max - whole - 5) / 2;
        let length = text.len();
        assert!((share - 4..=share).contains(&length), "{length} of {share}");
    }
    let before = all.clone();
    cut(&mut all);
    assert_eq!(all, before);
}

/// An error escapes the same characters as every other text that heph shows, in the same way.
#[test]
fn a_text_is_escaped_as_everywhere_in_heph() {
    let all: String = ('\0'..=char::MAX).collect();
    let mut text = all.clone();
    escape(&mut text);
    assert!(text == hcore::diagnostic::escape_control(&all));
    let once = text.clone();
    escape(&mut text);
    assert!(text == once, "nothing more is escaped");
}

#[test]
fn a_text_is_cut_between_characters() {
    // The shifts put the cut at every place in a character of four bytes.
    for shift in 0..4 {
        for max in 0..40 {
            let whole = format!("{}{}", "a".repeat(shift), "🦀".repeat(20));
            let mut text = whole.clone();
            cut_text(&mut text, max);
            let (start, end) = text.split_once(ELLIPSIS).expect("a mark");
            assert!(whole.starts_with(start) && whole.ends_with(end));
            assert!(text.len() <= max.max(ELLIPSIS.len()), "{max}: {text}");
        }
    }
}
