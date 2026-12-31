//! Every row of the table of refusals: its word, what to upgrade, and the
//! sentence a user reads.

use super::*;
use crate::feature::{Absent, Why};
use crate::protocol::features;
use OffReason::{Differs, Host, LeftOut, Predates, Undefined};
use Side::{Heph, Plugin};
use std::ffi::OsStr;

const FOREIGN: &str = "Build both from one commit, or use a released plugin.";
/// What to do about a broken plugin, for who only uses it and for who builds it.
const REPLACE: &str = "Use another release of \"go\", or report this to its author. If you build it \
                       yourself, correct it and rebuild it.";

fn go(version: &str) -> PluginId {
    PluginId {
        name: "go".into(),
        version: Some(version.into()),
        manifest: Some("https://x/m.json".into()),
        library: Some("/s/go.so".into()),
        host: None,
    }
}

/// What must come out: the code, the feature, the side to upgrade, the words.
#[track_caller]
fn check(
    refused: &Refused,
    code: &str,
    feature: Option<&str>,
    upgrade: Option<Side>,
    message: &str,
) {
    assert_eq!(refused.to_string(), message);
    assert_eq!(refused.reason.code(), code);
    assert_eq!(refused.feature.as_deref(), feature);
    assert_eq!(refused.upgrade, upgrade);
}

/// The two hellos and the variables, to the refusal.
fn offered(full: &Hello, switches: &Switches, plugin: &Hello) -> Box<NoConnection> {
    let offer = Offer {
        full,
        features: FEATURES,
        switches,
        over: Over::ANYTHING,
    };
    offer.settle(plugin).expect_err("refused")
}

fn settled(full: &Hello, plugin: &Hello) -> Box<NoConnection> {
    offered(full, &Switches::default(), plugin)
}

fn no(refusal: Refusal, reasons: &[(Side, &str, OffReason)]) -> NoConnection {
    let reasons = reasons.iter().map(|&(s, n, r)| ((s, n.to_owned()), r));
    NoConnection {
        refusal,
        reasons: reasons.collect(),
        speaks: 14,
        host: None,
    }
}

/// Unmet needs as `settle` gives them.
fn unmet(reasons: &[(Side, &str, OffReason)]) -> NoConnection {
    let of = |side| {
        let of = reasons.iter().filter(move |(s, ..)| *s == side);
        of.map(|(_, n, _)| (*n).to_owned()).collect()
    };
    let (of_heph, of_plugin) = (of(Heph), of(Plugin));
    no(Refusal::Unmet { of_heph, of_plugin }, reasons)
}

#[test]
fn renders_plugin_too_new() {
    let (needs, speaks) = (15, 14);
    let too_new = Refusal::NoNumber(NoNumber::PluginTooNew { needs, speaks });
    check(
        &go("1.4.0").no_connection(&no(too_new, &[])),
        "plugin_too_new",
        None,
        Some(Heph),
        "plugin \"go\" 1.4.0 (manifest https://x/m.json) needs protocol 15 or newer; this heph \
         speaks up to 14. Upgrade heph, or use an older release of \"go\".",
    );
    check(
        &go("1.4.0").later_entry(),
        "plugin_too_new",
        None,
        Some(Heph),
        "plugin \"go\" 1.4.0 (manifest https://x/m.json) needs a newer heph than this one. \
         Upgrade heph, or use an older release of \"go\".",
    );
}

/// With the variable set it is not heph that is old, unless it is that too.
#[test]
fn renders_plugin_too_new_for_a_switch() {
    let max = Switches::parse(Some(OsStr::new("2")), None, &heph(5)).expect("parse");
    let from = |min: u32| Hello {
        min,
        digests: digests(min..=9),
        ..plugin(9)
    };
    check(
        &go("1.4.0").no_connection(&offered(&heph(5), &max, &from(4))),
        "plugin_too_new",
        None,
        None,
        "plugin \"go\" 1.4.0 (manifest https://x/m.json) needs protocol 4 or newer; \
         HEPH_PROTOCOL_MAX keeps this heph at 2. Unset it.",
    );
    check(
        &go("1.4.0").no_connection(&offered(&heph(5), &max, &from(6))),
        "plugin_too_new",
        None,
        Some(Heph),
        "plugin \"go\" 1.4.0 (manifest https://x/m.json) needs protocol 6 or newer; this heph \
         speaks up to 5. Upgrade heph, or use an older release of \"go\".",
    );
}

#[test]
fn renders_heph_lacks_feature() {
    let needy = Hello {
        needs: names(&["path", "runtime_read"]),
        ..plugin(4)
    };
    check(
        &go("1.4.0").no_connection(&settled(&heph(3), &needy)),
        "heph_lacks_feature",
        Some("runtime_read"),
        Some(Heph),
        "plugin \"go\" 1.4.0 (manifest https://x/m.json) needs \"runtime_read\", which this heph \
         does not have. Upgrade heph, or use an older release of \"go\".",
    );

    // A newer heph would not help here.
    let mut branch = needy.clone();
    branch.digests.truncate(2 * DIGEST_BYTES);
    branch.digests.extend(*b"unmergedunmerged");
    check(
        &go("1.4.0").no_connection(&settled(&heph(5), &branch)),
        "heph_lacks_feature",
        Some("runtime_read"),
        None,
        &format!(
            "plugin \"go\" 1.4.0 (manifest https://x/m.json) needs \"runtime_read\", but it and \
             this heph were built from trees that differ at protocol 3. {FOREIGN}"
        ),
    );
    let without = OsStr::new("runtime_read");
    let without = Switches::parse(None, Some(without), &heph(5)).expect("parse");
    check(
        &go("1.4.0").no_connection(&offered(&heph(5), &without, &needy)),
        "heph_lacks_feature",
        Some("runtime_read"),
        None,
        "plugin \"go\" 1.4.0 (manifest https://x/m.json) needs \"runtime_read\", which \
         HEPH_PROTOCOL_WITHOUT turns off. Unset it.",
    );
    // Nor is one promised from a heph that leaves it out at a number that has it.
    let less = Hello {
        provides: names(&["path"]),
        ..heph(5)
    };
    check(
        &go("1.4.0").no_connection(&settled(&less, &needy)),
        "heph_lacks_feature",
        Some("runtime_read"),
        None,
        "plugin \"go\" 1.4.0 (manifest https://x/m.json) needs \"runtime_read\", which this heph \
         does not have. Use another release of heph or of \"go\".",
    );
}

/// A plugin that asks for what its own protocol does not have.
#[test]
fn renders_a_need_nobody_can_meet_as_broken() {
    for (max, name) in [(5, "driver"), (5, "toaster"), (3, "runtime_read")] {
        let needy = Hello {
            needs: names(&[name]),
            ..plugin(max)
        };
        let expected = format!(
            "plugin \"go\" 1.4.0 (/s/go.so) is not a usable heph plugin: it needs \"{name}\", \
             which no protocol it speaks gives heph. {REPLACE}"
        );
        let refused = go("1.4.0").no_connection(&settled(&heph(5), &needy));
        check(&refused, "broken", None, None, &expected);
    }
}

#[test]
fn renders_host_lacks_feature() {
    let need = |side, name| {
        go("1.4.0").no_connection(&NoConnection {
            host: Some("wasm.module".to_owned()),
            ..unmet(&[(side, name, Host)])
        })
    };
    check(
        &need(Heph, "plugin.assets"),
        "host_lacks_feature",
        Some("plugin.assets"),
        None,
        "plugin \"go\" 1.4.0 (manifest https://x/m.json) needs \"plugin.assets\", which host \
         \"wasm.module\" does not carry.",
    );
    check(
        &need(Plugin, "run.log_capture"),
        "host_lacks_feature",
        Some("run.log_capture"),
        None,
        "this heph needs \"run.log_capture\", which host \"wasm.module\" of plugin \"go\" does \
         not carry.",
    );
}

/// It is the link, and nobody is too old.
#[test]
fn renders_link_lacks_feature() {
    let need = |side, name| go("1.4.0").no_connection(&unmet(&[(side, name, Host)]));
    check(
        &need(Heph, "plugin.assets"),
        "host_lacks_feature",
        Some("plugin.assets"),
        None,
        "plugin \"go\" 1.4.0 (manifest https://x/m.json) needs \"plugin.assets\", which its \
         connection to heph does not carry.",
    );
    check(
        &need(Plugin, "run.log_capture"),
        "host_lacks_feature",
        Some("run.log_capture"),
        None,
        "this heph needs \"run.log_capture\", which the connection of plugin \"go\" to heph does \
         not carry.",
    );
}

#[test]
fn renders_plugin_too_old() {
    let strict = Hello {
        min: 4,
        digests: digests(4..=5),
        ..heph(5)
    };
    check(
        &go("0.42.0").no_connection(&settled(&strict, &plugin(3))),
        "plugin_too_old",
        None,
        Some(Plugin),
        "plugin \"go\" 0.42.0 (manifest https://x/m.json) speaks up to protocol 3; this heph \
         needs 4 or newer. Install a newer release of \"go\".",
    );
}

#[test]
fn renders_plugin_lacks_feature() {
    let needy = Hello {
        needs: names(&["walk"]),
        ..heph(5)
    };
    check(
        &go("0.42.0").no_connection(&settled(&needy, &plugin(3))),
        "plugin_lacks_feature",
        Some("walk"),
        Some(Plugin),
        "this heph needs \"walk\", which plugin \"go\" 0.42.0 does not have. Install a newer \
         release of \"go\".",
    );
    let refused = go("0.42.0").no_connection(&unmet(&[(Plugin, "walk", LeftOut)]));
    check(
        &refused,
        "plugin_lacks_feature",
        Some("walk"),
        None,
        "this heph needs \"walk\", which plugin \"go\" 0.42.0 does not have. Use another release of \
         heph or of \"go\".",
    );
    let refused = unmet(&[(Plugin, "walk", Differs { at: 4 })]);
    check(
        &go("0.42.0").no_connection(&refused),
        "plugin_lacks_feature",
        Some("walk"),
        None,
        &format!(
            "this heph needs \"walk\", but it and plugin \"go\" 0.42.0 were built from trees that \
             differ at protocol 4. {FOREIGN}"
        ),
    );
}

/// Names that share a reason share a sentence. Of two reasons, the one that no
/// upgrade helps with is told.
#[test]
fn renders_several_needs_in_one_line() {
    let old = Predates(Heph);
    let both = unmet(&[(Heph, "a", old), (Heph, "b", old)]);
    check(
        &go("1.4.0").no_connection(&both),
        "heph_lacks_feature",
        Some("a"),
        Some(Heph),
        "plugin \"go\" 1.4.0 (manifest https://x/m.json) needs \"a\" and \"b\", which this heph \
         does not have. Upgrade heph, or use an older release of \"go\".",
    );
    let mixed = unmet(&[(Heph, "a", old), (Heph, "b", Host)]);
    let refused = go("1.4.0").no_connection(&mixed);
    assert_eq!(refused.reason, Reason::HostLacksFeature);
    assert_eq!(refused.feature.as_deref(), Some("b"));
}

#[test]
fn renders_built_before_protocol() {
    let config = ".hephconfig";
    check(
        &go("0.9.0").built_before_protocol(Entry::Url { config }),
        "built_before_protocol",
        None,
        Some(Plugin),
        "plugin \"go\" 0.9.0 (manifest https://x/m.json) was built before heph's plugin protocol. \
         Replace its entry in .hephconfig: heph tool plugin add <url of a release made for this \
         heph>",
    );
    check(
        &go("0.9.0").built_before_protocol(Entry::Given),
        "built_before_protocol",
        None,
        Some(Plugin),
        "plugin \"go\" 0.9.0 (manifest https://x/m.json) was built before heph's plugin protocol. \
         Use the URL of a release made for this heph.",
    );
    check(
        &go("0.9.0").built_before_protocol(Entry::Path),
        "built_before_protocol",
        None,
        Some(Plugin),
        "plugin \"go\" 0.9.0 (manifest https://x/m.json) was built before heph's plugin protocol. \
         Rebuild or repack it.",
    );
}

#[test]
fn renders_load_failed() {
    check(
        &go("0.9.0").load_failed("no asset for linux/arm64."),
        "load_failed",
        None,
        None,
        "plugin \"go\" (manifest https://x/m.json) could not be loaded: no asset for linux/arm64.",
    );
}

#[test]
fn renders_host_refused() {
    check(
        &go("0.9.0").host_refused("wasm.module", "wasm"),
        "host_refused",
        None,
        None,
        "plugin \"go\" 0.9.0 (manifest https://x/m.json) runs on host \"wasm.module\", whose plugin \
         \"wasm\" is not loaded. Nothing is known to be wrong with \"go\" itself: fix \"wasm\" first.",
    );
}

#[test]
fn renders_nothing_shared() {
    let foreign = Hello {
        digests: vec![0xff; 5 * DIGEST_BYTES],
        ..plugin(5)
    };
    check(
        &go("0.9.0").no_connection(&settled(&heph(5), &foreign)),
        "nothing_shared",
        None,
        None,
        "plugin \"go\" (/s/go.so) and this heph were built from trees that share no protocol \
         version. Build both from one commit, or use a released plugin.",
    );
}

#[test]
fn renders_broken() {
    let odd = Hello {
        min: 3,
        ..plugin(2)
    };
    check(
        &go("0.9.0").no_connection(&settled(&heph(5), &odd)),
        "broken",
        None,
        None,
        &format!(
            "plugin \"go\" 0.9.0 (/s/go.so) is not a usable heph plugin: its hello is wrong: \
             protocol 3 to 2 is not a range. {REPLACE}"
        ),
    );
}

/// No other release of the plugin helps there.
#[test]
fn renders_a_broken_heph() {
    let odd = Hello { min: 6, ..heph(5) };
    check(
        &go("0.9.0").no_connection(&settled(&odd, &plugin(5))),
        "broken",
        None,
        None,
        "plugin \"go\" 0.9.0 (/s/go.so) cannot be used: heph's own hello is wrong: protocol 6 to 5 \
         is not a range. This is a bug in heph: report it, or use another release of heph.",
    );
}

#[test]
fn renders_manifest_mismatch() {
    check(
        &go("0.9.0").manifest_mismatch((1, 12), (1, 9)),
        "manifest_mismatch",
        None,
        None,
        "plugin \"go\" 0.9.0: its manifest says protocol 1 to 12, its library says 1 to 9. \
         Use another release of \"go\", or report this to its author. If you build it yourself, \
         repack it.",
    );
}

#[test]
fn renders_a_library_that_is_older_than_its_manifest() {
    check(
        &go("0.9.0").library_built_before_protocol(Some((1, 12))),
        "manifest_mismatch",
        None,
        None,
        "plugin \"go\" 0.9.0: its manifest says protocol 1 to 12, its library was built before \
         heph's plugin protocol. Use another release of \"go\", or report this to its author. If \
         you build it yourself, rebuild and repack it.",
    );
}

#[test]
fn renders_an_old_library_that_has_no_manifest() {
    let id = PluginId {
        version: None,
        ..go("0.9.0")
    };
    check(
        &id.library_built_before_protocol(None),
        "built_before_protocol",
        None,
        Some(Side::Plugin),
        "plugin \"go\" (/s/go.so) was built before heph's plugin protocol. Install a newer \
         release of \"go\", or rebuild it.",
    );
}

/// heph's own reason comes first, because it says what to upgrade.
#[test]
fn renders_an_entry_that_refused() {
    let strict = Hello {
        min: 4,
        digests: digests(4..=5),
        ..heph(5)
    };
    let known = settled(&strict, &plugin(3));
    let refused = go("0.9.0").entry_refused(Some(&known), "whatever");
    assert_eq!(refused, go("0.9.0").no_connection(&known));

    let own = |words: &str| {
        let refused = go("0.9.0").entry_refused(None, words);
        assert_eq!((refused.reason, refused.upgrade), (Reason::Broken, None));
        let start = "plugin \"go\" 0.9.0 (/s/go.so) is not a usable heph plugin: ";
        let words = refused.message.strip_prefix(start).expect("start");
        let words = words.strip_suffix(REPLACE).expect("what to do");
        words.trim_end().to_owned()
    };
    assert_eq!(own("no licence."), "no licence.");
    for words in ["", " \n"] {
        assert_eq!(own(words), "it refused to connect and gave no reason.");
    }
    assert_eq!(own("a\u{1b}[2J\nb"), "a\\u{1b}[2J\\nb.");
    let flood = own(&"x".repeat(1 << 20));
    assert_eq!(flood.len(), REFUSAL_SHOWN_BYTES + "….".len());
}

#[test]
fn renders_a_target() {
    let (attached, route) = (&features::RUN_ATTACHED, &features::RUNNER_HOST_ROUTE);
    let (heph_lacks, plugin_lacks) = ("heph_lacks_feature", "plugin_lacks_feature");
    let (terminal, connection) = (
        "a target cannot be started in the caller's place, with its terminal, arguments and \
         environment",
        "a credential that a target gets by a connection to heph cannot be used with the runner",
    );
    let trees = "this heph and the plugin were built from different source trees, which turns off";
    let commit = "build both from one commit, or use a released plugin";
    // `run.attached` is heph's to give, `runner.host_route` the plugin's.
    for (feature, why, code, upgrade, says) in [
        (
            attached,
            Why::Predates,
            heph_lacks,
            Some(Heph),
            format!("this heph is older than `run.attached`: {terminal}; upgrade heph"),
        ),
        (
            route,
            Why::Predates,
            plugin_lacks,
            Some(Plugin),
            format!(
                "the plugin is older than `runner.host_route`: {connection}; install a newer \
                 release of the plugin"
            ),
        ),
        (
            route,
            Why::OtherPredates,
            heph_lacks,
            Some(Heph),
            format!("this heph is older than `runner.host_route`: {connection}; upgrade heph"),
        ),
        (
            route,
            Why::LeftOut,
            plugin_lacks,
            Some(Plugin),
            format!(
                "the plugin was built without `runner.host_route`: {connection}; install a newer \
                 release of the plugin"
            ),
        ),
        (
            attached,
            Why::Differs,
            heph_lacks,
            None,
            format!("{trees} `run.attached`: {terminal}; {commit}"),
        ),
        (
            route,
            Why::Differs,
            plugin_lacks,
            None,
            format!("{trees} `runner.host_route`: {connection}; {commit}"),
        ),
        (
            route,
            Why::Switch(Switch::Max),
            heph_lacks,
            None,
            format!(
                "the environment variable HEPH_PROTOCOL_MAX turns off `runner.host_route`: \
                 {connection}; unset it"
            ),
        ),
        (
            attached,
            Why::HostCannotCarry,
            "host_lacks_feature",
            None,
            format!(
                "the plugin's connection cannot carry `run.attached`: {terminal}; an upgrade of \
                 heph or of the plugin does not help"
            ),
        ),
        (
            route,
            Why::NotImplemented,
            "not_implemented",
            None,
            format!(
                "the plugin does not implement `runner.host_route`: {connection}; its author has \
                 to add it"
            ),
        ),
    ] {
        let lacks = go("1.4.0").target_lacks("//a:b", Absent { feature, why }.into());
        assert_eq!(
            lacks.to_string(),
            format!("//a:b: plugin \"go\" 1.4.0: {says}.")
        );
        assert_eq!((lacks.reason.code(), lacks.upgrade), (code, upgrade));
        assert_eq!(
            (&*lacks.plugin, lacks.version.as_deref(), &*lacks.feature),
            ("go", Some("1.4.0"), feature.name)
        );
    }
}

/// While nothing was read, there is less to name.
#[test]
fn renders_what_is_known() {
    let bare = PluginId {
        name: "go".into(),
        ..PluginId::default()
    };
    let message = bare.load_failed("404").message;
    assert_eq!(message, "plugin \"go\" could not be loaded: 404.");
    let message = bare.broken("no table").message;
    assert_eq!(
        message,
        format!("plugin \"go\" is not a usable heph plugin: no table. {REPLACE}")
    );
}

#[test]
fn a_guest_is_named_with_its_host() {
    let id = |answers| PluginId {
        host: Some(OnHost {
            host: "wasm.module".into(),
            plugin: "wasm".into(),
            version: Some("1.0.0".into()),
            answers,
        }),
        ..go("1.4.0")
    };
    let guest = "plugin \"go\" 1.4.0 (on host \"wasm.module\" of plugin \"wasm\" 1.0.0)";
    let said = id(true).broken("why").message;
    assert!(
        said.starts_with(&format!("{guest} is not a usable heph plugin: why. ")),
        "{said}"
    );
    let said = id(true).failed("why");
    assert!(
        said.starts_with(&format!("{guest}: why. If its options")),
        "{said}"
    );

    // Only a newer host helps the guest of one that answers for it.
    let old = NoConnection {
        refusal: Refusal::NoNumber(NoNumber::PluginTooOld {
            speaks: 1,
            needs: 2,
        }),
        reasons: Default::default(),
        speaks: 2,
        host: None,
    };
    for (answers, newer, upgrade) in [
        (true, "plugin \"wasm\"", None),
        (false, "\"go\"", Some(Side::Plugin)),
    ] {
        let refused = id(answers).no_connection(&old);
        assert_eq!(
            refused.message,
            format!(
                "{guest} speaks up to protocol 1; this heph needs 2 or newer. Install a newer \
                 release of {newer}."
            )
        );
        assert_eq!(refused.upgrade, upgrade);
        let lacking = Lacking {
            feature: "run.attached".into(),
            reason: Reason::PluginLacksFeature,
            upgrade: Some(Side::Plugin),
            text: "it lacks it".into(),
        };
        let lacks = id(answers).target_lacks("//a:b", lacking);
        assert!(
            lacks
                .message
                .starts_with(&format!("//a:b: {guest}: it lacks it."))
        );
        assert_eq!(
            lacks.message.contains("newer release of plugin \"wasm\""),
            answers
        );
        assert_eq!(lacks.upgrade, upgrade);
    }
}

/// Nothing a manifest, a library or a peer wrote reaches the terminal as it is.
#[test]
fn renders_no_text_of_a_peer_unescaped() {
    let evil = "\u{1b}[2J\r\n\u{202e}";
    let id = PluginId {
        name: evil.into(),
        version: Some(evil.into()),
        manifest: Some(evil.into()),
        library: Some(evil.into()),
        host: None,
    };
    let malformed = Refusal::Malformed {
        heph: None,
        plugin: Some(Malformed::BadName {
            list: "needs",
            name: evil.into(),
        }),
    };
    let max = OffReason::Switch(Switch::Max);
    let lacking = Lacking {
        feature: evil.into(),
        reason: Reason::HostLacksFeature,
        upgrade: None,
        text: evil.into(),
    };
    let mut messages = vec![
        id.no_connection(&no(malformed, &[])).message,
        id.entry_refused(None, evil).message,
        id.later_entry().message,
        id.built_before_protocol(Entry::Url { config: evil })
            .message,
        id.load_failed(evil).message,
        id.host_refused(evil, evil).message,
        id.broken(evil).message,
        id.manifest_mismatch((1, 2), (1, 1)).message,
        id.manifest_needs_mismatch(&[evil]).message,
        id.library_built_before_protocol(Some((1, 2))).message,
        id.library_built_before_protocol(None).message,
        id.target_lacks(evil, lacking).message,
    ];
    let reasons = [
        Predates(Heph),
        Predates(Plugin),
        Differs { at: 3 },
        LeftOut,
        Undefined,
        Host,
        max,
    ];
    for reason in reasons {
        for side in [Heph, Plugin] {
            let refused = unmet(&[(side, evil, reason)]);
            messages.push(id.no_connection(&refused).message);
        }
    }
    for message in messages {
        let plain = |c: char| !c.is_control() && c != '\u{202e}';
        assert!(message.chars().all(plain), "{message:?}");
        assert!(message.contains("\\u{1b}[2J"), "{message:?}");
    }
}
