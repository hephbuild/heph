#![doc = include_str!("../FRAMES.md")]

use std::io::{self, Read};
use std::ops::Deref;

#[cfg(test)]
mod tests;

/// Bytes 0 to 2 of every frame. The last one is the format's number.
const MARK: [u8; 3] = [0xff, b'h', 1];
const HEADER: usize = 8;

/// In an entry of a frame's refs: the object is the receiver's own, and comes
/// back.
pub const GIVEN_BACK: u64 = 1 << 63;

/// `HEPH_PENDING`: the one status that is never sent.
const PENDING: i32 = -1;

mod kind {
    pub const HELLO: u8 = 1;
    pub const ACCEPT: u8 = 2;
    pub const REFUSE: u8 = 3;
    pub const CALL: u8 = 4;
    pub const NOTIFY: u8 = 5;
    pub const START: u8 = 6;
    pub const REPLY: u8 = 7;
    pub const CANCEL: u8 = 8;
    pub const DROP: u8 = 9;
    pub const RELEASE: u8 = 10;
    pub const CLOSE: u8 = 11;
}

/// How much one frame may hold. Only tests use others than the default.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// Bytes of a hello.
    pub hello: usize,
    /// Bytes of data in any other frame.
    pub data: usize,
    pub refs: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            hello: 1 << 20,
            data: 256 << 20,
            refs: 1 << 20,
        }
    }
}

/// One frame. `D` is its data: what was read is a `Vec`, what is written may be
/// a reply that still lies in someone else's memory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Frame<D = Vec<u8>> {
    Hello(D),
    Accept(D),
    Refuse(D),
    Call(Ask<D>),
    Notify { obj: u64, op: u32, data: D },
    Start(Ask<D>),
    Reply(Reply<D>),
    Cancel { id: u64, why: D },
    Drop { id: u64 },
    Release { obj: u64 },
    Close,
}

/// A `CALL` or a `START`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ask<D> {
    pub id: u64,
    pub obj: u64,
    pub op: u32,
    pub refs: Vec<u64>,
    pub data: D,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reply<D> {
    pub id: u64,
    pub status: i32,
    pub refs: Vec<u64>,
    pub data: D,
}

/// Whether a status comes with refs and data: `HEPH_OK` and `HEPH_ERR` do.
fn has_reply(status: i32) -> bool {
    status == 0 || status == 1
}

impl<D: Deref<Target = [u8]>> Frame<D> {
    /// Everything before the data.
    ///
    /// The caller keeps to the [`Limits`], which are far below what the length
    /// can say.
    pub fn head(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(48);
        out.extend(MARK);
        out.push(self.kind());
        out.extend([0; 4]);
        match self {
            Self::Hello(_) | Self::Accept(_) | Self::Refuse(_) | Self::Close => {}
            Self::Call(ask) | Self::Start(ask) => {
                out.extend(ask.id.to_le_bytes());
                out.extend(ask.obj.to_le_bytes());
                out.extend(ask.op.to_le_bytes());
                put_refs(&mut out, &ask.refs);
            }
            Self::Notify { obj, op, .. } => {
                out.extend(obj.to_le_bytes());
                out.extend(op.to_le_bytes());
            }
            Self::Reply(reply) => {
                out.extend(reply.id.to_le_bytes());
                out.extend(reply.status.to_le_bytes());
                put_refs(&mut out, &reply.refs);
            }
            Self::Cancel { id, .. } | Self::Drop { id } => out.extend(id.to_le_bytes()),
            Self::Release { obj } => out.extend(obj.to_le_bytes()),
        }
        let body = out.len() - HEADER + self.data().len();
        let len = u32::try_from(body).unwrap_or(u32::MAX).to_le_bytes();
        if let Some(at) = out.get_mut(4..HEADER) {
            at.copy_from_slice(&len);
        }
        out
    }

    /// What follows the [`head`](Self::head).
    pub fn data(&self) -> &[u8] {
        match self {
            Self::Hello(data) | Self::Accept(data) | Self::Refuse(data) => data,
            Self::Call(ask) | Self::Start(ask) => &ask.data,
            Self::Notify { data, .. } => data,
            Self::Reply(reply) => &reply.data,
            Self::Cancel { why, .. } => why,
            Self::Drop { .. } | Self::Release { .. } | Self::Close => &[],
        }
    }
}

impl<D> Frame<D> {
    fn kind(&self) -> u8 {
        match self {
            Self::Hello(_) => kind::HELLO,
            Self::Accept(_) => kind::ACCEPT,
            Self::Refuse(_) => kind::REFUSE,
            Self::Call(_) => kind::CALL,
            Self::Notify { .. } => kind::NOTIFY,
            Self::Start(_) => kind::START,
            Self::Reply(_) => kind::REPLY,
            Self::Cancel { .. } => kind::CANCEL,
            Self::Drop { .. } => kind::DROP,
            Self::Release { .. } => kind::RELEASE,
            Self::Close => kind::CLOSE,
        }
    }

    pub fn name(&self) -> &'static str {
        match self {
            Self::Hello(_) => "HELLO",
            Self::Accept(_) => "ACCEPT",
            Self::Refuse(_) => "REFUSE",
            Self::Call(_) => "CALL",
            Self::Notify { .. } => "NOTIFY",
            Self::Start(_) => "START",
            Self::Reply(_) => "REPLY",
            Self::Cancel { .. } => "CANCEL",
            Self::Drop { .. } => "DROP",
            Self::Release { .. } => "RELEASE",
            Self::Close => "CLOSE",
        }
    }
}

fn put_refs(out: &mut Vec<u8>, refs: &[u64]) {
    let count = u32::try_from(refs.len()).unwrap_or(u32::MAX);
    out.extend(count.to_le_bytes());
    out.extend(refs.iter().flat_map(|entry| entry.to_le_bytes()));
}

/// Why no frame was read.
#[derive(Debug)]
pub enum ReadError {
    /// The stream ended, between two frames.
    End,
    /// What came is no frame.
    Malformed(String),
    Io(io::Error),
}

impl std::fmt::Display for ReadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::End => write!(f, "the stream ended"),
            Self::Malformed(why) => f.write_str(why),
            Self::Io(error) => write!(f, "reading the stream: {error}"),
        }
    }
}

impl std::error::Error for ReadError {}

impl From<io::Error> for ReadError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

fn malformed(why: impl Into<String>) -> ReadError {
    ReadError::Malformed(why.into())
}

/// Reads one frame. A length alone makes nobody allocate: memory grows with the
/// bytes that really come.
pub fn read(from: &mut impl Read, limits: &Limits) -> Result<Frame, ReadError> {
    let mut header = [0; HEADER];
    let got = fill(from, &mut header)?;
    // Before the length: a short text without a frame behind it is told apart
    // from a frame that broke off.
    let mark = header.first_chunk::<3>().copied().unwrap_or_default();
    match mark.iter().zip(MARK).take(got).position(|(a, b)| *a != b) {
        Some(2) => {
            return Err(malformed(format!(
                "it speaks plugin frames of format {}, and this side only format {}",
                mark[2], MARK[2]
            )));
        }
        Some(_) => {
            let text = header.get(..got).unwrap_or_default().escape_ascii();
            return Err(malformed(format!(
                "this is no plugin frame, but something else that was written to the same \
                 stream: \"{text}\""
            )));
        }
        None if got == 0 => return Err(ReadError::End),
        None if got < HEADER => return Err(malformed("the stream ended inside a frame")),
        None => {}
    }
    let [_, _, _, kind, len @ ..] = header;
    let mut body = Body {
        from,
        left: usize::try_from(u32::from_le_bytes(len)).unwrap_or(usize::MAX),
        limits,
    };
    let frame = match kind {
        kind::HELLO => Frame::Hello(body.data(limits.hello)?),
        kind::ACCEPT => Frame::Accept(body.data(limits.hello)?),
        kind::REFUSE => Frame::Refuse(body.data(limits.hello)?),
        kind::CALL => Frame::Call(body.ask()?),
        kind::START => Frame::Start(body.ask()?),
        kind::NOTIFY => Frame::Notify {
            obj: body.u64()?,
            op: body.u32()?,
            data: body.data(limits.data)?,
        },
        kind::REPLY => Frame::Reply(body.reply()?),
        kind::CANCEL => Frame::Cancel {
            id: body.u64()?,
            why: body.data(limits.data)?,
        },
        kind::DROP => Frame::Drop { id: body.u64()? },
        kind::RELEASE => Frame::Release { obj: body.u64()? },
        kind::CLOSE => Frame::Close,
        // Never skipped: it is only sent to a side whose feature says that it
        // knows the kind, so one of the two sides is wrong about the other.
        other => {
            return Err(malformed(format!(
                "a frame has the kind {other}, which this side does not know"
            )));
        }
    };
    match body.left {
        0 => Ok(frame),
        more => Err(malformed(format!(
            "a {} frame has {more} bytes too many",
            frame.name()
        ))),
    }
}

/// How many bytes came before the end of the stream.
fn fill(from: &mut impl Read, buf: &mut [u8]) -> io::Result<usize> {
    let mut got = 0;
    while let Some(rest) = buf.get_mut(got..).filter(|rest| !rest.is_empty()) {
        match from.read(rest) {
            Ok(0) => break,
            Ok(n) => got += n,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(got)
}

/// The part of a body that was not read yet.
struct Body<'a, R> {
    from: &'a mut R,
    left: usize,
    limits: &'a Limits,
}

impl<R: Read> Body<'_, R> {
    fn array<const N: usize>(&mut self) -> Result<[u8; N], ReadError> {
        self.left = self
            .left
            .checked_sub(N)
            .ok_or_else(|| malformed("a frame is shorter than its fields"))?;
        let mut out = [0; N];
        match fill(self.from, &mut out)? {
            got if got == N => Ok(out),
            _ => Err(malformed("the stream ended inside a frame")),
        }
    }

    fn u64(&mut self) -> Result<u64, ReadError> {
        self.array().map(u64::from_le_bytes)
    }

    fn u32(&mut self) -> Result<u32, ReadError> {
        self.array().map(u32::from_le_bytes)
    }

    fn bytes(&mut self, len: usize) -> Result<Vec<u8>, ReadError> {
        let mut out = Vec::with_capacity(len.min(64 << 10));
        let mut from = self.from.by_ref().take(len as u64);
        if from.read_to_end(&mut out)? < len {
            return Err(malformed("the stream ended inside a frame"));
        }
        self.left -= len;
        Ok(out)
    }

    fn data(&mut self, limit: usize) -> Result<Vec<u8>, ReadError> {
        if self.left > limit {
            return Err(malformed(format!(
                "a frame has {} bytes of data, and {limit} are allowed",
                self.left
            )));
        }
        self.bytes(self.left)
    }

    fn refs(&mut self) -> Result<Vec<u64>, ReadError> {
        let count = usize::try_from(self.u32()?).unwrap_or(usize::MAX);
        if count > self.limits.refs {
            return Err(malformed(format!(
                "a frame has {count} references, and {} are allowed",
                self.limits.refs
            )));
        }
        let len = count.saturating_mul(8);
        if len > self.left {
            return Err(malformed("a frame is shorter than its references"));
        }
        let bytes = self.bytes(len)?;
        let (entries, _) = bytes.as_chunks::<8>();
        Ok(entries.iter().copied().map(u64::from_le_bytes).collect())
    }

    fn ask(&mut self) -> Result<Ask<Vec<u8>>, ReadError> {
        Ok(Ask {
            id: self.u64()?,
            obj: self.u64()?,
            op: self.u32()?,
            refs: self.refs()?,
            data: self.data(self.limits.data)?,
        })
    }

    fn reply(&mut self) -> Result<Reply<Vec<u8>>, ReadError> {
        let id = self.u64()?;
        let status = self.array().map(i32::from_le_bytes)?;
        let refs = self.refs()?;
        let data = self.data(self.limits.data)?;
        if status == PENDING {
            return Err(malformed("a reply says that there is none yet"));
        }
        if !has_reply(status) && !(refs.is_empty() && data.is_empty()) {
            return Err(malformed(format!(
                "a reply with status {status} comes with a message"
            )));
        }
        Ok(Reply {
            id,
            status,
            refs,
            data,
        })
    }
}
