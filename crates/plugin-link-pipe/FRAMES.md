# Plugin frames, format 1

One plugin connection over two streams of bytes, one each way: a program's stdin and stdout, or a socket that is both. This format carries what the functions of `heph_plugin.h` carry, by the rules of `heph_plugin.rules.md`, and nothing else. Payloads are the protocol's business and are not looked at.

**Frozen once released.** It is not released yet, so it may still change. What may be added after that, and how, is under "Growing it".

## A frame

| Bytes | What |
|---|---|
| 0 | `0xff`, which no UTF-8 text contains: a program that prints to its stdout is noticed at the first byte |
| 1 | `0x68`, an `h` |
| 2 | the number of this format, 1 |
| 3 | the kind |
| 4 to 7 | the length of the body |
| 8 on | the body |

Every number is little-endian and unsigned, except `status`. A body is the fields of its kind, in order and without gaps. *data* is the rest of the body and may be empty. *refs* is a `u32`, their count, and then so many `u64`: the header's `objs`, with bit 63 as it has it.

| Kind | Name | From | Body |
|---|---|---|---|
| 1 | `HELLO` | heph | data: heph's hello |
| 2 | `ACCEPT` | plugin | data: the plugin's hello. The connection is open |
| 3 | `REFUSE` | plugin | data: the plugin's hello. There is no connection |
| 4 | `CALL` | both | `id: u64`, `obj: u64`, `op: u32`, refs, data |
| 5 | `NOTIFY` | both | `obj: u64`, `op: u32`, data |
| 6 | `START` | both | as `CALL` |
| 7 | `REPLY` | both | `id: u64`, `status: i32`, refs, data |
| 8 | `CANCEL` | both | `id: u64`, data: why |
| 9 | `DROP` | both | `id: u64` |
| 10 | `RELEASE` | both | `obj: u64` |
| 11 | `CLOSE` | heph | – |

## Rules

- **Order.** The frames of a stream take effect in their order. What waits is what a `START` began, not the reading: a side goes on reading while its ops run and while its own frames are not taken, so two sides that both send a lot never wait for each other.
- **Opening.** heph sends one `HELLO`, first. The plugin answers with one `ACCEPT` or `REFUSE`, first. heph sends nothing else before it has the answer. After a `REFUSE` both streams end. The plugin sends nothing after `ACCEPT` until heph's first `CALL`, `NOTIFY` or `START` has come. One pair of streams is one connection.
- **Ids.** Each side numbers its `CALL`s and `START`s together: 1, 2, 3 and so on, in the order it sends them. The two sides' numbers have nothing to do with each other.
- **Replies.** Each `CALL` and each `START` gets exactly one `REPLY` with its id, in any order, a dropped one too. `status` is one of the header's. Only 0 and 1 (`HEPH_OK`, `HEPH_ERR`) come with refs or data, and -1 (`HEPH_PENDING`) is never sent.
- **One-way ops** are `NOTIFY`, and get no reply. A `CALL` is for an op that has one.
- **`CANCEL` and `DROP`** are the header's `cancel` and `drop` of a future. They may cross with the `REPLY`, so one for an id that has its reply is ignored. After `DROP` nothing more is sent for the id. The `REPLY` that still comes says `HEPH_GONE` if the op was stopped, and anything if it was faster. Its sender passes on the references in it, and its receiver ends them.
- **References** pass with the frame they are in, whatever comes back. `RELEASE` ends one. It never names object 0 on either side.
- **Closing.** heph sends `CLOSE`, last, by the header's rule: once every op it started has its reply or a `DROP`. The plugin then answers its own open calls with `HEPH_GONE`, ends its stream, and sends nothing more. heph reads to the end of that stream and ignores what it reads.
- **The end of a stream** without a `CLOSE` means that the other side died. Whatever is open is answered with `HEPH_GONE`, and every reference is void, as after a close.
- **Limits.** A hello is at most 1 MiB, the data of any other frame 256 MiB, and a frame has at most 1,048,576 refs. A sender fails its own call instead of sending more.
- **A frame that breaks any of this** ends the connection, and nothing after it is read: a wrong first byte, another format, an unknown kind, one that is not this side's to send, a body that is shorter or longer than its fields, more than a limit, an id out of order, a reply to an id that is not open. An `obj` or a ref that names nothing only fails its call, with `HEPH_BAD_OBJECT`. A `RELEASE` or `CANCEL` that names nothing is a bug of its sender; whether its receiver minds is not promised.

## Growing it

- **What a version of heph or of a plugin sends today, every later one reads.** A later reader knows more kinds and may have higher limits. It asks nothing of a frame of today that this page does not ask: no longer body, no lower limit, no frame that a side of today does not send.
- **By a kind.** Kinds from 12 on are free. A new one belongs to a feature of the handshake and is sent only while that feature is on, so nobody ever receives a kind it does not know. One that comes all the same ends the connection, by the last rule above; it is never skipped. The frames themselves do not say which kinds the other side knows: only the features do. A new kind brings its own body and rules. `REPLY` may answer it, if it has an id of the same numbering. For example `fd`, a duplicate of a descriptor: a request with an id and an object, and a reply that brings the descriptor with it, over a socket.
- **Never by a field.** A body has one shape forever. What would need another field is another kind.
- **A limit** is never lowered. It is raised under a feature of the side that receives, as the protocol's are.
- **If the format itself proves wrong,** another one gets the number 2 in byte 2. Its other bytes may mean anything, except the first three. Whoever sees a number it does not know says so by name, instead of calling it garbage.
