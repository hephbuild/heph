//! A function, a call and its outcome come back as they were sent, and what breaks a rule is refused.

use super::super::testing::{refused, sent};
use super::*;
use hcore::htvalue::signature::ParamType;
use hplugin::provider::{Approval, AttachDecl, EndpointDecl};
use std::collections::{BTreeMap, HashMap};

fn text(s: &str) -> Value {
    Value::String(s.to_owned())
}

fn signature() -> FnSignature {
    FnSignature {
        positional: vec![
            Param::required("a", ParamType::String),
            Param::optional("b", ParamType::list(ParamType::Int), Value::Null()),
        ],
        named: vec![
            Param::optional("z", ParamType::Bool, Value::Bool(false)),
            Param::required("a", ParamType::map(ParamType::String)),
        ],
        variadic: Some(Param::required("rest", ParamType::Float)),
        returns: ParamType::Null,
    }
}

fn bare_target() -> DeclaredTarget {
    DeclaredTarget {
        name: "bare".to_owned(),
        ..Default::default()
    }
}

fn target() -> DeclaredTarget {
    DeclaredTarget {
        name: "t".to_owned(),
        driver: "exec".to_owned(),
        labels: vec!["b".to_owned(), "a".to_owned(), "b".to_owned()],
        transitive: Value::Map(HashMap::from([("deps".to_owned(), text(":x"))])),
        approval: Approval {
            required: true,
            notice: vec!["plan".to_owned()],
        },
        config: HashMap::from([
            ("run".to_owned(), text("${read://:x}")),
            ("n".to_owned(), Value::Uint(3)),
        ]),
        doc: Some(" raw\n".to_owned()),
        params: vec![
            ("z".to_owned(), None),
            ("a".to_owned(), Some(String::new())),
        ],
        attach: vec![AttachDecl {
            files: vec!["*.go".to_owned()],
            line: Some(3),
            pattern: Some("x".to_owned()),
            bind: BTreeMap::from([("a".to_owned(), "$1".to_owned())]),
        }],
        endpoints: vec![EndpointDecl {
            name: "dbg".to_owned(),
            protocol: "dap".to_owned(),
            port: 4000,
            program: Some(":x".to_owned()),
        }],
    }
}

fn outcome() -> FnOutcome {
    let state = |provider: &str, args| DeclaredState {
        provider: provider.to_owned(),
        args,
    };
    FnOutcome::from_parts(
        Value::List(vec![text("//p:t"), Value::Null()]),
        vec![target(), bare_target()],
        vec![
            state("go", HashMap::from([("x".to_owned(), Value::Int(-1))])),
            state("empty", HashMap::new()),
        ],
    )
}

fn call() -> Call {
    Call {
        request_id: Some("r".to_owned()),
        package: PkgBuf::from("p/q"),
        args: FnArgs {
            positional: vec![Value::Int(1), Value::Null()],
            named: HashMap::from([
                ("k".to_owned(), text("v")),
                (String::new(), Value::List(vec![])),
            ]),
        },
    }
}

/// Everything of a signature: [`FnSignature`] can't be compared.
fn shown(s: &FnSignature) -> String {
    format!("{s:?}")
}

#[track_caller]
fn same_outcome(a: FnOutcome, b: FnOutcome) {
    let ((value, targets, states), b) = (a.into_parts(), b.into_parts());
    assert!(value.same(&b.0), "{value:?} {:?}", b.0);
    assert_eq!((targets, states), (b.1, b.2));
}

#[track_caller]
fn same_call(a: &Call, b: &Call) {
    assert_eq!(a.request_id, b.request_id);
    assert_eq!(a.package, b.package);
    assert_eq!(a.args.positional, b.args.positional);
    assert_eq!(a.args.named, b.args.named);
}

#[test]
fn a_function_crosses() {
    for doc in ["", "Says *how*."] {
        let m = sent(&function_decl_to_pb(&signature(), doc).expect("out"));
        assert_eq!(m.doc.is_some(), !doc.is_empty());
        let (back, back_doc) = function_decl_from_pb(m).expect("back");
        assert_eq!((shown(&back), &*back_doc), (shown(&signature()), doc));
    }
}

/// The names of a signature live as long as the process, so a plugin that is
/// loaded again must not add to them.
#[test]
fn a_name_is_kept_once() {
    let read = || {
        let m = fn_signature_to_pb(&signature()).expect("out");
        fn_signature_from_pb(m).expect("back")
    };
    let (one, other) = (read(), read());
    let names = |s: &FnSignature| {
        let all = s.positional.iter().chain(&s.named).chain(&s.variadic);
        all.map(|p| p.name.as_ptr()).collect::<Vec<_>>()
    };
    assert_eq!(names(&one), names(&other));
}

#[test]
fn a_signature_that_breaks_a_rule_is_refused() {
    let changed = |f: fn(&mut FnSignature)| {
        let mut s = signature();
        f(&mut s);
        fn_signature_to_pb(&s)
    };
    let received = |f: fn(&mut pb::FnSignature)| {
        let mut m = fn_signature_to_pb(&signature()).expect("out");
        f(&mut m);
        fn_signature_from_pb(sent(&m))
    };
    let twice = "FnSignature.named has \"z\" twice";
    refused(
        changed(|s| s.named.push(Param::required("z", ParamType::Any))),
        twice,
    );
    refused(
        received(|m| m.named.extend(m.named.first().cloned())),
        twice,
    );
    refused(
        changed(|s| s.variadic = Some(Param::optional("r", ParamType::Any, Value::Null()))),
        VARIADIC_DEFAULT,
    );
    refused(
        received(|m| m.variadic = m.named.first().cloned().into()),
        VARIADIC_DEFAULT,
    );
    refused(
        received(|m| m.returns = Default::default()),
        "FnSignature.returns is missing",
    );
    refused(
        received(|m| m.positional.iter_mut().for_each(|p| p.name = None)),
        "FnSignature.positional[0]: Param.name is missing",
    );
    refused(
        received(|m| m.named.iter_mut().for_each(|p| p.ty = Default::default())),
        "FnSignature.named[0]: z: Param.ty is missing",
    );
    refused(
        function_decl_from_pb(pb::FunctionDecl::default()),
        "FunctionDecl.signature is missing",
    );
}

#[test]
fn a_call_crosses() {
    let root = Call {
        request_id: None,
        package: PkgBuf::from(""),
        args: FnArgs::default(),
    };
    for make in [call, || Call {
        request_id: None,
        package: PkgBuf::from(""),
        args: FnArgs::default(),
    }] {
        let back = call_from_pb(sent(&call_to_pb(make()).expect("out"))).expect("back");
        same_call(&back, &make());
        let other = CallOther {
            plugin: "fs".to_owned(),
            function: "glob".to_owned(),
            call: make(),
        };
        let back = call_other_from_pb(sent(&call_other_to_pb(other).expect("out"))).expect("back");
        assert_eq!((&*back.plugin, &*back.function), ("fs", "glob"));
        same_call(&back.call, &make());
    }
    let m = call_to_pb(root).expect("out");
    assert_eq!(m.package.as_deref(), Some(""), "the root package is said");
}

#[test]
fn a_call_without_a_part_is_refused() {
    refused(
        call_from_pb(pb::CallRequest::default()),
        "CallRequest.package is missing",
    );
    refused(
        call_from_pb(pb::CallRequest {
            package: Some("../b".to_owned()),
            ..Default::default()
        }),
        "CallRequest.package is \"../b\", and it is relative and stays in the workspace",
    );
    refused(
        call_from_pb(pb::CallRequest {
            package: Some(String::new()),
            positional: vec![pb::Value::default()],
            ..Default::default()
        }),
        "CallRequest.positional[0]: Value.kind is missing",
    );
    let other = |plugin: Option<&str>| {
        call_other_from_pb(pb::CallFunctionRequest {
            plugin: plugin.map(str::to_owned),
            package: Some(String::new()),
            ..Default::default()
        })
    };
    refused(other(None), "CallFunctionRequest.plugin is missing");
    refused(other(Some("p")), "CallFunctionRequest.function is missing");
}

#[test]
fn an_outcome_crosses() {
    let back = outcome_from_pb(sent(&outcome_to_pb(outcome()).expect("out")));
    same_outcome(back.expect("back"), outcome());
    let back = outcome_of_other_from_pb(sent(&outcome_of_other_to_pb(outcome()).expect("out")));
    same_outcome(back.expect("back"), outcome());

    let m = outcome_to_pb(outcome()).expect("out");
    let [_, bare] = &*m.targets else {
        panic!("two targets")
    };
    let said_nothing = pb::DeclaredTarget {
        name: Some("bare".to_owned()),
        ..Default::default()
    };
    assert_eq!(*bare, said_nothing);
}

#[test]
fn an_outcome_that_breaks_a_rule_is_refused() {
    let received = |f: fn(&mut pb::CallReply)| {
        let mut m = outcome_to_pb(outcome()).expect("out");
        f(&mut m);
        outcome_from_pb(sent(&m))
    };
    refused(
        received(|m| m.value = Default::default()),
        "CallReply.value is missing",
    );
    refused(
        received(|m| m.targets.iter_mut().for_each(|t| t.name = None)),
        "CallReply.targets[0]: DeclaredTarget.name is missing",
    );
    refused(
        received(|m| {
            m.targets
                .iter_mut()
                .for_each(|t| t.driver = Some(String::new()));
        }),
        "CallReply.targets[0]: t: DeclaredTarget.driver is empty",
    );
    refused(
        received(|m| m.states.iter_mut().for_each(|s| s.provider = None)),
        "CallReply.states[0]: DeclaredState.provider is missing",
    );
    // Null is what an absent one is.
    let null = received(|m| {
        for t in &mut m.targets {
            t.transitive = value_to_pb(&Value::Null(), NONE).expect("null").into();
        }
    });
    let transitive = |t: &DeclaredTarget| t.transitive.same(&Value::Null());
    assert!(null.expect("back").targets().iter().all(transitive));
}
