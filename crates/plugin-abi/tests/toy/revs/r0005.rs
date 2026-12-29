// A def says which kind of terminal it wants, not only whether.

use super::super::{reshapes::Reshape0005, wire};
use plugin_abi::reshape::{Hop, Refuse};

pub struct R0005;

impl Reshape0005 for R0005 {
    fn up_def(&self, m: &mut wire::Def, _: &mut Hop<'_>) -> Result<(), Refuse> {
        if let Some(pty) = m.pty.take() {
            let kind = if pty {
                wire::TERMINAL_KIND_PTY
            } else {
                wire::TERMINAL_KIND_NONE
            };
            m.terminal = wire::Terminal {
                kind: Some(kind),
                ..Default::default()
            }
            .into();
        }
        Ok(())
    }

    fn down_def(&self, m: &mut wire::Def, _: &mut Hop<'_>) -> Result<(), Refuse> {
        if let Some(terminal) = m.terminal.take() {
            m.pty = Some(match terminal.kind {
                Some(wire::TERMINAL_KIND_NONE) => false,
                Some(wire::TERMINAL_KIND_PTY) => true,
                _ => return Err(Refuse::malformed("a terminal without a known kind")),
            });
        }
        Ok(())
    }
}
