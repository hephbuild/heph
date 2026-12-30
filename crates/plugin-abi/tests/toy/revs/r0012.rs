// Who asks for a target and where an artifact lies are messages, a terminal is a yes or no again,
// and a request can want several outputs. A parse has no trace any more. A hook is told that a
// target ended, not that it finished: it may have failed. Nobody asks for colours or beeps any more.

use super::super::{features, reshapes::Reshape0012, wire};
use plugin_abi::reshape::{Hop, Refuse};

pub struct R0012;

impl Reshape0012 for R0012 {
    fn up_artifact(&self, m: &mut wire::Artifact, _: &mut Hop<'_>) -> Result<(), Refuse> {
        if let path @ Some(_) = m.path.take() {
            m.file = wire::LocalFile {
                path,
                ..Default::default()
            }
            .into();
        }
        Ok(())
    }

    fn down_artifact(&self, m: &mut wire::Artifact, _: &mut Hop<'_>) -> Result<(), Refuse> {
        if let Some(file) = m.file.take() {
            // `artifact.modified` is off below this number, and its fallback comes first.
            if file.modified.is_some() {
                return Err(Refuse::malformed("a file that says when it was made"));
            }
            let path = file.path;
            m.path = Some(path.ok_or_else(|| Refuse::malformed("a file without a path"))?);
        }
        Ok(())
    }

    fn up_parse_request(&self, m: &mut wire::ParseRequest, _: &mut Hop<'_>) -> Result<(), Refuse> {
        m.trace = None;
        if let executor @ Some(_) = m.executor.take() {
            m.asker = wire::Asker {
                executor,
                ..Default::default()
            }
            .into();
        }
        Ok(())
    }

    fn down_parse_request(
        &self,
        m: &mut wire::ParseRequest,
        _: &mut Hop<'_>,
    ) -> Result<(), Refuse> {
        if let Some(asker) = m.asker.take() {
            let executor = asker.executor;
            let executor = executor.ok_or_else(|| Refuse::malformed("nobody who asks"))?;
            m.executor = Some(executor);
        }
        Ok(())
    }

    fn up_result_request(
        &self,
        m: &mut wire::ResultRequest,
        _: &mut Hop<'_>,
    ) -> Result<(), Refuse> {
        m.outputs.extend(m.output.take());
        Ok(())
    }

    fn down_result_request(
        &self,
        m: &mut wire::ResultRequest,
        _: &mut Hop<'_>,
    ) -> Result<(), Refuse> {
        if m.outputs.len() > 1 {
            return Err(Refuse::malformed("more than one output"));
        }
        m.output = m.outputs.pop();
        Ok(())
    }

    fn up_terminal(&self, m: &mut wire::Terminal, _: &mut Hop<'_>) -> Result<(), Refuse> {
        m.pty = match m.kind.take() {
            None => None,
            Some(wire::TERMINAL_KIND_NONE) => Some(false),
            Some(wire::TERMINAL_KIND_PTY) => Some(true),
            Some(_) => return Err(Refuse::malformed("a terminal of an unknown kind")),
        };
        Ok(())
    }

    fn down_terminal(&self, m: &mut wire::Terminal, _: &mut Hop<'_>) -> Result<(), Refuse> {
        m.kind = m.pty.take().map(|pty| {
            if pty {
                wire::TERMINAL_KIND_PTY
            } else {
                wire::TERMINAL_KIND_NONE
            }
        });
        Ok(())
    }

    /// A terminal shows every colour, and nothing but a terminal shows any.
    fn inbound_heph_palette(
        &self,
        m: wire::PaletteRequest,
        hop: &mut Hop<'_>,
    ) -> Result<wire::PaletteReply, Refuse> {
        let Some(pty) = m.terminal.pty else {
            return Err(Refuse::malformed("a palette of no terminal"));
        };
        let has_blue = hop.features().has(&features::COLOUR_BLUE);
        let blue = has_blue.then_some(wire::COLOUR_BLUE);
        let colours = [wire::COLOUR_RED].into_iter().chain(blue);
        Ok(wire::PaletteReply {
            colours: colours.filter(|_| pty).collect(),
            terminal: m.terminal,
            ..Default::default()
        })
    }

    /// Nobody hears it.
    fn inbound_heph_beep(&self, _: wire::BeepRequest, _: &mut Hop<'_>) -> Result<(), Refuse> {
        Ok(())
    }

    fn inbound_hook_finished(
        &self,
        m: wire::FinishedRequest,
        _: &mut Hop<'_>,
    ) -> Result<wire::EndedRequest, Refuse> {
        Ok(wire::EndedRequest {
            target: m.addr,
            terminal: m.terminal,
            ..Default::default()
        })
    }

    fn inbound_hook_finished_reply(
        &self,
        m: wire::EndedReply,
        _: &mut Hop<'_>,
    ) -> Result<wire::FinishedReply, Refuse> {
        if m.note.is_some() {
            return Err(Refuse::malformed("a note"));
        }
        Ok(wire::FinishedReply::default())
    }

    fn outbound_hook_ended(
        &self,
        m: wire::EndedRequest,
        _: &mut Hop<'_>,
    ) -> Result<wire::FinishedRequest, Refuse> {
        if m.error.is_some() {
            return Err(Refuse::malformed("why a target failed"));
        }
        Ok(wire::FinishedRequest {
            addr: m.target,
            terminal: m.terminal,
            ..Default::default()
        })
    }

    fn outbound_hook_ended_reply(
        &self,
        _: wire::FinishedReply,
        _: &mut Hop<'_>,
    ) -> Result<wire::EndedReply, Refuse> {
        Ok(wire::EndedReply::default())
    }

    /// A command was a line for the shell.
    fn inbound_runner_shell(
        &self,
        m: wire::ShellRequest,
        _: &mut Hop<'_>,
    ) -> Result<wire::ExecRequest, Refuse> {
        let line = m.command.into_iter();
        let argv = line.flat_map(|line| ["sh".to_owned(), "-c".to_owned(), line]);
        Ok(wire::ExecRequest {
            argv: argv.collect(),
            ..Default::default()
        })
    }

    fn inbound_runner_shell_reply(
        &self,
        m: wire::ExecReply,
        _: &mut Hop<'_>,
    ) -> Result<wire::ShellReply, Refuse> {
        if m.host.is_some() {
            return Err(Refuse::malformed("another host"));
        }
        Ok(wire::ShellReply {
            pid: m.pid,
            ..Default::default()
        })
    }

    fn outbound_runner_exec(
        &self,
        m: wire::ExecRequest,
        _: &mut Hop<'_>,
    ) -> Result<wire::ShellRequest, Refuse> {
        let command = match m.argv.as_slice() {
            [] => None,
            [shell, flag, line] if shell == "sh" && flag == "-c" => Some(line.clone()),
            _ => return Err(Refuse::malformed("a command that is no line for `sh`")),
        };
        Ok(wire::ShellRequest {
            command,
            ..Default::default()
        })
    }

    fn outbound_runner_exec_reply(
        &self,
        m: wire::ShellReply,
        _: &mut Hop<'_>,
    ) -> Result<wire::ExecReply, Refuse> {
        Ok(wire::ExecReply {
            pid: m.pid,
            ..Default::default()
        })
    }

    fn inbound_executor_local(
        &self,
        m: wire::LocalRequest,
        _: &mut Hop<'_>,
    ) -> Result<wire::FilesRequest, Refuse> {
        Ok(wire::FilesRequest {
            addrs: m.addr.into_option().into_iter().collect(),
            ..Default::default()
        })
    }

    fn inbound_executor_local_reply(
        &self,
        mut m: wire::FilesReply,
        _: &mut Hop<'_>,
    ) -> Result<wire::LocalReply, Refuse> {
        if m.artifacts.len() > 1 {
            return Err(Refuse::malformed("more than one artifact"));
        }
        Ok(wire::LocalReply {
            artifact: m.artifacts.pop().into(),
            ..Default::default()
        })
    }

    fn outbound_executor_files(
        &self,
        mut m: wire::FilesRequest,
        _: &mut Hop<'_>,
    ) -> Result<wire::LocalRequest, Refuse> {
        if m.addrs.len() > 1 {
            return Err(Refuse::malformed("more than one target"));
        }
        Ok(wire::LocalRequest {
            addr: m.addrs.pop().into(),
            ..Default::default()
        })
    }

    fn outbound_executor_files_reply(
        &self,
        m: wire::LocalReply,
        _: &mut Hop<'_>,
    ) -> Result<wire::FilesReply, Refuse> {
        Ok(wire::FilesReply {
            artifacts: m.artifact.into_option().into_iter().collect(),
            ..Default::default()
        })
    }
}
