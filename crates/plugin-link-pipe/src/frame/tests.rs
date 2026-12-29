//! The bytes, which are frozen, and everything that is not a frame.

use super::*;

/// Every kind once, and its bytes. Never change a line; add one for a new kind.
fn golden() -> Vec<(Frame, &'static str)> {
    let ask = || Ask {
        id: 1,
        obj: 0x21,
        op: 7,
        refs: vec![0x31, GIVEN_BACK | 5],
        data: b"req".to_vec(),
    };
    let bare = Ask {
        refs: vec![],
        data: vec![],
        ..ask()
    };
    vec![
        (Frame::Hello(b"hi".to_vec()), "ff680101 02000000 6869"),
        (Frame::Accept(b"hi".to_vec()), "ff680102 02000000 6869"),
        (Frame::Refuse(b"no".to_vec()), "ff680103 02000000 6e6f"),
        (
            Frame::Call(ask()),
            "ff680104 2b000000 0100000000000000 2100000000000000 07000000 \
             02000000 3100000000000000 0500000000000080 726571",
        ),
        (
            Frame::Call(bare),
            "ff680104 18000000 0100000000000000 2100000000000000 07000000 00000000",
        ),
        (
            Frame::Notify {
                obj: 0,
                op: 0x01020304,
                data: b"log".to_vec(),
            },
            "ff680105 0f000000 0000000000000000 04030201 6c6f67",
        ),
        (
            Frame::Start(ask()),
            "ff680106 2b000000 0100000000000000 2100000000000000 07000000 \
             02000000 3100000000000000 0500000000000080 726571",
        ),
        (
            Frame::Reply(Reply {
                id: 0x0102030405060708,
                status: 0,
                refs: vec![0x41],
                data: b"ok".to_vec(),
            }),
            "ff680107 1a000000 0807060504030201 00000000 01000000 4100000000000000 6f6b",
        ),
        (
            Frame::Reply(Reply {
                id: 2,
                status: 1,
                refs: vec![],
                data: b"err".to_vec(),
            }),
            "ff680107 13000000 0200000000000000 01000000 00000000 657272",
        ),
        (
            Frame::Reply(Reply {
                id: 3,
                status: 4,
                refs: vec![],
                data: vec![],
            }),
            "ff680107 10000000 0300000000000000 04000000 00000000",
        ),
        (
            Frame::Cancel {
                id: 9,
                why: b"^C".to_vec(),
            },
            "ff680108 0a000000 0900000000000000 5e43",
        ),
        (Frame::Drop { id: 9 }, "ff680109 08000000 0900000000000000"),
        (
            Frame::Release { obj: 0x1000 },
            "ff68010a 08000000 0010000000000000",
        ),
        (Frame::Close, "ff68010b 00000000"),
    ]
}

fn unhex(text: &str) -> Vec<u8> {
    let digits: Vec<u8> = text.bytes().filter(|b| *b != b' ').collect();
    let (pairs, rest) = digits.as_chunks::<2>();
    assert!(rest.is_empty(), "{text}");
    pairs
        .iter()
        .map(|pair| {
            let pair = std::str::from_utf8(pair).expect("ascii");
            u8::from_str_radix(pair, 16).expect("hex")
        })
        .collect()
}

fn bytes(frame: &Frame) -> Vec<u8> {
    [&frame.head()[..], frame.data()].concat()
}

fn read_all(mut bytes: &[u8]) -> Frame {
    let frame = read(&mut bytes, &Limits::default()).expect("a frame");
    assert_eq!(bytes, b"", "one frame, and all of it");
    frame
}

fn why(bytes: &[u8]) -> String {
    match read(&mut &bytes[..], &Limits::default()) {
        Err(ReadError::Malformed(why)) => why,
        other => panic!("{bytes:02x?} is malformed, not {other:?}"),
    }
}

#[test]
fn frames_have_their_golden_bytes() {
    let mut kinds = std::collections::BTreeSet::new();
    for (frame, hex) in golden() {
        assert_eq!(bytes(&frame), unhex(hex), "{}", frame.name());
        assert_eq!(read_all(&unhex(hex)), frame);
        kinds.insert(frame.kind());
    }
    let all: Vec<u8> = kinds.into_iter().collect();
    assert_eq!(all, (1..=11).collect::<Vec<u8>>(), "every kind is here");
}

/// The numbers themselves, since other tests use smaller ones.
#[test]
fn frames_limits_are_golden() {
    let Limits { hello, data, refs } = Limits::default();
    assert_eq!((hello, data, refs), (1_048_576, 268_435_456, 1_048_576));
}

#[test]
fn frames_follow_each_other() {
    let stream: Vec<u8> = golden()
        .iter()
        .flat_map(|(frame, _)| bytes(frame))
        .collect();
    let mut left = &stream[..];
    for (frame, _) in golden() {
        assert_eq!(read(&mut left, &Limits::default()).expect("next"), frame);
    }
    assert!(matches!(
        read(&mut left, &Limits::default()),
        Err(ReadError::End)
    ));
}

/// A stream gives its bytes in any pieces, and is interrupted.
#[test]
fn frames_are_read_from_a_slow_stream() {
    struct Slow<'a>(&'a [u8], bool);
    impl Read for Slow<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.1 = !self.1;
            if self.1 {
                return Err(io::ErrorKind::Interrupted.into());
            }
            let n = buf.len().min(1);
            self.0.read(&mut buf[..n])
        }
    }
    for (frame, hex) in golden() {
        let bytes = unhex(hex);
        let read = read(&mut Slow(&bytes, false), &Limits::default());
        assert_eq!(read.expect("a frame"), frame);
    }
}

/// Every place where a stream can break off. Only the start is an end.
#[test]
fn frames_cut_short_are_malformed() {
    for (frame, hex) in golden() {
        let whole = unhex(hex);
        for cut in 1..whole.len() {
            let why = why(&whole[..cut]);
            assert_eq!(why, "the stream ended inside a frame", "{frame:?} at {cut}");
        }
    }
    let empty = read(&mut &b""[..], &Limits::default());
    assert!(matches!(empty, Err(ReadError::End)));
}

/// `frame` with the length `len` instead of its own.
fn with_len(hex: &str, len: u32) -> Vec<u8> {
    let mut bytes = unhex(hex);
    bytes[4..8].copy_from_slice(&len.to_le_bytes());
    bytes
}

#[test]
fn frames_shorter_than_their_fields_are_malformed() {
    for (frame, hex) in golden() {
        let fixed = frame.head().len() - HEADER;
        for len in 0..fixed {
            let why = why(&with_len(hex, len as u32));
            assert!(why.contains("is shorter than its"), "{frame:?}: {why}");
        }
    }
}

#[test]
fn frames_longer_than_their_fields_are_malformed() {
    for (frame, hex) in golden() {
        if !matches!(
            frame,
            Frame::Drop { .. } | Frame::Release { .. } | Frame::Close
        ) {
            continue;
        }
        let mut long = with_len(hex, frame.head().len() as u32 - HEADER as u32 + 3);
        long.extend([0; 3]);
        let name = frame.name();
        assert_eq!(why(&long), format!("a {name} frame has 3 bytes too many"));
    }
}

/// Above a limit nothing is read, so nothing is allocated either: there is no
/// body behind these headers.
#[test]
fn frames_above_a_limit_are_malformed() {
    let hello = with_len("ff680101 00000000", (1 << 20) + 1);
    assert!(why(&hello).contains("1048577 bytes of data, and 1048576 are allowed"));
    let notify = "ff680105 00000000 0000000000000000 00000000";
    let most = (256 << 20) + 12;
    assert_eq!(
        why(&with_len(notify, most)),
        "the stream ended inside a frame",
        "allowed"
    );
    assert!(why(&with_len(notify, most + 1)).contains("268435457 bytes of data"));
    let reply = "ff680107 ffffffff 0100000000000000 00000000 01001000";
    assert!(why(&unhex(reply)).contains("1048577 references, and 1048576 are allowed"));

    let small = Limits {
        hello: 2,
        data: 3,
        refs: 2,
    };
    for (frame, hex) in golden() {
        let fits = read(&mut &unhex(hex)[..], &small);
        assert_eq!(fits.expect("at the limit"), frame);
    }
    let smaller = Limits {
        hello: 1,
        data: 1,
        refs: 0,
    };
    for (frame, hex) in golden() {
        let refs = match &frame {
            Frame::Call(ask) | Frame::Start(ask) => ask.refs.len(),
            Frame::Reply(reply) => reply.refs.len(),
            _ => 0,
        };
        let fits = read(&mut &unhex(hex)[..], &smaller).is_ok();
        assert_eq!(fits, frame.data().is_empty() && refs == 0, "{frame:?}");
    }
}

#[test]
fn frames_of_an_unknown_kind_are_malformed() {
    for kind in [0, 12, 0x7f, 0xff] {
        let why = why(&[0xff, b'h', 1, kind, 0, 0, 0, 0]);
        let want = format!("a frame has the kind {kind}, which this side does not know");
        assert_eq!(why, want);
    }
}

/// A later sender to today's reader: everything of today before the added kind
/// is read, and the added one ends the stream by name. It is not skipped, and
/// its body is not waited for.
#[test]
fn frames_of_a_later_version_end_a_reader_of_today() {
    let mut stream: Vec<u8> = golden().iter().flat_map(|(_, hex)| unhex(hex)).collect();
    stream.extend(unhex("ff68010c ffffff00"));
    let mut left = &stream[..];
    for (frame, _) in golden() {
        assert_eq!(read(&mut left, &Limits::default()).expect("today's"), frame);
    }
    let Err(ReadError::Malformed(why)) = read(&mut left, &Limits::default()) else {
        panic!("it was read")
    };
    assert!(why.contains("the kind 12, which this side does not know"));
}

/// Today's sender to a later reader. These bytes and limits are what is out
/// there: a reader that wants a longer body, or allows less, fails here. Never
/// change a line.
#[test]
fn frames_of_today_are_read_by_every_later_version() {
    // The smallest frame of each kind that has data or refs.
    let smallest = [
        "ff680101 00000000",
        "ff680102 00000000",
        "ff680103 00000000",
        "ff680104 18000000 0100000000000000 0000000000000000 00000000 00000000",
        "ff680105 0c000000 0000000000000000 00000000",
        "ff680106 18000000 0100000000000000 0000000000000000 00000000 00000000",
        "ff680107 10000000 0100000000000000 00000000 00000000",
        "ff680108 08000000 0100000000000000",
    ];
    let today = golden();
    let frames = smallest
        .into_iter()
        .chain(today.iter().map(|(_, hex)| *hex));
    let raised = Limits {
        hello: 2 << 20,
        data: 512 << 20,
        refs: 2 << 20,
    };
    for hex in frames {
        let now = read_all(&unhex(hex));
        let later = read(&mut &unhex(hex)[..], &raised).expect("with raised limits");
        assert_eq!(now, later, "{hex}");
    }
    // The largest hello and the most refs that today's side sends.
    let hello = Frame::Hello(vec![7; 1_048_576]);
    assert_eq!(read_all(&bytes(&hello)), hello);
    let refs = Frame::Reply(Reply {
        id: 1,
        status: 0,
        refs: vec![16; 1_048_576],
        data: vec![],
    });
    assert_eq!(read_all(&bytes(&refs)), refs);
}

/// The hint that heph or the plugin is too old.
#[test]
fn frames_of_another_format_are_named() {
    let why = why(&[0xff, b'h', 2, 1, 0, 0, 0, 0]);
    assert_eq!(
        why,
        "it speaks plugin frames of format 2, and this side only format 1"
    );
}

/// Anything a program may print, short or long, says what it was. Without the
/// first byte, "abc\n" would be a length and the reader would wait for 174 MB.
#[test]
fn frames_text_in_the_stream_is_quoted() {
    for (text, quoted) in [
        (&b"\n"[..], "\"\\n\""),
        (b"abc\n", "\"abc\\n\""),
        (b"panicked at", "\"panicked\""),
        ("é".as_bytes(), "\"\\xc3\\xa9\""),
        (&[0; 9], "\"\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x00\""),
        (&[0xff, 0xff], "\"\\xff\\xff\""),
    ] {
        let why = why(text);
        assert!(why.contains("this is no plugin frame"), "{why}");
        assert!(why.ends_with(quoted), "{why}");
    }
}

#[test]
fn frames_replies_say_one_thing() {
    let id = "0100000000000000";
    for (status, hex) in [
        ("-1", format!("ff680107 10000000 {id} ffffffff 00000000")),
        ("4", format!("ff680107 11000000 {id} 04000000 00000000 6f")),
        (
            "2",
            format!("ff680107 18000000 {id} 02000000 01000000 {id}"),
        ),
    ] {
        let want = match status {
            "-1" => "a reply says that there is none yet".to_string(),
            _ => format!("a reply with status {status} comes with a message"),
        };
        assert_eq!(why(&unhex(&hex)), want);
    }
    // A status added later is not the format's business.
    let later = format!("ff680107 10000000 {id} 63000000 00000000");
    assert!(matches!(
        read_all(&unhex(&later)),
        Frame::Reply(Reply { status: 99, .. })
    ));
}

#[test]
fn frames_errors_of_the_stream_come_through() {
    struct Broken;
    impl Read for Broken {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            Err(io::ErrorKind::ConnectionReset.into())
        }
    }
    assert!(matches!(
        read(&mut Broken, &Limits::default()),
        Err(ReadError::Io(error)) if error.kind() == io::ErrorKind::ConnectionReset
    ));
}
