//! What a user reads when a plugin is refused, and when a target needs what
//! its plugin, its heph or the link or host in between lacks.
//!
//! A [`Refused`] is made by the [`PluginId`] it is about. Its `reason` and
//! `upgrade` are for `--json`, its message is one line for a human. Whatever
//! came from a manifest, a library or a hello is cut and escaped on its way
//! into the message.

use super::show::quoted_list;
use super::{
    Malformed, NAME_MAX_BYTES, NoConnection, NoNumber, OffReason, REFUSAL_SHOWN_BYTES, Refusal,
    Side, Switch, shown,
};
use crate::feature::{Absent, Why};
use std::fmt;

/// How much of a version, and of a path, a URL or an address, is shown.
const VERSION_SHOWN_BYTES: usize = 64;
const PLACE_SHOWN_BYTES: usize = 1024;

/// Which refusal it is. The set is open; a word once printed is there for good.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Reason {
    PluginTooNew,
    HephLacksFeature,
    HostLacksFeature,
    PluginTooOld,
    PluginLacksFeature,
    BuiltBeforeProtocol,
    LoadFailed,
    NothingShared,
    Broken,
    ManifestMismatch,
    NotImplemented,
    HostRefused,
}

impl Reason {
    /// The word `--json` gives.
    #[must_use]
    pub fn code(self) -> &'static str {
        match self {
            Reason::PluginTooNew => "plugin_too_new",
            Reason::HephLacksFeature => "heph_lacks_feature",
            Reason::HostLacksFeature => "host_lacks_feature",
            Reason::PluginTooOld => "plugin_too_old",
            Reason::PluginLacksFeature => "plugin_lacks_feature",
            Reason::BuiltBeforeProtocol => "built_before_protocol",
            Reason::LoadFailed => "load_failed",
            Reason::NothingShared => "nothing_shared",
            Reason::Broken => "broken",
            Reason::ManifestMismatch => "manifest_mismatch",
            Reason::NotImplemented => "not_implemented",
            Reason::HostRefused => "host_refused",
        }
    }
}

/// Why a plugin is not loaded.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct Refused {
    pub reason: Reason,
    /// The feature it is about. Where it is about several, the first.
    pub feature: Option<String>,
    /// The side whose upgrade helps, if one does.
    pub upgrade: Option<Side>,
    pub message: String,
}

/// Why one target of a loaded plugin cannot run: it needs a feature that is
/// off. The plugin's name and version are what the config and its manifest
/// say, and the feature's name can be the plugin's word: only `message` is
/// cut and escaped.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct TargetLacks {
    pub plugin: String,
    pub version: Option<String>,
    /// The full name of the host that it runs on, if it is a guest.
    pub host: Option<String>,
    pub feature: String,
    pub reason: Reason,
    /// The side whose upgrade helps, if one does.
    pub upgrade: Option<Side>,
    pub message: String,
}

/// How the entry of a plugin from before the protocol got into the config.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Entry<'a> {
    /// By URL, in this config file; in several, joined for the message.
    Url { config: &'a str },
    /// It did not: a command was given the manifest's URL.
    Given,
    /// By `path:`, so it is built here.
    Path,
}

/// A plugin as messages name it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PluginId {
    /// Its name in the config.
    pub name: String,
    /// `None` while no manifest was read.
    pub version: Option<String>,
    /// Where its manifest is from: a URL or a path.
    pub manifest: Option<String>,
    /// The library that was opened.
    pub library: Option<String>,
    /// Of a guest: the host that runs it. Messages name it instead of the
    /// manifest and the library.
    pub host: Option<OnHost>,
}

/// The host that a guest runs on, as messages name it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OnHost {
    /// `<plugin>.<name>`.
    pub host: String,
    /// The plugin that has it, and its version.
    pub plugin: String,
    pub version: Option<String>,
    /// Whether it answers for its guests itself. Then a guest lacks what the
    /// host lacks, and only a newer host helps.
    pub answers: bool,
}

impl OnHost {
    /// `on`, if it answers for the guest that runs on it.
    #[must_use]
    pub fn answering(on: Option<&Self>) -> Option<&Self> {
        on.filter(|on| on.answers)
    }

    /// `host "wasm.module" of plugin "wasm"`
    #[must_use]
    pub fn full(&self) -> String {
        format!(
            "host {} of plugin {}",
            quoted(&self.host),
            quoted(&self.plugin)
        )
    }

    /// What helps a guest that its host answers for:
    /// `a newer release of plugin "wasm"`.
    #[must_use]
    pub fn newer(&self) -> String {
        format!("a newer release of plugin {}", quoted(&self.plugin))
    }
}

/// What stands before the error of a host that did not open a guest. As the
/// context of that error it tells it from every other one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotOpened(String);

impl fmt::Display for NotOpened {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// What one use of a plugin needs and does not get.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lacking {
    pub feature: String,
    pub reason: Reason,
    pub upgrade: Option<Side>,
    /// Who lacks it, what does not work without it and what to do.
    pub text: String,
}

impl From<Absent> for Lacking {
    fn from(absent: Absent) -> Self {
        let side = absent.feature.side;
        let of = |side| match side {
            Side::Heph => Reason::HephLacksFeature,
            Side::Plugin => Reason::PluginLacksFeature,
        };
        let (reason, upgrade) = match absent.why {
            Why::Predates => (of(side), Some(side)),
            Why::OtherPredates => (of(side.other()), Some(side.other())),
            Why::LeftOut => (Reason::PluginLacksFeature, Some(Side::Plugin)),
            Why::Differs => (of(side), None),
            Why::Switch(_) => (Reason::HephLacksFeature, None),
            Why::HostCannotCarry => (Reason::HostLacksFeature, None),
            Why::NotImplemented => (Reason::NotImplemented, None),
        };
        Self {
            feature: absent.feature.name.to_owned(),
            reason,
            upgrade,
            text: absent.to_string(),
        }
    }
}

/// A name in quotes, as short as a feature's.
fn quoted(name: &str) -> String {
    format!("\"{}\"", shown(name, NAME_MAX_BYTES))
}

fn place(text: &str) -> String {
    shown(text, PLACE_SHOWN_BYTES)
}

/// The end of every sentence about two trees.
const ONE_COMMIT: &str = "Build both from one commit, or use a released plugin.";

/// Who needs a feature, for the sentences that are the same whoever it is.
struct Needs<'a> {
    /// What the sentence starts with: a plugin or heph.
    who: &'a dyn fmt::Display,
    /// The two sides, where they were built from different trees.
    both: &'a dyn fmt::Display,
    /// What is between the two.
    link: &'a dyn fmt::Display,
}

impl PluginId {
    /// `plugin "go"`
    fn bare(&self) -> String {
        format!("plugin {}", quoted(&self.name))
    }

    /// `plugin "go" 1.4.0`
    fn versioned(&self) -> String {
        let bare = self.bare();
        match &self.version {
            Some(version) => format!("{bare} {}", shown(version, VERSION_SHOWN_BYTES)),
            None => bare,
        }
    }

    /// ` (manifest <src>)`, or nothing. Of a guest:
    /// ` (on host "wasm.module" of plugin "wasm" 1.0.0)`.
    fn at_manifest(&self) -> String {
        if let Some(on) = &self.host {
            let of = PluginId {
                name: on.plugin.clone(),
                version: on.version.clone(),
                ..Self::default()
            };
            return format!(" (on host {} of {})", quoted(&on.host), of.versioned());
        }
        let manifest = self.manifest.as_deref();
        manifest.map_or_else(String::new, |m| format!(" (manifest {})", place(m)))
    }

    /// ` (<path>)`, or what is known instead.
    fn at_library(&self) -> String {
        let library = self.library.as_deref().filter(|_| self.host.is_none());
        library.map_or_else(|| self.at_manifest(), |l| format!(" ({})", place(l)))
    }

    /// `plugin "go" 1.4.0 (manifest <src>)`
    fn full(&self) -> String {
        self.versioned() + &self.at_manifest()
    }

    /// The host that answers for the plugin, if one does.
    fn answered_by(&self) -> Option<&OnHost> {
        OnHost::answering(self.host.as_ref())
    }

    fn install_newer(&self) -> String {
        match self.answered_by() {
            Some(on) => format!("Install {}.", on.newer()),
            None => format!("Install a newer release of {}.", quoted(&self.name)),
        }
    }

    /// Who has to be newer where the plugin is too old. It is no upgrade of a
    /// guest that its host answers for.
    fn upgrade_plugin(&self) -> Option<Side> {
        self.answered_by().is_none().then_some(Side::Plugin)
    }

    fn upgrade_heph(&self) -> String {
        let name = quoted(&self.name);
        format!("Upgrade heph, or use an older release of {name}.")
    }

    /// The plugin itself is wrong: what to do for who only uses it, and
    /// `yourself` for who builds it. Which of them reads it is not known.
    fn replace(&self, yourself: &str) -> String {
        format!(
            "Use another release of {}, or report this to its author. If you build it yourself, \
             {yourself}.",
            quoted(&self.name)
        )
    }

    /// One side leaves out what its number has, so newer is not surely better.
    fn either_release(&self) -> String {
        format!("Use another release of heph or of {}.", quoted(&self.name))
    }

    /// The two sides do not come together: [`Offer::settle`] and
    /// [`Offer::check_manifest`] give this.
    ///
    /// [`Offer::settle`]: super::Offer::settle
    /// [`Offer::check_manifest`]: super::Offer::check_manifest
    #[must_use]
    pub fn no_connection(&self, no: &NoConnection) -> Refused {
        match &no.refusal {
            Refusal::Malformed { heph, plugin } => self.malformed(heph.as_ref(), plugin.as_ref()),
            Refusal::NoNumber(NoNumber::PluginTooNew { needs, speaks }) => {
                let held_back = no.is_held_back();
                let rest = if held_back {
                    let var = Switch::Max.var();
                    format!("{var} keeps this heph at {speaks}. Unset it.")
                } else {
                    let speaks = no.speaks;
                    format!("this heph speaks up to {speaks}. {}", self.upgrade_heph())
                };
                Refused {
                    reason: Reason::PluginTooNew,
                    feature: None,
                    upgrade: (!held_back).then_some(Side::Heph),
                    message: format!("{} needs protocol {needs} or newer; {rest}", self.full()),
                }
            }
            Refusal::NoNumber(NoNumber::PluginTooOld { speaks, needs }) => Refused {
                reason: Reason::PluginTooOld,
                feature: None,
                upgrade: self.upgrade_plugin(),
                message: format!(
                    "{} speaks up to protocol {speaks}; this heph needs {needs} or newer. {}",
                    self.full(),
                    self.install_newer()
                ),
            },
            Refusal::NoNumber(NoNumber::NothingShared) => Refused {
                reason: Reason::NothingShared,
                feature: None,
                upgrade: None,
                message: format!(
                    "{}{} and this heph were built from trees that share no protocol version. \
                     {ONE_COMMIT}",
                    self.bare(),
                    self.at_library()
                ),
            },
            Refusal::Unmet { .. } => self.unmet(no),
        }
    }

    /// The library's entry returned non-zero. If heph itself sees why, the
    /// message gives that reason, because it says what to upgrade. Otherwise it
    /// gives the plugin's own words, which may be empty.
    #[must_use]
    pub fn entry_refused(&self, no: Option<&NoConnection>, words: &str) -> Refused {
        match no {
            Some(no) => self.no_connection(no),
            None if words.trim().is_empty() => {
                self.broken("it refused to connect and gave no reason")
            }
            None => self.broken(words),
        }
    }

    /// The library exports only an entry this heph does not know.
    #[must_use]
    pub fn later_entry(&self) -> Refused {
        Refused {
            reason: Reason::PluginTooNew,
            feature: None,
            upgrade: Some(Side::Heph),
            message: format!(
                "{} needs a newer heph than this one. {}",
                self.full(),
                self.upgrade_heph()
            ),
        }
    }

    /// Neither its manifest nor its library speaks of a protocol.
    #[must_use]
    pub fn built_before_protocol(&self, entry: Entry) -> Refused {
        let help = match entry {
            Entry::Url { config } => format!(
                "Replace its entry in {}: heph tool plugin add <url of a release made for this \
                 heph>",
                place(config)
            ),
            Entry::Given => "Use the URL of a release made for this heph.".to_owned(),
            Entry::Path => "Rebuild or repack it.".to_owned(),
        };
        Refused {
            reason: Reason::BuiltBeforeProtocol,
            feature: None,
            upgrade: Some(Side::Plugin),
            message: format!(
                "{} was built before heph's plugin protocol. {help}",
                self.full()
            ),
        }
    }

    /// There is nothing to shake hands with: a fetch, a checksum, an
    /// unreadable manifest, no asset for this platform.
    #[must_use]
    pub fn load_failed(&self, error: &str) -> Refused {
        Refused {
            reason: Reason::LoadFailed,
            feature: None,
            upgrade: None,
            message: format!(
                "{}{} could not be loaded: {}.",
                self.bare(),
                self.at_manifest(),
                clause(error)
            ),
        }
    }

    /// It runs on `host`, and `provider`, the plugin that has this host, is not
    /// loaded.
    #[must_use]
    pub fn host_refused(&self, host: &str, provider: &str) -> Refused {
        let provider = quoted(provider);
        Refused {
            reason: Reason::HostRefused,
            feature: None,
            upgrade: None,
            message: format!(
                "{} runs on host {}, whose plugin {provider} is not loaded. Nothing is known to be \
                 wrong with {} itself: fix {provider} first.",
                self.full(),
                quoted(host),
                quoted(&self.name),
            ),
        }
    }

    /// What goes before the error of `host`, which did not open the plugin.
    #[must_use]
    pub fn not_opened(&self, host: &str) -> NotOpened {
        NotOpened(match &self.host {
            Some(_) => format!("{}: the host could not start it", self.full()),
            None => format!(
                "{} runs on host {}, which did not open it",
                self.full(),
                quoted(host)
            ),
        })
    }

    /// Of a guest: how each message about it begins, with its host.
    #[must_use]
    pub fn as_guest(&self) -> Option<String> {
        self.host.as_ref().map(|_| self.full())
    }

    /// Its host cannot run it, for the reason `why`. Which of the two is too old
    /// for the other is not known.
    #[must_use]
    pub fn unfit(&self, why: &str) -> String {
        let mut others = quoted(&self.name);
        if let Some(on) = &self.host {
            others += &format!(" or of plugin {}", quoted(&on.plugin));
        }
        format!(
            "{}: {}. Use another release of {others}.",
            self.full(),
            clause(why)
        )
    }

    /// Any other failure of a guest, `why`: whose it is, and what to do.
    #[must_use]
    pub fn failed(&self, why: &str) -> String {
        format!("{}: {}. {}", self.full(), clause(why), self.report())
    }

    /// The end of a message about a plugin that fails, by its own fault or not.
    #[must_use]
    pub fn report(&self) -> String {
        let name = quoted(&self.name);
        // heph cannot tell a guest's fault from its host's.
        let (others, author) = match &self.host {
            Some(on) => (
                format!("{name} or of plugin {}", quoted(&on.plugin)),
                "their authors",
            ),
            None => (name, "its author"),
        };
        format!(
            "If its options are right, use another release of {others}, or report this to {author}."
        )
    }

    /// A broken hello or table, or two sides that agreed on different things.
    /// `what` was wrong.
    #[must_use]
    pub fn broken(&self, what: &str) -> Refused {
        Refused {
            reason: Reason::Broken,
            feature: None,
            upgrade: None,
            message: format!(
                "{}{} is not a usable heph plugin: {}. {}",
                self.versioned(),
                self.at_library(),
                clause(what),
                self.replace("correct it and rebuild it")
            ),
        }
    }

    /// Each is the lowest and the highest number, both spoken.
    #[must_use]
    pub fn manifest_mismatch(&self, manifest: (u32, u32), library: (u32, u32)) -> Refused {
        Refused {
            reason: Reason::ManifestMismatch,
            feature: None,
            upgrade: None,
            message: format!(
                "{}: its manifest says protocol {} to {}, its library says {} to {}. {}",
                self.versioned(),
                manifest.0,
                manifest.1,
                library.0,
                library.1,
                self.replace("repack it")
            ),
        }
    }

    /// `features` are needed according to one of the two and not to the other.
    #[must_use]
    pub fn manifest_needs_mismatch(&self, features: &[&str]) -> Refused {
        let named: Vec<String> = features.iter().map(|name| quoted(name)).collect();
        Refused {
            reason: Reason::ManifestMismatch,
            feature: features.first().map(|name| (*name).to_owned()),
            upgrade: None,
            message: format!(
                "{}: its manifest and its library do not need the same of heph: they differ in \
                 {}. {}",
                self.versioned(),
                named.join(", "),
                self.replace("repack it")
            ),
        }
    }

    /// The library has only the entry from before the protocol. `manifest` is
    /// the lowest and the highest number that its manifest speaks of, if it has
    /// one.
    #[must_use]
    pub fn library_built_before_protocol(&self, manifest: Option<(u32, u32)>) -> Refused {
        let Some(manifest) = manifest else {
            return Refused {
                reason: Reason::BuiltBeforeProtocol,
                feature: None,
                upgrade: Some(Side::Plugin),
                message: format!(
                    "{}{} was built before heph's plugin protocol. Install a newer release of {}, \
                     or rebuild it.",
                    self.versioned(),
                    self.at_library(),
                    quoted(&self.name)
                ),
            };
        };
        Refused {
            reason: Reason::ManifestMismatch,
            feature: None,
            upgrade: None,
            message: format!(
                "{}: its manifest says protocol {} to {}, its library was built before heph's \
                 plugin protocol. {}",
                self.versioned(),
                manifest.0,
                manifest.1,
                self.replace("rebuild and repack it")
            ),
        }
    }

    /// One target needs a feature that is off, or an ability that the
    /// component does not implement.
    #[must_use]
    pub fn target_lacks(&self, addr: &str, lacking: Lacking) -> TargetLacks {
        let on = self.host.as_ref().map(|_| self.at_manifest());
        // The text is about a plugin that has its own components.
        let instead = self
            .answered_by()
            .filter(|_| lacking.upgrade == Some(Side::Plugin));
        let help = instead.map(|on| {
            let newer = on.newer();
            format!(" Its host makes its components, so it takes {newer}.")
        });
        TargetLacks {
            plugin: self.name.clone(),
            version: self.version.clone(),
            host: self.host.as_ref().map(|on| on.host.clone()),
            message: format!(
                "{}: {}{}: {}.{}",
                place(addr),
                self.versioned(),
                on.unwrap_or_default(),
                clause(&lacking.text),
                help.unwrap_or_default()
            ),
            feature: lacking.feature,
            reason: lacking.reason,
            upgrade: lacking.upgrade.filter(|_| instead.is_none()),
        }
    }

    fn malformed(&self, heph: Option<&Malformed>, plugin: Option<&Malformed>) -> Refused {
        match (plugin, heph) {
            (Some(wrong), _) => self.broken(&format!("its hello is wrong: {wrong}")),
            (None, Some(wrong)) => Refused {
                reason: Reason::Broken,
                feature: None,
                upgrade: None,
                message: format!(
                    "{}{} cannot be used: heph's own hello is wrong: {}. This is a bug in heph: \
                     report it, or use another release of heph.",
                    self.versioned(),
                    self.at_library(),
                    clause(&wrong.to_string())
                ),
            },
            (None, None) => self.broken("its hello is wrong"),
        }
    }

    /// One side needs a feature of the other that is not on. The message gives
    /// one reason. Of several, it gives one that no upgrade helps with.
    /// Otherwise the user would learn of it only after the upgrade.
    fn unmet(&self, no: &NoConnection) -> Refused {
        let stuck = no.reasons.iter().find(|(_, r)| r.upgrade().is_none());
        let Some((&(side, _), &reason)) = stuck.or_else(|| no.reasons.iter().next()) else {
            return self.broken("one side needs what the other does not have");
        };
        let same = no
            .reasons
            .iter()
            .filter(|((s, _), r)| (*s, **r) == (side, reason));
        let names: Vec<&str> = same.map(|((_, name), _)| name.as_str()).collect();
        let host = no
            .host
            .as_deref()
            .map(|host| format!("host {}", quoted(host)));
        match side {
            Side::Heph => {
                let needs = Needs {
                    who: &self.full(),
                    both: &"it and this heph",
                    link: &host.as_deref().unwrap_or("its connection to heph"),
                };
                let lacks = needs.lacks(&names, side, reason);
                lacks.unwrap_or_else(|| self.heph_lacks(&names, reason))
            }
            Side::Plugin => {
                let needs = Needs {
                    who: &"this heph",
                    both: &format!("it and {}", self.versioned()),
                    link: &match host {
                        Some(host) => format!("{host} of {}", self.bare()),
                        None => format!("the connection of {} to heph", self.bare()),
                    },
                };
                let lacks = needs.lacks(&names, side, reason);
                lacks.unwrap_or_else(|| self.plugin_lacks("this heph", &names, reason))
            }
        }
    }

    fn heph_lacks(&self, names: &[&str], reason: OffReason) -> Refused {
        let listed = features(names);
        // Its own number has no such feature of heph's, so no heph has it.
        if matches!(
            reason,
            OffReason::Predates(Side::Plugin) | OffReason::Undefined
        ) {
            return self.broken(&format!(
                "it needs {listed}, which no protocol it speaks gives heph"
            ));
        }
        let upgrade = reason.upgrade();
        let help = upgrade.map_or_else(|| self.either_release(), |_| self.upgrade_heph());
        Refused {
            reason: Reason::HephLacksFeature,
            feature: first(names),
            upgrade,
            message: format!(
                "{} needs {listed}, which this heph does not have. {help}",
                self.full()
            ),
        }
    }

    fn plugin_lacks(&self, who: &str, names: &[&str], reason: OffReason) -> Refused {
        let upgrade = reason.upgrade().filter(|side| *side == Side::Plugin);
        let help = upgrade.map_or_else(|| self.either_release(), |_| self.install_newer());
        let listed = features(names);
        let message = match &self.host {
            // The guest comes first.
            Some(_) => format!(
                "{} does not have {listed}, which {who} needs. {help}",
                self.full()
            ),
            None => format!(
                "{who} needs {listed}, which {} does not have. {help}",
                self.versioned()
            ),
        };
        Refused {
            reason: Reason::PluginLacksFeature,
            feature: first(names),
            upgrade: upgrade.and_then(|_| self.upgrade_plugin()),
            message,
        }
    }
}

impl Needs<'_> {
    fn not_carried(&self, names: &[&str]) -> Refused {
        Refused {
            reason: Reason::HostLacksFeature,
            feature: first(names),
            upgrade: None,
            message: format!(
                "{} needs {}, which {} does not carry.",
                self.who,
                features(names),
                self.link,
            ),
        }
    }

    /// The reasons for which neither side is too old: the link, two trees, a
    /// variable. `None` for the others.
    fn lacks(&self, names: &[&str], side: Side, reason: OffReason) -> Option<Refused> {
        let (who, listed) = (self.who, features(names));
        let (code, message) = match reason {
            OffReason::Host => return Some(self.not_carried(names)),
            OffReason::Differs { at } => {
                let code = match side {
                    Side::Heph => Reason::HephLacksFeature,
                    Side::Plugin => Reason::PluginLacksFeature,
                };
                let both = self.both;
                let message = format!(
                    "{who} needs {listed}, but {both} were built from trees that differ at \
                     protocol {at}. {ONE_COMMIT}"
                );
                (code, message)
            }
            OffReason::Switch(switch) => {
                let var = switch.var();
                let message = format!("{who} needs {listed}, which {var} turns off. Unset it.");
                (Reason::HephLacksFeature, message)
            }
            OffReason::Predates(_) | OffReason::LeftOut | OffReason::Undefined => return None,
        };
        Some(Refused {
            reason: code,
            feature: first(names),
            upgrade: None,
            message,
        })
    }
}

fn first(names: &[&str]) -> Option<String> {
    names.first().map(|name| (*name).to_owned())
}

fn features(names: &[&str]) -> String {
    quoted_list(names.iter().map(|name| shown(name, NAME_MAX_BYTES)))
}

/// Text that ends a sentence of ours, which has a full stop of its own.
fn clause(text: &str) -> String {
    let text = shown(text.trim(), REFUSAL_SHOWN_BYTES);
    text.strip_suffix('.')
        .map_or_else(|| text.clone(), str::to_owned)
}
