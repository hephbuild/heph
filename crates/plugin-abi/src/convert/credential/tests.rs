//! Declarations, material and configs of credentials come back as they were sent, and what lacks
//! something is refused.

use super::super::testing::{refused, sent};
use super::super::value::{text_value, value_to_pb};
use super::*;
use hcore::htvalue::Value;
use hplugin::credential::{ExpiryNote, helper_ty};
use serde_json::json;

pub(super) fn strings(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| (*s).to_owned()).collect()
}

fn claim() -> Claim {
    Claim {
        key: "default".to_owned(),
        label: "the profile `default`".to_owned(),
        clash: "both write it".to_owned(),
    }
}

fn accepted() -> AcceptedField {
    AcceptedField {
        name: "token".to_owned(),
        spellings: strings(&["token", "TOKEN"]),
        required: true,
        hint: Some("Say `token`.".to_owned()),
    }
}

fn kind() -> MaterialKindDecl {
    MaterialKindDecl::new("cloud", &["id", "secret"], &["session"])
        .with_aliases("secret", &["Secret", "SECRET"])
        .with_aliases("session", &["Session"])
}

/// Every field of a declaration that a plugin's presenter can set.
fn full_decl() -> PresenterDecl {
    let field = |name: &str, ty| HelperField::new(name, ty);
    PresenterDecl {
        env: vec![
            EnvName::Exact("B".to_owned()),
            EnvName::Indexed("A_".to_owned()),
        ],
        files: strings(&["b.cfg", "a.cfg"]),
        subdir: Some("sub".to_owned()),
        config_keys: strings(&["user", "command"]),
        merged_files: strings(&["merged"]),
        merges: false,
        shims: strings(&["shim"]),
        credential_shims: strings(&["each"]),
        accepts: vec![
            accepted(),
            AcceptedField {
                required: false,
                hint: None,
                ..accepted()
            },
        ],
        responds: true,
        reads_request: true,
        templated: false,
        kinds: vec![kind(), MaterialKindDecl::new("bare", &[], &[])],
        content_selectors: strings(&["REGION"]),
        env_prefixes: strings(&["A_"]),
        owned_names: strings(&["sub"]),
        uniform_claims: true,
        env_claim: Some(EnvClaim {
            names: strings(&["TOKEN"]),
            claim: Some(claim()),
            why: "a tool reads it first".to_owned(),
        }),
        helper_fields: vec![
            field("text", HelperFieldType::String),
            field("flag", HelperFieldType::Bool),
            field("number", HelperFieldType::Int),
            field("texts", HelperFieldType::Strings),
            field("one", HelperFieldType::OneOf(strings(&["a"]))),
            // The conversion neither sorts the values nor removes duplicates.
            field("some", HelperFieldType::OneOf(strings(&["b", "a", "b"]))),
        ],
        listener: Some(ListenerDecl {
            headers: strings(&["X-Token", "accept"]),
            body: true,
            unreachable_hint: "Present a file.".to_owned(),
        }),
    }
}

/// Every optional part is there, with only what it needs.
fn sparse_decl() -> PresenterDecl {
    PresenterDecl {
        merges: true,
        responds: true,
        env_claim: Some(EnvClaim {
            names: vec![],
            claim: None,
            why: String::new(),
        }),
        listener: Some(ListenerDecl::default()),
        ..PresenterDecl::default()
    }
}

/// `v` after a round trip through heph's own JSON.
fn today<T: serde::Serialize + serde::de::DeserializeOwned>(v: &T) -> T {
    serde_json::from_value(serde_json::to_value(v).expect("json")).expect("json")
}

/// Everything a plugin's presenter can declare arrives unchanged.
#[test]
fn a_declaration_crosses() {
    for decl in [full_decl(), sparse_decl(), PresenterDecl::default()] {
        let m = sent(&presenter_decl_to_pb(decl.clone()).expect("out"));
        let back = presenter_decl_from_pb(m).expect("back");
        assert_eq!(back, decl);
        assert_eq!(back, today(&decl));
    }
}

/// Settings do not imply any ability. A presenter with only a listener can have
/// them, and so can one with no ability.
#[test]
fn settings_go_with_no_ability() {
    for listener in [Some(ListenerDecl::default()), None] {
        let decl = PresenterDecl {
            helper_fields: vec![HelperField::new("a", HelperFieldType::Int)],
            listener,
            ..Default::default()
        };
        let m = sent(&presenter_decl_to_pb(decl.clone()).expect("out"));
        assert!(m.helper.is_unset());
        assert_eq!(m.listener.is_set(), decl.listener.is_some());
        assert_eq!(presenter_decl_from_pb(m).expect("back"), decl);
    }
}

/// An ability is there exactly when its message is. Either of the two lists,
/// `config_keys` and `merged_files`, is enough to say that a presenter merges.
#[test]
fn an_ability_is_its_message() {
    let m = presenter_decl_to_pb(PresenterDecl::default()).expect("out");
    assert!(m.merge.is_unset() && m.helper.is_unset() && m.listener.is_unset());
    let m = presenter_decl_to_pb(sparse_decl()).expect("out");
    assert!(m.merge.is_set() && m.helper.is_set() && m.listener.is_set());

    for decl in [
        PresenterDecl {
            config_keys: strings(&["k"]),
            ..Default::default()
        },
        PresenterDecl {
            merged_files: strings(&["f"]),
            ..Default::default()
        },
    ] {
        let m = presenter_decl_to_pb(decl.clone()).expect("out");
        assert!(m.merge.is_set());
        assert_eq!(presenter_decl_from_pb(m).expect("back"), decl);
        // `merges` beside the list adds nothing: the declaration is the same.
        let twice = PresenterDecl {
            merges: true,
            ..decl.clone()
        };
        let m = presenter_decl_to_pb(twice).expect("out");
        assert_eq!(presenter_decl_from_pb(m).expect("back"), decl);
    }
}

/// heph's type can hold these declarations, but the schema has no place for
/// them.
#[test]
fn a_declaration_that_has_no_place_is_refused() {
    let decl = PresenterDecl::default;
    for (decl, says) in [
        (
            PresenterDecl {
                templated: true,
                ..decl()
            },
            "it is templated, which only a presenter within heph can be",
        ),
        (
            PresenterDecl {
                reads_request: true,
                ..decl()
            },
            "it reads a helper's request and does not respond to one",
        ),
        (
            PresenterDecl {
                helper_fields: vec![HelperField::new("a", HelperFieldType::OneOf(vec![]))],
                ..decl()
            },
            "PresenterDecl.settings[0]: a: ParamType.Union.types is empty",
        ),
        (
            PresenterDecl {
                accepts: vec![AcceptedField {
                    spellings: vec![],
                    ..accepted()
                }],
                ..decl()
            },
            "PresenterDecl.accepts[0]: token: AcceptedField.spellings is empty, and it has at \
             least one",
        ),
        (
            PresenterDecl {
                kinds: vec![MaterialKindDecl::new("k", &["a"], &["a"])],
                ..decl()
            },
            "PresenterDecl.kinds[0]: k: MaterialKind.fields has \"a\" twice",
        ),
        (
            PresenterDecl {
                kinds: vec![MaterialKindDecl::new("k", &["a"], &[]).with_aliases("b", &["c"])],
                ..decl()
            },
            "PresenterDecl.kinds[0]: k: the aliases are of the field \"b\", which the kind \
             doesn't have",
        ),
    ] {
        refused(presenter_decl_to_pb(decl), says);
    }
}

#[test]
fn a_declaration_that_lacks_something_is_refused() {
    let edited = |edit: fn(&mut pb::PresenterDecl)| {
        let mut m = presenter_decl_to_pb(full_decl()).expect("out");
        edit(&mut m);
        presenter_decl_from_pb(m)
    };
    refused(
        edited(|m| m.env[1].name = None),
        "PresenterDecl.env[1]: EnvName.name is missing",
    );
    refused(
        edited(|m| m.accepts[0].name = None),
        "PresenterDecl.accepts[0]: AcceptedField.name is missing",
    );
    refused(
        edited(|m| m.accepts[1].spellings.clear()),
        "PresenterDecl.accepts[1]: token: AcceptedField.spellings is empty, and it has at least \
         one",
    );
    refused(
        edited(|m| m.kinds[0].name = None),
        "PresenterDecl.kinds[0]: MaterialKind.name is missing",
    );
    refused(
        edited(|m| m.kinds[0].fields[2].name = Some("id".to_owned())),
        "PresenterDecl.kinds[0]: cloud: MaterialKind.fields has \"id\" twice",
    );
    refused(
        edited(|m| m.kinds[0].fields[0].name = None),
        "PresenterDecl.kinds[0]: cloud: MaterialKind.Field.name is missing",
    );
    let env_claim = |edit: fn(&mut pb::EnvClaim)| {
        let mut m = presenter_decl_to_pb(full_decl()).expect("out");
        edit(m.env_claim.as_option_mut().expect("there"));
        presenter_decl_from_pb(m)
    };
    refused(
        env_claim(|c| c.why = None),
        "PresenterDecl.env_claim: EnvClaim.why is missing",
    );
    refused(
        env_claim(|c| c.claim = Some(pb::Claim::default()).into()),
        "PresenterDecl.env_claim: EnvClaim.claim: Claim.key is missing",
    );
}

/// A field of a helper has one of heph's five types, although a `ParamType` can
/// hold others. The error quotes the plugin's type as a BUILD file writes it.
#[test]
fn a_helpers_field_of_another_type_is_refused() {
    let read = |ty: &ParamType| {
        helper_field_from_pb(pb::SettingDecl {
            name: Some("f".to_owned()),
            ty: param_type_to_pb(ty).expect("out").into(),
            ..Default::default()
        })
    };
    for ty in [
        ParamType::Any,
        ParamType::Float,
        ParamType::Uint,
        ParamType::list(ParamType::Int),
        ParamType::map(ParamType::String),
        ParamType::Union(vec![ParamType::Literal("a".to_owned()), ParamType::Null]),
        helper_ty(),
    ] {
        let says = format!(
            "f: SettingDecl.ty is `{}`, and a presenter's setting is a string, a bool, an int, a \
             list of strings or one of some texts",
            ty.render()
        );
        refused(read(&ty), &says);
    }
    refused(
        helper_field_from_pb(pb::SettingDecl {
            name: Some("f".to_owned()),
            ..Default::default()
        }),
        "f: SettingDecl.ty is missing",
    );
}

/// heph's type keeps a kind's required fields together, wherever a plugin put
/// them in its list. They keep the plugin's order among themselves.
#[test]
fn a_kinds_fields_are_told_apart() {
    let mut m = material_kind_to_pb(&kind()).expect("out");
    m.fields.rotate_right(1);
    let back = material_kind_from_pb(sent(&m)).expect("back");
    assert_eq!(back, kind());
}

#[test]
fn a_plugins_declaration_crosses() {
    let decl = PluginCredentialDecl {
        ci_detectors: vec![
            CiDetector::new("", "CI"),
            CiDetector::new("b", "B").value("true"),
        ],
        id_token_providers: vec![
            IdTokenProvider::new("", "mint"),
            IdTokenProvider::new("c", "mint_c"),
        ],
    };
    for decl in [decl, PluginCredentialDecl::default()] {
        let m = sent(&credential_decl_to_pb(decl.clone()));
        let back = credential_decl_from_pb(m).expect("back");
        assert_eq!(back, decl);
        assert_eq!(back, today(&decl));
    }

    let detector = |name: Option<&str>, env: Option<&str>| {
        ci_detector_from_pb(pb::CiDetector {
            name: name.map(str::to_owned),
            env: env.map(str::to_owned),
            ..Default::default()
        })
    };
    refused(detector(Some(""), Some("CI")), "CiDetector.name is empty");
    refused(detector(None, None), "CiDetector.env is missing");
    let provider = |name: Option<&str>| {
        id_token_provider_from_pb(pb::IdTokenProvider {
            name: name.map(str::to_owned),
            ..Default::default()
        })
    };
    refused(provider(Some("")), "IdTokenProvider.name is empty");
    refused(provider(None), "IdTokenProvider.function is missing");
}

// ---- Material and config ----

pub(super) const SECRET: &str = "s3cr3t";

pub(super) fn material() -> Material {
    Material {
        fields: BTreeMap::from([
            ("token".to_owned(), SECRET.to_owned()),
            ("empty".to_owned(), String::new()),
        ]),
        files: BTreeMap::from([("key".to_owned(), PathBuf::from("/k/key.pem"))]),
        expires_at: Some(0),
        env_digest: None,
        expiry_note: None,
    }
}

/// [`Material`] can't be compared, but its JSON can.
#[track_caller]
pub(super) fn same_material(a: &Material, b: &Material) {
    let json = |m| serde_json::to_value(m).expect("json");
    assert_eq!(json(a), json(b));
}

/// The debug output of `shown` has the secret neither as text nor as bytes.
#[track_caller]
pub(super) fn hides(shown: &dyn std::fmt::Debug) {
    let text = format!("{shown:?}");
    assert!(!text.contains(SECRET), "{text}");
    let bytes = format!("{:?}", SECRET.as_bytes());
    let bytes = bytes.trim_matches(['[', ']']);
    assert!(!text.contains(bytes), "{text}");
}

/// heph's type also holds what a source said about where its material came from.
/// That part stays with heph and does not cross.
#[test]
fn material_crosses_without_its_origin() {
    for m in [material(), Material::default()] {
        let with_origin = Material {
            env_digest: Some("digest".to_owned()),
            expiry_note: Some(ExpiryNote::Ttl),
            ..m.clone()
        };
        let crossed = sent(&material_to_pb(with_origin).expect("out"));
        hides(&crossed);
        let back = material_from_pb(crossed);
        hides(&back);
        same_material(&back, &m);
    }
}

#[cfg(unix)]
#[test]
fn a_path_that_is_no_text_is_refused() {
    use std::os::unix::ffi::OsStrExt as _;
    let path = Path::new(std::ffi::OsStr::from_bytes(b"/k/\xff"));
    let m = Material {
        files: BTreeMap::from([("key".to_owned(), path.to_owned())]),
        ..Material::default()
    };
    refused(
        material_to_pb(m),
        "key: Material.files is \"/k/\\xFF\", which is no UTF-8",
    );
}

/// `config` as a field of a message.
fn field(config: Option<pb::Value>) -> MessageField<pb::Value> {
    config.into()
}

/// The message that is sent for `config`, and the JSON that comes back from it.
fn config_through(config: &serde_json::Value, templates: Templates) -> (pb::Value, String) {
    let m = config_to_pb(config, "config", templates).expect("out");
    let back = config_from_pb(field(Some(sent(&m))), "config", templates).expect("back");
    (m, back.to_string())
}

/// The JSON is the same to the byte, because a presenter decodes it and heph's
/// key covers it.
#[test]
fn a_config_crosses() {
    let config = json!({
        "z": null,
        "a": [true, "", "x", {}],
        "numbers": [0, -1, i64::MIN, i64::MAX, u64::MAX, 1.5, 3.0],
        "template": "a ${read://p:v} b ${own} $${c}",
        "nested": {"b": 1, "a": "${read://p:v}"},
    });
    for templates in [Templates::Allowed, Templates::Refused] {
        assert_eq!(config_through(&config, templates).1, config.to_string());
    }
}

/// A string is a template exactly where heph splits it, and only where the
/// schema has a place for one.
#[test]
fn a_config_has_templates_where_heph_splits() {
    use pb::value::Kind;
    let kind = |s: &str, templates| config_through(&json!(s), templates).0.kind;
    for s in ["${read://p:v}", "a${runtime_read://:v}b"] {
        let got = kind(s, Templates::Allowed);
        assert!(matches!(got, Some(Kind::Template(_))), "{s}: {got:?}");
        let got = kind(s, Templates::Refused);
        assert_eq!(got, Some(Kind::StringVal(s.to_owned())));
    }
    for s in ["", "${token}", "${file:key}", "$${read://p:v}"] {
        let got = kind(s, Templates::Allowed);
        assert_eq!(got, Some(Kind::StringVal(s.to_owned())));
    }
}

#[test]
fn a_config_without_a_json_form_is_refused() {
    let read = |v: &Value, templates| {
        let m = value_to_pb(v, Templates::Allowed).expect("out");
        config_from_pb(field(Some(m)), "X.config", templates)
    };
    let list = Value::List(vec![Value::Float(f64::NAN)]);
    refused(
        read(&list, Templates::Allowed),
        "X.config: the list[0]: NaN has no JSON form",
    );
    let split = text_value("${read://p:v}", Templates::Allowed);
    refused(
        read(&split, Templates::Refused),
        "X.config: Value.template is set, and a split reference of heph's has no place here",
    );
    refused(
        config_from_pb(field(None), "X.config", Templates::Allowed),
        "X.config is missing",
    );
}
