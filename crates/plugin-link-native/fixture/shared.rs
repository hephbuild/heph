#[path = "ops.rs"]
mod ops;
#[path = "stamp.rs"]
mod stamp;

use ops::*;
use plugin_abi::link::*;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

pub const STAMP: u64 = stamp::stamp(include_bytes!("shared.rs"));

static COUNTED: AtomicU32 = AtomicU32::new(0);

/// `N` tells the two apart.
pub struct Fixture<const N: u32>;

impl<const N: u32> Plugin for Fixture<N> {
    fn accept(hello: &[u8], link: Link, _: PortFns) -> Answer {
        assert_ne!(hello, b"panic", "it was told to");
        let refused = hello == b"refuse";
        Answer {
            hello: match refused {
                true => b"not with this heph".to_vec(),
                false => format!("rust {N}, over {link:?}").into_bytes(),
            },
            root: (!refused).then(|| Arc::new(Root { name: N }) as _),
        }
    }
    fn refuse(why: &str) -> Vec<u8> {
        why.into()
    }
    fn error(text: &str) -> Vec<u8> {
        text.into()
    }
}

struct Root {
    name: u32,
}

impl Object for Root {
    fn call(&self, op: u32, _: Request<'_>, _: Peer) -> Outcome {
        match op {
            COUNT => {
                let count = COUNTED.fetch_add(1, Ordering::Relaxed) + 1;
                Ok(count.to_le_bytes().to_vec().into())
            }
            _ => Err(Refusal::NoSuchOp),
        }
    }

    #[expect(clippy::panic, reason = "PANIC is for that")]
    fn start(self: Arc<Self>, op: u32, request: Request<'_>, cx: &Start) -> Started {
        match op {
            ASK => {
                let (question, heph) = (request.data.to_vec(), cx.peer());
                Started::future(async move {
                    match heph.start(ASK, &question, Refs::none()).await {
                        Ok(answer) => {
                            let heard = String::from_utf8_lossy(&answer.data).into_owned();
                            let name = self.name;
                            Ok(format!("rust {name} heard {heard}").into_bytes().into())
                        }
                        Err(failure) => {
                            Err(Refusal::Error(failure.to_string().into_bytes().into()))
                        }
                    }
                })
            }
            GREETER => {
                let greeter = Ref::Local(Arc::new(Greeter));
                Started::Ready(Ok(Message::new(vec![], [greeter])))
            }
            PANIC => panic!("a fixture's panic"),
            _ => Refusal::NoSuchOp.into(),
        }
    }
}

struct Greeter;

impl Object for Greeter {
    fn start(self: Arc<Self>, op: u32, request: Request<'_>, _: &Start) -> Started {
        match op {
            GREET => Started::Ready(Ok([b"hello ", request.data].concat().into())),
            _ => Refusal::NoSuchOp.into(),
        }
    }
}
