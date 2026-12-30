//! Two paths that are one file on a case-insensitive disk, which a Mac's is.
//!
//! Such a pair is two files on Linux, and on a Mac the second replaces the
//! first. So a target's files may hold one on Linux and not on a Mac:
//! [`refused_here`] decides, and where it says no, no check runs. Files that a
//! plugin ships are refused on every system instead, as one release serves all.
//!
//! Two paths are one if they are equal after canonical decomposition
//! (NFD) and full case folding, whether they meet in the leaf (`A.h`, `a.h`) or
//! in a parent (`A/x`, `a/y`). That is what a Mac's disk (APFS) holds as one
//! file, no more and no less: `ß` is `ss` and `İ` is `i` with a dot above, but
//! the Turkish `ı` and `İ` are not `i`. The test `this_macs_disk_agrees` asks
//! the disk. What is not UTF-8 in a name is compared as it is.

use rustc_hash::{FxBuildHasher, FxHashMap};
use std::borrow::Cow;
use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::hash::BuildHasher as _;

/// Whether a target's files may not hold two names that clash on this system.
/// The system decides and the disk is not asked: a Mac with a case-sensitive
/// volume is a Mac, or what builds would depend on where the workspace is.
pub fn refused_here() -> bool {
    refused_on(std::env::consts::OS)
}

/// [`refused_here`] on `os`, one of [`std::env::consts::OS`].
fn refused_on(os: &str) -> bool {
    os == "macos"
}

/// Two spellings of what is one path on a case-insensitive disk: the first
/// met, then the second. Either may be a directory above what was listed.
///
/// Its `Display` continues a sentence whose subject is what holds the two: files
/// that a plugin ships. For a target's see [`held_in`](Self::held_in).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaseClash {
    pub first: String,
    pub second: String,
}

impl std::fmt::Display for CaseClash {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let one_file = self.one_file(["", ""]);
        write!(
            f,
            "{one_file}, so heph refuses them on every system. Rename one"
        )
    }
}

impl CaseClash {
    fn of(first: &[u8], second: &[u8]) -> Self {
        let shown = |path| String::from_utf8_lossy(path).into_owned();
        Self {
            first: shown(first),
            second: shown(second),
        }
    }

    /// The clash in a target's files, said to whoever builds it on a Mac. It
    /// continues a sentence as `Display` does, with `places` put behind the
    /// first and the second, and `not_yours`, what to do about files that the
    /// reader cannot rename.
    pub fn held_in(&self, places: [&str; 2], not_yours: &str) -> String {
        format!(
            "{}, so heph refuses them there. On Linux they are two files, and this works. To \
             build it on a Mac too, rename one, or, if they are not yours to rename, {not_yours}",
            self.one_file(places)
        )
    }

    fn one_file(&self, places: [&str; 2]) -> String {
        // Escaped: two Unicode forms of one name look the same.
        format!(
            "holds {}{} and {}{}, which are one name after Unicode normalization and case \
             folding: on a Mac they are one file",
            self.first.escape_default(),
            places[0],
            self.second.escape_default(),
            places[1],
        )
    }
}

impl std::error::Error for CaseClash {}

/// The first two of `paths` that clash.
///
/// Every `fs` glob asks this on every build, so [`may_clash`] answers nearly
/// always. It allocates nothing for a path that folding does not change.
pub fn find<'a>(paths: impl Iterator<Item = &'a [u8]> + Clone) -> Option<CaseClash> {
    // Most artifacts are one file, and a path does not clash with itself.
    paths.clone().nth(1)?;
    if !may_clash(paths.clone()) {
        return None;
    }
    let mut names = CaseNames::default();
    paths.map(|path| names.add(path)).find_map(Result::err)
}

/// The first of `new` that clashes with one of `held`, as the clash's second.
/// No two of `held` clash; two of `new` that do are not looked at.
///
/// Where folding changes none of the names, this only reads them.
pub fn find_against<'a>(
    held: impl Iterator<Item = &'a [u8]>,
    new: impl Iterator<Item = &'a [u8]> + Clone,
) -> Option<CaseClash> {
    // Of two names that clash folding changes one at least.
    let any = new.clone().any(|path| !folds_to_itself(path));
    let mut names = CaseNames::default();
    for path in held.filter(|path| any || !folds_to_itself(path)) {
        if let Err(clash) = names.add(path) {
            return Some(clash);
        }
    }
    if names.seen.is_empty() {
        return None;
    }
    let mut last: &[u8] = b"";
    for path in new {
        for name in names_not_in(last, path) {
            match names.seen.get(&fold(Cow::Borrowed(name))) {
                // What is above it is held with it.
                Some(held) if **held == *name => break,
                Some(held) => return Some(CaseClash::of(held, name)),
                None => {}
            }
        }
        last = path;
    }
    None
}

/// `false` if no two of `paths` clash. By the hashes of the folded names, so
/// `true` is only nearly always right.
///
/// Of two names that clash folding changes one at least, so only such names are
/// kept, and the others are looked up among them.
fn may_clash<'a>(paths: impl Iterator<Item = &'a [u8]> + Clone) -> bool {
    let hash = |name: &[u8]| FxBuildHasher.hash_one(name);
    let changed = paths.clone().filter(|path| !folds_to_itself(path));
    let count = changed.clone().count();
    if count == 0 {
        return false;
    }
    let mut kept: FxHashMap<u64, &[u8]> = FxHashMap::default();
    kept.reserve(count);
    let mut folded = Vec::new();
    let mut last: &[u8] = b"";
    for path in changed {
        // What is above one that folds to itself does too.
        for name in names_not_in(last, path).take_while(|name| !folds_to_itself(name)) {
            fold_into(name, &mut folded);
            if *kept.entry(hash(&folded)).or_insert(name) != name {
                return true;
            }
        }
        last = path;
    }
    last = b"";
    for path in paths {
        for name in names_not_in(last, path).filter(|name| folds_to_itself(name)) {
            if kept.contains_key(&hash(name)) {
                return true;
            }
        }
        last = path;
    }
    false
}

/// `path` and the directories above it, up to the first that `last` is in too:
/// a tree is listed directory by directory, so mostly `path` alone.
fn names_not_in<'a>(last: &'a [u8], path: &'a [u8]) -> impl Iterator<Item = &'a [u8]> {
    std::iter::successors(Some(path), move |name| {
        let end = memchr::memrchr(b'/', name)?;
        let shared = last.get(..=end) == path.get(..=end);
        if shared { None } else { path.get(..end) }
    })
}

/// The rule, fed one path at a time.
#[derive(Debug, Default)]
pub struct CaseNames<'a> {
    /// Each path seen and each directory above it, from its folded form to its
    /// spelling.
    seen: HashMap<Cow<'a, [u8]>, Cow<'a, [u8]>>,
}

impl<'a> CaseNames<'a> {
    /// Check `path`, relative and `/`-separated, against those added before.
    /// One spelled the same is no clash.
    pub fn add(&mut self, path: impl Into<Cow<'a, [u8]>>) -> Result<(), CaseClash> {
        let mut path = path.into();
        loop {
            match self.seen.entry(fold(path.clone())) {
                // What is above it was added with it.
                Entry::Occupied(seen) if *seen.get() == path => return Ok(()),
                Entry::Occupied(seen) => return Err(CaseClash::of(seen.get(), &path)),
                Entry::Vacant(new) => new.insert(path.clone()),
            };
            match parent(path) {
                Some(above) => path = above,
                None => return Ok(()),
            }
        }
    }
}

fn parent(path: Cow<'_, [u8]>) -> Option<Cow<'_, [u8]>> {
    let end = path.iter().rposition(|b| *b == b'/')?;
    match path {
        Cow::Borrowed(path) => path.get(..end).map(Cow::Borrowed),
        Cow::Owned(mut path) => {
            path.truncate(end);
            Some(Cow::Owned(path))
        }
    }
}

/// ASCII without a capital letter. Looks at every byte, since the compiler
/// then compares many at once.
fn folds_to_itself(path: &[u8]) -> bool {
    !path.iter().fold(false, |changes, b| {
        changes | !b.is_ascii() | b.is_ascii_uppercase()
    })
}

fn fold(path: Cow<'_, [u8]>) -> Cow<'_, [u8]> {
    if folds_to_itself(&path) {
        return path;
    }
    let mut out = Vec::with_capacity(path.len());
    fold_into(&path, &mut out);
    Cow::Owned(out)
}

/// Make `out` the folded `path`.
fn fold_into(path: &[u8], out: &mut Vec<u8>) {
    out.clear();
    if path.is_ascii() {
        out.extend_from_slice(path);
        out.make_ascii_lowercase();
        return;
    }
    for chunk in path.utf8_chunks() {
        fold_text(chunk.valid(), out);
        out.extend_from_slice(chunk.invalid());
    }
}

/// Append `text` folded to `out`: NFD, full case folding, and NFD again, since
/// folding can put marks out of order. What it makes of a text never changes:
/// the test `the_fold_never_changes` says why.
fn fold_text(text: &str, out: &mut Vec<u8>) {
    use unicode_normalization::UnicodeNormalization as _;
    let cased = caseless::default_case_fold_str(&text.nfd().collect::<String>());
    let mut buf = [0; 4];
    for c in cased.nfd().map(fold_unicode_17) {
        out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
    }
}

/// The capitals that Unicode 17 added: a Mac's disk folds them, and `caseless`
/// does not know them yet.
fn fold_unicode_17(c: char) -> char {
    let to_small = match c {
        '\u{a7ce}' | '\u{a7d2}' | '\u{a7d4}' => 1,
        '\u{16ea0}'..='\u{16eb8}' => 0x1b,
        _ => return c,
    };
    char::from_u32(u32::from(c) + to_small).unwrap_or(c)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn clash(paths: &[&[u8]]) -> Option<(String, String)> {
        find(paths.iter().copied()).map(|c| (c.first, c.second))
    }

    /// Two names, and whether a Mac's disk makes one file of them.
    const ON_A_MAC: &[(&str, &str, bool)] = &[
        ("A.h", "a.h", true),
        ("\u{e9}", "e\u{301}", true),
        ("\u{c9}", "e\u{301}", true),
        ("\u{212a}", "k", true),
        ("\u{df}", "ss", true),
        ("\u{1e9e}", "\u{df}", true),
        ("\u{3c2}", "\u{3c3}", true),
        ("\u{fb01}", "fi", true),
        ("\u{17f}", "s", true),
        // New in Unicode 17: all of its pairs but one alphabet, and that one's
        // first and last.
        ("\u{a7ce}", "\u{a7cf}", true),
        ("\u{a7d2}", "\u{a7d3}", true),
        ("\u{a7d4}", "\u{a7d5}", true),
        ("\u{16ea0}", "\u{16ebb}", true),
        ("\u{16eb8}", "\u{16ed3}", true),
        ("\u{16eb9}", "\u{16ed4}", false),
        // Each `i` of Turkish is a letter of its own, `İ` with its dot.
        ("\u{130}", "i\u{307}", true),
        ("\u{130}", "i", false),
        ("\u{130}", "I", false),
        ("i\u{307}", "i", false),
        ("\u{131}", "i", false),
        ("\u{131}", "I", false),
        ("\u{131}", "\u{130}", false),
        // Compatible, not the same.
        ("\u{ff41}", "a", false),
        ("\u{b2}", "2", false),
        ("e", "\u{e9}", false),
    ];

    #[test]
    fn the_rule_is_what_a_macs_disk_does() {
        for (a, b, one) in ON_A_MAC {
            for (a, b) in [(a, b), (b, a)] {
                for (a, b) in [
                    ((*a).to_owned(), (*b).to_owned()),
                    (format!("{a}x"), format!("{b}x")),
                    (format!("x{a}/y"), format!("x{b}/z")),
                ] {
                    let found = clash(&[a.as_bytes(), b.as_bytes()]);
                    assert_eq!(found.is_some(), *one, "{a:?} and {b:?}");
                }
            }
        }
    }

    /// The disk itself is asked, about [`ON_A_MAC`] and about every character
    /// that folding changes. It takes no name with a character that is newer
    /// than itself, so an older macOS has nothing to say about some.
    #[cfg(target_os = "macos")]
    #[test]
    fn this_macs_disk_agrees() {
        let dir = crate::fsutil::tempdir().expect("a directory");
        let too_new = |e: &std::io::Error| e.raw_os_error() == Some(libc::EILSEQ);
        let one_file = |a: &str, b: &str| {
            let a = dir.path().join(a);
            match std::fs::write(&a, "") {
                Err(e) if too_new(&e) => return None,
                made => made.expect("a file"),
            }
            let one = match dir.path().join(b).try_exists() {
                Err(e) if too_new(&e) => None,
                one => Some(one.expect("an answer")),
            };
            std::fs::remove_file(&a).expect("no file");
            one
        };
        if one_file("A", "a") == Some(false) {
            eprintln!("skipping: this disk tells `A` from `a`");
            return;
        }
        for (a, b, one) in ON_A_MAC {
            for (a, b) in [(a, b), (b, a)] {
                let (a, b) = (format!("{a}x"), format!("{b}x"));
                let disk = one_file(&a, &b).unwrap_or(*one);
                assert_eq!(disk, *one, "{a:?} and {b:?}");
            }
        }
        let mut differ = Vec::new();
        for c in '\u{80}'..=char::MAX {
            let c = c.to_string();
            let mut folded = Vec::new();
            fold_text(&c, &mut folded);
            let folded = String::from_utf8(folded).expect("text");
            if folded != c && one_file(&folded, &c) == Some(false) {
                differ.push((c, folded));
            }
        }
        assert!(differ.is_empty(), "{}: {differ:?}", differ.len());
    }

    #[test]
    fn one_file_on_a_mac_is_a_clash() {
        for (a, b) in [
            ("dir/A.h", "dir/a.h"),
            // One is the directory of the other.
            ("lib", "LIB/x"),
            ("\u{c9}/x", "e\u{301}/x"),
        ] {
            for (a, b) in [(a, b), (b, a)] {
                let found = clash(&[b"other", a.as_bytes(), b"x/y", b.as_bytes()]);
                assert!(found.is_some(), "{a:?} and {b:?}");
            }
        }
        // What is above the two is named where only that clashes.
        let both = |a: &str, b: &str| Some((a.to_owned(), b.to_owned()));
        assert_eq!(clash(&[b"p/A/x", b"p/a/y"]), both("p/A", "p/a"));
        assert_eq!(clash(&[b"p/A/x", b"p/a/x"]), both("p/A/x", "p/a/x"));
        // The rest of a name that is not UTF-8 is still folded.
        assert!(clash(&[b"A\xff", b"a\xff"]).is_some());
        assert!(clash(&[b"\xc3\x89/\xff", b"\xc3\xa9/\xff"]).is_some());
    }

    /// A promise, to plugins since number 1 of their interface and to every
    /// BUILD file: **two names that heph takes for two, every later heph takes
    /// for two.** So this number never changes.
    ///
    /// Red after an upgrade of `unicode-normalization` or `caseless`: their new
    /// tables make one name of two that were accepted. Unicode never changes the
    /// folding or the normalization of a character that is assigned, so only
    /// characters that it added since can have moved the number. They have to
    /// keep comparing as they did: let [`fold_text`] leave each of them as it
    /// is, and fold the text before and after it by itself. Then the number is
    /// this one again. To find them, print what is hashed here with the old and
    /// the new tables and compare.
    ///
    /// The tables it was made with are two versions, 17.0 for the folding (16.0
    /// in `caseless`, the rest in [`fold_unicode_17`]) and 18.0 for the
    /// normalization. All that the second knows of the characters `caseless`
    /// lacks is the order of 68 combining marks.
    #[test]
    fn the_fold_never_changes() {
        let folded = |text: &str| {
            let mut to = Vec::new();
            fold_text(text, &mut to);
            to
        };
        let mut hash = xxhash_rust::xxh3::Xxh3::new();
        for c in '\0'..=char::MAX {
            hash.update(&folded(c.encode_utf8(&mut [0; 4])));
            // Between two marks a third changes places with one of them.
            hash.update(&folded(&format!("\u{35d}{c}\u{334}")));
            hash.update(b"\xff");
        }
        assert_eq!(
            format!("{:016x}", hash.digest()),
            "386b69a4949d6eef",
            "the rule for two names that are one file on a Mac has changed. If `caseless` or \
             `unicode-normalization` was upgraded, don't change this number: the characters that \
             are new in Unicode have to keep comparing as they did. This test's doc says how"
        );
    }

    #[test]
    fn two_files_everywhere_are_none() {
        for paths in [
            &[b"a.h".as_slice(), b"ab.h", b"A", b"AB"] as &[&[u8]],
            &[b"A/x", b"A/y", b"A/x/z"],
            &[b"A.h", b"A.h"],
            &[b"A", b"A/b", b"A"],
            &[b"A/b", b"a.b", b"Ab"],
            &["\u{e9}".as_bytes(), b"e", b"E1"],
            &[b"A\xff", b"a\xfe", b"a"],
            &[],
        ] {
            assert_eq!(clash(paths), None, "{paths:?}");
        }
    }

    /// [`find_against`] says what the rule says of a held path and each new
    /// one, whatever stands around them.
    #[test]
    fn a_new_name_is_held_against_the_old_ones() {
        let parts = ["a", "A", "b", "\u{e9}", "E\u{301}"];
        let mut paths: Vec<String> = parts.map(str::to_owned).to_vec();
        paths.extend(parts.iter().flat_map(|a| parts.map(|b| format!("{a}/{b}"))));
        let mut clashes = 0;
        for held in &paths {
            for one in &paths {
                for two in &paths {
                    let new = [one, two].map(|p| p.as_bytes());
                    let rule = new.iter().find_map(|p| clash(&[held.as_bytes(), p]));
                    let found = find_against([held.as_bytes()].into_iter(), new.into_iter());
                    let found = found.map(|c| (c.first, c.second));
                    assert_eq!(found, rule, "{held} against {one} {two}");
                    clashes += usize::from(rule.is_some());
                }
            }
        }
        assert!(clashes > 1000, "{clashes}");
        // Two new names that clash with each other only.
        let new: [&[u8]; 2] = [b"A.h", b"a.h"];
        assert_eq!(
            find_against([b"B".as_slice()].into_iter(), new.into_iter()),
            None
        );
    }

    /// [`may_clash`] never says that there is none where there is one, and
    /// hardly ever the reverse: over every list of three short paths, in every
    /// order, with parents that come back and that do not.
    #[test]
    fn the_quick_answer_is_the_one_of_the_rule() {
        let parts = ["a", "A", "b", "\u{e9}", "E\u{301}"];
        let deep = |above: &str| parts.map(|leaf| format!("{above}/{leaf}"));
        let mut paths: Vec<String> = parts.map(str::to_owned).to_vec();
        paths.extend(parts.iter().flat_map(|above| deep(above)));
        paths.extend(["a/A", "A/b"].iter().flat_map(|above| deep(above)));
        let mut clashes = 0;
        for a in &paths {
            for b in &paths {
                for c in &paths {
                    let list = [a, b, c].map(|p| p.as_bytes());
                    let mut names = CaseNames::default();
                    let rule = list.iter().any(|p| names.add(*p).is_err());
                    assert_eq!(may_clash(list.iter().copied()), rule, "{a} {b} {c}");
                    clashes += usize::from(rule);
                }
            }
        }
        assert!(clashes > 1000 && clashes < paths.len().pow(3) - 1000);
    }

    #[test]
    fn many_paths_without_a_clash() {
        let paths: Vec<String> = (0..10_000)
            .map(|i| format!("Src/d{}/File{i}.h", i % 100))
            .collect();
        let bytes = || paths.iter().map(|p| p.as_bytes());
        assert_eq!(find(bytes()), None);
        let last: &[u8] = b"src/d1/other.h";
        let found = find(bytes().chain([last])).expect("a clash");
        assert_eq!((&*found.first, &*found.second), ("Src/d1", "src/d1"));
    }

    /// The two forms of one name would read the same.
    #[test]
    fn it_says_which_two_and_what_to_do() {
        let clash = find(["\u{e9}", "e\u{301}"].iter().map(|p| p.as_bytes()));
        let clash = clash.expect("a clash");
        assert_eq!(
            clash.to_string(),
            "holds \\u{e9} and e\\u{301}, which are one name after Unicode normalization and case \
             folding: on a Mac they are one file, so heph refuses them on every system. Rename one"
        );
        assert_eq!(
            clash.held_in([" of x", " of y"], "leave one out"),
            "holds \\u{e9} of x and e\\u{301} of y, which are one name after Unicode normalization \
             and case folding: on a Mac they are one file, so heph refuses them there. On Linux \
             they are two files, and this works. To build it on a Mac too, rename one, or, if \
             they are not yours to rename, leave one out"
        );
    }

    #[test]
    fn only_a_mac_refuses_a_targets_files() {
        assert!(refused_on("macos"));
        assert!(!refused_on("linux"));
        assert_eq!(refused_here(), cfg!(target_os = "macos"));
    }
}
