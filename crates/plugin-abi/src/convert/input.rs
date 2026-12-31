//! What a target depends on (`Input` of `def.proto`).
//!
//! The message has fields for what heph's own type holds in annotations and in
//! [`InputOrigin`]. The annotations are in cache keys, so each field becomes
//! exactly the annotation that heph's own type uses. An absent field becomes no
//! annotation.
//!
//! The role of an input ([`pb::Role`]) comes from the places where heph itself
//! reads it, so nothing is guessed. These are the annotations `scratch`,
//! `credential` and `heph.deferred.src`, and the origins `Runner`,
//! `RuntimeRead` and `Driver`. An input with none of them is a dependency. An
//! input with two of them is refused.

use super::addr::{target_addr_from_pb, target_addr_to_pb};
use super::{from_msg, known, missing, not_empty, required, required_enum, unless_empty};
use crate::protocol::pb;
use anyhow::{Context as _, bail};
use buffa::EnumValue;
use hplugin::driver::input_facts::{
    CREDENTIAL_ANNOTATION as CREDENTIAL, DEFERRED_SRC_ANNOTATION as DEFERRED_SRC, InputFacts,
    READ_ONLY_ANNOTATION as READ_ONLY, Role, SCRATCH_ANNOTATION as SCRATCH,
    STAGE_PER_FILE_ANNOTATION as STAGE_PER_FILE, Staging, TYPED_ANNOTATIONS as TYPED,
    UNPACK_ROOT_ANNOTATION as UNPACK_ROOT,
};
use hplugin::driver::targetdef::{
    Input, InputMode, InputOrigin, SOURCE_MAP_ANNOTATION, TOOL_HINT_ANNOTATION,
};

/// Fails for what heph's type can hold and the protocol cannot: a link, and one
/// of heph's annotations with a value that heph never writes.
pub fn input_to_pb(i: &Input) -> anyhow::Result<pb::Input> {
    take_apart!(let Input {
        r#ref,
        mode,
        origin_id,
        annotations: _,
        hashed,
        runtime,
        origin,
        dep_name,
    } = i);
    (|| {
        let facts = InputFacts::of(i)?;
        if let Some(root) = facts.unpack_root {
            check_unpack_root(root)?;
        }
        let role = role_out(facts.role);
        check_role(role, *hashed, *runtime)?;
        anyhow::Ok(pb::Input {
            r#ref: target_addr_to_pb(r#ref).context("Input.ref")?.into(),
            mode: Some(
                match mode {
                    InputMode::Standard => pb::InputMode::Standard,
                    InputMode::Tool => pb::InputMode::Tool,
                    InputMode::Link => bail!("an input that is a link does not cross"),
                    #[cfg(not(feature = "in-tree"))]
                    _ => bail!("an input of a kind that this plugin does not know"),
                }
                .into(),
            ),
            origin_id: Some(origin_id.clone()),
            annotations: facts
                .own()
                .map(|(name, value)| (name.to_owned(), value.to_owned()))
                .collect(),
            hashed: Some(*hashed),
            staged: Some(*runtime),
            staging: facts.staging.map(|s| EnumValue::from(staging_out(s))),
            unpack_root: facts.unpack_root.map(str::to_owned),
            source_map: facts.source_map.then_some(true),
            role: Some(role.into()),
            tool_hint: facts.tool_hint.map(str::to_owned),
            declared: declared_out(*origin).into(),
            dep_name: unless_empty(dep_name),
            __buffa_unknown_fields: Default::default(),
        })
    })()
    .with_context(|| format!("the input {}", r#ref))
}

pub fn input_from_pb(i: pb::Input) -> anyhow::Result<Input> {
    let pb::Input {
        r#ref,
        mode,
        origin_id,
        mut annotations,
        hashed,
        staged,
        staging,
        unpack_root,
        source_map,
        role,
        tool_hint,
        declared,
        dep_name,
        __buffa_unknown_fields: _,
    } = i;
    let r#ref = from_msg(r#ref, "Input.ref", target_addr_from_pb)?;
    let shown = r#ref.to_string();
    (|| {
        if let Some(name) = TYPED.iter().find(|name| annotations.contains_key(**name)) {
            bail!("Input.annotations has {name:?}, which a field of Input says");
        }
        let mode = match required_enum(mode, "Input.mode")? {
            pb::InputMode::Standard => InputMode::Standard,
            pb::InputMode::Tool => InputMode::Tool,
            pb::InputMode::Unspecified => bail!(missing("Input.mode")),
        };
        let hashed = required(hashed, "Input.hashed")?;
        let runtime = required(staged, "Input.staged")?;
        let role = required_enum(role, "Input.role")?;
        check_role(role, hashed, runtime)?;
        let origin = origin_in(role, declared.into_option())?;

        let mut say = |name: &str, value: &str| {
            annotations.insert(name.to_owned(), value.to_owned());
        };
        role_in(role, &mut say);
        if let Some(staging) = staging {
            staging_in(known(staging, "Input.staging")?, &mut say)?;
        }
        if let Some(root) = unpack_root {
            check_unpack_root(&root)?;
            say(UNPACK_ROOT, &root);
        }
        if source_map.unwrap_or(false) {
            say(SOURCE_MAP_ANNOTATION, "true");
        }
        if let Some(hint) = tool_hint.filter(|hint| !hint.is_empty()) {
            say(TOOL_HINT_ANNOTATION, &hint);
        }
        anyhow::Ok(made!(Input::standard(
            r#ref,
            mode,
            origin_id: not_empty(origin_id, "Input.origin_id")?,
            annotations,
        ) {
            hashed,
            runtime,
            origin,
            dep_name: match dep_name {
                None => String::new(),
                name => not_empty(name, "Input.dep_name")?,
            },
        }))
    })()
    .with_context(|| format!("the input {shown}"))
}

fn check_unpack_root(root: &str) -> anyhow::Result<()> {
    if matches!(root, "" | "." | "..") || root.contains(['/', '\0']) {
        bail!("Input.unpack_root is {root:?}, and it is the name of one directory");
    }
    Ok(())
}

// ---- Staging ----

/// `COPIED` is not the same as an absent field. Through a transparent target it
/// overrides what the other side says, as the annotation `read_only` = "false"
/// does.
fn staging_out(staging: Staging) -> pb::Staging {
    match staging {
        Staging::Copied => pb::Staging::Copied,
        Staging::ReadOnly => pb::Staging::ReadOnly,
        Staging::ReadOnlyPerFile => pb::Staging::ReadOnlyPerFile,
        #[cfg(not(feature = "in-tree"))]
        _ => pb::Staging::Unspecified,
    }
}

fn staging_in(staging: pb::Staging, say: &mut impl FnMut(&str, &str)) -> anyhow::Result<()> {
    match staging {
        pb::Staging::Unspecified => bail!(missing("Input.staging")),
        pb::Staging::Copied => say(READ_ONLY, "false"),
        pb::Staging::ReadOnly => say(READ_ONLY, "true"),
        pb::Staging::ReadOnlyPerFile => {
            say(READ_ONLY, "true");
            say(STAGE_PER_FILE, "true");
        }
    }
    Ok(())
}

// ---- What an input is to heph ----

fn role_out(role: Role) -> pb::Role {
    match role {
        Role::Dep => pb::Role::Dep,
        Role::Scratch => pb::Role::Scratch,
        Role::Credential => pb::Role::Credential,
        Role::Runner => pb::Role::Runner,
        Role::RuntimeRead => pb::Role::RuntimeRead,
        Role::Src => pb::Role::Src,
        Role::Driver => pb::Role::Driver,
        #[cfg(not(feature = "in-tree"))]
        _ => pb::Role::Unspecified,
    }
}

/// Writes the annotation of each role that heph recognises by an annotation.
/// [`origin_in`] gives the origin of the roles that heph recognises by origin.
fn role_in(role: pb::Role, say: &mut impl FnMut(&str, &str)) {
    match role {
        pb::Role::Scratch => say(SCRATCH, "true"),
        pb::Role::Credential => say(CREDENTIAL, "true"),
        pb::Role::Src => say(DEFERRED_SRC, ""),
        pb::Role::Unspecified
        | pb::Role::Dep
        | pb::Role::Runner
        | pb::Role::RuntimeRead
        | pb::Role::Driver => {}
    }
}

fn role_name(role: pb::Role) -> &'static str {
    match role {
        pb::Role::Unspecified => "UNSPECIFIED",
        pb::Role::Dep => "DEP",
        pb::Role::Scratch => "SCRATCH",
        pb::Role::Credential => "CREDENTIAL",
        pb::Role::Runner => "RUNNER",
        pb::Role::RuntimeRead => "RUNTIME_READ",
        pb::Role::Src => "SRC",
        pb::Role::Driver => "DRIVER",
    }
}

/// Checks the two flags against what `def.proto` says for each role. The engine,
/// not this function, refuses a runner whose `ref` has an `output`, because the
/// engine can show where the user wrote it.
fn check_role(role: pb::Role, hashed: bool, runtime: bool) -> anyhow::Result<()> {
    let wanted = match role {
        pb::Role::Unspecified => bail!(missing("Input.role")),
        pb::Role::Dep | pb::Role::Driver => return Ok(()),
        pb::Role::Scratch | pb::Role::Credential | pb::Role::RuntimeRead => (false, false),
        pb::Role::Runner => (true, false),
        pb::Role::Src => (true, true),
    };
    if (hashed, runtime) != wanted {
        bail!(
            "Input.role is {}, which has `hashed` {} and `runtime` {}, and they are {hashed} \
             and {runtime}",
            role_name(role),
            wanted.0,
            wanted.1,
        );
    }
    Ok(())
}

// ---- Where the author asked for it ----

fn declared_out(origin: InputOrigin) -> Option<pb::InputDeclared> {
    use pb::input_declared::Place;
    let option = |name: &str| Some(Place::Option(name.to_owned()));
    let reference = |kind: pb::ReferenceKind| Some(Place::Reference(kind.into()));
    let place = match origin {
        InputOrigin::Unspecified | InputOrigin::Driver => None,
        InputOrigin::Deps => option("deps"),
        InputOrigin::RuntimeDeps => option("runtime_deps"),
        InputOrigin::HashDeps => option("hash_deps"),
        InputOrigin::Tools => option("tools"),
        InputOrigin::Scratch => option("scratch"),
        InputOrigin::Credentials => option("credentials"),
        InputOrigin::Runner => option("runner"),
        InputOrigin::Read => reference(pb::ReferenceKind::Read),
        InputOrigin::RuntimeRead => reference(pb::ReferenceKind::RuntimeRead),
        InputOrigin::Src => reference(pb::ReferenceKind::Src),
        #[cfg(not(feature = "in-tree"))]
        _ => None,
    };
    place.map(|place| pb::InputDeclared {
        place: Some(place),
        __buffa_unknown_fields: Default::default(),
    })
}

/// Three origins, `Runner`, `RuntimeRead` and `Driver`, change what heph does
/// with an input. A role that has one of them gets it whatever `declared` says,
/// and no other role ever gets one. An option that heph's type has no name for
/// becomes `Unspecified`. That loses only text that heph displays.
fn origin_in(role: pb::Role, declared: Option<pb::InputDeclared>) -> anyhow::Result<InputOrigin> {
    use pb::input_declared::Place;
    let shown = match declared {
        None => InputOrigin::Unspecified,
        Some(pb::InputDeclared {
            place,
            __buffa_unknown_fields: _,
        }) => match required(place, "InputDeclared.place")? {
            Place::Option(name) => match name.as_str() {
                "deps" => InputOrigin::Deps,
                "runtime_deps" => InputOrigin::RuntimeDeps,
                "hash_deps" => InputOrigin::HashDeps,
                "tools" => InputOrigin::Tools,
                "scratch" => InputOrigin::Scratch,
                "credentials" => InputOrigin::Credentials,
                _ => InputOrigin::Unspecified,
            },
            Place::Reference(kind) => match known(kind, "InputDeclared.reference")? {
                pb::ReferenceKind::Unspecified => bail!(missing("InputDeclared.reference")),
                pb::ReferenceKind::Read => InputOrigin::Read,
                pb::ReferenceKind::Src => InputOrigin::Src,
                pb::ReferenceKind::RuntimeRead if role == pb::Role::RuntimeRead => {
                    InputOrigin::RuntimeRead
                }
                kind @ (pb::ReferenceKind::RuntimeRead
                | pb::ReferenceKind::Resource
                | pb::ReferenceKind::Endpoint) => bail!(
                    "InputDeclared.reference is {kind:?}, which makes no input with the role {}",
                    role_name(role)
                ),
            },
        },
    };
    Ok(match role {
        pb::Role::Runner => InputOrigin::Runner,
        pb::Role::RuntimeRead => InputOrigin::RuntimeRead,
        pb::Role::Driver => InputOrigin::Driver,
        pb::Role::Unspecified
        | pb::Role::Dep
        | pb::Role::Scratch
        | pb::Role::Credential
        | pb::Role::Src => shown,
    })
}

#[cfg(test)]
pub(super) mod tests {
    use super::super::addr::tests::{addr, rich_target_addr};
    use super::super::testing::{refused, sent};
    use super::*;
    use buffa::Message as _;
    use hplugin::driver::TargetAddr;
    use std::hash::Hash;

    pub fn input(annotations: &[(&str, &str)], flags: (bool, bool), origin: InputOrigin) -> Input {
        Input {
            r#ref: TargetAddr {
                r#ref: addr("d", "x", &[]),
                ..Default::default()
            },
            mode: InputMode::Standard,
            origin_id: "o".to_owned(),
            annotations: annotations
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            hashed: flags.0,
            runtime: flags.1,
            origin,
            dep_name: String::new(),
        }
    }

    /// One of each kind of input that heph and its drivers make.
    pub fn every_input() -> Vec<Input> {
        use InputOrigin as O;
        let (dep, tool) = (
            (true, true),
            &[(READ_ONLY, "true"), (STAGE_PER_FILE, "true")],
        );
        let mut all = vec![
            input(&[], dep, O::Unspecified),
            input(&[("k", "v"), ("", "")], dep, O::Deps),
            input(&[], (false, true), O::RuntimeDeps),
            input(&[], (true, false), O::HashDeps),
            input(&[], (true, false), O::Read),
            input(&[(READ_ONLY, "true")], dep, O::Deps),
            input(&[(READ_ONLY, "false")], dep, O::Deps),
            input(&[(UNPACK_ROOT, "dir_x")], dep, O::Unspecified),
            input(&[(SOURCE_MAP_ANNOTATION, "true")], dep, O::Deps),
            input(&[(SCRATCH, "true")], (false, false), O::Scratch),
            input(&[(SCRATCH, "true")], (false, false), O::Unspecified),
            input(&[(CREDENTIAL, "true")], (false, false), O::Credentials),
            input(&[(DEFERRED_SRC, "")], dep, O::Src),
            input(&[], (false, false), O::RuntimeRead),
            input(&[], (true, false), O::Runner),
            input(&[], (false, true), O::Driver),
            input(&[], dep, O::Driver),
        ];
        let mut full = input(tool, dep, O::Tools);
        full.mode = InputMode::Tool;
        full.r#ref = rich_target_addr();
        for (k, v) in [
            (UNPACK_ROOT, "tools"),
            (SOURCE_MAP_ANNOTATION, "true"),
            (TOOL_HINT_ANNOTATION, "declare it"),
            ("é", "\n"),
        ] {
            full.annotations.insert(k.to_owned(), v.to_owned());
        }
        all.push(full);
        // These differ only in the `origin_id`, which is hashed. Drivers and heph give the first
        // four. The others are what the name of a group allows.
        for origin_id in [
            "dep|",
            "transitive_runtime_tool|lib",
            "template:src",
            "option|credential[0]|read|env.A B[1]|0",
            "dep|a|b",
            "|",
            " dep|a ",
            "\x1f\0é\\n\n",
        ] {
            all.push(Input {
                origin_id: origin_id.to_owned(),
                ..input(&[], dep, O::Deps)
            });
        }
        all
    }

    /// Two inputs that share a name, one with another name, and one whose name is
    /// not a word. A name is any text that an author wrote.
    fn named_inputs() -> Vec<Input> {
        let named = |name: &str, i| Input {
            dep_name: name.to_owned(),
            ..i
        };
        let dep = |flags| input(&[("k", "v")], flags, InputOrigin::Deps);
        vec![
            named("lib", dep((true, true))),
            named("lib", dep((false, true))),
            named("src", dep((true, false))),
            named("é \n\0", dep((true, true))),
        ]
    }

    /// The bytes that the `Hash` of a value feeds to its hasher. Def hashes are
    /// made with the `Hash` of an input.
    pub fn hashed_bytes(v: &impl Hash) -> Vec<u8> {
        struct Bytes(Vec<u8>);
        impl std::hash::Hasher for Bytes {
            fn write(&mut self, bytes: &[u8]) {
                self.0.extend_from_slice(bytes);
            }
            fn finish(&self) -> u64 {
                0
            }
        }
        let mut bytes = Bytes(Vec::new());
        v.hash(&mut bytes);
        bytes.0
    }

    fn there_and_back(i: &Input) -> Input {
        input_from_pb(sent(&input_to_pb(i).expect("goes out"))).expect("comes back")
    }

    /// Every field of an input. The origin is added by hand, because neither
    /// serde nor `Hash` covers it.
    fn shown(i: &Input) -> String {
        let json = serde_json::to_string(i).expect("json");
        format!("{json} {:?}", i.origin)
    }

    #[test]
    fn an_input_comes_back_the_same() {
        for i in every_input().into_iter().chain(named_inputs()) {
            let back = there_and_back(&i);
            assert_eq!(shown(&back), shown(&i));
            assert_eq!(hashed_bytes(&back), hashed_bytes(&i), "{}", shown(&i));
        }
    }

    /// The message of an input without a name has no `dep_name`, so its bytes are
    /// those that a side without the field writes. A name adds only that field.
    #[test]
    fn only_a_named_input_says_its_name() {
        let bytes = |i: &Input| input_to_pb(i).expect("goes out").encode_to_vec();
        for i in named_inputs() {
            let unnamed = Input {
                dep_name: String::new(),
                ..i.clone()
            };
            let sent = input_to_pb(&unnamed).expect("goes out");
            assert_eq!(sent.dep_name, None);
            // The tag (field 13, wire type 2), then the length.
            let name = i.dep_name.as_bytes();
            let len = u8::try_from(name.len()).expect("a short name");
            let mut wanted = bytes(&unnamed);
            wanted.extend([13 << 3 | 2, len]);
            wanted.extend(name);
            assert_eq!(bytes(&i), wanted, "{:?}", i.dep_name);
        }
    }

    /// A cache key holds the same numbers as a message.
    #[test]
    fn keys_number_as_the_schema_does() {
        for staging in [Staging::Copied, Staging::ReadOnly, Staging::ReadOnlyPerFile] {
            assert_eq!(staging_out(staging) as i32, i32::from(staging.number()));
        }
        for role in [
            Role::Dep,
            Role::Scratch,
            Role::Credential,
            Role::Runner,
            Role::RuntimeRead,
            Role::Src,
            Role::Driver,
        ] {
            assert_eq!(role_out(role) as i32, i32::from(role.number()));
        }
    }

    /// The receiver learns the kind of an input from its role alone, so the
    /// message's annotations hold nothing about it.
    #[test]
    fn each_kind_of_input_has_its_role() {
        use InputOrigin as O;
        let role = |notes: &[(&str, &str)], flags, origin| {
            let pb = input_to_pb(&input(notes, flags, origin)).expect("goes out");
            assert!(pb.annotations.is_empty());
            pb.role.expect("a role")
        };
        for (got, want) in [
            (role(&[], (true, true), O::Deps), pb::Role::Dep),
            (role(&[], (true, true), O::Tools), pb::Role::Dep),
            (role(&[], (true, false), O::Read), pb::Role::Dep),
            (
                role(&[(SCRATCH, "true")], (false, false), O::Unspecified),
                pb::Role::Scratch,
            ),
            (
                role(&[(CREDENTIAL, "true")], (false, false), O::Unspecified),
                pb::Role::Credential,
            ),
            (
                role(&[(DEFERRED_SRC, "")], (true, true), O::Src),
                pb::Role::Src,
            ),
            (role(&[], (true, false), O::Runner), pb::Role::Runner),
            (
                role(&[], (false, false), O::RuntimeRead),
                pb::Role::RuntimeRead,
            ),
            (role(&[], (false, true), O::Driver), pb::Role::Driver),
        ] {
            assert_eq!(got, EnumValue::from(want));
        }
    }

    /// The annotation decides, and the option that heph displays does not. An
    /// input declared under `scratch` without the annotation is a dependency.
    #[test]
    fn what_is_shown_does_not_decide() {
        let i = input(&[], (true, true), InputOrigin::Scratch);
        assert_eq!(
            input_to_pb(&i).expect("goes out").role,
            Some(pb::Role::Dep.into())
        );
        assert_eq!(shown(&there_and_back(&i)), shown(&i));

        // A plugin's own option may be called `runner`. heph must not use its
        // input as the runner of the target.
        let mut m = input_to_pb(&input(&[], (true, true), InputOrigin::Deps)).expect("goes out");
        m.declared = pb::InputDeclared {
            place: Some(pb::input_declared::Place::Option("runner".to_owned())),
            ..Default::default()
        }
        .into();
        let back = input_from_pb(sent(&m)).expect("comes back");
        assert_eq!(back.origin, InputOrigin::Unspecified);

        // A role that heph recognises by its origin gets that origin.
        m.role = Some(pb::Role::Driver.into());
        let back = input_from_pb(sent(&m)).expect("comes back");
        assert_eq!(back.origin, InputOrigin::Driver);
    }

    #[test]
    fn role_is_required_and_matches_its_flags() {
        let every = [(false, false), (false, true), (true, false), (true, true)];
        for (role, allowed) in [
            (pb::Role::Dep, &every[..]),
            (pb::Role::Driver, &every[..]),
            (pb::Role::Scratch, &every[..1]),
            (pb::Role::Credential, &every[..1]),
            (pb::Role::RuntimeRead, &every[..1]),
            (pb::Role::Runner, &every[2..3]),
            (pb::Role::Src, &every[3..]),
        ] {
            for (hashed, runtime) in every {
                let m = pb::Input {
                    role: Some(role.into()),
                    hashed: Some(hashed),
                    staged: Some(runtime),
                    ..message()
                };
                let taken = input_from_pb(sent(&m)).is_ok();
                let says = format!("{role:?} {hashed} {runtime}");
                assert_eq!(taken, allowed.contains(&(hashed, runtime)), "{says}");
            }
        }
        refused(
            input_to_pb(&input(&[], (false, false), InputOrigin::Runner)),
            "the input //d:x: Input.role is RUNNER, which has `hashed` true and `runtime` false, \
             and they are false and false",
        );
    }

    fn message() -> pb::Input {
        input_to_pb(&input(&[], (true, true), InputOrigin::Unspecified)).expect("goes out")
    }

    #[test]
    fn old_annotation_name_is_refused() {
        for name in TYPED {
            let mut m = message();
            m.annotations.insert(name.to_owned(), "true".to_owned());
            refused(
                input_from_pb(sent(&m)),
                &format!(
                    "the input //d:x: Input.annotations has {name:?}, which a field of Input says"
                ),
            );
        }
    }

    #[test]
    fn what_an_input_is_refused_for() {
        let with = |f: &dyn Fn(&mut pb::Input)| {
            let mut m = message();
            f(&mut m);
            input_from_pb(m)
        };
        let place = |place: Option<pb::input_declared::Place>| pb::InputDeclared {
            place,
            ..Default::default()
        };
        let of = |says: &str| format!("the input //d:x: {says}");
        refused(input_from_pb(pb::Input::default()), "Input.ref is missing");
        for (got, says) in [
            (with(&|m| m.mode = None), "Input.mode is missing"),
            (
                with(&|m| m.mode = Some(pb::InputMode::Unspecified.into())),
                "Input.mode is missing",
            ),
            (with(&|m| m.origin_id = None), "Input.origin_id is missing"),
            (
                with(&|m| m.origin_id = Some(String::new())),
                "Input.origin_id is empty",
            ),
            (
                with(&|m| m.dep_name = Some(String::new())),
                "Input.dep_name is empty",
            ),
            (with(&|m| m.hashed = None), "Input.hashed is missing"),
            (with(&|m| m.staged = None), "Input.staged is missing"),
            (with(&|m| m.role = None), "Input.role is missing"),
            (
                with(&|m| m.role = Some(pb::Role::Unspecified.into())),
                "Input.role is missing",
            ),
            (
                with(&|m| m.role = Some(EnumValue::Unknown(99))),
                "Input.role has the value 99, which is unknown",
            ),
            (
                with(&|m| m.staging = Some(pb::Staging::Unspecified.into())),
                "Input.staging is missing",
            ),
            (
                with(&|m| m.staging = Some(EnumValue::Unknown(99))),
                "Input.staging has the value 99, which is unknown",
            ),
            (
                with(&|m| m.unpack_root = Some("a/b".to_owned())),
                "Input.unpack_root is \"a/b\", and it is the name of one directory",
            ),
            (
                with(&|m| m.unpack_root = Some(String::new())),
                "Input.unpack_root is \"\", and it is the name of one directory",
            ),
            (
                with(&|m| m.declared = place(None).into()),
                "InputDeclared.place is missing",
            ),
            (
                with(&|m| {
                    let kind = pb::ReferenceKind::RuntimeRead.into();
                    m.declared = place(Some(pb::input_declared::Place::Reference(kind))).into();
                }),
                "InputDeclared.reference is REFERENCE_KIND_RUNTIME_READ, which makes no input \
                 with the role DEP",
            ),
        ] {
            refused(got, &of(says));
        }
    }

    #[test]
    fn what_does_not_cross_fails_the_sender() {
        let dep = (true, true);
        let link = Input {
            mode: InputMode::Link,
            ..input(&[], dep, InputOrigin::Deps)
        };
        let noted = |notes: &[(&str, &str)], flags| input(notes, flags, InputOrigin::Unspecified);
        for (i, says) in [
            (link, "an input that is a link does not cross"),
            (
                noted(&[(SOURCE_MAP_ANNOTATION, "false")], dep),
                "its annotation \"source_map\" is \"false\", which means nothing to heph",
            ),
            (
                noted(&[(SCRATCH, "1")], (false, false)),
                "its annotation \"scratch\" is \"1\", which means nothing to heph",
            ),
            (
                noted(&[(STAGE_PER_FILE, "true")], dep),
                "its annotations \"read_only\" and \"stage_per_file\" are None and \
                 Some(\"true\"), which is no way to stage an input",
            ),
            (
                noted(&[(SCRATCH, "true"), (CREDENTIAL, "true")], (false, false)),
                "it is marked as a SCRATCH and as a CREDENTIAL",
            ),
            (
                input(&[(CREDENTIAL, "true")], (false, false), InputOrigin::Driver),
                "it is marked as a CREDENTIAL and as a DRIVER",
            ),
        ] {
            refused(input_to_pb(&i), &format!("the input //d:x: {says}"));
        }
    }
}
