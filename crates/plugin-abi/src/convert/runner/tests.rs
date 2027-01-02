//! What a runner says and is asked comes back as it was sent, its fingerprint to the byte, and what
//! breaks a rule is refused.

use super::super::testing::{refused, sent};
use super::*;
use hexecrunner::config::RunnerConfig;
use hexecrunner::registry::RunnerRegistry;

fn addr() -> Addr {
    hmodel::htaddr::parse_addr("//tools:runner").expect("addr")
}

fn os(bytes: &[u8]) -> OsString {
    OsString::from_vec(bytes.to_vec())
}

/// Its variables sorted, as they come back.
fn command() -> SpecRewrite {
    SpecRewrite {
        program: PathBuf::from(os(b"/bin/\xff")),
        args: vec![os(b""), os(b"--x=\xfe")],
        env: vec![(os(b"A\xff"), os(b"\xfd")), (os(b"TOKEN"), os(b"sup3r"))],
        cwd: PathBuf::from(os(b"/s/\xff")),
    }
}

/// A config with every kind of value that a `runner.json` can hold.
fn config() -> serde_json::Value {
    serde_json::from_str(
        r#"{"b": [null, true, {}], "a": "${read://x:y}", "i": -9223372036854775808,
            "n": 3, "u": 18446744073709551615, "f": 3.0, "z": -0.0, "e": 1e300, "t": 0.1}"#,
    )
    .expect("JSON")
}

fn environment() -> Environment {
    Environment {
        addr: addr(),
        fingerprint: "sha256:0a".to_owned(),
        config: config(),
        visible_dirs: vec!["/h".into(), "/w".into()],
    }
}

fn prepare() -> Prepare {
    Prepare {
        request_id: Some("r".to_owned()),
        environment: environment(),
        command: command(),
        tty: true,
    }
}

fn message() -> pb::RunnerPrepareRequest {
    prepare_to_pb(prepare()).expect("crosses")
}

fn across(p: Prepare) -> Prepare {
    prepare_from_pb(sent(&prepare_to_pb(p).expect("crosses"))).expect("read")
}

fn route(endpoint: ClientEndpoint) -> anyhow::Result<HostRoute> {
    host_route_from_pb(sent(&host_route_to_pb(HostRoute {
        environment: environment(),
        endpoint,
    })?))
}

#[test]
fn a_declaration_crosses_and_what_is_absent_is_the_careful_answer() {
    for (supplies_environment, pins_presented_files) in [(false, true), (true, false)] {
        let declared = Declared {
            supplies_environment,
            pins_presented_files,
        };
        let got = runner_decl_from_pb(sent(&runner_decl_to_pb(declared)));
        assert_eq!(got, declared);
    }
    // An absent field reads as the default of heph's trait.
    struct Silent;
    #[async_trait::async_trait]
    impl ExecRunner for Silent {
        fn name(&self) -> &str {
            "silent"
        }
        async fn prepare(&self, _: &RunnerCtx<'_>, c: SpecRewrite) -> anyhow::Result<SpecRewrite> {
            Ok(c)
        }
    }
    let absent = runner_decl_from_pb(pb::RunnerDecl::default());
    assert_eq!(absent, Declared::of(&Silent));
    let registry = RunnerRegistry::with_builtins();
    let local = Declared::of(registry.get("local").expect("builtin").as_ref());
    assert!(!local.pins_presented_files);
}

#[test]
fn a_prepare_comes_back_as_it_was_sent() {
    let got = across(prepare());
    assert_eq!(got, prepare());
    assert_eq!(got.environment.addr.format(), "//tools:runner");
    // Compared as text too, because -0.0 equals 0.0.
    assert_eq!(
        got.environment.config.to_string(),
        r#"{"a":"${read://x:y}","b":[null,true,{}],"e":1e+300,"f":3.0,"i":-9223372036854775808,"n":3,"t":0.1,"u":18446744073709551615,"z":-0.0}"#
    );

    let reply = prepare_reply_to_pb(command()).expect("crosses");
    let got = prepare_reply_from_pb(sent(&reply)).expect("read");
    assert_eq!(got, command());
}

#[test]
fn an_environment_is_what_heph_tells_a_runner() {
    let ctoken = hcore::hasync::StdCancellationToken::new();
    let config = config();
    let ctx = RunnerCtx {
        addr: "//tools:runner",
        fingerprint: "sha256:0a",
        config: &config,
        visible_dirs: &["/h".into(), "/w".into()],
        request_id: Some("r"),
        ctoken: &ctoken,
        tty: true,
    };
    assert_eq!(Environment::of(&ctx).expect("reads"), environment());
    let nowhere = Environment::of(&RunnerCtx { addr: "", ..ctx });
    let why = nowhere.expect_err("no address").to_string();
    assert_eq!(why, "the address of the runner \"\"");
}

/// heph drops these variables without an error, so it must not drop any other:
/// nobody would see that one is lost.
#[test]
fn only_what_no_process_can_be_given_is_dropped() {
    let var = |key: &str| (OsString::from(key), OsString::from("v"));
    let mut env = ["", "=a", "a=b", "a\0b", "BASH_FUNC_x%%", "é", "A"]
        .map(var)
        .to_vec();
    super::drop_unnameable(&mut env);
    assert_eq!(env, ["BASH_FUNC_x%%", "é", "A"].map(var));
    super::super::each(env, "env", super::env_var_to_pb)
        .map(|_: Vec<_>| ())
        .expect("crosses");
}

/// A consumer's key covers the bytes of the `runner.json`. Of the fields that
/// cross, that file holds only `fingerprint` and `config`.
#[test]
fn the_fingerprint_crosses_to_the_byte_and_nothing_else_changes_it() {
    let file = |e: &Environment| {
        serde_json::to_vec(&RunnerConfig {
            version: 1,
            fingerprint: e.fingerprint.clone(),
            runner: "container".to_owned(),
            config: e.config.clone(),
            failure_hint: String::new(),
        })
        .expect("writes")
    };
    for fingerprint in ["f", " F\t", "é\u{301}\0\u{feff}", "e\u{301}", "//a:b", "3"] {
        let mut base = prepare();
        base.environment.fingerprint = fingerprint.to_owned();
        let of_key = file(&base.environment);
        let variants: [fn(&mut Prepare); 6] = [
            |_| {},
            |p| p.request_id = None,
            |p| p.environment.addr = hmodel::htaddr::parse_addr("//o:r@k=v").expect("addr"),
            |p| p.environment.visible_dirs = vec!["/elsewhere".into()],
            |p| p.command.env = vec![(os(b"PATH"), os(b"/bin"))],
            |p| p.tty = false,
        ];
        for change in variants {
            let mut p = base.clone();
            change(&mut p);
            let got = across(p);
            assert_eq!(
                got.environment.fingerprint.as_bytes(),
                fingerprint.as_bytes()
            );
            assert_eq!(file(&got.environment), of_key);
        }
        let asked = HostRoute {
            environment: base.environment,
            endpoint: ClientEndpoint::Loopback("127.0.0.1:1".parse().expect("addr")),
        };
        let m = host_route_to_pb(asked).expect("crosses");
        let got = host_route_from_pb(sent(&m)).expect("read");
        assert_eq!(file(&got.environment), of_key);
    }
}

#[test]
fn a_number_of_a_config_is_in_the_arm_it_fits() {
    use pb::value::Kind;
    let kind = |json: &str| {
        let json = serde_json::from_str(json).expect("JSON");
        config_to_pb(&json).expect("crosses").kind.expect("kind")
    };
    assert!(matches!(kind("3"), Kind::IntVal(3)));
    assert!(matches!(kind("9223372036854775808"), Kind::UintVal(_)));
    assert!(matches!(kind("3.0"), Kind::FloatVal(_)));
    // A `runner.json` without a `config` has null.
    assert!(matches!(kind("null"), Kind::NullVal(_)));

    let mut m = message();
    m.config = pb::Value {
        kind: Some(Kind::FloatVal(f64::NAN)),
        ..Default::default()
    }
    .into();
    refused(
        prepare_from_pb(sent(&m)),
        "RunnerPrepareRequest.config: NaN has no JSON form",
    );
}

/// heph's own type can hold both, and two readers could then pick different
/// ones. So only one crosses.
#[test]
fn the_later_of_two_variables_with_one_key_holds() {
    let mut twice = command();
    twice.env = vec![
        (os(b"B"), os(b"1")),
        (os(b"A"), os(b"2")),
        (os(b"B"), os(b"3")),
    ];
    let holds = vec![(os(b"A"), os(b"2")), (os(b"B"), os(b"3"))];
    let m = command_to_pb(twice.clone()).expect("crosses");
    assert_eq!(m.env.len(), 2);
    assert_eq!(command_from_pb(sent(&m)).expect("read").env, holds);

    let mut m = command_to_pb(command()).expect("crosses");
    m.env = each(twice.env, "Command.env", env_var_to_pb).expect("crosses");
    assert_eq!(command_from_pb(sent(&m)).expect("read").env, holds);
}

#[test]
fn visible_dirs_cross_sorted_by_their_bytes() {
    let mut p = prepare();
    // Sorted by bytes. Sorted by path components, "/a/b" would come first.
    p.environment.visible_dirs = ["/a/b", "/a-b", "/a/b"].map(PathBuf::from).to_vec();
    let want = ["/a-b", "/a/b"].map(PathBuf::from).to_vec();
    assert_eq!(across(p).environment.visible_dirs, want);

    for (dirs, says) in [
        (
            ["/b", "/a"],
            r#"RunnerPrepareRequest.visible_dirs has "/a" after "/b", and they are sorted and each there once"#,
        ),
        (
            ["/a", "/a"],
            r#"RunnerPrepareRequest.visible_dirs has "/a" after "/a", and they are sorted and each there once"#,
        ),
        (
            ["/a", "b"],
            r#"RunnerPrepareRequest.visible_dirs[1]: RunnerPrepareRequest.visible_dirs is "b", which is no absolute path"#,
        ),
    ] {
        let mut m = message();
        m.visible_dirs = dirs.map(str::to_owned).to_vec();
        refused(prepare_from_pb(sent(&m)), says);
    }
}

#[test]
fn a_prepare_that_breaks_a_rule_is_refused() {
    type Break = fn(&mut pb::RunnerPrepareRequest);
    let cases: [(Break, &str); 9] = [
        (
            |m| m.addr = None.into(),
            "RunnerPrepareRequest.addr is missing",
        ),
        (
            |m| m.fingerprint = None,
            "RunnerPrepareRequest.fingerprint is missing",
        ),
        (
            |m| m.fingerprint = Some(String::new()),
            "RunnerPrepareRequest.fingerprint is empty",
        ),
        (
            |m| m.config = None.into(),
            "RunnerPrepareRequest.config is missing",
        ),
        (
            |m| m.command = None.into(),
            "RunnerPrepareRequest.command is missing",
        ),
        (|m| m.tty = None, "RunnerPrepareRequest.tty is missing"),
        (
            |m| m.command.get_or_insert_default().program = Some(vec![]),
            "RunnerPrepareRequest.command: Command.program is empty",
        ),
        (
            |m| m.command.get_or_insert_default().cwd = Some(b"x".to_vec()),
            r#"RunnerPrepareRequest.command: Command.cwd is "x", which is no absolute path"#,
        ),
        (
            |m| m.command.get_or_insert_default().env = vec![pb::EnvVar::default()],
            "RunnerPrepareRequest.command: Command.env[0]: EnvVar.key is missing",
        ),
    ];
    for (break_it, says) in cases {
        let mut m = message();
        break_it(&mut m);
        refused(prepare_from_pb(sent(&m)), says);
    }

    // The sender's side of the rules that heph's types don't hold.
    let mut p = prepare();
    p.environment.fingerprint.clear();
    refused(
        prepare_to_pb(p),
        "RunnerPrepareRequest.fingerprint is empty",
    );
    let mut c = command();
    c.cwd = PathBuf::new();
    refused(
        prepare_reply_to_pb(c),
        r#"RunnerPrepareReply.command: Command.cwd is "", which is no absolute path"#,
    );
}

#[test]
fn a_route_is_asked_and_answered() {
    for endpoint in [
        ClientEndpoint::Loopback("127.0.0.1:65535".parse().expect("addr")),
        ClientEndpoint::HelperSocket {
            path: PathBuf::from(os(b"/run/\xff.sock")),
            command: "/opt/heph".into(),
        },
    ] {
        let got = route(endpoint.clone()).expect("crosses");
        assert_eq!(got.endpoint, endpoint);
        assert_eq!(got.environment, environment());
    }
    for answer in [
        ClientRoute::Direct,
        ClientRoute::unreachable("the container has a network of its own"),
    ] {
        let m = host_route_reply_to_pb(answer.clone()).expect("crosses");
        let got = host_route_reply_from_pb(sent(&m)).expect("read");
        assert_eq!(got, answer);
    }
}

#[test]
fn a_route_that_breaks_a_rule_is_refused() {
    for (at, says) in [
        ("[::1]:80", "Loopback.ip is ::1, and it is 127.0.0.1"),
        (
            "127.0.0.2:80",
            "Loopback.ip is 127.0.0.2, and it is 127.0.0.1",
        ),
        ("127.0.0.1:0", "Loopback.port is 0"),
    ] {
        refused(
            route(ClientEndpoint::Loopback(at.parse().expect("addr"))),
            &format!("HostRouteRequest.endpoint: {says}"),
        );
    }
    refused(
        route(ClientEndpoint::HelperSocket {
            path: "/s".into(),
            command: "heph".into(),
        }),
        r#"HostRouteRequest.endpoint: HelperSocket.command is "heph", which is no absolute path"#,
    );

    let loopback = |ip: &str, port| pb::Loopback {
        ip: Some(ip.to_owned()),
        port: Some(port),
        ..Default::default()
    };
    for (l, says) in [
        (
            loopback("::1", 1),
            r#"Loopback.ip is "::1", and it is 127.0.0.1"#,
        ),
        (
            loopback("127.0.0.1", 0),
            "Loopback.port is 0, and it is from 1 to 65535",
        ),
        (
            loopback("127.0.0.1", 65536),
            "Loopback.port is 65536, and it is from 1 to 65535",
        ),
        (pb::Loopback::default(), "Loopback.ip is missing"),
    ] {
        refused(loopback_from_pb(sent(&l)), says);
    }
    refused(
        endpoint_from_pb(pb::HostEndpoint::default()),
        "HostEndpoint.kind is missing",
    );

    // heph treats a failed call as "unreachable".
    refused(
        host_route_reply_from_pb(pb::HostRouteReply::default()),
        "HostRouteReply.route is missing",
    );
    let silent = host_route_reply_to_pb(ClientRoute::unreachable("")).expect("goes out");
    let silent = host_route_reply_from_pb(sent(&silent)).expect("a runner may give no reason");
    assert_eq!(silent, ClientRoute::unreachable(""));
}

#[test]
fn which_environment_to_start_crosses() {
    let asked = || start_to_pb(environment()).expect("crosses");
    assert_eq!(start_from_pb(sent(&asked())).expect("read"), environment());

    let unnamed = Environment {
        fingerprint: String::new(),
        ..environment()
    };
    let empty = "RunnerStartRequest.fingerprint is empty";
    refused(start_to_pb(unnamed), empty);
    refused(
        start_from_pb(pb::RunnerStartRequest::default()),
        "RunnerStartRequest.addr is missing",
    );
    let mut asks = asked();
    asks.fingerprint = Some(String::new());
    refused(start_from_pb(asks), empty);
    let mut asks = asked();
    asks.config = Default::default();
    refused(start_from_pb(asks), "RunnerStartRequest.config is missing");
}

#[test]
fn on_which_machine_a_runner_is_comes_back() {
    let asked = network_to_pb(environment()).expect("crosses");
    assert_eq!(network_from_pb(sent(&asked)).expect("read"), environment());
    for answer in [
        Network::this_machine(Vec::new()),
        Network::this_machine(b"\xffcas".to_vec()),
        Network::OtherMachine,
        Network::unknown("the daemon does not answer"),
    ] {
        let m = network_reply_to_pb(answer.clone()).expect("crosses");
        assert_eq!(network_reply_from_pb(sent(&m)).expect("read"), answer);
    }
}

/// A newer plugin could mean another machine with a part that this heph does not
/// know. Its targets must not get this machine's CAs then.
#[test]
fn an_answer_that_heph_does_not_know_is_never_this_machine() {
    let unknown = Network::unknown("its answer is one that this heph does not know");
    // Nothing; an arm with the number 4; `this_machine`, with a field 2 in it; and `this_machine`
    // beside a field 5.
    for bytes in [
        &[][..],
        &[0x22, 0x00],
        &[0x0a, 0x02, 0x10, 0x01],
        &[0x0a, 0x00, 0x28, 0x01],
    ] {
        let reply = <pb::RunnerNetworkReply as buffa::Message>::decode_from_slice(bytes);
        let got = network_reply_from_pb(reply.expect("a message")).expect("read");
        assert_eq!(got, unknown, "{bytes:?}");
    }
    let silent = network_reply_to_pb(Network::unknown("")).expect("crosses");
    assert_eq!(
        network_reply_from_pb(sent(&silent)).expect("read"),
        Network::unknown("it gives no reason")
    );
}

#[test]
fn an_answer_with_too_many_cas_or_with_variables_is_refused() {
    let says = "ThisMachine.cas has 8388609 bytes, and at most 8388608 are allowed";
    let large = vec![0; RUNNER_CAS_MAX_BYTES + 1];
    refused(
        network_reply_to_pb(Network::this_machine(large.clone())),
        says,
    );
    let mut hostile = network_reply_to_pb(Network::this_machine(Vec::new())).expect("crosses");
    if let Some(pb::runner_network_reply::Network::ThisMachine(this)) = &mut hostile.network {
        this.cas = Some(large);
    }
    refused(network_reply_from_pb(hostile), says);
    let variables = Network::ThisMachine {
        env: vec![(os(b"SSL_CERT_FILE"), os(b"/ca.pem"))],
        cas: Vec::new(),
    };
    refused(
        network_reply_to_pb(variables),
        "a plugin's runner answers with CA certificates, and not with variables",
    );
}

#[test]
fn a_run_asks_for_its_runner_by_the_input_that_stands_for_it() {
    let want = PrepareExec {
        runner_origin_id: "runner".to_owned(),
        command: command(),
        tty: false,
        path_suffix: Vec::new(),
        path_fallback: None,
    };
    // An absent fallback differs from an empty one. The suffix and the fallback
    // need not be UTF-8.
    let raw = || OsString::from_vec(b"/a:/\xff".to_vec());
    for (path_suffix, path_fallback) in [
        (vec![], None),
        (vec![], Some(OsString::new())),
        (vec!["/b".into(), "".into(), raw()], Some(raw())),
    ] {
        let want = PrepareExec {
            path_suffix,
            path_fallback,
            ..want.clone()
        };
        let m = prepare_exec_to_pb(want.clone()).expect("crosses");
        assert_eq!(prepare_exec_from_pb(sent(&m)).expect("read"), want);
    }
    let m = prepare_exec_reply_to_pb(command()).expect("crosses");
    let got = prepare_exec_reply_from_pb(sent(&m)).expect("read");
    assert_eq!(got, command());

    refused(
        prepare_exec_to_pb(PrepareExec {
            runner_origin_id: String::new(),
            ..want
        }),
        "PrepareExecRequest.runner_origin_id is empty",
    );
    refused(
        prepare_exec_reply_from_pb(pb::PrepareExecReply::default()),
        "PrepareExecReply.command is missing",
    );
}

#[test]
fn no_secret_is_in_debug_output() {
    let exec = PrepareExec {
        runner_origin_id: "runner".to_owned(),
        command: command(),
        tty: false,
        path_suffix: Vec::new(),
        path_fallback: None,
    };
    for shown in [
        format!("{:?}", prepare()),
        format!("{:?}", message()),
        format!("{exec:?}"),
        format!("{:?}", prepare_exec_to_pb(exec).expect("crosses")),
    ] {
        assert!(!shown.contains("sup3r"), "{shown}");
        // The same bytes, as the `Debug` of a generated message would print them.
        assert!(!shown.contains("115, 117, 112, 51, 114"), "{shown}");
    }
}
