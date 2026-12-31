//! Parsing and formatting of sizes and durations. Everything that takes a size
//! from a person uses this module: the caps of `heph tool gc`, the `max_size` of a
//! `scratch` declaration, and a config file. So `500MB` means the same in all of
//! them.
//!
//! There are two size parsers. [`parse_size`] reads a cap from the CLI or from
//! `scratch`, and accepts whitespace (`" 8 MiB "`), which users rely on.
//! [`parse_memory_size`] reads a memory reservation and refuses whitespace,
//! because `"4 G"` in a BUILD file is probably a typo. They must agree on every
//! unit, and the test `memory_size_parse_table` checks that.

use anyhow::Context as _;

/// Parse a human size (`50GiB`, `500MB`, `1024`) into bytes.
///
/// Every unit is binary: `50G`, `50GB` and `50GiB` are the same size. A decimal
/// gigabyte would surprise a user who sets a disk cap.
pub fn parse_size(s: &str) -> anyhow::Result<u64> {
    let t = s.trim();
    let digits = t.find(|c: char| !c.is_ascii_digit()).unwrap_or(t.len());
    let (num, unit) = t.split_at(digits);
    let n: u64 = num
        .parse()
        .with_context(|| format!("{s:?} does not start with a number"))?;
    let mult = match unit.trim().to_ascii_lowercase().as_str() {
        "" | "b" => 1,
        "k" | "kb" | "kib" => 1024,
        "m" | "mb" | "mib" => 1024 * 1024,
        "g" | "gb" | "gib" => 1024 * 1024 * 1024,
        "t" | "tb" | "tib" => 1024u64 * 1024 * 1024 * 1024,
        other => anyhow::bail!("unknown size unit {other:?} in {s:?}; try 50GiB, 500MiB, 1024"),
    };
    n.checked_mul(mult)
        .ok_or_else(|| anyhow::anyhow!("size {s:?} overflows"))
}

/// Parse a memory amount (`4G`, `4GiB`, `4096M`, `4096`) into bytes. Both a
/// target's `resources.memory` and the memory capacity in `.hephconfig` use it.
///
/// An amount is ASCII digits, then directly an optional binary unit: `K`, `M`,
/// `G` or `T`, each optionally followed by `B` or `iB`, in any case. `B` or no
/// unit means bytes.
///
/// It is stricter than [`parse_size`]. It refuses whitespace, a sign, a fraction,
/// an exponent, a `_` separator and a non-ASCII digit, because each is probably a
/// typo. An error is better than a reservation of the wrong size.
pub fn parse_memory_size(s: &str) -> anyhow::Result<u64> {
    let digits = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
    let (num, unit) = s.split_at(digits);
    if num.is_empty() {
        anyhow::bail!(
            "memory amount {s:?} must start with an ASCII digit; write e.g. \"4G\", \"512M\" or \"1024\""
        );
    }
    let n: u64 = num
        .parse()
        .with_context(|| format!("memory amount {s:?} is too large"))?;
    let mult: u64 = match unit.to_ascii_lowercase().as_str() {
        "" | "b" => 1,
        "k" | "kb" | "kib" => 1 << 10,
        "m" | "mb" | "mib" => 1 << 20,
        "g" | "gb" | "gib" => 1 << 30,
        "t" | "tb" | "tib" => 1 << 40,
        _ => anyhow::bail!(
            "memory amount {s:?} has an unknown unit {unit:?}; use K, M, G or T right after the digits (e.g. \"4G\")"
        ),
    };
    n.checked_mul(mult)
        .ok_or_else(|| anyhow::anyhow!("memory amount {s:?} overflows 64 bits of bytes"))
}

/// Format a byte count for a person (`512 B`, `3.4 KiB`, `1.2 GiB`).
///
/// The units are binary and have binary names: `1 << 30` bytes is `1.0 GiB`, not
/// `GB`. Use this function everywhere, so that `heph tool gc` and the TUI show
/// the same text for the same bytes.
///
/// A count below 1 KiB has no decimal: `1023 B`, not `1023.0 B`.
pub fn human_bytes(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["KiB", "MiB", "GiB", "TiB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut v = bytes as f64;
    let mut unit = UNITS[0];
    for u in UNITS {
        unit = u;
        v /= 1024.0;
        if v < 1024.0 {
            break;
        }
    }
    format!("{v:.1} {unit}")
}

/// `n` with `,` between each group of three digits: `1,204`. Use it for every
/// count, so that a failure report and a job summary write a number the same way.
pub fn thousands(n: usize) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thousands_groups_digits_in_threes() {
        assert_eq!(thousands(0), "0");
        assert_eq!(thousands(7), "7");
        assert_eq!(thousands(999), "999");
        assert_eq!(thousands(1_000), "1,000");
        assert_eq!(thousands(4_117), "4,117");
        assert_eq!(thousands(20_140), "20,140");
        assert_eq!(thousands(999_999), "999,999");
        assert_eq!(thousands(1_000_000), "1,000,000");
        assert_eq!(thousands(1_234_567_890), "1,234,567,890");
    }

    #[test]
    fn human_bytes_reads_like_a_person_wrote_it() {
        assert_eq!(human_bytes(0), "0 B");
        // No decimal below 1 KiB.
        assert_eq!(human_bytes(1023), "1023 B");
        assert_eq!(human_bytes(1024), "1.0 KiB");
        assert_eq!(human_bytes(1536), "1.5 KiB");
        assert_eq!(human_bytes(10 * 1024 * 1024 * 1024), "10.0 GiB");
        // A binary divisor has a binary name: "GB" would be wrong.
        assert_eq!(human_bytes(1 << 30), "1.0 GiB");
        // TiB is the largest unit. No cache or build artifact reaches a
        // pebibyte, and few people know that unit.
        assert_eq!(human_bytes(u64::MAX), "16777216.0 TiB");
    }

    /// A formatted size must parse back to about the same size. Otherwise the
    /// formatter and the parser disagree about a unit.
    #[test]
    fn the_two_halves_agree_on_units() {
        for n in [1024u64, 1536, 5 * 1024 * 1024, 3 * 1024 * 1024 * 1024] {
            let rendered = human_bytes(n);
            let (num, unit) = rendered.split_once(' ').expect("has a unit");
            let reparsed = parse_size(&format!("1{unit}")).expect("unit parses");
            // The text is rounded to one decimal, so this checks that the unit
            // matches, not that every byte is the same.
            let scaled = num.parse::<f64>().expect("number") * reparsed as f64;
            assert!(
                (scaled - n as f64).abs() < 1.0,
                "{rendered} did not round-trip: {scaled} vs {n}"
            );
        }
    }

    #[test]
    fn parse_size_accepts_the_units_people_type() {
        assert_eq!(parse_size("1024").expect("plain"), 1024);
        assert_eq!(parse_size("1KiB").expect("kib"), 1024);
        // Every unit is binary, also `GB`.
        assert_eq!(
            parse_size("2GB").expect("gb"),
            parse_size("2GiB").expect("gib")
        );
        assert_eq!(parse_size("50GiB").expect("gib"), 50 * 1024 * 1024 * 1024);
        assert_eq!(parse_size(" 8 MiB ").expect("spaces"), 8 * 1024 * 1024);
    }

    #[test]
    fn parse_size_rejects_nonsense_with_a_usable_message() {
        let err = parse_size("lots").expect_err("not a number");
        assert!(format!("{err:#}").contains("number"));
        let err = parse_size("5 parsecs").expect_err("bad unit");
        let msg = format!("{err:#}");
        assert!(msg.contains("parsecs"), "{msg}");
        assert!(msg.contains("50GiB"), "must suggest a valid form: {msg}");
    }

    #[test]
    fn parse_size_does_not_overflow_silently() {
        assert!(parse_size("99999999999999999999TiB").is_err());
    }

    #[test]
    fn memory_size_parse_table() {
        const G: u64 = 1 << 30;
        let ok: &[(&str, u64)] = &[
            ("4G", 4 * G),
            ("4g", 4 * G),
            ("4GiB", 4 * G),
            ("4GB", 4 * G),
            ("4096M", 4 * G),
            ("4096", 4096),
            ("0", 0),
            ("17179869183G", 17_179_869_183 * G),
        ];
        for (s, want) in ok {
            assert_eq!(
                parse_memory_size(s).unwrap_or_else(|e| panic!("{s:?}: {e:#}")),
                *want,
                "{s:?}"
            );
            // `parse_size` accepts more, but gives the same bytes for these.
            assert_eq!(parse_size(s).ok(), Some(*want), "parse_size {s:?}");
        }
        let err: &[&str] = &[
            "4 G",
            "",
            "G",
            "4GG",
            "-4G",
            "+4G",
            "4.5G",
            "1_000",
            "4e3",
            "4G\n",
            " 4G",
            "\u{FF14}G",    // fullwidth 4
            "4\u{00A0}G",   // NBSP
            "\u{0664}G",    // Arabic-Indic 4
            "17179869184G", // the checked_mul edge: 2^34 GiB = 2^64
            "99999999999999999999G",
        ];
        for s in err {
            assert!(parse_memory_size(s).is_err(), "{s:?} must be refused");
        }
    }
}

/// Parse a human duration (`55m`, `6h`, `90s`, `1h30m`) into a [`Duration`].
///
/// Everything that takes a duration uses it, so a credential's `ttl` and a config
/// timeout have the same format.
///
/// A number without a unit is **seconds**, as in the vendor APIs that report a
/// lease (`lease_duration`, `expires_in`). A fraction such as `1.5h` is refused:
/// a lifetime does not need that precision, and there is no rounding to define.
///
/// [`Duration`]: std::time::Duration
pub fn parse_duration(s: &str) -> anyhow::Result<std::time::Duration> {
    let t = s.trim();
    if t.is_empty() {
        anyhow::bail!("empty duration; try 30s, 55m, 6h, 1h30m");
    }
    let mut total = 0u64;
    let mut rest = t;
    let mut any = false;
    while !rest.is_empty() {
        let digits = rest
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(rest.len());
        if digits == 0 {
            anyhow::bail!("{s:?} is not a duration; try 30s, 55m, 6h, 1h30m");
        }
        let (num, tail) = rest.split_at(digits);
        let n: u64 = num
            .parse()
            .with_context(|| format!("{s:?} is not a duration"))?;
        let unit_len = tail
            .find(|c: char| c.is_ascii_digit())
            .unwrap_or(tail.len());
        let (unit, next) = tail.split_at(unit_len);
        let mult = match unit.trim().to_ascii_lowercase().as_str() {
            "" | "s" | "sec" | "secs" => 1,
            "m" | "min" | "mins" => 60,
            "h" | "hr" | "hrs" => 3600,
            "d" => 86400,
            other => anyhow::bail!("unknown duration unit {other:?} in {s:?}; try 30s, 55m, 6h"),
        };
        total = total
            .checked_add(n.saturating_mul(mult))
            .ok_or_else(|| anyhow::anyhow!("duration {s:?} overflows"))?;
        any = true;
        rest = next;
    }
    if !any {
        anyhow::bail!("{s:?} is not a duration; try 30s, 55m, 6h, 1h30m");
    }
    Ok(std::time::Duration::from_secs(total))
}

/// Format a duration exactly, for a value that a user *declared* (a timeout, a
/// ttl). It writes every non-zero unit, without padding: `0s`, `90s` → `1m30s`,
/// `10m`, `1h5s`, `1d2h3m4s`.
///
/// A whole number of seconds parses back with [`parse_duration`] to the same
/// value. A remainder below one second is kept as `ms` (`1s500ms`, `500ms`),
/// which [`parse_duration`] does not read. A value from a BUILD file never has
/// such a remainder.
///
/// For an elapsed time shown to a person, use [`human_duration`].
pub fn format_duration(d: std::time::Duration) -> String {
    let secs = d.as_secs();
    let mut out = String::new();
    for (n, unit) in [
        (secs / 86_400, "d"),
        (secs % 86_400 / 3_600, "h"),
        (secs % 3_600 / 60, "m"),
        (secs % 60, "s"),
        (u64::from(d.subsec_millis()), "ms"),
    ] {
        if n != 0 {
            out += &n.to_string();
            out += unit;
        }
    }
    if out.is_empty() {
        out.push_str("0s");
    }
    out
}

/// Format an elapsed time or an age for a person, padded for a column (the TUI,
/// the job summary). It writes the two largest units and cuts off the rest
/// without rounding: `0s`, `59s`, `1m05s`, `1h05m`, `2d03h`.
///
/// The output parses back with [`parse_duration`], to the precision shown. For a
/// declared value, which must read back exactly, use [`format_duration`].
pub fn human_duration(d: std::time::Duration) -> String {
    let secs = d.as_secs();
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3_600 {
        format!("{}m{:02}s", secs / 60, secs % 60)
    } else if secs < 86_400 {
        format!("{}h{:02}m", secs / 3_600, (secs % 3_600) / 60)
    } else {
        format!("{}d{:02}h", secs / 86_400, (secs % 86_400) / 3_600)
    }
}

#[cfg(test)]
mod duration_tests {
    use super::{format_duration, human_duration, parse_duration};
    use std::time::Duration;

    #[test]
    fn format_duration_is_exact_and_unpadded() {
        let f = |s: u64| format_duration(Duration::from_secs(s));
        assert_eq!(f(0), "0s");
        assert_eq!(f(59), "59s");
        assert_eq!(f(60), "1m");
        assert_eq!(f(90), "1m30s");
        assert_eq!(f(600), "10m");
        assert_eq!(
            f(3_605),
            "1h5s",
            "no unit is dropped, unlike human_duration"
        );
        assert_eq!(f(5_400), "1h30m");
        assert_eq!(f(86_400 + 2 * 3_600 + 3 * 60 + 4), "1d2h3m4s");
        assert_eq!(format_duration(Duration::from_millis(1_500)), "1s500ms");
        assert_eq!(format_duration(Duration::from_millis(500)), "500ms");
        assert_eq!(
            format_duration(Duration::from_secs(u64::MAX)),
            "213503982334601d7h15s"
        );
    }

    #[test]
    fn format_duration_parses_back_exactly() {
        for s in [1, 59, 61, 3_599, 3_605, 86_399, 86_401, 7 * 86_400 + 1] {
            let d = Duration::from_secs(s);
            assert_eq!(
                parse_duration(&format_duration(d)).expect("parse"),
                d,
                "{s}"
            );
        }
    }

    #[test]
    fn human_duration_shows_the_two_coarsest_units_at_each_boundary() {
        let h = |s: u64| human_duration(Duration::from_secs(s));
        assert_eq!(h(0), "0s");
        assert_eq!(human_duration(Duration::from_millis(999)), "0s");
        assert_eq!(h(59), "59s");
        assert_eq!(human_duration(Duration::from_millis(59_999)), "59s");
        assert_eq!(h(60), "1m00s");
        assert_eq!(h(65), "1m05s");
        assert_eq!(h(3_599), "59m59s");
        assert_eq!(h(3_600), "1h00m");
        assert_eq!(h(86_399), "23h59m");
        assert_eq!(h(86_400), "1d00h");
        assert_eq!(h(86_400 * 3 + 3_600 * 5 + 59), "3d05h");
        // No overflow at the top of the range.
        assert_eq!(human_duration(Duration::MAX), "213503982334601d07h");
    }

    #[test]
    fn human_duration_parses_back() {
        for s in [0, 59, 65, 3_600 + 5 * 60, 86_400 * 2 + 3 * 3_600] {
            let d = Duration::from_secs(s);
            assert_eq!(parse_duration(&human_duration(d)).expect("parse"), d);
        }
    }

    #[test]
    fn a_bare_number_is_seconds() {
        // Vendor APIs report a lease as a number of seconds.
        assert_eq!(
            parse_duration("3600").expect("parse"),
            Duration::from_secs(3600)
        );
    }

    #[test]
    fn units_and_compounds() {
        assert_eq!(
            parse_duration("55m").expect("parse"),
            Duration::from_secs(3300)
        );
        assert_eq!(
            parse_duration("6h").expect("parse"),
            Duration::from_secs(21600)
        );
        assert_eq!(
            parse_duration("1h30m").expect("parse"),
            Duration::from_secs(5400)
        );
        assert_eq!(
            parse_duration(" 2d ").expect("parse"),
            Duration::from_secs(172800)
        );
    }

    #[test]
    fn a_fraction_is_rejected_rather_than_rounded() {
        assert!(parse_duration("1.5h").is_err());
    }

    #[test]
    fn an_unknown_unit_names_itself() {
        let err = parse_duration("5y").expect_err("must fail");
        assert!(format!("{err:#}").contains("\"y\""), "{err:#}");
    }
}
