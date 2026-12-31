//! The calls of a source: what heph asks it, what it answers, and what it asks
//! of heph while it runs.
//!
//! A source declares nothing, so there is no function for `SourceDecl`. What
//! heph checks for its builtin sources too (an empty command, the options of a
//! choice, a path within the state) is checked there and not here.

use super::super::value::Templates;
use super::super::{each, from_msg, missing, once, required, required_enum, required_msg};
use super::{
    config_from_pb, config_to_pb, material_from_pb, material_kind_from_pb, material_kind_to_pb,
    material_to_pb, path_to_pb,
};
use crate::convert::diag::errors::{exit_from_pb, exit_to_pb};
use crate::protocol::pb;
use anyhow::{Context as _, bail};
use buffa::{MessageField, ProtoBox};
use hplugin::credential::source::{
    Acquired, ChoiceFrom, ChoiceRequest, ChoiceSlot, Chosen, CommandExit, CommandOutput,
    CommandRequest, LoginRequest, MaterialKindDecl, ProbeOutcome, SessionStatus, SignInDecl,
    SignInReport, SignInStatus, Yield,
};
use hplugin::credential::{ExpiryNote, Material, NoJwtExp, kit};
use hplugin::error::Exit;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// heph refuses a reference in a source's config when it parses the
/// credential. What is left there is a text, whatever it looks like.
const TEXT: Templates = Templates::Refused;

// ---- yields ----

pub fn yields_request_to_pb(
    config: &serde_json::Value,
    kinds: &[MaterialKindDecl],
) -> anyhow::Result<pb::YieldsRequest> {
    Ok(pb::YieldsRequest {
        config: config_to_pb(config, "YieldsRequest.config", TEXT)?.into(),
        kinds: each(kinds, "YieldsRequest.kinds", material_kind_to_pb)?,
        __buffa_unknown_fields: Default::default(),
    })
}

pub fn yields_request_from_pb(
    r: pb::YieldsRequest,
) -> anyhow::Result<(serde_json::Value, Vec<MaterialKindDecl>)> {
    let pb::YieldsRequest {
        config,
        kinds,
        __buffa_unknown_fields: _,
    } = r;
    Ok((
        config_from_pb(config, "YieldsRequest.config", TEXT)?,
        each(kinds, "YieldsRequest.kinds", material_kind_from_pb)?,
    ))
}

pub fn yields_reply_to_pb(y: Yield) -> pb::YieldsReply {
    use pb::yields_reply::{Names, Unknown, Yields};
    let names = |names: BTreeSet<String>| {
        Box::new(Names {
            names: names.into_iter().collect(),
            __buffa_unknown_fields: Default::default(),
        })
    };
    pb::YieldsReply {
        yields: Some(match y {
            Yield::Fields(f) => Yields::Fields(names(f)),
            Yield::Files(f) => Yields::Files(names(f)),
            Yield::Deferred => Yields::from(Unknown {
                __buffa_unknown_fields: Default::default(),
            }),
            #[cfg(not(feature = "in-tree"))]
            _ => Yields::from(Unknown {
                __buffa_unknown_fields: Default::default(),
            }),
        }),
        __buffa_unknown_fields: Default::default(),
    }
}

pub fn yields_reply_from_pb(r: pb::YieldsReply) -> anyhow::Result<Yield> {
    use pb::yields_reply::{Names, Unknown, Yields};
    let pb::YieldsReply {
        yields,
        __buffa_unknown_fields: _,
    } = r;
    let names = |names: Names, field| {
        let Names {
            names,
            __buffa_unknown_fields: _,
        } = names;
        once(names.iter().map(String::as_str), field)?;
        anyhow::Ok(names.into_iter().collect())
    };
    Ok(match required(yields, "YieldsReply.yields")? {
        Yields::Fields(f) => Yield::Fields(names(*f, "YieldsReply.fields")?),
        Yields::Files(f) => Yield::Files(names(*f, "YieldsReply.files")?),
        Yields::Unknown(u) => {
            let Unknown {
                __buffa_unknown_fields: _,
            } = *u;
            Yield::Deferred
        }
    })
}

// ---- What a source is called with ----

/// What a source may use while it runs, beside its config. heph's own type for
/// it is a trait. Its `root` isn't here: it is `CreateRequest.workspace_root`,
/// the same for every call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Context {
    /// The number of the object that answers what the source asks of heph.
    pub cx: u32,
    pub state_dir: Option<PathBuf>,
    pub kinds: Vec<MaterialKindDecl>,
}

fn context_to_pb(c: &Context, field: &'static str) -> anyhow::Result<pb::SourceContext> {
    let Context {
        cx,
        state_dir,
        kinds,
    } = c;
    let state_dir = state_dir
        .as_deref()
        .map(|dir: &Path| path_to_pb(dir, "SourceContext.state_dir"));
    Ok(pb::SourceContext {
        cx: Some(*cx),
        state_dir: state_dir.transpose().context(field)?,
        kinds: each(kinds, "SourceContext.kinds", material_kind_to_pb).context(field)?,
        __buffa_unknown_fields: Default::default(),
    })
}

fn context_from_pb(
    c: MessageField<pb::SourceContext, impl ProtoBox<pb::SourceContext>>,
    field: &'static str,
) -> anyhow::Result<Context> {
    from_msg(c, field, |c| {
        let pb::SourceContext {
            cx,
            state_dir,
            kinds,
            __buffa_unknown_fields: _,
        } = c;
        Ok(Context {
            cx: required(cx, "SourceContext.cx")?,
            state_dir: state_dir.map(PathBuf::from),
            kinds: each(kinds, "SourceContext.kinds", material_kind_from_pb)?,
        })
    })
}

// ---- probe ----

pub fn probe_request_to_pb(
    context: &Context,
    config: &serde_json::Value,
) -> anyhow::Result<pb::SourceProbeRequest> {
    Ok(pb::SourceProbeRequest {
        context: context_to_pb(context, "SourceProbeRequest.context")?.into(),
        config: config_to_pb(config, "SourceProbeRequest.config", TEXT)?.into(),
        __buffa_unknown_fields: Default::default(),
    })
}

pub fn probe_request_from_pb(
    r: pb::SourceProbeRequest,
) -> anyhow::Result<(Context, serde_json::Value)> {
    let pb::SourceProbeRequest {
        context,
        config,
        __buffa_unknown_fields: _,
    } = r;
    Ok((
        context_from_pb(context, "SourceProbeRequest.context")?,
        config_from_pb(config, "SourceProbeRequest.config", TEXT)?,
    ))
}

pub fn probe_reply_to_pb(o: ProbeOutcome) -> pb::SourceProbeReply {
    use pb::source_probe_reply::{Applies, Outcome, Skip};
    pb::SourceProbeReply {
        outcome: Some(match o {
            ProbeOutcome::Applies => Outcome::from(Applies {
                __buffa_unknown_fields: Default::default(),
            }),
            variant!(ProbeOutcome::Skip {
                reason,
                sign_in_repairs,
            }) => Outcome::from(Skip {
                reason: Some(reason),
                sign_in_repairs: sign_in_repairs.then_some(true),
                __buffa_unknown_fields: Default::default(),
            }),
            #[cfg(not(feature = "in-tree"))]
            _ => return pb::SourceProbeReply::default(),
        }),
        __buffa_unknown_fields: Default::default(),
    }
}

pub fn probe_reply_from_pb(r: pb::SourceProbeReply) -> anyhow::Result<ProbeOutcome> {
    use pb::source_probe_reply::{Applies, Outcome, Skip};
    let pb::SourceProbeReply {
        outcome,
        __buffa_unknown_fields: _,
    } = r;
    Ok(match required(outcome, "SourceProbeReply.outcome")? {
        Outcome::Applies(a) => {
            let Applies {
                __buffa_unknown_fields: _,
            } = *a;
            ProbeOutcome::Applies
        }
        Outcome::Skip(s) => {
            let Skip {
                reason,
                sign_in_repairs,
                __buffa_unknown_fields: _,
            } = *s;
            let reason = required(reason, "SourceProbeReply.Skip.reason")?;
            match sign_in_repairs.unwrap_or(false) {
                true => ProbeOutcome::skip_until_sign_in(reason),
                false => ProbeOutcome::skip(reason),
            }
        }
    })
}

// ---- acquire ----

pub fn acquire_request_to_pb(
    context: &Context,
    config: &serde_json::Value,
) -> anyhow::Result<pb::AcquireRequest> {
    Ok(pb::AcquireRequest {
        context: context_to_pb(context, "AcquireRequest.context")?.into(),
        config: config_to_pb(config, "AcquireRequest.config", TEXT)?.into(),
        __buffa_unknown_fields: Default::default(),
    })
}

pub fn acquire_request_from_pb(
    r: pb::AcquireRequest,
) -> anyhow::Result<(Context, serde_json::Value)> {
    let pb::AcquireRequest {
        context,
        config,
        __buffa_unknown_fields: _,
    } = r;
    Ok((
        context_from_pb(context, "AcquireRequest.context")?,
        config_from_pb(config, "AcquireRequest.config", TEXT)?,
    ))
}

pub fn acquire_reply_to_pb(a: Acquired) -> anyhow::Result<pb::AcquireReply> {
    use pb::acquire_reply::Outcome;
    Ok(pb::AcquireReply {
        outcome: Some(match a {
            Acquired::Material(m) => Outcome::from(acquired_to_pb(m)?),
            variant!(Acquired::NeedsLogin { argv, reason }) => {
                Outcome::from(needs_login_to_pb(argv, reason))
            }
            #[cfg(not(feature = "in-tree"))]
            _ => bail!("an answer of a kind that this plugin does not know"),
        }),
        __buffa_unknown_fields: Default::default(),
    })
}

pub fn acquire_reply_from_pb(r: pb::AcquireReply) -> anyhow::Result<Acquired> {
    use pb::acquire_reply::Outcome;
    let pb::AcquireReply {
        outcome,
        __buffa_unknown_fields: _,
    } = r;
    Ok(match required(outcome, "AcquireReply.outcome")? {
        Outcome::Acquired(a) => Acquired::Material(acquired_from_pb(*a)?),
        Outcome::NeedsLogin(n) => needs_login_from_pb(*n),
    })
}

/// The material together with what [`material_to_pb`] leaves out.
fn acquired_to_pb(mut m: Material) -> anyhow::Result<pb::Acquired> {
    let env_digest = m.env_digest.take();
    let note = m.expiry_note.take();
    Ok(pb::Acquired {
        material: material_to_pb(m).context("Acquired.material")?.into(),
        env_digest,
        expiry_explanation: note
            .map(|note| pb::ExpiryExplanation {
                note: Some(expiry_note_to_pb(note).into()),
                __buffa_unknown_fields: Default::default(),
            })
            .into(),
        __buffa_unknown_fields: Default::default(),
    })
}

/// A note that this version has no word for is left out as a whole, since
/// [`ExpiryNote`] has no arm for it either.
fn acquired_from_pb(a: pb::Acquired) -> anyhow::Result<Material> {
    let pb::Acquired {
        material,
        env_digest,
        expiry_explanation,
        __buffa_unknown_fields: _,
    } = a;
    let note = expiry_explanation.into_option().and_then(|e| {
        let pb::ExpiryExplanation {
            note,
            __buffa_unknown_fields: _,
        } = e;
        note
    });
    let note = note.map(|n| {
        let field = "ExpiryExplanation.note";
        expiry_note_from_pb(required_enum(Some(n), field)?, field)
    });
    let mut m = material_from_pb(required_msg(material, "Acquired.material")?);
    m.env_digest = env_digest;
    m.expiry_note = note.transpose()?;
    Ok(m)
}

fn expiry_note_to_pb(n: ExpiryNote) -> pb::ExpiryNote {
    use pb::ExpiryNote as P;
    match n {
        ExpiryNote::Ttl => P::EXPIRY_NOTE_TTL,
        ExpiryNote::JwtExp => P::EXPIRY_NOTE_JWT_EXP,
        ExpiryNote::NoJwtExp(why) => match why {
            NoJwtExp::NotAString => P::EXPIRY_NOTE_JWT_NOT_A_STRING,
            NoJwtExp::NotAJwt => P::EXPIRY_NOTE_JWT_NOT_A_JWT,
            NoJwtExp::TooLarge => P::EXPIRY_NOTE_JWT_TOO_LARGE,
            NoJwtExp::NotBase64 => P::EXPIRY_NOTE_JWT_NOT_BASE64,
            NoJwtExp::NotJson => P::EXPIRY_NOTE_JWT_NOT_JSON,
            NoJwtExp::NoExp => P::EXPIRY_NOTE_JWT_NO_EXP,
            NoJwtExp::NotAnInteger => P::EXPIRY_NOTE_JWT_NOT_AN_INTEGER,
            NoJwtExp::Past => P::EXPIRY_NOTE_JWT_PAST,
            NoJwtExp::TooFar => P::EXPIRY_NOTE_JWT_TOO_FAR,
            #[cfg(not(feature = "in-tree"))]
            _ => P::EXPIRY_NOTE_UNSPECIFIED,
        },
        #[cfg(not(feature = "in-tree"))]
        _ => P::EXPIRY_NOTE_UNSPECIFIED,
    }
}

fn expiry_note_from_pb(n: pb::ExpiryNote, field: &'static str) -> anyhow::Result<ExpiryNote> {
    use pb::ExpiryNote as P;
    let why = match n {
        P::EXPIRY_NOTE_UNSPECIFIED => bail!(missing(field)),
        P::EXPIRY_NOTE_TTL => return Ok(ExpiryNote::Ttl),
        P::EXPIRY_NOTE_JWT_EXP => return Ok(ExpiryNote::JwtExp),
        P::EXPIRY_NOTE_JWT_NOT_A_STRING => NoJwtExp::NotAString,
        P::EXPIRY_NOTE_JWT_NOT_A_JWT => NoJwtExp::NotAJwt,
        P::EXPIRY_NOTE_JWT_TOO_LARGE => NoJwtExp::TooLarge,
        P::EXPIRY_NOTE_JWT_NOT_BASE64 => NoJwtExp::NotBase64,
        P::EXPIRY_NOTE_JWT_NOT_JSON => NoJwtExp::NotJson,
        P::EXPIRY_NOTE_JWT_NO_EXP => NoJwtExp::NoExp,
        P::EXPIRY_NOTE_JWT_NOT_AN_INTEGER => NoJwtExp::NotAnInteger,
        P::EXPIRY_NOTE_JWT_PAST => NoJwtExp::Past,
        P::EXPIRY_NOTE_JWT_TOO_FAR => NoJwtExp::TooFar,
    };
    Ok(ExpiryNote::NoJwtExp(why))
}

fn needs_login_to_pb(argv: Vec<Vec<String>>, reason: Option<String>) -> pb::NeedsLogin {
    let command = |argv| pb::needs_login::Command {
        argv,
        __buffa_unknown_fields: Default::default(),
    };
    pb::NeedsLogin {
        commands: argv.into_iter().map(command).collect(),
        reason,
        __buffa_unknown_fields: Default::default(),
    }
}

fn needs_login_from_pb(n: pb::NeedsLogin) -> Acquired {
    let pb::NeedsLogin {
        commands,
        reason,
        __buffa_unknown_fields: _,
    } = n;
    let argv = |c| {
        let pb::needs_login::Command {
            argv,
            __buffa_unknown_fields: _,
        } = c;
        argv
    };
    Acquired::needs_login(commands.into_iter().map(argv).collect(), reason)
}

// ---- describe_sign_in ----

pub fn describe_sign_in_request_to_pb(
    config: &serde_json::Value,
) -> anyhow::Result<pb::DescribeSignInRequest> {
    Ok(pb::DescribeSignInRequest {
        config: config_to_pb(config, "DescribeSignInRequest.config", TEXT)?.into(),
        __buffa_unknown_fields: Default::default(),
    })
}

pub fn describe_sign_in_request_from_pb(
    r: pb::DescribeSignInRequest,
) -> anyhow::Result<serde_json::Value> {
    let pb::DescribeSignInRequest {
        config,
        __buffa_unknown_fields: _,
    } = r;
    config_from_pb(config, "DescribeSignInRequest.config", TEXT)
}

pub fn describe_sign_in_reply_to_pb(d: Option<SignInDecl>) -> pb::DescribeSignInReply {
    let decl = |d| {
        take_apart!(let SignInDecl {
            state,
            pass_env,
            scopes,
        } = d);
        pb::SignInDecl {
            state_key: state,
            pass_env,
            scopes,
            __buffa_unknown_fields: Default::default(),
        }
    };
    pb::DescribeSignInReply {
        sign_in: d.map(decl).into(),
        __buffa_unknown_fields: Default::default(),
    }
}

pub fn describe_sign_in_reply_from_pb(r: pb::DescribeSignInReply) -> Option<SignInDecl> {
    let pb::DescribeSignInReply {
        sign_in,
        __buffa_unknown_fields: _,
    } = r;
    let pb::SignInDecl {
        state_key: state,
        pass_env,
        scopes,
        __buffa_unknown_fields: _,
    } = sign_in.into_option()?;
    Some(made!(SignInDecl::new(state) {
        pass_env,
        scopes,
    }))
}

// ---- login ----

pub fn login_request_to_pb(
    context: &Context,
    config: &serde_json::Value,
    req: LoginRequest,
) -> anyhow::Result<pb::LoginRequest> {
    take_apart!(let LoginRequest { reauth, rechoose } = req);
    Ok(pb::LoginRequest {
        context: context_to_pb(context, "LoginRequest.context")?.into(),
        config: config_to_pb(config, "LoginRequest.config", TEXT)?.into(),
        reauth: reauth.then_some(true),
        rechoose: rechoose.then_some(true),
        __buffa_unknown_fields: Default::default(),
    })
}

pub fn login_request_from_pb(
    r: pb::LoginRequest,
) -> anyhow::Result<(Context, serde_json::Value, LoginRequest)> {
    let pb::LoginRequest {
        context,
        config,
        reauth,
        rechoose,
        __buffa_unknown_fields: _,
    } = r;
    Ok((
        context_from_pb(context, "LoginRequest.context")?,
        config_from_pb(config, "LoginRequest.config", TEXT)?,
        made!(LoginRequest::default() {
            reauth: reauth.unwrap_or(false),
            rechoose: rechoose.unwrap_or(false),
        }),
    ))
}

/// How long a session lasts, as [`SignInReport`] and [`SessionStatus`] hold
/// it: the times are RFC 3339 texts.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Life {
    pub session_expires: Option<String>,
    pub token_expires: Option<String>,
    pub refreshable: bool,
}

pub fn login_reply_to_pb(r: SignInReport) -> pb::LoginReply {
    take_apart!(let SignInReport {
        subject,
        selections,
        session_expires,
        refreshable,
        token_expires,
    } = r);
    let life = Life {
        session_expires,
        token_expires,
        refreshable,
    };
    let selection = |(id, chosen)| {
        take_apart!(let Chosen { value, from } = chosen);
        pb::login_reply::Selection {
            id: Some(id),
            value: Some(value),
            origin: origin_to_pb(from).into(),
            __buffa_unknown_fields: Default::default(),
        }
    };
    pb::LoginReply {
        subject: Some(subject),
        selections: selections.into_iter().map(selection).collect(),
        life: life_to_pb(life).into(),
        __buffa_unknown_fields: Default::default(),
    }
}

pub fn login_reply_from_pb(r: pb::LoginReply) -> anyhow::Result<SignInReport> {
    let pb::LoginReply {
        subject,
        selections,
        life,
        __buffa_unknown_fields: _,
    } = r;
    let selection = |s| {
        let pb::login_reply::Selection {
            id,
            value,
            origin,
            __buffa_unknown_fields: _,
        } = s;
        let chosen = made!(Chosen::new(
            value: required(value, "LoginReply.Selection.value")?,
            from: from_msg(origin, "LoginReply.Selection.origin", origin_from_pb)?,
        ));
        Ok((required(id, "LoginReply.Selection.id")?, chosen))
    };
    let Life {
        session_expires,
        token_expires,
        refreshable,
    } = from_msg(life, "LoginReply.life", life_from_pb)?;
    Ok(made!(SignInReport::new(
        subject: required(subject, "LoginReply.subject")?,
    ) {
        selections: each(selections, "LoginReply.selections", selection)?,
        session_expires,
        refreshable,
        token_expires,
    }))
}

fn origin_to_pb(from: ChoiceFrom) -> pb::ChoiceOrigin {
    use pb::ChoiceFrom as P;
    let from = match from {
        ChoiceFrom::Declared => Some(P::CHOICE_FROM_DECLARED),
        ChoiceFrom::Env => Some(P::CHOICE_FROM_ENV),
        ChoiceFrom::Stored => Some(P::CHOICE_FROM_STORED),
        ChoiceFrom::Only => Some(P::CHOICE_FROM_ONLY),
        ChoiceFrom::Prompt => Some(P::CHOICE_FROM_PROMPT),
        ChoiceFrom::Other => None,
        #[cfg(not(feature = "in-tree"))]
        _ => None,
    };
    pb::ChoiceOrigin {
        from: from.map(Into::into),
        __buffa_unknown_fields: Default::default(),
    }
}

fn origin_from_pb(o: pb::ChoiceOrigin) -> anyhow::Result<ChoiceFrom> {
    use pb::ChoiceFrom as P;
    let pb::ChoiceOrigin {
        from,
        __buffa_unknown_fields: _,
    } = o;
    if from.is_none() {
        return Ok(ChoiceFrom::Other);
    }
    let field = "ChoiceOrigin.from";
    Ok(match required_enum(from, field)? {
        P::CHOICE_FROM_UNSPECIFIED => bail!(missing(field)),
        P::CHOICE_FROM_DECLARED => ChoiceFrom::Declared,
        P::CHOICE_FROM_ENV => ChoiceFrom::Env,
        P::CHOICE_FROM_STORED => ChoiceFrom::Stored,
        P::CHOICE_FROM_ONLY => ChoiceFrom::Only,
        P::CHOICE_FROM_PROMPT => ChoiceFrom::Prompt,
    })
}

const SESSION_EXPIRES: &str = "SessionLife.session_expires_at_unix_s";
const TOKEN_EXPIRES: &str = "SessionLife.token_expires_at_unix_s";

/// A time that the message can't hold is left out, as if it were not known.
/// heph only shows it, so it must not fail a sign-in that has succeeded.
fn life_to_pb(l: Life) -> pb::SessionLife {
    let Life {
        session_expires,
        token_expires,
        refreshable,
    } = l;
    let time = |text: Option<String>, field| {
        time_to_pb(&text?, field)
            .inspect_err(|e| tracing::warn!(error = %format!("{e:#}"), "told heph no such time"))
            .ok()
    };
    pb::SessionLife {
        session_expires_at_unix_s: time(session_expires, SESSION_EXPIRES),
        token_expires_at_unix_s: time(token_expires, TOKEN_EXPIRES),
        refreshable: refreshable.then_some(true),
        __buffa_unknown_fields: Default::default(),
    }
}

fn life_from_pb(l: pb::SessionLife) -> anyhow::Result<Life> {
    let pb::SessionLife {
        session_expires_at_unix_s,
        token_expires_at_unix_s,
        refreshable,
        __buffa_unknown_fields: _,
    } = l;
    let time = |secs: Option<u64>, field| secs.map(|s| time_from_pb(s, field)).transpose();
    Ok(Life {
        session_expires: time(session_expires_at_unix_s, SESSION_EXPIRES)?,
        token_expires: time(token_expires_at_unix_s, TOKEN_EXPIRES)?,
        refreshable: refreshable.unwrap_or(false),
    })
}

/// The second that an RFC 3339 text is in.
fn time_to_pb(text: &str, field: &'static str) -> anyhow::Result<u64> {
    let time = chrono::DateTime::parse_from_rfc3339(text)
        .with_context(|| format!("{field} is made from {text:?}, which is no RFC 3339 time"))?;
    match u64::try_from(time.timestamp()) {
        Ok(secs) => Ok(secs),
        Err(_) => bail!("{field} is made from {text:?}, which is before 1970"),
    }
}

/// The text that heph's own sources make of such a second.
fn time_from_pb(secs: u64, field: &'static str) -> anyhow::Result<String> {
    kit::rfc3339(secs).with_context(|| format!("{field} is {secs}, and no calendar has that time"))
}

// ---- status ----

pub fn status_request_to_pb(
    context: &Context,
    config: &serde_json::Value,
) -> anyhow::Result<pb::SignInStatusRequest> {
    Ok(pb::SignInStatusRequest {
        context: context_to_pb(context, "SignInStatusRequest.context")?.into(),
        config: config_to_pb(config, "SignInStatusRequest.config", TEXT)?.into(),
        __buffa_unknown_fields: Default::default(),
    })
}

pub fn status_request_from_pb(
    r: pb::SignInStatusRequest,
) -> anyhow::Result<(Context, serde_json::Value)> {
    let pb::SignInStatusRequest {
        context,
        config,
        __buffa_unknown_fields: _,
    } = r;
    Ok((
        context_from_pb(context, "SignInStatusRequest.context")?,
        config_from_pb(config, "SignInStatusRequest.config", TEXT)?,
    ))
}

pub fn status_reply_to_pb(s: SignInStatus) -> pb::SignInStatusReply {
    take_apart!(let SignInStatus {
        subject,
        choices,
        session,
    } = s);
    take_apart!(let SessionStatus {
        subject: session,
        token_expires,
        session_expires,
        refreshable,
    } = session);
    let life = Life {
        session_expires,
        token_expires,
        refreshable,
    };
    let choice = |c| {
        take_apart!(let ChoiceSlot {
            id,
            scope,
            declared,
        } = c);
        pb::sign_in_status_reply::Choice {
            id: Some(id),
            scope: Some(scope),
            declared,
            __buffa_unknown_fields: Default::default(),
        }
    };
    pb::SignInStatusReply {
        subject: Some(subject),
        choices: choices.into_iter().map(choice).collect(),
        session: Some(session),
        life: life_to_pb(life).into(),
        __buffa_unknown_fields: Default::default(),
    }
}

pub fn status_reply_from_pb(r: pb::SignInStatusReply) -> anyhow::Result<SignInStatus> {
    let pb::SignInStatusReply {
        subject,
        choices,
        session,
        life,
        __buffa_unknown_fields: _,
    } = r;
    let choice = |c| {
        let pb::sign_in_status_reply::Choice {
            id,
            scope,
            declared,
            __buffa_unknown_fields: _,
        } = c;
        Ok(made!(ChoiceSlot::new(
            id: required(id, "SignInStatusReply.Choice.id")?,
            scope: required(scope, "SignInStatusReply.Choice.scope")?,
        ) {
            declared,
        }))
    };
    let Life {
        session_expires,
        token_expires,
        refreshable,
    } = from_msg(life, "SignInStatusReply.life", life_from_pb)?;
    Ok(made!(SignInStatus::new(
        subject: required(subject, "SignInStatusReply.subject")?,
        session: made!(SessionStatus::new(
            subject: required(session, "SignInStatusReply.session")?,
        ) {
            token_expires,
            session_expires,
            refreshable,
        }),
    ) {
        choices: each(choices, "SignInStatusReply.choices", choice)?,
    }))
}

// ---- What a source asks of heph: its surroundings ----

pub fn env_request_to_pb(name: &str) -> pb::EnvRequest {
    pb::EnvRequest {
        name: Some(name.to_owned()),
        __buffa_unknown_fields: Default::default(),
    }
}

pub fn env_request_from_pb(r: pb::EnvRequest) -> anyhow::Result<String> {
    let pb::EnvRequest {
        name,
        __buffa_unknown_fields: _,
    } = r;
    required(name, "EnvRequest.name")
}

/// The value may be a secret, but heph's trait has a plain string for it. The
/// caller must not show it.
pub fn env_reply_to_pb(value: Option<String>) -> pb::EnvReply {
    pb::EnvReply {
        value,
        __buffa_unknown_fields: Default::default(),
    }
}

/// As for [`env_reply_to_pb`].
pub fn env_reply_from_pb(r: pb::EnvReply) -> Option<String> {
    let pb::EnvReply {
        value,
        __buffa_unknown_fields: _,
    } = r;
    value
}

pub fn resolves_request_to_pb(program: &str, runner: Option<&str>) -> pb::ResolvesRequest {
    pb::ResolvesRequest {
        program: Some(program.to_owned()),
        runner: runner.map(str::to_owned),
        __buffa_unknown_fields: Default::default(),
    }
}

/// The program, and the runner it would run in.
pub fn resolves_request_from_pb(
    r: pb::ResolvesRequest,
) -> anyhow::Result<(String, Option<String>)> {
    let pb::ResolvesRequest {
        program,
        runner,
        __buffa_unknown_fields: _,
    } = r;
    Ok((required(program, "ResolvesRequest.program")?, runner))
}

pub fn resolves_reply_to_pb(missing: Option<String>) -> pb::ResolvesReply {
    pb::ResolvesReply {
        missing,
        __buffa_unknown_fields: Default::default(),
    }
}

/// `None`: the program is found.
pub fn resolves_reply_from_pb(r: pb::ResolvesReply) -> Option<String> {
    let pb::ResolvesReply {
        missing,
        __buffa_unknown_fields: _,
    } = r;
    missing
}

// ---- What a source asks of heph: commands ----

pub fn run_command_request_to_pb(r: CommandRequest) -> pb::RunCommandRequest {
    take_apart!(let CommandRequest {
        argv,
        env,
        runner,
        timeout,
    } = r);
    pb::RunCommandRequest {
        argv,
        env: env_to_pb(env),
        runner,
        timeout_ms: Some(millis(timeout)),
        __buffa_unknown_fields: Default::default(),
    }
}

/// `env` in the order of its names.
pub fn run_command_request_from_pb(r: pb::RunCommandRequest) -> anyhow::Result<CommandRequest> {
    let pb::RunCommandRequest {
        argv,
        env,
        runner,
        timeout_ms,
        __buffa_unknown_fields: _,
    } = r;
    let timeout_ms = required(timeout_ms, "RunCommandRequest.timeout_ms")?;
    Ok(made!(CommandRequest::new(
        argv,
        timeout: Duration::from_millis(timeout_ms),
    ) {
        env: env.into_iter().collect(),
        runner,
    }))
}

/// For a name that is there twice, a process gets the last value, so the last
/// value is the one that is sent.
fn env_to_pb(env: Vec<(String, String)>) -> BTreeMap<String, String> {
    env.into_iter().collect()
}

/// Rounded up, so a command never gets less time than was asked for, and only
/// a zero timeout becomes 0. A timeout that is too large for a `u64` becomes
/// `u64::MAX`, which is 584 million years.
fn millis(timeout: Duration) -> u64 {
    let ms = timeout.as_nanos().div_ceil(1_000_000);
    u64::try_from(ms).unwrap_or(u64::MAX)
}

pub fn run_command_reply_to_pb(o: CommandOutput) -> pb::RunCommandReply {
    take_apart!(let CommandOutput { stdout } = o);
    pb::RunCommandReply {
        stdout: Some(stdout),
        __buffa_unknown_fields: Default::default(),
    }
}

pub fn run_command_reply_from_pb(r: pb::RunCommandReply) -> anyhow::Result<CommandOutput> {
    let pb::RunCommandReply {
        stdout,
        __buffa_unknown_fields: _,
    } = r;
    Ok(made!(CommandOutput::new(
        stdout: required(stdout, "RunCommandReply.stdout")?,
    )))
}

pub fn run_interactive_request_to_pb(r: CommandRequest) -> pb::RunInteractiveRequest {
    take_apart!(let CommandRequest {
        argv,
        env,
        runner,
        timeout,
    } = r);
    pb::RunInteractiveRequest {
        argv,
        env: env_to_pb(env),
        runner,
        timeout_ms: Some(millis(timeout)),
        __buffa_unknown_fields: Default::default(),
    }
}

/// `env` in the order of its names.
pub fn run_interactive_request_from_pb(
    r: pb::RunInteractiveRequest,
) -> anyhow::Result<CommandRequest> {
    let pb::RunInteractiveRequest {
        argv,
        env,
        runner,
        timeout_ms,
        __buffa_unknown_fields: _,
    } = r;
    let timeout_ms = required(timeout_ms, "RunInteractiveRequest.timeout_ms")?;
    Ok(made!(CommandRequest::new(
        argv,
        timeout: Duration::from_millis(timeout_ms),
    ) {
        env: env.into_iter().collect(),
        runner,
    }))
}

pub fn run_interactive_reply_to_pb(e: CommandExit) -> pb::RunInteractiveReply {
    use pb::run_interactive_reply::{End, TimedOut};
    pb::RunInteractiveReply {
        end: Some(match e {
            CommandExit::Code(code) => End::from(exit_to_pb(Exit::Code(code))),
            CommandExit::Signal(signal) => End::from(exit_to_pb(Exit::Signal(signal))),
            // The time is not sent: the source knows the timeout it asked for.
            CommandExit::TimedOut(_) => End::from(TimedOut {
                __buffa_unknown_fields: Default::default(),
            }),
            #[cfg(not(feature = "in-tree"))]
            _ => return pb::RunInteractiveReply::default(),
        }),
        __buffa_unknown_fields: Default::default(),
    }
}

/// `timeout` is the one of the [`CommandRequest`] that this answers.
pub fn run_interactive_reply_from_pb(
    r: pb::RunInteractiveReply,
    timeout: Duration,
) -> anyhow::Result<CommandExit> {
    use pb::run_interactive_reply::{End, TimedOut};
    let pb::RunInteractiveReply {
        end,
        __buffa_unknown_fields: _,
    } = r;
    Ok(match required(end, "RunInteractiveReply.end")? {
        End::Exit(exit) => match required(exit_from_pb(*exit), "ExitStatus.status")? {
            Exit::Code(code) => CommandExit::Code(code),
            Exit::Signal(signal) => CommandExit::Signal(signal),
        },
        End::TimedOut(t) => {
            let TimedOut {
                __buffa_unknown_fields: _,
            } = *t;
            CommandExit::TimedOut(timeout)
        }
    })
}

// ---- What a source asks of heph: choices ----

pub fn choose_request_to_pb(r: ChoiceRequest) -> pb::ChooseRequest {
    take_apart!(let ChoiceRequest {
        id,
        scope,
        subject,
        options,
        hint,
    } = r);
    pb::ChooseRequest {
        id: Some(id),
        scope: Some(scope),
        subject: Some(subject),
        options,
        hint,
        __buffa_unknown_fields: Default::default(),
    }
}

pub fn choose_request_from_pb(r: pb::ChooseRequest) -> anyhow::Result<ChoiceRequest> {
    let pb::ChooseRequest {
        id,
        scope,
        subject,
        options,
        hint,
        __buffa_unknown_fields: _,
    } = r;
    Ok(made!(ChoiceRequest::new(
        id: required(id, "ChooseRequest.id")?,
        scope: required(scope, "ChooseRequest.scope")?,
        subject: required(subject, "ChooseRequest.subject")?,
        options,
    ) {
        hint,
    }))
}

pub fn choose_reply_to_pb(c: Chosen) -> pb::ChooseReply {
    take_apart!(let Chosen { value, from } = c);
    pb::ChooseReply {
        value: Some(value),
        origin: origin_to_pb(from).into(),
        __buffa_unknown_fields: Default::default(),
    }
}

pub fn choose_reply_from_pb(r: pb::ChooseReply) -> anyhow::Result<Chosen> {
    let pb::ChooseReply {
        value,
        origin,
        __buffa_unknown_fields: _,
    } = r;
    Ok(made!(Chosen::new(
        value: required(value, "ChooseReply.value")?,
        from: from_msg(origin, "ChooseReply.origin", origin_from_pb)?,
    )))
}

pub fn choice_request_to_pb(id: &str, scope: &str) -> pb::ChoiceRequest {
    pb::ChoiceRequest {
        id: Some(id.to_owned()),
        scope: Some(scope.to_owned()),
        __buffa_unknown_fields: Default::default(),
    }
}

/// The choice's id and its scope.
pub fn choice_request_from_pb(r: pb::ChoiceRequest) -> anyhow::Result<(String, String)> {
    let pb::ChoiceRequest {
        id,
        scope,
        __buffa_unknown_fields: _,
    } = r;
    Ok((
        required(id, "ChoiceRequest.id")?,
        required(scope, "ChoiceRequest.scope")?,
    ))
}

pub fn choice_reply_to_pb(value: Option<String>) -> pb::ChoiceReply {
    pb::ChoiceReply {
        value,
        __buffa_unknown_fields: Default::default(),
    }
}

/// `None`: none is stored.
pub fn choice_reply_from_pb(r: pb::ChoiceReply) -> Option<String> {
    let pb::ChoiceReply {
        value,
        __buffa_unknown_fields: _,
    } = r;
    value
}

// ---- What a source asks of heph: its state ----

pub fn state_read_request_to_pb(path: &str) -> pb::StateReadRequest {
    pb::StateReadRequest {
        path: Some(path.to_owned()),
        __buffa_unknown_fields: Default::default(),
    }
}

pub fn state_read_request_from_pb(r: pb::StateReadRequest) -> anyhow::Result<String> {
    let pb::StateReadRequest {
        path,
        __buffa_unknown_fields: _,
    } = r;
    required(path, "StateReadRequest.path")
}

/// The content is a secret, but heph's trait has plain bytes for it. The
/// caller must not show it.
pub fn state_read_reply_to_pb(content: Option<Vec<u8>>) -> pb::StateReadReply {
    pb::StateReadReply {
        content,
        __buffa_unknown_fields: Default::default(),
    }
}

/// `None`: there is no such file. As for [`state_read_reply_to_pb`].
pub fn state_read_reply_from_pb(r: pb::StateReadReply) -> Option<Vec<u8>> {
    let pb::StateReadReply {
        content,
        __buffa_unknown_fields: _,
    } = r;
    content
}

/// As for [`state_read_reply_to_pb`].
pub fn state_write_request_to_pb(path: &str, content: &[u8]) -> pb::StateWriteRequest {
    pb::StateWriteRequest {
        path: Some(path.to_owned()),
        content: Some(content.to_owned()),
        __buffa_unknown_fields: Default::default(),
    }
}

/// The path and the content. As for [`state_read_reply_to_pb`].
pub fn state_write_request_from_pb(r: pb::StateWriteRequest) -> anyhow::Result<(String, Vec<u8>)> {
    let pb::StateWriteRequest {
        path,
        content,
        __buffa_unknown_fields: _,
    } = r;
    Ok((
        required(path, "StateWriteRequest.path")?,
        required(content, "StateWriteRequest.content")?,
    ))
}

pub fn state_remove_request_to_pb(path: &str) -> pb::StateRemoveRequest {
    pb::StateRemoveRequest {
        path: Some(path.to_owned()),
        __buffa_unknown_fields: Default::default(),
    }
}

pub fn state_remove_request_from_pb(r: pb::StateRemoveRequest) -> anyhow::Result<String> {
    let pb::StateRemoveRequest {
        path,
        __buffa_unknown_fields: _,
    } = r;
    required(path, "StateRemoveRequest.path")
}

#[cfg(test)]
mod tests;
