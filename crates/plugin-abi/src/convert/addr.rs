//! Addresses, and the matchers that select targets by them (`common.proto`).
//!
//! heph's [`Addr`] takes any text, and what a plugin puts into one becomes a
//! directory of heph's cache. So heph holds what a provider or a driver
//! declares to [`check_addr`].
//!
//! The conversions themselves refuse only what no address can be. A user may
//! type `//a:b/c`, which no target can be called, and a provider answers "not
//! found". A later heph may also accept addresses that this one does not. A
//! built plugin that refused them could never be asked about them.

use super::{check_inside, check_relative, each, from_msg, required};
use crate::protocol::pb;
use anyhow::{Context as _, bail};
use hmodel::htaddr::{Addr, check_arg_key, check_name};
use hmodel::htmatcher::Matcher;
use hmodel::htpkg::PkgBuf;
use hplugin::driver::TargetAddr;
use std::collections::BTreeMap;

pub fn addr_to_pb(a: &Addr) -> anyhow::Result<pb::Addr> {
    let hmodel::htaddr::AddrInner {
        package,
        name,
        args,
    } = &**a;
    let package = package_to_pb(package, "Addr.package")?;
    check_name_and_args(name, args)?;
    Ok(pb::Addr {
        package: Some(package),
        name: Some(name.clone()),
        args: args.clone(),
        __buffa_unknown_fields: Default::default(),
    })
}

pub fn addr_from_pb(a: pb::Addr) -> anyhow::Result<Addr> {
    let pb::Addr {
        package,
        name,
        args,
        __buffa_unknown_fields: _,
    } = a;
    let package = package_from_pb(required(package, "Addr.package")?, "Addr.package")?;
    let name = required(name, "Addr.name")?;
    check_name_and_args(&name, &args)?;
    Ok(Addr::new(package, name, args))
}

fn check_name_and_args(name: &str, args: &BTreeMap<String, String>) -> anyhow::Result<()> {
    if name.is_empty() {
        bail!("Addr.name is empty");
    }
    if args.contains_key("") {
        bail!("Addr.args has an empty key");
    }
    Ok(())
}

/// heph's rule for an address that a plugin declares or depends on: one that
/// can be written down, but for what [`package_from_pb`] says.
pub fn check_addr(a: &Addr) -> anyhow::Result<()> {
    check_package(&a.package, "Addr.package")?;
    check_name(&a.name).context("Addr.name")?;
    a.args
        .keys()
        .try_for_each(|key| check_arg_key(key))
        .context("Addr.args")
}

/// heph's rule for a package that a plugin found: another spelling of its path
/// would be another package.
pub fn check_package(package: &PkgBuf, field: &'static str) -> anyhow::Result<()> {
    match package.as_str() {
        "" => Ok(()),
        package => check_relative(package, field),
    }
}

/// A package as every message has one: relative to the workspace root and
/// without slashes at either end. Empty is the root package.
///
/// One with a `:` or a space passes, though no address that is written down
/// can name it: heph finds such a directory, lists its targets, and runs those
/// that a query selects.
pub fn package_from_pb(package: String, field: &'static str) -> anyhow::Result<PkgBuf> {
    check_inside(package.as_bytes(), field)?;
    Ok(PkgBuf::from(package))
}

pub fn package_to_pb(package: &PkgBuf, field: &'static str) -> anyhow::Result<String> {
    check_inside(package.as_str().as_bytes(), field)?;
    Ok(package.as_str().to_owned())
}

pub fn target_addr_to_pb(t: &TargetAddr) -> anyhow::Result<pb::TargetAddr> {
    take_apart!(let TargetAddr {
        r#ref,
        output,
        filters,
    } = t);
    Ok(pb::TargetAddr {
        r#ref: addr_to_pb(r#ref).context("TargetAddr.ref")?.into(),
        output: output.clone(),
        filters: filters.clone(),
        __buffa_unknown_fields: Default::default(),
    })
}

/// An output that is there and empty is the unnamed group, not "all of them".
pub fn target_addr_from_pb(t: pb::TargetAddr) -> anyhow::Result<TargetAddr> {
    let pb::TargetAddr {
        r#ref,
        output,
        filters,
        __buffa_unknown_fields: _,
    } = t;
    Ok(made!(TargetAddr::default() {
        r#ref: from_msg(r#ref, "TargetAddr.ref", addr_from_pb)?,
        output,
        filters,
    }))
}

pub fn matcher_to_pb(m: &Matcher) -> anyhow::Result<pb::Matcher> {
    use pb::matcher::Kind;
    let list = |ms: &[Matcher]| {
        anyhow::Ok(Box::new(pb::MatcherList {
            matchers: each(ms, "MatcherList.matchers", matcher_to_pb)?,
            __buffa_unknown_fields: Default::default(),
        }))
    };
    let kind = match m {
        Matcher::Addr(a) => Kind::Addr(Box::new(addr_to_pb(a).context("Matcher.addr")?)),
        Matcher::Label(l) => Kind::Label(l.clone()),
        Matcher::Driver(d) => Kind::Driver(d.clone()),
        Matcher::Package(p) => Kind::Package(package_to_pb(p, "Matcher.package")?),
        Matcher::PackagePrefix(p) => {
            Kind::PackagePrefix(package_to_pb(p, "Matcher.package_prefix")?)
        }
        Matcher::TreeOutputTo(p) => Kind::TreeOutputTo(package_to_pb(p, "Matcher.tree_output_to")?),
        // The protocol has no arm for it. A plugin that needs it names a query
        // target, whose expression heph itself reads.
        Matcher::Codegen(kind) => anyhow::bail!(
            "a plugin cannot query by codegen kind; to depend on what matches, depend on \
             `//@heph/query:query@expr=\"codegen({kind})\"`, with the rest of the query in `expr` too"
        ),
        Matcher::Or(ms) => Kind::Or(list(ms)?),
        Matcher::And(ms) => Kind::And(list(ms)?),
        Matcher::Not(inner) => Kind::Not(Box::new(matcher_to_pb(inner)?)),
        #[cfg(not(feature = "in-tree"))]
        _ => anyhow::bail!("a matcher of a kind that this plugin does not know"),
    };
    Ok(pb::Matcher {
        kind: Some(kind),
        __buffa_unknown_fields: Default::default(),
    })
}

pub fn matcher_from_pb(m: pb::Matcher) -> anyhow::Result<Matcher> {
    use pb::matcher::Kind;
    let list = |l: Box<pb::MatcherList>| {
        let pb::MatcherList {
            matchers,
            __buffa_unknown_fields: _,
        } = *l;
        each(matchers, "MatcherList.matchers", matcher_from_pb)
    };
    let pb::Matcher {
        kind,
        __buffa_unknown_fields: _,
    } = m;
    Ok(match required(kind, "Matcher.kind")? {
        Kind::Addr(a) => Matcher::Addr(addr_from_pb(*a).context("Matcher.addr")?),
        Kind::Label(l) => Matcher::Label(l),
        Kind::Driver(d) => Matcher::Driver(d),
        Kind::Package(p) => Matcher::Package(package_from_pb(p, "Matcher.package")?),
        Kind::PackagePrefix(p) => {
            Matcher::PackagePrefix(package_from_pb(p, "Matcher.package_prefix")?)
        }
        Kind::TreeOutputTo(p) => {
            Matcher::TreeOutputTo(package_from_pb(p, "Matcher.tree_output_to")?)
        }
        Kind::Or(l) => Matcher::Or(list(l)?),
        Kind::And(l) => Matcher::And(list(l)?),
        Kind::Not(inner) => Matcher::Not(Box::new(matcher_from_pb(*inner)?)),
    })
}

#[cfg(test)]
pub(super) mod tests {
    use super::super::testing::{refused, sent};
    use super::*;

    pub fn addr(package: &str, name: &str, args: &[(&str, &str)]) -> Addr {
        let args = args.iter().map(|(k, v)| (k.to_string(), v.to_string()));
        Addr::new(PkgBuf::from(package), name.to_owned(), args.collect())
    }

    pub fn rich_addr() -> Addr {
        addr(
            "@heph/é/..a/my dir:x",
            "t-é.x",
            &[("z", ""), ("a", "b=c,\"d\"\n"), ("é", "é")],
        )
    }

    pub fn rich_target_addr() -> TargetAddr {
        TargetAddr {
            r#ref: rich_addr(),
            output: Some("out".to_owned()),
            filters: vec!["b/*".to_owned(), "a".to_owned()],
        }
    }

    fn every_matcher() -> Matcher {
        let pkg = || PkgBuf::from("a/b");
        Matcher::And(vec![
            Matcher::Or(vec![]),
            Matcher::And(vec![]),
            Matcher::Or(vec![
                Matcher::Addr(rich_addr()),
                Matcher::Label("l".to_owned()),
                Matcher::Driver("d".to_owned()),
            ]),
            Matcher::Not(Box::new(Matcher::Not(Box::new(Matcher::Package(pkg()))))),
            Matcher::PackagePrefix(pkg()),
            Matcher::PackagePrefix(PkgBuf::from("")),
            Matcher::TreeOutputTo(pkg()),
        ])
    }

    #[test]
    fn an_address_comes_back_the_same() {
        for a in [rich_addr(), addr("", "t", &[])] {
            let out = addr_to_pb(&a).expect("goes out");
            let back = addr_from_pb(sent(&out)).expect("comes back");
            assert_eq!(back, a);
            assert_eq!(back.hash_str(), a.hash_str());
        }
    }

    #[test]
    fn a_target_address_comes_back_the_same() {
        let root = |output: Option<&str>| TargetAddr {
            r#ref: addr("", "t", &[]),
            output: output.map(str::to_owned),
            filters: vec![],
        };
        for t in [rich_target_addr(), root(None), root(Some(""))] {
            let out = target_addr_to_pb(&t).expect("goes out");
            let back = target_addr_from_pb(sent(&out)).expect("comes back");
            assert_eq!(back, t);
        }
    }

    #[test]
    fn a_matcher_comes_back_the_same() {
        let m = every_matcher();
        let out = matcher_to_pb(&m).expect("goes out");
        let back = matcher_from_pb(sent(&out)).expect("comes back");
        assert_eq!(back, m);
    }

    #[test]
    fn what_an_address_is_refused_for() {
        let ok = addr_to_pb(&addr("p", "t", &[])).expect("goes out");
        let package = |p: &str| pb::Addr {
            package: Some(p.to_owned()),
            ..ok.clone()
        };
        let name = |n: &str| pb::Addr {
            name: Some(n.to_owned()),
            ..ok.clone()
        };
        let path = |p: &str| {
            format!("Addr.package is {p:?}, and it is relative and stays in the workspace")
        };
        for p in ["/", "/a", "..", "a/../../b"] {
            refused(addr_from_pb(package(p)), &path(p));
            refused(addr_to_pb(&addr(p, "t", &[])), &path(p));
        }
        let bad = pb::Addr {
            args: [(String::new(), String::new())].into(),
            ..ok.clone()
        };
        refused(addr_from_pb(bad), "Addr.args has an empty key");
        refused(
            addr_to_pb(&addr("p", "t", &[("", "")])),
            "Addr.args has an empty key",
        );
        for (a, says) in [
            (pb::Addr::default(), "Addr.package is missing"),
            (
                pb::Addr {
                    name: None,
                    ..ok.clone()
                },
                "Addr.name is missing",
            ),
            (name(""), "Addr.name is empty"),
        ] {
            refused(addr_from_pb(a), says);
        }
        refused(
            target_addr_from_pb(pb::TargetAddr::default()),
            "TargetAddr.ref is missing",
        );
        refused(
            target_addr_from_pb(pb::TargetAddr {
                r#ref: package("/a").into(),
                ..Default::default()
            }),
            &format!("TargetAddr.ref: {}", path("/a")),
        );
        refused(addr_to_pb(&addr("p", "", &[])), "Addr.name is empty");
        refused(
            target_addr_to_pb(&TargetAddr {
                r#ref: addr("/a", "t", &[]),
                ..rich_target_addr()
            }),
            &format!("TargetAddr.ref: {}", path("/a")),
        );
    }

    /// An address that a user types and heph parses reaches the provider unchanged, even one that
    /// no target can have. The provider then answers "not found".
    #[test]
    fn every_address_that_parses_crosses_both_ways() {
        for typed in [
            "//a:b/c",
            "//a//b/:x",
            "//a/./b/../c:x",
            "//:t",
            "//a:../x",
            "//é/%20:t.é\"x",
            r#"//a:b@k="v,\"w\" x",é=1"#,
        ] {
            let a = hmodel::htaddr::parse_addr(typed).expect(typed);
            let back = addr_from_pb(sent(&addr_to_pb(&a).expect(typed))).expect(typed);
            assert_eq!(back, a, "{typed}");
            let m = Matcher::Addr(a);
            let back = matcher_from_pb(sent(&matcher_to_pb(&m).expect(typed))).expect(typed);
            assert_eq!(back, m, "{typed}");
        }
    }

    /// These addresses cross, but heph accepts them from no provider or driver.
    #[test]
    fn what_heph_refuses_an_address_for() {
        for a in [rich_addr(), addr("", "t", &[])] {
            check_addr(&a).expect("an address like any other");
        }
        for (a, says) in [
            (
                addr("a//b", "t", &[]),
                "Addr.package is \"a//b\", and a relative path has no empty part, no `.` and no \
                 `..`",
            ),
            (
                addr("p", "../x", &[]),
                "Addr.name: target name `../x` contains `/`; a name may not contain `@`, `:`, \
                 `|`, `/` or a space",
            ),
            (
                addr("p", "t", &[("a=b", "")]),
                "Addr.args: the arg key `a=b` contains `=`; a key may not contain `=`, `,`, `@`, \
                 `|`, `\"` or a space",
            ),
        ] {
            let back = addr_from_pb(sent(&addr_to_pb(&a).expect("goes out"))).expect("crosses");
            assert_eq!(back, a);
            refused(check_addr(&back), says);
        }
    }

    #[test]
    fn what_a_matcher_is_refused_for() {
        use pb::matcher::Kind;
        let matcher = |kind: Option<Kind>| pb::Matcher {
            kind,
            ..Default::default()
        };
        let list = |m: pb::Matcher| {
            Box::new(pb::MatcherList {
                matchers: vec![matcher(Some(Kind::Label("l".to_owned()))), m],
                ..Default::default()
            })
        };
        let rule = "and it is relative and stays in the workspace";
        for (kind, says) in [
            (None, "Matcher.kind is missing".to_owned()),
            (
                Some(Kind::Not(Box::new(matcher(None)))),
                "Matcher.kind is missing".to_owned(),
            ),
            (
                Some(Kind::Or(list(matcher(None)))),
                "MatcherList.matchers[1]: Matcher.kind is missing".to_owned(),
            ),
            (
                Some(Kind::And(list(matcher(None)))),
                "MatcherList.matchers[1]: Matcher.kind is missing".to_owned(),
            ),
            (
                Some(Kind::Addr(Default::default())),
                "Matcher.addr: Addr.package is missing".to_owned(),
            ),
            (
                Some(Kind::Package("/a".to_owned())),
                format!("Matcher.package is \"/a\", {rule}"),
            ),
            (
                Some(Kind::PackagePrefix("/".to_owned())),
                format!("Matcher.package_prefix is \"/\", {rule}"),
            ),
            (
                Some(Kind::TreeOutputTo("../a".to_owned())),
                format!("Matcher.tree_output_to is \"../a\", {rule}"),
            ),
        ] {
            refused(matcher_from_pb(matcher(kind)), &says);
        }
        let bad = || PkgBuf::from("/a");
        for (m, says) in [
            (
                Matcher::Package(bad()),
                format!("Matcher.package is \"/a\", {rule}"),
            ),
            (
                Matcher::PackagePrefix(bad()),
                format!("Matcher.package_prefix is \"/a\", {rule}"),
            ),
            (
                Matcher::TreeOutputTo(bad()),
                format!("Matcher.tree_output_to is \"/a\", {rule}"),
            ),
            (
                Matcher::Not(Box::new(Matcher::Addr(addr("/a", "t", &[])))),
                format!("Matcher.addr: Addr.package is \"/a\", {rule}"),
            ),
            (
                Matcher::Codegen(hmodel::htmatcher::CodegenKind::InPlace),
                "a plugin cannot query by codegen kind; to depend on what matches, depend on \
                 `//@heph/query:query@expr=\"codegen(in_place)\"`, with the rest of the query in \
                 `expr` too"
                    .to_owned(),
            ),
        ] {
            refused(matcher_to_pb(&m), &says);
            refused(
                matcher_to_pb(&Matcher::Or(vec![Matcher::Or(vec![]), m])),
                &format!("MatcherList.matchers[1]: {says}"),
            );
        }
    }
}
