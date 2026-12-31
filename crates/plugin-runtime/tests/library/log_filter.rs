//! heph's log filter, in a plugin. The unit tests of its rules are in `plugin-sdk`'s `next/logs.rs`.

use super::*;

/// The plugin gets the filter when it is loaded, and sends only what heph asks for. The longest prefix of
/// a line's target decides. A line that comes through `log` is judged by its own target. This test does
/// not filter again by level.
#[tokio::test(flavor = "multi_thread")]
async fn a_plugin_sends_what_heph_asks_for() {
    listen();
    get(&provider(), "//a:logs_by_prefix")
        .await
        .expect("a target");
    // A clone, so that a failed assertion does not poison the lock: every other test logs.
    let lines = LINES.lock().expect("the lines").clone();
    let lines = lines
        .iter()
        .filter(|(_, target, _)| target.starts_with("prefix"));
    let got: Vec<_> = lines
        .map(|(level, target, line)| (*level, target.as_str(), line.as_str()))
        .collect();
    let expected = [
        (Level::WARN, "prefix::other", "goes"),
        (Level::DEBUG, "prefix::long::it", "goes"),
        (Level::WARN, "prefix::by_log", "goes"),
        (Level::DEBUG, "prefix::long::by_log", "goes"),
    ];
    assert_eq!(got, expected);
}
