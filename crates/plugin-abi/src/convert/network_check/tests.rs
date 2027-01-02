//! A check and its answer come back as they were sent, and a broken or hostile
//! answer never reads as a check that passed.

use super::super::testing::{refused, sent};
use super::*;
use hplugin::driver::targetdef::CacheConfig;
use pb::network_check_reply::{Came, Ran, Refused};

fn target() -> TargetDef {
    TargetDef {
        addr: hmodel::htaddr::parse_addr("//a/b:c").expect("addr"),
        labels: vec!["l".to_owned()],
        cache: CacheConfig::off(),
        ..Default::default()
    }
}

#[test]
fn a_check_comes_back_as_it_was_sent() {
    let (target, helper) = (target(), ["/bin/heph".to_owned(), "check".to_owned()]);
    let mut want = NetworkCheckRequest::new(&target, "/s".into(), "a.corp", &helper);
    want.request_id = "r";
    want.run_id = "this id stays with heph";
    want.ca_bundle = Some("/home/ca.pem".into());
    want.tree_root_path = "/w".into();
    want.cwd = Some(OsString::from_vec(b"/c\xff".to_vec()).into());
    want.base_env = Some(vec![("TOKEN".into(), "hush".into())]);
    want.limit = Duration::from_millis(1500);

    let asked = network_check_to_pb(want.clone(), 3).expect("crosses");
    assert!(!format!("{asked:?}").contains("hush"), "{asked:?}");
    let asked = network_check_from_pb(sent(&asked)).expect("read");
    assert_eq!(asked.run, 3);
    let got = asked.request("here");
    assert_eq!(got.target.addr, want.target.addr);
    assert_eq!(got.target.labels, want.target.labels);
    assert_eq!(got.run_id, "here");
    assert_eq!(got.ca_bundle, want.ca_bundle);
    assert_eq!(
        (got.request_id, got.sandbox_dir, got.tree_root_path, got.cwd),
        (
            want.request_id,
            want.sandbox_dir,
            want.tree_root_path,
            want.cwd
        )
    );
    assert_eq!(
        (got.base_env, got.host, got.helper, got.limit),
        (want.base_env, want.host, want.helper, want.limit)
    );
}

#[test]
fn each_answer_comes_back_as_it_was_sent() {
    for want in [
        NetworkCheck::FromHeph,
        NetworkCheck::ran("{}\n", ["B".to_owned(), "A".to_owned()].into()),
        NetworkCheck::refused("no runner"),
        NetworkCheck::refused_saying("exit 1", "line 1\nline 2"),
    ] {
        let reply = network_check_reply_to_pb(want.clone()).expect("crosses");
        let got = network_check_reply_from_pb(sent(&reply)).expect("read");
        assert_eq!(got, want);
    }
}

#[test]
fn a_check_on_a_machine_without_added_cas_has_no_file() {
    let (target, helper) = (target(), ["/bin/heph".to_owned()]);
    let want = NetworkCheckRequest::new(&target, "/s".into(), "a.corp", &helper);
    let asked = network_check_to_pb(want, 0).expect("crosses");
    let asked = network_check_from_pb(sent(&asked)).expect("read");
    assert_eq!(asked.request("").ca_bundle, None);
}

#[test]
fn a_ca_file_without_an_absolute_path_is_refused() {
    let (target, helper) = (target(), ["/bin/heph".to_owned()]);
    let mut want = NetworkCheckRequest::new(&target, "/s".into(), "a.corp", &helper);
    want.ca_bundle = Some("ca.pem".into());
    let Err(e) = network_check_to_pb(want, 0) else {
        panic!("a relative path crossed");
    };
    let e = format!("{e:#}");
    assert!(e.contains("NetworkCheckRequest.ca_bundle"), "{e}");
}

fn reply(came: impl Into<Came>) -> anyhow::Result<NetworkCheck> {
    network_check_reply_from_pb(pb::NetworkCheckReply {
        came: Some(came.into()),
        ..Default::default()
    })
}

#[test]
fn an_answer_without_a_variant_is_a_refusal() {
    let got = network_check_reply_from_pb(pb::NetworkCheckReply::default()).expect("read");
    let says = "the driver's answer is one that this heph does not know";
    assert_eq!(got, NetworkCheck::refused(says));
}

#[test]
fn a_hostile_answer_is_refused_or_cut() {
    let large = "x".repeat(NETWORK_CHECK_STDOUT_MAX_BYTES + 1);
    let says = "Ran.stdout has 4194305 bytes, and at most 4194304 are allowed";
    refused(
        network_check_reply_to_pb(NetworkCheck::ran(large.clone(), BTreeSet::new())),
        says,
    );
    refused(
        reply(Ran {
            stdout: Some(large.clone()),
            ..Default::default()
        }),
        says,
    );
    for name in ["", "A=secret", "A\0", "A\u{1b}[31m"] {
        refused(
            reply(Ran {
                unset_env: vec![name.to_owned()],
                ..Default::default()
            }),
            "Ran.unset_env has an entry that is no name of a variable",
        );
    }
    refused(
        reply(Ran {
            unset_env: vec!["A".to_owned(), "A".to_owned()],
            ..Default::default()
        }),
        "Ran.unset_env has a name twice",
    );

    let silent = reply(Refused::default()).expect("read");
    assert_eq!(silent, NetworkCheck::refused("the driver gives no reason"));
    let flood = reply(Refused {
        reason: Some(format!("\u{1b}[31m{large}")),
        said: Some(format!("{large}é the end")),
        ..Default::default()
    });
    let NetworkCheck::Refused { reason, said } = flood.expect("read") else {
        panic!("a refusal became another answer");
    };
    assert!(reason.starts_with("\\u{1b}[31mxx"), "{reason:.20}");
    assert!(reason.len() < NETWORK_CHECK_SHOWN_BYTES + 16);
    assert!(said.len() <= NETWORK_CHECK_SHOWN_BYTES && said.ends_with("xé the end"));
}
