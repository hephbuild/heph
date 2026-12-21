//! Human-readable unit parsing, shared by anything that takes a size from a
//! person: `heph tool gc`'s caps, a `scratch` declaration's `max_size`, and a
//! config file. One definition, so `500MB` cannot come to mean two things
//! depending on which surface it was typed into.
//!
//! Two parsers, one unit table: [`parse_size`] is a CLI and `scratch` cap and
//! forgives whitespace (`" 8 MiB "`), which its callers' tests and users rely
//! on; [`parse_memory_size`] is a reservation and refuses it, since `"4 G"` in a
//! BUILD file is more often a typo than a meaning. Folding the lenient one into
//! the strict one would change what `heph tool gc --max-size` accepts, so they
//! stay apart; they must agree on every unit, which `memory_size_parse_table`
//! checks against `parse_size`.

use anyhow::Context as _;

/// Parse a human size (`50GiB`, `500MB`, `1024`) into bytes.
///
/// Accepts the binary units people actually type and treats the `B`-less forms
/// as the same thing, because `50G` meaning something different from `50GiB`
/// would be a trap and nobody wants decimal gigabytes for a disk cap.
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

/// Parse a memory amount (`4G`, `4GiB`, `4096M`, `4096`) into bytes: the one
/// parser behind a target's `resources.memory` and a config file's memory
/// capacity, so `4G` means the same thing in a BUILD file and in `.hephconfig`.
///
/// Stricter than [`parse_size`] on purpose: an amount is ASCII digits followed
/// immediately by an optional binary unit (`K`, `M`, `G`, `T`, each optionally
/// followed by `B` or `iB`, any case; `B` or nothing is bytes). No whitespace
/// anywhere, no sign, no fraction, no exponent, no `_` separator, no non-ASCII
/// digit — each is a typo more often than a meaning, and a reservation that
/// silently read as something else is worse than one refused.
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

/// Format a byte count the way a person reads one (`512 B`, `3.4 KiB`,
/// `1.2 GiB`).
///
/// Binary units throughout, and labelled as such. Three copies of this existed —
/// in the TUI, in the engine's stall diagnostics, and in `heph tool scratch` —
/// and the engine's divided by binary powers while labelling the result `GB`,
/// which is simply wrong: `1 << 30` bytes is a gibibyte. One definition means
/// one answer, and `heph tool gc` reporting a different number than the TUI for
/// the same bytes is the kind of discrepancy nobody can explain later.
///
/// No decimal in the bytes band: `1023 B`, not `1023.0 B`. A fraction of a byte
/// is not a thing.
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

/// `n` with `,` between each group of three digits: `1,204`. heph's one count
/// format, so a failure report and a job summary write the same number the
/// same way.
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
        // No decimal in the bytes band — a fraction of a byte is not a thing.
        assert_eq!(human_bytes(1023), "1023 B");
        assert_eq!(human_bytes(1024), "1.0 KiB");
        assert_eq!(human_bytes(1536), "1.5 KiB");
        assert_eq!(human_bytes(10 * 1024 * 1024 * 1024), "10.0 GiB");
        // Binary divisors get binary labels. The engine's old copy divided by
        // `1 << 30` and called it "GB".
        assert_eq!(human_bytes(1 << 30), "1.0 GiB");
        // Saturates at TiB rather than inventing PiB/EiB — nothing this
        // formats (a cache, a build artifact) reaches a pebibyte, and an
        // absurd-looking number is better than a unit nobody recognises.
        assert_eq!(human_bytes(u64::MAX), "16777216.0 TiB");
    }

    /// Every size this formats must parse back to roughly itself, or the two
    /// halves of this module disagree about what a unit is.
    #[test]
    fn the_two_halves_agree_on_units() {
        for n in [1024u64, 1536, 5 * 1024 * 1024, 3 * 1024 * 1024 * 1024] {
            let rendered = human_bytes(n);
            let (num, unit) = rendered.split_once(' ').expect("has a unit");
            let reparsed = parse_size(&format!("1{unit}")).expect("unit parses");
            // Compare in f64 rather than casting back: the rendered value is
            // rounded to one decimal, so the point is that the *unit* matches,
            // not that the bytes survive a lossy round trip.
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
        // Binary throughout: `50GB` meaning something different from `50GiB`
        // would be a trap for a disk cap.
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
            // The lenient parser agrees on every strict amount.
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

/// Parse a human duration (`55m`, `6h`, `90s`, `1h30m`, `500ms`) into a
/// [`Duration`].
///
/// Same shape as [`parse_size`] and for the same reason: a credential's `ttl` and
/// a config timeout must not come to mean two things depending on which surface
/// they were typed into.
///
/// A bare number is **seconds**, matching every vendor API that reports a lease
/// in them (`lease_duration`, `expires_in`). Fractions are deliberately not
/// accepted: rejecting `1.5h` is cheaper than deciding what it rounds to. A
/// sub-second value is written in `ms` (`500ms`, `1s500ms`), the finest unit; a
/// caller to whom that is false precision (a credential's `ttl`) refuses the
/// remainder itself.
///
/// [`Duration`]: std::time::Duration
pub fn parse_duration(s: &str) -> anyhow::Result<std::time::Duration> {
    let t = s.trim();
    if t.is_empty() {
        anyhow::bail!("empty duration; try 30s, 55m, 6h, 1h30m");
    }
    // Seconds and milliseconds apart, so a value with no `ms` adds up exactly
    // as it did before the unit existed (its seconds saturate the same way).
    let mut total = 0u64;
    let mut millis = 0u64;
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
            "ms" => {
                millis = millis
                    .checked_add(n)
                    .ok_or_else(|| anyhow::anyhow!("duration {s:?} overflows"))?;
                any = true;
                rest = next;
                continue;
            }
            // Bare number => seconds. See the doc comment.
            "" | "s" | "sec" | "secs" => 1,
            "m" | "min" | "mins" => 60,
            "h" | "hr" | "hrs" => 3600,
            "d" => 86400,
            other => {
                anyhow::bail!("unknown duration unit {other:?} in {s:?}; try 500ms, 30s, 55m, 6h")
            }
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
    std::time::Duration::from_secs(total)
        .checked_add(std::time::Duration::from_millis(millis))
        .ok_or_else(|| anyhow::anyhow!("duration {s:?} overflows"))
}

/// Format a duration exactly, for a value someone *declared* (a timeout, a
/// ttl) rather than one that elapsed: every non-zero unit, unpadded —
/// `0s`, `90s` → `1m30s`, `10m`, `1h5s`, `1d2h3m4s`.
///
/// A whole number of milliseconds parses back with [`parse_duration`] to the
/// same value: a sub-second remainder is kept as `ms` (`1s500ms`, `500ms`). A
/// sub-millisecond remainder is dropped.
///
/// For an elapsed time shown to a person, where precision is noise, use
/// [`human_duration`].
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

/// Format a duration the way a person reads an elapsed time or an age, padded
/// for a column (the TUI, the job summary): the coarsest two units, truncated,
/// never rounded — `0s`, `59s`, `1m05s`, `1h05m`, `2d03h`.
///
/// Sub-second precision is dropped: this is for "how long ago / how long
/// until", where `12.4s` is noise. The output parses back with
/// [`parse_duration`] (to the precision shown). Not for a declared value,
/// which must read back exactly: that is [`format_duration`].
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
        // Every vendor lease field reports seconds, so this is the form that
        // arrives from an API rather than from a person.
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

    /// `ms`, the finest unit: alone, in a compound, in any case, and never
    /// mistaken for `m` (minutes) followed by something.
    #[test]
    fn milliseconds() {
        let ok: &[(&str, Duration)] = &[
            ("500ms", Duration::from_millis(500)),
            ("0ms", Duration::ZERO),
            ("1s500ms", Duration::from_millis(1_500)),
            ("1m500ms", Duration::from_millis(60_500)),
            ("5m", Duration::from_secs(300)),
            ("1500ms", Duration::from_millis(1_500)),
            ("500MS", Duration::from_millis(500)),
            ("500 ms", Duration::from_millis(500)),
            ("250ms250ms", Duration::from_millis(500)),
            ("1ms30", Duration::from_millis(30_001)),
        ];
        for (s, want) in ok {
            assert_eq!(
                parse_duration(s).unwrap_or_else(|e| panic!("{s:?}: {e:#}")),
                *want,
                "{s:?}"
            );
        }
        for bad in ["ms", "1.5ms", "500msec", "500mss", "-500ms", "1us"] {
            assert!(parse_duration(bad).is_err(), "{bad:?} must be refused");
        }
        assert!(parse_duration("18446744073709551615ms18446744073709551615ms").is_err());
    }

    /// A value with a sub-second part reads back exactly from its own
    /// format: `format_duration`'s `ms` is now a unit `parse_duration` reads.
    #[test]
    fn format_duration_parses_back_with_millis() {
        for ms in [1, 500, 999, 1_500, 60_001, 3_600_250] {
            let d = Duration::from_millis(ms);
            assert_eq!(
                parse_duration(&format_duration(d)).expect("parse"),
                d,
                "{ms}"
            );
        }
    }

    /// The seconds side is unchanged by `ms`: a value too large for `u64`
    /// seconds saturates exactly as it did before.
    #[test]
    fn seconds_saturate_as_before() {
        assert_eq!(
            parse_duration("99999999999999999d").expect("parse"),
            Duration::from_secs(u64::MAX)
        );
    }

    #[test]
    fn an_unknown_unit_names_itself() {
        let err = parse_duration("5y").expect_err("must fail");
        assert!(format!("{err:#}").contains("\"y\""), "{err:#}");
    }
}
