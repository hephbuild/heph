//! Which members a selection on a transparent group takes (D13).
//!
//! On a transparent group `G`, `:G|x` names deps, not output groups: a group
//! has no outputs of its own.
//!
//! - When `G`'s deps are named (`deps = {"lib": [...], "data": [...]}`), `x`
//!   must be one of the names and takes the deps under it, each as written.
//!   The names always decide: nothing falls through to what the members
//!   declare.
//! - When they are unnamed and there is exactly one, `x` passes through to
//!   it: `:G|x` is `:d|x`, its filters kept. A dep written `:d|y` takes only
//!   `x == y`.
//! - Anything else fails, and says how to name the deps.
//!
//! [`select`] reads `G`'s def alone (K4), never what a member produced, and
//! every caller goes through it: expansion (what a consumer's records key),
//! the transparent merge (what `${read://p:G|x}` reads) and that read's memo
//! key (what it builds), so they agree.
//! A pass-through to a transparent `d` is applied again by the caller, which
//! has `d`'s def; [`select`] is pure.

use crate::engine::driver::TargetAddr;
use crate::engine::driver::targetdef::{Input, TargetDef};
use crate::engine::result::OutputMatcher;
use hmodel::htaddr::Addr;
use smallvec::SmallVec;
use std::borrow::Cow;

/// The members a selection on a transparent group takes. (No `Debug`:
/// [`Input`] has none.)
#[expect(
    clippy::large_enum_variant,
    reason = "one per group walked, held by a boxed future and never collected; inline \
              members are what keep a one- or two-member selection off the heap"
)]
pub(crate) enum Selection<'a> {
    /// Every member, as declared. Borrowed: the plain `:G` path, warm runs
    /// included, allocates nothing.
    All(&'a [Input]),
    /// The members a selection took. A pass-through member is owned (its ref
    /// rewritten to `:d|x`); a named one is borrowed as declared.
    Picked(SmallVec<[Cow<'a, Input>; 2]>),
}

impl Selection<'_> {
    /// The selected members, in order.
    pub(crate) fn iter(&self) -> impl Iterator<Item = &Input> + Clone {
        let (all, picked): (&[Input], &[Cow<'_, Input>]) = match self {
            Self::All(all) => (all, &[]),
            Self::Picked(picked) => (&[], picked),
        };
        all.iter().chain(picked.iter().map(AsRef::as_ref))
    }

    /// How many members the selection took.
    pub(crate) fn len(&self) -> usize {
        match self {
            Self::All(all) => all.len(),
            Self::Picked(picked) => picked.len(),
        }
    }
}

/// Why a selection on a transparent group took nothing it could name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SelectRefusal {
    /// The group names its deps, and not this one.
    UnknownName,
    /// The group's deps are unnamed and there is not exactly one: nothing
    /// says which of them the selection means. `first` is the first dep, to
    /// show selecting on a member directly.
    Unnamed { deps: usize, first: Option<Addr> },
    /// The group's only dep already selects another group.
    Conflict { dep: TargetAddr },
}

/// A selection [`select`] refused. The caller completes it with the consumer
/// and the input it wrote, into a [`GroupSelectionRefused`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GroupSelectError {
    /// The transparent group selected on.
    pub(crate) group: Addr,
    /// The name it was selected by: the one refused.
    pub(crate) selector: String,
    pub(crate) reason: SelectRefusal,
    /// The group's dep names, sorted; empty when its deps are unnamed.
    pub(crate) declared_names: Vec<String>,
}

/// Whether the transparent `def` names its deps: any input carries a dep
/// name. The engine refuses a transparent def that names some deps and not
/// others, right after `parse`; it appends unnamed deferred and credential
/// edges after that check, so this asks for any, not all. On any other def a
/// dep name is no name to select by, and its callers ask only of a
/// transparent one.
pub(crate) fn names_deps(def: &TargetDef) -> bool {
    def.inputs.iter().any(|input| !input.dep_name.is_empty())
}

/// The names `def` gives its deps: its inputs' distinct names, sorted. A
/// group's names are exactly the ones its deps carry; its driver refuses a
/// name with no deps.
pub(crate) fn dep_names(def: &TargetDef) -> Vec<String> {
    let mut names: Vec<&str> = def
        .inputs
        .iter()
        .map(|input| input.dep_name.as_str())
        .filter(|name| !name.is_empty())
        .collect();
    names.sort_unstable();
    names.dedup();
    names.into_iter().map(str::to_owned).collect()
}

/// The members of the transparent `group` that `outputs` selects (D13).
///
/// `None` and `All` take every member, borrowed. `Exact` takes, for each of
/// its names sorted with duplicates removed, the members named so (named
/// deps) or the one dep with the name passed through to it (an unnamed
/// single dep); every name is checked.
pub(crate) fn select<'a>(
    group: &'a TargetDef,
    outputs: &OutputMatcher,
) -> Result<Selection<'a>, GroupSelectError> {
    let names = match outputs {
        OutputMatcher::None | OutputMatcher::All => return Ok(Selection::All(&group.inputs)),
        OutputMatcher::Exact(names) => names,
    };
    let mut names: SmallVec<[&str; 2]> = names.iter().map(String::as_str).collect();
    names.sort_unstable();
    names.dedup();

    // The names are listed only on a refusal.
    let refuse = |selector: &str, reason| GroupSelectError {
        group: group.addr.clone(),
        selector: selector.to_owned(),
        reason,
        declared_names: dep_names(group),
    };
    let mut picked = SmallVec::new();
    if names_deps(group) {
        for name in names {
            let before = picked.len();
            picked.extend(
                group
                    .inputs
                    .iter()
                    .filter(|input| input.dep_name == name)
                    .map(Cow::Borrowed),
            );
            // Every name has a dep, so one that took none is not a name;
            // nor is `""`, which only an unnamed edge the engine appended
            // could carry.
            if name.is_empty() || picked.len() == before {
                return Err(refuse(name, SelectRefusal::UnknownName));
            }
        }
        return Ok(Selection::Picked(picked));
    }

    let [dep] = group.inputs.as_slice() else {
        return Err(refuse(
            names.first().copied().unwrap_or_default(),
            SelectRefusal::Unnamed {
                deps: group.inputs.len(),
                first: group.inputs.first().map(|input| input.r#ref.r#ref.clone()),
            },
        ));
    };
    for name in names {
        match &dep.r#ref.output {
            Some(own) if own == name => picked.push(Cow::Borrowed(dep)),
            Some(_) => {
                return Err(refuse(
                    name,
                    SelectRefusal::Conflict {
                        dep: dep.r#ref.clone(),
                    },
                ));
            }
            None => {
                // `:d[f]` becomes `:d|x[f]`: the walk, the link and the
                // record all read this one ref.
                let mut through = dep.clone();
                through.r#ref.output = Some(name.to_owned());
                picked.push(Cow::Owned(through));
            }
        }
    }
    Ok(Selection::Picked(picked))
}

/// A selection on a transparent group refused, as the consumer wrote it.
#[derive(Debug)]
pub(crate) struct GroupSelectionRefused {
    /// The target (or group) whose declaration lists `input`; `None` when
    /// the selection was requested directly (`heph run //p:G --output x`).
    pub(crate) consumer: Option<Addr>,
    /// The reference as the consumer wrote it. For a nested pass-through,
    /// the outer `:G|x`, not the `:H|x` it became.
    pub(crate) input: TargetAddr,
    pub(crate) refusal: GroupSelectError,
}

impl std::fmt::Display for GroupSelectionRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self {
            consumer,
            input,
            refusal:
                GroupSelectError {
                    group,
                    selector: x,
                    reason,
                    declared_names,
                },
        } = self;
        if let Some(consumer) = consumer {
            write!(f, "{consumer}: ")?;
        }
        write!(f, "input \"{input}\": ")?;
        match reason {
            SelectRefusal::UnknownName => {
                write!(f, "group {group} declares named deps [")?;
                for (i, name) in declared_names.iter().enumerate() {
                    if i > 0 {
                        f.write_str(", ")?;
                    }
                    f.write_str(name)?;
                }
                write!(f, "]; {x:?} is none of them")?;
                let near = hcore::suggest::suggest(x, declared_names.iter().map(String::as_str));
                if let Some(near) = near.first() {
                    write!(f, " (did you mean {near:?}?)")?;
                }
                f.write_str(". Use one of: ")?;
                for name in declared_names {
                    write!(f, "{group}|{name}, ")?;
                }
                write!(f, "or {group} for all.")
            }
            SelectRefusal::Unnamed { deps, first } => {
                write!(f, "{group} is a transparent group ")?;
                if *deps == 0 {
                    f.write_str("that has no deps")?;
                } else {
                    write!(f, "with {deps} unnamed deps")?;
                }
                write!(
                    f,
                    ", so |{x} has nothing to select. Name them in {group}: group(deps = {{\"{x}\": [...]}})"
                )?;
                match first {
                    Some(first) => write!(f, ", or select on a member directly ({first}|{x})."),
                    None => f.write_str("."),
                }
            }
            SelectRefusal::Conflict { dep } => {
                let own = dep.output.as_deref().unwrap_or_default();
                write!(
                    f,
                    "{group}'s only dep is \"{dep}\", which already selects |{own}. Use {group} \
                     (it already means |{own}), or change the dep in {group} to {}.",
                    dep.r#ref
                )
            }
        }
    }
}

impl std::error::Error for GroupSelectionRefused {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::driver::targetdef::InputMode;
    use hmodel::htpkg::PkgBuf;

    fn r(s: &str) -> TargetAddr {
        TargetAddr::parse(s, &PkgBuf::from("")).expect("parse addr")
    }

    fn member(s: &str, name: &str) -> Input {
        Input {
            r#ref: r(s),
            origin_id: "group:0".to_owned(),
            mode: InputMode::Standard,
            annotations: Default::default(),
            hashed: true,
            runtime: true,
            origin: Default::default(),
            dep_name: name.to_owned(),
            slot: None,
        }
    }

    fn group(members: Vec<Input>) -> TargetDef {
        TargetDef {
            addr: hmodel::htaddr::parse_addr("//p:G").expect("addr"),
            inputs: members,
            transparent: true,
            ..Default::default()
        }
    }

    fn exact(names: &[&str]) -> OutputMatcher {
        OutputMatcher::Exact(names.iter().map(|n| (*n).to_owned()).collect())
    }

    fn refs(sel: &Selection<'_>) -> Vec<String> {
        sel.iter().map(|i| i.r#ref.to_string()).collect()
    }

    fn refused(def: &TargetDef, outputs: &OutputMatcher) -> GroupSelectError {
        match select(def, outputs) {
            Err(e) => e,
            Ok(sel) => panic!("selected {:?}", refs(&sel)),
        }
    }

    /// The D13 contract, case by case (feature-quality r5).
    #[test]
    fn select_cases() {
        let named = group(vec![
            member("//p:c", "data"),
            member("//p:a", "lib"),
            member("//p:b|y", "lib"),
        ]);

        // `None` and `All` take every member, borrowing the slice.
        for outputs in [OutputMatcher::None, OutputMatcher::All] {
            let sel = select(&named, &outputs).expect("all");
            assert!(matches!(sel, Selection::All(s) if std::ptr::eq(s, named.inputs.as_slice())));
            assert_eq!(sel.len(), 3);
        }

        // A name takes the deps under it, each as written.
        let sel = select(&named, &exact(&["lib"])).expect("lib");
        assert_eq!(refs(&sel), ["//p:a", "//p:b|y"]);
        assert!(
            matches!(&sel, Selection::Picked(p) if p.iter().all(|c| matches!(c, Cow::Borrowed(_))))
        );

        // An unknown name fails, listing the names: near miss, empty,
        // non-ASCII.
        for bad in ["libs", "", "lïb"] {
            let e = refused(&named, &exact(&[bad]));
            assert_eq!(e.reason, SelectRefusal::UnknownName, "{bad:?}");
            assert_eq!(e.selector, bad);
            assert_eq!(e.declared_names, ["data", "lib"]);
        }

        // The names always decide: `|y` fails on a named group although a
        // member selects output group `y`.
        assert_eq!(
            refused(&named, &exact(&["y"])).reason,
            SelectRefusal::UnknownName
        );

        // The names are the inputs' own: an unnamed edge the engine appended
        // after the dep-name check (a deferred read) neither unnames the
        // group nor answers to `""`.
        let mut appended = group(vec![member("//p:a", "lib"), member("//p:read", "")]);
        appended.inputs.rotate_right(1);
        let sel = select(&appended, &exact(&["lib"])).expect("lib");
        assert_eq!(refs(&sel), ["//p:a"]);
        let e = refused(&appended, &exact(&[""]));
        assert_eq!(e.reason, SelectRefusal::UnknownName);
        assert_eq!(e.declared_names, ["lib"]);

        // The same dep under two names is two members.
        let twice = group(vec![member("//p:m", "a"), member("//p:m", "b")]);
        let sel = select(&twice, &exact(&["b", "a", "a"])).expect("both");
        assert_eq!(refs(&sel), ["//p:m", "//p:m"]);

        // `Exact([a, b])` is the sorted union, duplicates removed.
        let sel = select(&named, &exact(&["lib", "data", "lib"])).expect("union");
        assert_eq!(refs(&sel), ["//p:c", "//p:a", "//p:b|y"]);
        // Every name is checked.
        assert_eq!(refused(&named, &exact(&["lib", "nope"])).selector, "nope");

        // A single unnamed dep passes the name through, its filters kept;
        // the input returned is the rewritten ref, with no dep name.
        let single = group(vec![member("//p:d[src/*.go]", "")]);
        let sel = select(&single, &exact(&["x"])).expect("pass-through");
        assert_eq!(refs(&sel), ["//p:d|x[src/*.go]"]);
        let through = sel.iter().next().expect("one");
        assert!(through.dep_name.is_empty(), "{:?}", through.dep_name);
        assert!(matches!(&sel, Selection::Picked(p) if matches!(p[0], Cow::Owned(_))));

        // `:d|y` under `|y` passes through unchanged; under `|x` conflicts.
        let selecting = group(vec![member("//p:d|y", "")]);
        let sel = select(&selecting, &exact(&["y"])).expect("same group");
        assert_eq!(refs(&sel), ["//p:d|y"]);
        assert_eq!(
            refused(&selecting, &exact(&["x"])).reason,
            SelectRefusal::Conflict { dep: r("//p:d|y") }
        );

        // Zero or two unnamed deps: nothing says which, so it fails.
        let none = group(vec![]);
        assert_eq!(
            refused(&none, &exact(&["x"])).reason,
            SelectRefusal::Unnamed {
                deps: 0,
                first: None
            }
        );
        let two = group(vec![member("//p:a", ""), member("//p:b", "")]);
        assert_eq!(
            refused(&two, &exact(&["x"])).reason,
            SelectRefusal::Unnamed {
                deps: 2,
                first: Some(r("//p:a").r#ref)
            }
        );
        // Unnamed groups take everything without a selector, as today.
        assert_eq!(select(&two, &OutputMatcher::All).expect("all").len(), 2);
    }

    fn text(def: &TargetDef, input: &str, outputs: &OutputMatcher) -> String {
        GroupSelectionRefused {
            consumer: Some(hmodel::htaddr::parse_addr("//p:app").expect("addr")),
            input: r(input),
            refusal: refused(def, outputs),
        }
        .to_string()
    }

    /// Each D13 text, pinned: agents match on them (product-vision r5).
    #[test]
    fn group_selection_error_texts() {
        let named = group(vec![member("//p:c", "data"), member("//p:a", "lib")]);
        assert_eq!(
            text(&named, "//p:G|libs", &exact(&["libs"])),
            "//p:app: input \"//p:G|libs\": group //p:G declares named deps [data, lib]; \
             \"libs\" is none of them (did you mean \"lib\"?). Use one of: //p:G|data, \
             //p:G|lib, or //p:G for all."
        );
        // No hint when nothing is close: the spec's `tpyo` is four edits
        // from `lib`, over `hcore::suggest`'s bound, which fails closed.
        assert_eq!(
            text(&named, "//p:G|tpyo", &exact(&["tpyo"])),
            "//p:app: input \"//p:G|tpyo\": group //p:G declares named deps [data, lib]; \
             \"tpyo\" is none of them. Use one of: //p:G|data, //p:G|lib, or //p:G for all."
        );

        let two = group(vec![member("//p:a", ""), member("//p:b", "")]);
        assert_eq!(
            text(&two, "//p:G|x", &exact(&["x"])),
            "//p:app: input \"//p:G|x\": //p:G is a transparent group with 2 unnamed deps, \
             so |x has nothing to select. Name them in //p:G: group(deps = {\"x\": [...]}), \
             or select on a member directly (//p:a|x)."
        );
        assert_eq!(
            text(&group(vec![]), "//p:G|x", &exact(&["x"])),
            "//p:app: input \"//p:G|x\": //p:G is a transparent group that has no deps, \
             so |x has nothing to select. Name them in //p:G: group(deps = {\"x\": [...]})."
        );

        let selecting = group(vec![member("//p:d|y", "")]);
        assert_eq!(
            text(&selecting, "//p:G|x", &exact(&["x"])),
            "//p:app: input \"//p:G|x\": //p:G's only dep is \"//p:d|y\", which already \
             selects |y. Use //p:G (it already means |y), or change the dep in //p:G to //p:d."
        );

        // Requested directly, there is no consumer to name.
        let direct = GroupSelectionRefused {
            consumer: None,
            input: r("//p:G|x"),
            refusal: refused(&selecting, &exact(&["x"])),
        };
        assert!(
            direct
                .to_string()
                .starts_with("input \"//p:G|x\": //p:G's only dep"),
            "{direct}"
        );
    }
}
