//! What this heph really says, against the record of what it said before (`protocol/heph.txt`).

use super::*;
use crate::protocol::{heph_hello, plugin_hello};

const RECORD: &str = include_str!("../../../protocol/heph.txt");

fn hello() -> Hello {
    heph_hello("heph 1.2.3").expect("this build has a hello")
}

/// The record's lines that start with `word`, without it.
fn recorded<'a>(record: &'a str, word: &str) -> Vec<&'a str> {
    let rest = |line: &'a str| line.strip_prefix(word)?.strip_prefix(' ');
    record.lines().filter_map(rest).collect()
}

fn minimums(record: &str, hello: &Hello) -> Result<(), String> {
    let min = hello.min.to_string();
    if recorded(record, "min") == [min.as_str()] && recorded(record, "needs") == hello.needs {
        return Ok(());
    }
    Err(format!(
        "heph now asks for number {min} and for {:?}. Raising either refuses every plugin that was \
         built before: only the user decides that, and then `protocol/heph.txt` says it, too",
        hello.needs
    ))
}

fn list(record: &str, hello: &Hello) -> Result<(), String> {
    let recorded = recorded(record, "provides");
    let provides = |name: &&str| hello.provides.iter().any(|p| p == name);
    let gone: Vec<&str> = recorded.iter().copied().filter(|n| !provides(n)).collect();
    if !gone.is_empty() {
        return Err(format!(
            "heph no longer offers {gone:?}. This breaks every plugin that needs it: a feature stays \
             for good, so bring it back, and leave `protocol/heph.txt` as it is"
        ));
    }
    let names = hello.provides.iter().map(String::as_str);
    let new: Vec<&str> = names.filter(|n| !recorded.contains(n)).collect();
    if !new.is_empty() {
        let lines: Vec<String> = new.iter().map(|n| format!("provides {n}")).collect();
        return Err(format!(
            "heph offers something new, which breaks nothing. Append to `protocol/heph.txt`:\n{}",
            lines.join("\n")
        ));
    }
    Ok(())
}

#[test]
fn heph_minimums_golden() {
    assert_eq!(minimums(RECORD, &hello()), Ok(()));
    let raised = Hello { min: 2, ..hello() };
    let needing = Hello {
        needs: names(&["driver"]),
        ..hello()
    };
    for changed in [raised, needing] {
        let told = minimums(RECORD, &changed).expect_err("it is another one");
        assert!(told.contains("only the user decides"), "{told}");
    }
}

#[test]
fn heph_list_only_grows() {
    assert_eq!(list(RECORD, &hello()), Ok(()));
    let mut less = hello();
    let gone = less.provides.remove(0);
    // Something new does not make up for it.
    less.provides.push("something.new".to_owned());
    let told = list(RECORD, &less).expect_err("one is gone");
    assert!(told.contains("breaks") && told.contains(&gone), "{told}");
    let mut more = hello();
    more.provides.push("something.new".to_owned());
    let told = list(RECORD, &more).expect_err("one is new");
    assert!(told.ends_with("\nprovides something.new"), "{told}");
}

#[test]
fn every_line_of_the_record_is_read() {
    let words = ["min", "needs", "provides"];
    let read: usize = words.map(|word| recorded(RECORD, word).len()).iter().sum();
    assert_eq!(read, RECORD.lines().count());
}

/// heph's own hello follows the rules that a plugin's has to follow, and a plugin of the same build
/// gets every feature.
#[test]
fn heph_speaks_to_a_plugin_of_its_own_build() {
    use crate::protocol::features::ALL;
    let heph = hello();
    assert_eq!(Hello::decode(&heph.encode()), Ok(heph.clone()));
    let of_heph = ALL.iter().copied().filter(|f| f.side == Side::Heph);
    // An author who names each of them twice gets the same hello.
    let needs: Vec<&Feature> = of_heph.clone().chain(of_heph).collect();
    let plugin = plugin_hello("some-sdk 4.5.6", &needs).expect("this build has a hello");
    assert_eq!(Hello::decode(&plugin.encode()), Ok(plugin.clone()));
    let agreed = agree(&heph, &plugin, ALL).expect("both are the same build");
    assert_eq!(agreed.number(), heph.max);
    assert!(ALL.iter().all(|f| agreed.is_on(f.side, f.name)));
    let mut needs = plugin.needs;
    needs.sort_unstable();
    let mut provides = heph.provides;
    provides.sort_unstable();
    assert_eq!(needs, provides);
}

/// heph would refuse such a plugin as one that needs what heph lacks, and upgrading would not help.
#[test]
fn plugin_cannot_need_a_feature_of_its_own() {
    use crate::protocol::features::{DRIVER, PLUGIN_ASSETS};
    let wrong = plugin_hello("some-sdk 4.5.6", &[&PLUGIN_ASSETS, &DRIVER]);
    let told = wrong.expect_err("a driver is a plugin's").to_string();
    assert!(told.starts_with("plugin cannot need `driver`"), "{told}");
}
