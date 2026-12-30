//! heph's log filter, in a plugin. Its rules' own cases are in `plugin-sdk`'s `next/logs.rs`.

use super::*;

/// The plugin gets the filter as it is loaded, and sends only what heph asks for: by the longest prefix
/// of a line's target, and by the own target of what comes through `log`. Nothing here filters again.
#[tokio::test(flavor = "multi_thread")]
async fn a_plugin_sends_what_heph_asks_for() {
    listen();
    get(&provider(), "//a:logs_by_prefix")
        .await
        .expect("a target");
    // Not held while this can fail: every other test logs.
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
