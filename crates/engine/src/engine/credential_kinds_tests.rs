//! The parse-time kind check (I14), table T-K: each source's yield, known
//! from its declaration, against what every presenter call of its
//! presentation reads.
//!
//! The rows here present through `auth`'s own template. The rows that present
//! through a vendor plugin's presenter (a cloud, a forge, a registry) are
//! `vendor_kind_matching` in `crates/e2e/tests/e2e/credential_kinds.rs`.

use super::keys_golden::{call, list, map, s};
use super::*;
use crate::engine::cache_test_support::addr;
use hcore::htvalue::Value;

/// An engine with only the builtin plugins.
fn test_engine() -> (Engine, tempfile::TempDir) {
    let dir = tempfile::tempdir().expect("tempdir");
    let _rt = crate::engine::test_rt_enter();
    let engine = Engine::new(crate::engine::Config {
        parallelism: None,
        ..crate::engine::Config::for_tests(dir.path())
    })
    .expect("engine");
    (engine, dir)
}

/// What the check said about one declaration.
#[derive(Debug)]
enum Verdict {
    Accepted,
    /// Refused: the failing source's 1-based index, its label, and the
    /// fields it lacks.
    Refused(usize, &'static str, Vec<&'static str>),
}

/// `heph.auth.exec(["sh"], fields = {field: field, …})`.
fn exec_fields(fields: &[&str]) -> Value {
    let fields: Vec<(&str, Value)> = fields.iter().map(|f| (*f, s(f))).collect();
    call("exec", vec![list(&["sh"])], &[("fields", map(&fields))])
}

fn env_present(tmpl: &str) -> Value {
    map(&[("env", map(&[("T", s(tmpl))]))])
}

fn check(engine: &Engine, sources: Vec<Value>, present: Value) -> anyhow::Result<()> {
    let spec = hplugin::provider::TargetSpec {
        addr: addr("c"),
        driver: DRIVER_NAME.to_string(),
        config: [
            ("sources".to_string(), Value::List(sources)),
            ("present".to_string(), present),
        ]
        .into_iter()
        .collect(),
        ..Default::default()
    };
    let def = parse_declaration(&spec).expect("the declaration parses");
    hcore::blocking::block_on(engine.check_declared_kinds(&spec.addr, &def))
}

/// T-K, every row the parse-time check answers through the template.
#[test]
fn kind_matching() {
    use Verdict::{Accepted, Refused};
    let (engine, _dir) = test_engine();
    let rows: Vec<(&str, Vec<Value>, Value, Verdict)> = vec![
        (
            "${Token} against token",
            vec![exec_fields(&["token"])],
            env_present("${Token}"),
            Refused(1, "exec(sh)", vec!["Token"]),
        ),
        (
            "a target source",
            vec![s("//auth:minted")],
            env_present("${nope}"),
            Accepted,
        ),
        (
            "two sources, the second does not fit",
            vec![
                exec_fields(&["token"]),
                call("env", vec![list(&["PASSWORD"])], &[]),
            ],
            env_present("${token}"),
            Refused(2, "env(PASSWORD)", vec!["token"]),
        ),
        (
            "a non-ASCII field name",
            vec![exec_fields(&["tokén"])],
            env_present("${token}"),
            Refused(1, "exec(sh)", vec!["token"]),
        ),
        (
            "a field name holding a control byte",
            vec![exec_fields(&["tok\u{1}en"])],
            env_present("${token}"),
            Refused(1, "exec(sh)", vec!["token"]),
        ),
        // D4: a declared kind, checked by name.
        (
            "a raw exec declared bearer, to ${token}",
            vec![call("exec", vec![list(&["sh"])], &[("kind", s("bearer"))])],
            env_present("${token}"),
            Accepted,
        ),
        (
            "the same raw exec undeclared, to ${token}",
            vec![call("exec", vec![list(&["sh"])], &[])],
            env_present("${token}"),
            Refused(1, "exec(sh)", vec!["token"]),
        ),
    ];
    for (row, sources, present, want) in rows {
        let got = check(&engine, sources, present);
        match (want, got) {
            (Accepted, Ok(())) => {}
            (Refused(index, label, missing), Err(e)) => {
                let k = e
                    .downcast_ref::<KindMismatch>()
                    .unwrap_or_else(|| panic!("{row}: not a KindMismatch: {e:#}"));
                assert_eq!((k.index, k.label.as_str()), (index, label), "{row}");
                assert_eq!(
                    k.missing
                        .iter()
                        .map(|a| a.name.as_str())
                        .collect::<Vec<_>>(),
                    missing,
                    "{row}"
                );
                assert_eq!(k.credential, "//pkg:c", "{row}");
                let text = e.to_string();
                assert!(
                    text.contains(&format!("source {index} ({label})")),
                    "{row}: {text}"
                );
            }
            (want, got) => panic!("{row}: wanted {want:?}, got {got:?}"),
        }
    }
}
