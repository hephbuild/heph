//! Errors as plain JSON, both ways: the text of every frame, and each typed
//! fact heph or a plugin can match on.

use crate::plain::{Plain, arm, choice, field, object};
use crate::shape::{Shape, Shaped as _, fields};
use anyhow::bail;
use hcore::diagnostic::{Diagnostic, Hint, HintKind, SourceLoc, Stage};
use hcore::hmemoizer::downcast_chain_ref;
use hcore::process::Exit;
use hmodel::htaddr::Addr;
use hplugin::cache_backend::{BackendFailure, FailureKind};
use hplugin::credential::sign_in::HostRefusal;
use hplugin::diagnostic::find_diagnostic;
use hplugin::driver::outputartifact::OutputArtifact;
use hplugin::error::{
    AfterProcess, CancelledError, CycleError, FailureArtifacts, FailureOutNotKept,
    FailureWriteBack, FixesNotWrittenWhy, ProcessFailed, RunExit, RunHints, error_frames,
    failure_artifacts, failure_out_not_kept, failure_write_back, is_cancelled,
    with_failure_artifacts, with_failure_write_back,
};
use serde_json::{Value as Json, json};

fn exit_to_plain(e: Exit) -> Json {
    match e {
        Exit::Code(c) => json!({"code": c}),
        Exit::Signal(s) => json!({"signal": s}),
    }
}

/// `err` as recorded: its frames, outermost first, and its typed facts. A
/// [`RunExit`] as the outermost frame has no text. What it says is in `exit`.
pub fn to_plain(err: &anyhow::Error) -> Json {
    let mut o = serde_json::Map::new();
    let marks = usize::from(err.downcast_ref::<RunExit>().is_some());
    let frames: Vec<String> = error_frames(err).into_iter().skip(marks).collect();
    o.insert("frames".into(), json!(frames));
    if is_cancelled(err) {
        o.insert("cancelled".into(), json!(true));
    }
    if let Some(exit) = hplugin::error::process_exit(err) {
        o.insert("exit".into(), exit_to_plain(exit));
    }
    // A diagnostic can also be the context of another error. The loop over the
    // causes below would miss that one.
    if let Some(d) = find_diagnostic(err) {
        o.insert("diagnostic".into(), diagnostic(d));
    }
    for cause in err.chain() {
        if let Some(CycleError { path }) = cause.downcast_ref() {
            o.insert("cycle".into(), path.to_plain());
        }
        if let Some(r) = cause.downcast_ref::<HostRefusal>() {
            o.insert("refusal".into(), r.to_plain());
        }
    }
    if let Some(FailureArtifacts(left)) = failure_artifacts(err) {
        o.insert("artifacts".into(), left.to_plain());
    }
    if let Some(FailureWriteBack(fixes)) = failure_write_back(err) {
        o.insert("write_back".into(), fixes.to_plain());
    }
    if let Some(why) = failure_out_not_kept(err) {
        o.insert("failure_out_not_kept".into(), json!(why));
    }
    if let Some(why) = downcast_chain_ref::<FixesNotWrittenWhy>(err) {
        o.insert("fixes_not_written".into(), why.to_plain());
    }
    if let Some(h) = downcast_chain_ref::<RunHints>(err) {
        o.insert("hints".into(), hints(&h.hints));
    }
    if downcast_chain_ref::<AfterProcess>(err).is_some() {
        o.insert("after_process".into(), json!(true));
    }
    match BackendFailure::kind_of(err) {
        FailureKind::Other => {}
        FailureKind::Auth => drop(o.insert("backend".into(), json!("auth"))),
        FailureKind::Skip => drop(o.insert("backend".into(), json!("skip"))),
    }
    Json::Object(o)
}

/// The names of the typed facts that `err` carries, as [`to_plain`] writes
/// them. A fact that is an enum has the name of its arm too.
pub fn facts(err: &anyhow::Error) -> Vec<String> {
    let plain = to_plain(err);
    let facts = plain.as_object().into_iter().flatten();
    let named = facts.filter(|(k, _)| *k != "frames").map(|(k, v)| match v {
        Json::String(which) => format!("{k} {which}"),
        Json::Object(o) if o.len() == 1 => {
            format!("{k} {}", o.keys().next().map_or("", String::as_str))
        }
        _ => k.clone(),
    });
    named.collect()
}

/// The shape of what [`to_plain`] writes. A fact that the error does not have is
/// left out.
pub fn shape() -> Shape {
    let diagnostic = || {
        fields! {
            "stage": String, "addr": Option<String>, "message": String,
            "location": Option<String>, "snippet": Option<String>,
            "hints": Vec<(String, String)>, "plugin": Option<String>,
            "truncated": bool, "restates_source": bool,
        }
    };
    let exit = || {
        Shape::Arms(vec![
            ("code", Some(Shape::Leaf)),
            ("signal", Some(Shape::Leaf)),
        ])
    };
    Shape::Sparse(vec![
        ("frames", Vec::<String>::shape()),
        ("cancelled", Shape::Solid),
        ("exit", Shape::Named("exit", exit, None)),
        ("diagnostic", Shape::Named("diagnostic", diagnostic, None)),
        ("cycle", Vec::<Addr>::shape()),
        ("refusal", HostRefusal::shape()),
        ("artifacts", Vec::<OutputArtifact>::shape()),
        ("write_back", Vec::<OutputArtifact>::shape()),
        ("failure_out_not_kept", Vec::<String>::shape()),
        ("fixes_not_written", FixesNotWrittenWhy::shape()),
        ("hints", Vec::<(String, String)>::shape()),
        ("after_process", Shape::Solid),
        ("backend", Shape::Leaf),
    ])
}

choice!(FixesNotWrittenWhy { ; Refused, WriteFailed, Unknown; });

fn hints(hints: &[Hint]) -> Json {
    let hints = hints.iter().map(|h| json!([h.kind.as_str(), h.text]));
    hints.collect::<Vec<_>>().into()
}

fn diagnostic(d: &Diagnostic) -> Json {
    let Diagnostic {
        stage,
        addr,
        message,
        location,
        snippet,
        hints: hinted,
        plugin,
        truncated,
        restates_source,
    } = d;
    json!({
        "stage": stage.as_str(),
        "addr": addr,
        "message": message,
        "location": location.as_ref().map(ToString::to_string),
        "snippet": snippet,
        "hints": hints(hinted),
        "plugin": plugin,
        "truncated": truncated,
        "restates_source": restates_source,
    })
}

/// The error a script describes: `"text"`, or `{"frames": [outermost, …],
/// "typed": {…}, …}`. The typed error is the innermost. What a failed run
/// leaves behind is wrapped around the frames.
pub fn from_plain(j: &Json) -> anyhow::Error {
    build(j).unwrap_or_else(|e| e.context(format!("the script's error {j} cannot be built")))
}

fn build(j: &Json) -> anyhow::Result<anyhow::Error> {
    if let Some(s) = j.as_str() {
        return Ok(anyhow::anyhow!("{s}"));
    }
    let known = [
        "frames",
        "typed",
        "after_process",
        "artifacts",
        "write_back",
        "fixes_not_written",
        "failure_out_not_kept",
    ];
    let o = object(j, "error", &known)?;
    let mut frames: Vec<String> = field(o, "frames")?;
    let mut err = match o.get("typed") {
        None => anyhow::Error::msg(frames.pop().unwrap_or_default()),
        Some(t) => match arm(t)? {
            ("cancelled", _) => CancelledError.into(),
            ("cycle", path) => CycleError {
                path: Plain::from_plain(path)?,
            }
            .into(),
            ("exit", code) => {
                let code = i32::from_plain(code)?;
                ProcessFailed::new(format!("exit status: {code}"), Some(Exit::Code(code))).into()
            }
            ("signal", n) => {
                let n = i32::from_plain(n)?;
                ProcessFailed::new(format!("signal: {n}"), Some(Exit::Signal(n))).into()
            }
            ("refusal", r) => HostRefusal::from_plain(r)?.into(),
            ("auth", inner) => BackendFailure::auth(from_plain(inner)),
            ("skip", inner) => BackendFailure::skip(from_plain(inner)),
            ("hinted", h) => {
                let o = object(h, "hinted", &["message", "hint"])?;
                let hint = Hint::new(HintKind::DidYouMean, field::<String>(o, "hint")?);
                RunHints::error(field(o, "message")?, vec![hint])
            }
            ("diagnostic", d) => {
                let known = [
                    "message",
                    "file",
                    "snippet",
                    "hint",
                    "addr",
                    "plugin",
                    "truncated",
                    "restates_source",
                    "over",
                ];
                let o = object(d, "diagnostic", &known)?;
                let mut d = Diagnostic::new(Stage::Eval, field::<String>(o, "message")?);
                if let Some(file) = field(o, "file")? {
                    let at = SourceLoc::checked(file, 3, 7).map_err(anyhow::Error::msg)?;
                    d = d.with_location(at);
                }
                if let Some(hint) = field::<Option<String>>(o, "hint")? {
                    d = d.with_hint(Hint::new(HintKind::DidYouMean, hint));
                }
                d.snippet = field(o, "snippet")?;
                d.addr = field(o, "addr")?;
                d.plugin = field(o, "plugin")?;
                d.truncated = field(o, "truncated")?;
                d.restates_source = field(o, "restates_source")?;
                match o.get("over") {
                    None => d.into(),
                    Some(cause) => from_plain(cause).context(d),
                }
            }
            (other, _) => bail!("no typed error {other:?}"),
        },
    };
    while let Some(f) = frames.pop() {
        err = err.context(f);
    }
    if field(o, "after_process")? {
        err = AfterProcess::mark(err);
    }
    err = with_failure_artifacts(err, field(o, "artifacts")?);
    err = with_failure_write_back(err, field(o, "write_back")?);
    if let Some(why) = field::<Option<FixesNotWrittenWhy>>(o, "fixes_not_written")? {
        err = err.context(why);
    }
    if let Some(why) = field::<Option<Vec<String>>>(o, "failure_out_not_kept")? {
        err = err.context(FailureOutNotKept(why));
    }
    Ok(err)
}
