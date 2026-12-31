//! `http_fetch` with a credential that answers for one URL at a time.
//!
//! For a URL, the presenter answers with the headers that authenticate a GET of
//! it, as that of `heph.http_fetch.bearer` does. It refuses a URL that the
//! credential does not cover.
//!
//! The driver asks through [`CredentialMount::helper`], in this process. It asks
//! just before each request, so the headers are as fresh as the credential's
//! source allows. They are never stored.
//!
//! A credential made for another tool, such as git, has a helper too, and only
//! its answer shows that it is of no use here. The fetch then fails before
//! anything goes to the server.
//!
//! This module and `hfetch` check every answer, whichever presenter it comes
//! from. An error names the credential and the header, never a value.

use super::auth;
use anyhow::Context as _;
use hplugin::credential::kit::{HttpHelperAnswer, HttpHelperRequest, parse_http_helper_answer};
use hplugin::credential::{CredentialHelper, PresenterFailed};
use hplugin::driver::CredentialMount;

/// The largest answer that is used. No server accepts headers of this size.
///
/// This limit must never become smaller, as the contract on
/// [`HttpHelperRequest`] says.
const ANSWER_MAX: usize = 64 * 1024;

/// The helper of the only credential of a run.
#[derive(Debug)]
pub(crate) struct Helper<'a> {
    /// The credential's address, for messages.
    credential: String,
    helper: &'a CredentialHelper,
    /// The target's own headers. The credential may not set one of these.
    own: &'a [(String, String)],
}

impl<'a> Helper<'a> {
    /// The helper among `mounts`, or `None` when no credential is used through
    /// one.
    ///
    /// When a credential has a netrc, the fetch uses the netrc. A credential
    /// beside it that also presents something to a tool, such as git's, is then
    /// not for this fetch. One that has only a helper is, and is refused.
    ///
    /// A credential that is used through its helper must be the only one of the
    /// target, because a request carries one identity. Only the helper knows
    /// which URLs it covers, so this code cannot choose between it and another
    /// credential.
    pub(crate) fn among(
        mounts: &'a [CredentialMount],
        own: &'a [(String, String)],
    ) -> anyhow::Result<Option<Self>> {
        let by_netrc = mounts.iter().any(|m| auth::netrc_path(m).is_some());
        let Some((at, mount, helper)) = mounts
            .iter()
            .enumerate()
            .filter(|(_, m)| !by_netrc || (m.is_only_helper() && auth::netrc_path(m).is_none()))
            .find_map(|(at, m)| Some((at, m, m.helper.as_ref()?)))
        else {
            return Ok(None);
        };
        let credential = mount.addr.format();
        let others: Vec<String> = mounts
            .iter()
            .enumerate()
            .filter(|(i, _)| *i != at)
            .map(|(_, m)| m.addr.format())
            .collect();
        anyhow::ensure!(
            others.is_empty(),
            "credential {credential} must be the only one in `credentials`, which also names {}: a \
             request carries one identity, so keep only the credential for this url",
            others.join(", ")
        );
        Ok(Some(Self {
            credential,
            helper,
            own,
        }))
    }

    async fn ask(&self, url: &str) -> anyhow::Result<hfetch::CredentialHeaders> {
        let request = HttpHelperRequest::new(url).encode()?;
        let answer = self
            .helper
            .ask(None, request.as_bytes())
            .await
            .map_err(explain)?;
        anyhow::ensure!(
            answer.len() <= ANSWER_MAX,
            "the credential answered more than {ANSWER_MAX} bytes"
        );
        let answer = parse_http_helper_answer(&answer).with_context(|| {
            format!(
                "the credential did not answer with HTTP headers. {}",
                auth::OTHER_TOOL
            )
        })?;
        let headers = match answer {
            HttpHelperAnswer::Headers(headers) => headers,
            // A refusal is an answer, which heph passes on as it is, so a URL that
            // it quotes still has its query.
            HttpHelperAnswer::Refused(reason) => {
                anyhow::bail!(hfetch::redact_urls(&reason).into_owned())
            }
        };
        hfetch::CredentialHeaders::checked(headers, self.own)
            .context("the credential's answer cannot be sent")
    }

    /// The [`Refused`] for `err`, the failure of a GET of `url` with this
    /// credential. `None` when no server answered.
    pub(crate) fn refused(&self, err: &anyhow::Error, url: &str) -> Option<Refused> {
        let answer = hfetch::status_error(err)?;
        Some(Refused {
            credential: self.credential.clone(),
            url: hfetch::redact_url(url).into_owned(),
            status: answer.status(),
            reason: answer.reason(),
            code: answer.code().map(str::to_string),
            answered_by: answer.answered_by().map(str::to_string),
        })
    }
}

/// What `err`, the failure to get headers for a URL, tells the user.
///
/// A presenter for HTTP requests answers a request that it does not
/// authenticate with [`HttpHelperAnswer::Refused`]. So an error of a presenter
/// may come from one for another tool, which cannot parse the request, and the
/// message adds what to do about that. heph has already cut the query of a URL
/// that the presenter quoted.
fn explain(err: anyhow::Error) -> anyhow::Error {
    let Some(PresenterFailed(cause)) = err.downcast_ref::<PresenterFailed>() else {
        return err;
    };
    anyhow::anyhow!("{cause:#}. {}", auth::OTHER_TOOL)
}

impl hfetch::HeaderSource for Helper<'_> {
    fn headers<'a>(&'a self, url: &'a str) -> hfetch::HeadersFuture<'a> {
        Box::pin(async move {
            self.ask(url).await.with_context(|| {
                format!(
                    "credential {}: get the headers for GET {}",
                    self.credential,
                    hfetch::redact_url(url)
                )
            })
        })
    }
}

/// A server answered with something other than the file, to a fetch that used
/// the credential of a [`Helper`]. It replaces the error of the HTTP library.
#[derive(Debug)]
pub(crate) struct Refused {
    credential: String,
    /// The url requested, without its query.
    url: String,
    status: u16,
    /// Why the answer is not the file, when it is not a 4xx or 5xx.
    reason: Option<&'static str>,
    /// The server's own error code.
    code: Option<String>,
    /// The url that answered, when that request did not carry the credential.
    answered_by: Option<String>,
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self {
            credential,
            url,
            status,
            reason,
            code,
            answered_by,
        } = self;
        let code = code.as_ref().map(|c| format!(" {c}")).unwrap_or_default();
        if let Some(other) = answered_by {
            return write!(
                f,
                "GET {url} was redirected to {other}, which answered HTTP {status}{code}. heph \
                 does not send credential {credential} to another server. If the link should \
                 work by itself, it may have expired: retry. If {other} needs the credential, \
                 use its url in `url` and add its host to the credential."
            );
        }
        write!(
            f,
            "the server answered HTTP {status}{code} for GET {url} with credential {credential}"
        )?;
        match status {
            400 => write!(
                f,
                ": the server rejected the request: check the url; the credential may also be \
                 malformed or expired (if it comes from a login, `heph auth login {credential}`)"
            ),
            401 => write!(
                f,
                ": the server rejected the credential: check that it is current and meant for \
                 this server; if it comes from a login, run `heph auth login {credential}`"
            ),
            403 => write!(
                f,
                ": the server refused the request: the key or signature was rejected, the \
                 credential has no access, or nothing is there (the code, when shown, says \
                 which). `heph auth explain {credential}` shows which source won"
            ),
            404 => f.write_str(
                ": nothing exists at this url, or nothing the credential may see; check the url, \
                 then the credential's access",
            ),
            // `hfetch` follows every redirect with a usable `Location`, so this
            // one has none.
            300..=399 => f.write_str(
                ": this is not the file; check the url's host, and the region if the url or the \
                 credential names one",
            ),
            _ => match reason {
                Some(why) => write!(f, ": {why}"),
                None => Ok(()),
            },
        }
    }
}

impl std::error::Error for Refused {}

#[cfg(test)]
#[path = "helper_tests.rs"]
mod tests;
