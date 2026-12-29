//! A plugin program for the tests in `child.rs`: it serves the frames on its
//! stdin and stdout, and misbehaves when it is asked to.

mod ops;

use ops::*;
use plugin_abi::link::*;
use plugin_link_pipe::frame::Frame;
use plugin_link_pipe::{Ended, serve};
use std::fs::File;
use std::io::{self, Write};
use std::os::fd::AsFd;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::thread;
use std::time::Duration;

static THINGS: AtomicUsize = AtomicUsize::new(0);

struct Thing;

impl Thing {
    fn new() -> Arc<Self> {
        THINGS.fetch_add(1, SeqCst);
        Arc::new(Self)
    }
}

impl Drop for Thing {
    fn drop(&mut self) {
        THINGS.fetch_sub(1, SeqCst);
    }
}

/// Stays until the test kills the program, or a while longer than a test may
/// take, if the test itself was killed.
fn stay() -> Outcome {
    eprintln!("{HERE}");
    thread::sleep(Duration::from_secs(180));
    std::process::exit(3)
}

fn failed(error: io::Error) -> Refusal {
    Refusal::Error(error.to_string().into_bytes().into())
}

impl Object for Thing {
    fn call(&self, op: u32, request: Request<'_>, _: Peer) -> Outcome {
        match op {
            ECHO => Ok(Message::new(request.data.to_vec(), request.refs)),
            NEW => Ok(Message::new(vec![], [Ref::Local(Thing::new())])),
            COUNT => Ok(THINGS.load(SeqCst).to_string().into_bytes().into()),
            STUCK => stay(),
            HALF => {
                let data = b"never whole".to_vec();
                let head = Frame::Notify { obj: 0, op, data }.head();
                let mut to = io::stdout();
                to.write_all(head.get(..10).unwrap_or_default())
                    .and_then(|()| to.flush())
                    .map_err(failed)?;
                stay()
            }
            EXIT => std::process::exit(0),
            PRINT => {
                println!("{}", String::from_utf8_lossy(request.data));
                Ok(Message::default())
            }
            _ => Err(Refusal::NoSuchOp),
        }
    }

    fn start(self: Arc<Self>, op: u32, request: Request<'_>, cx: &Start) -> Started {
        let peer = cx.peer();
        if op != CALL_BACK {
            return Started::Ready(self.call(op, request, peer));
        }
        let data = request.data.to_vec();
        Started::future(async move {
            peer.call(ECHO, &data, Refs::from([Ref::Local(Thing::new())]))
                .map_err(|failure| Refusal::Error(format!("{failure:?}").into_bytes().into()))
        })
    }
}

struct Program;
impl Plugin for Program {
    fn accept(hello: &[u8], _: Link, _: PortFns) -> Answer {
        Answer {
            hello: hello.to_vec(),
            root: Some(Thing::new()),
        }
    }
    fn refuse(why: &str) -> Vec<u8> {
        why.into()
    }
    fn error(text: &str) -> Vec<u8> {
        text.into()
    }
}

fn main() -> io::Result<ExitCode> {
    // Not `io::stdin` and `io::stdout`, which have buffers of their own.
    let from = File::from(io::stdin().as_fd().try_clone_to_owned()?);
    let to = File::from(io::stdout().as_fd().try_clone_to_owned()?);
    match std::env::args().nth(1).as_deref() {
        Some(SERVE) => {}
        Some(GREET) => println!("Welcome!"),
        Some(SILENT) => {
            io::copy(&mut &from, &mut io::sink())?;
            return Ok(ExitCode::SUCCESS);
        }
        _ => return Err(io::Error::other("a program for tests, which start it")),
    }
    let ended = serve::<Program>(from, to);
    eprintln!("{ended}");
    Ok(match ended {
        Ended::Closed => ExitCode::SUCCESS,
        _ => ExitCode::FAILURE,
    })
}
