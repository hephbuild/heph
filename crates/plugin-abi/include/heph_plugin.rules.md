# The rules of `heph_plugin.h`, frozen with it

heph and a plugin call each other through the functions of `heph_plugin.h`. These rules hold for both sides, unless one says which side it means. The two tables at the end are part of the rules.

Words used here:

- **Host**: heph's side of a connection. **Peer**: the other side, seen from either one.
- **Caller** and **callee**: who calls a function, and whose function it is. heph and the plugin are each both.
- **Port**: `heph_port`, how to call one side of one connection. Each side has one, and gives it to the other when the connection opens.
- **Object**: something that ops are sent to. It has a number, its id. **Reference**: the right to call an object. It is counted, and has to be ended.
- **Op**: one thing that can be asked of an object. The `.proto` files list the ops.
- **Close**: the end of a connection. **Table**: one of the structs whose names end in `_vt`.

## Growth

- `heph_msg`, the three handles, every signature in the header and every rule below never change.
- A later version may add function pointers at the end of a table, status values, exported symbols, types and constants that only those use, and their rules. A rule about all functions of a table binds an added one unless its own rules say otherwise.
- A table is constant, lives until the process exits, and holds `size` followed by function pointers and nothing else. `size` is `sizeof` the table in the header its owner was built with.
- A side uses a member only when `size` covers it whole (`HEPH_HAS`), whatever its own header declares, and never reads past `size`. Members are read one at a time through a raw pointer, never through a reference to, or a copy of, the whole table. A `size` larger than a side knows is fine: it leaves the rest alone.
- A port table whose `size` is below the first version's (32 bytes) is a broken peer. So is one in which a function of the first version is NULL. The plugin then returns non-zero from the entry. The host does not load the plugin, and does not call that port, not even to close. A future or waker table below its first size (32 and 40 bytes) is undefined behaviour, like a bad id.
- A function added later may be NULL, which means absent. The first version's never are.
- An added function has one feature of the handshake (`hello.proto`) per side that may hold it, provided by that side. A side that does not provide the feature leaves the slot NULL. An added function brings its own rules, including where it may be called from.
- An added function is used only when its holder's feature is on for the connection **and** the table has it. Future and waker tables are tested at each use, and the first version's functions always remain the way to do without.
- A port table without the function of a feature that is on is a broken peer too. If it is the host's, the plugin returns non-zero from the entry. If it is the plugin's, the host closes the connection with it and does not load the plugin. The one exception is a plugin that heph reaches through something that does not carry the function: heph then does without it.
- An added status is returned only where its feature is on, and never with a reply.

## Connections

- **The entry** is `heph_plugin_connect`. The plugin's library exports it by this name, with C linkage. It may be called any number of times, from any thread, concurrently.
- Each call that returns 0 opens an independent connection: its own `ctx` on each side, its own root objects, its own ids. There can be several at once in one process. What the library keeps in globals, all of them share.
- The host zeroes `*reply` and `*plugin` first. The plugin writes its hello to `*reply`, whatever it returns. The host releases `*reply` once, whatever the entry returned.
- The plugin returns non-zero when the rules of `hello.proto` give no connection, when the host's port is broken, and when anything goes wrong inside the entry, an exception or a panic included. Its hello is then its usual one, with the reason in `refusal`. It does not write `*plugin`. There is no connection then: neither side ever uses the other's port.
- The plugin does not use the host's port until the host's first `call` or `start` on that connection has begun.
- Only the host closes a connection: with `release(ctx, 0)` on the plugin's port, once no function of that port is running and every future it started there is dropped. It does so once, and never uses that port again. So the plugin may free `ctx`; a plugin whose own threads use `ctx` keeps it alive for them.
- Close may arrive on any thread, also inside a call the plugin is making. It may arrive before any call, when heph refuses after the entry returned 0.
- Close takes effect when `release(ctx, 0)` is entered. The plugin then ends every reference it exported and has not yet seen ended, whatever status its message got. From then on it records none it exports, and ignores any of its own that comes back. The references it held to the host's objects are void: it need not release them.
- After close the host's port accepts any id: `call` and futures answer `HEPH_GONE`, `release` does nothing. A future of the host's that the plugin still holds is woken, answers `HEPH_GONE`, and still has to be dropped.
- With `HEPH_GONE`, close ends what is left of that message's references. Whoever returns it need not release them, and whoever gets it leaves them to close. The host's port may answer it shortly before close arrives.
- A `call` that was already running on the host's port finishes, and references in its reply are void.
- Close voids object references only: futures, replies and waker clones are still ended as usual. An object is freed only when no function or future uses it. Every other function handed across stays callable until exit.

## Calls

- The protocol says of each op how it is sent: the `kind` of the op in the `.proto` files. `CALL` and `ONEWAY` ops are sent with `call`, `START` ops with `start`.
- `call` is for an op that completes without waiting. `start` is for every other op. It never fails; its future's first `poll` reports the status.
- **A one-way op** is a `call` with an empty reply, no references and no callback, such as a log line. Its sender does nothing with the status. If there is a reply all the same, such as the `Error` of `HEPH_ERR`, the sender releases it.
- **What may be used from where.** This is about the thread that runs the function, until it returns.

  | While this runs | it may use, of the other side |
  |---|---|
  | `poll` | anything |
  | `call`, `start`, `cancel`, `drop` and `release` | only `release`, `drop`, waker functions, and one-way ops |
  | a waker function, a waker's `drop` among them | only waker functions |
  | the entry | nothing |

  In the first column, `release` means the port's and a message's, and `drop` a future's. In the second, `drop` also means a waker's. A thread of a side's own that is in none of these functions may use anything, and may wait.
- **None of these functions waits**: not for another thread, the other side, a process or the network. A `poll` that cannot finish returns `HEPH_PENDING`. Taking a lock that is only ever held for work in memory is not waiting.
- Any of them may be entered from inside a call the same thread is making. So hold no lock while calling the other side if one of your own functions takes it.
- The calling thread offers no runtime, reactor or thread-local state.
- A status a side does not know is a failed call with no reply. So is `HEPH_PENDING` from `call`, which no callee returns.
- A failed op ends that op alone. The connection goes on, except after `HEPH_GONE`.
- Starting a plugin is itself an op (`create` on the plugin's root, `plugin.proto`), so a start-up failure is an ordinary `Error`.
- An op number that the object does not have is answered with `HEPH_NO_SUCH_OP`, and so is an op that came by the wrong one of `call` and `start`. A caller never sends an op of a feature that is off, so `HEPH_NO_SUCH_OP` always means a bug.

## Messages

- **A request** is always borrowed: valid until `call` or `start` returns, so the callee copies what it keeps. The same holds for `hello` until the entry returns, and for `why` until `cancel` returns. The callee does not read `owner` and `release` of these three, and never calls their `release`.
- **A reply struct** is the caller's: it has one size forever, the caller zeroes it first, and the callee writes it only with `HEPH_OK` or `HEPH_ERR`. The callee may leave it zeroed for an empty reply. It does not keep the pointer to it. For the entry, `*reply` is written whatever is returned.
- **What a reply points at** is the callee's. A reply whose `release` is `NULL` is empty or points at static memory. Otherwise the caller calls `release` exactly once, from any thread, with a pointer to the struct. It may have moved the struct, not changed it. A reply stays valid until released, whatever happens to its future or connection.
- `req`, `reply`, `waker`, `why`, `hello` and `plugin` are non-NULL, and so is every `vt`. Only `heph_msg.release` may be NULL among the first version's function pointers.
- `ctx`, `owner` and the `data` of a waker or a future are their maker's own, and need not point at anything. NULL is a value like any other. The other side does not test or read them, and only passes them back.
- A handle's first word goes only to functions of that handle's own table, also where two handles of one kind come from the same side.
- `heph_msg.data` with `len` 0 is not read and may be NULL, and so is `objs` with `nobjs` 0. With any other length neither is NULL. `objs` is aligned for `uint64_t`; `data` need not be aligned.
- The two hellos and `why` carry no objects.

## Objects

- Object 0 is each side's root. It is there from the start and is not counted: `release` of it closes the connection on the plugin's port, and does nothing on the host's.
- Other ids are chosen by the side that exports the object, are below 2^63, are opaque to the receiver, and are not reused while a reference is live. An exporter may use one id for several references to an object, or a new id for each.
- Each entry of `objs` carries one reference. With bit 63 clear the object is the sender's, and the receiver now holds one more reference to it. With bit 63 set the remaining bits name one of the receiver's own objects, and the sender gives back one reference it held. Bit 63 appears only in `objs`; id 0 never does.
- Except with `HEPH_GONE` or after close, the receiver ends every entry, including one no known field names. For an object of the sender's, that is to release it, or to give it back, once it is no longer used. For an object of the receiver's own, that is to count one reference less.
- A holder ends a reference once: with `release`, or by giving it back in `objs`.
- A caller holds a reference to `obj` for as long as the `call` or `start` on it runs. Until that returns, it does not release that reference or give it back, not even in the `objs` of that same function. After `start` has returned it may: a started future keeps its object alive by itself.
- A bad id is undefined behaviour, except on the host's port after close. A bad id is one that names no object, or one whose last reference has ended. A side that checks may answer it with `HEPH_BAD_OBJECT`; nobody can count on that.

## Futures and wakers

- A future's functions never run concurrently or inside one another, and each sees what the previous one wrote. The future may move between threads between calls.
- An op may begin at `start` or at first `poll`.
- After a non-pending `poll` only `drop` is called. `drop` is called exactly once, also after completion. After `drop` nothing is.
- `cancel` asks the op to stop and says why in a protocol message (`cancel.proto`). It may precede the first `poll` and may repeat. The caller keeps polling, and the op answers when it has stopped. An op that was done already may answer with its result.
- A caller may poll without a wake, and polls once after `cancel` without waiting for one.
- `drop` before completion abandons the op: it stops as soon as it can and nobody learns the result.
- The waker passed to `poll` is borrowed for that call, and on it only `clone` and `wake_by_ref` are called. `clone` it to keep it; the newest replaces older ones.
- A future that returned `HEPH_PENDING` wakes the newest waker it was given as soon as polling again can get further. Close counts, and so does stopping after `cancel`.
- Every clone ends in exactly one `wake` or `drop`. A clone can be cloned, too.
- Waker functions may be called from any thread, concurrently, also after the future is dropped or the connection closed. A wake only schedules: it never polls before returning. A wake that comes too late does nothing.
- A wake during or after a `poll` that returned pending causes one more `poll`, unless the caller drops the future. Several wakes may cause one `poll` together. Everything the waking thread wrote before the wake is visible to that `poll`.

## Threads, lifetime, failure

- Any port function may be called from any thread, concurrently.
- Where a rule puts one function after another and names no other moment, the first has returned, and what it wrote is visible to the second. Whoever calls the second sees to that.
- When a function returns, it has let go of every mutex it locked, the thread's floating-point mode and locale are as it found them, and it blocks no signal that was not blocked before. `errno` and thread-locals of its own do not count.
- A function may be called on a stack that is not the thread's own, and the next call on that thread may come on another one: heph moves to a new stack when little is left. So a runtime that checks the bounds of the stack finds them anew at each call.
- heph leaves at least 64 KiB of stack for a function that it calls, and a plugin at least 256 KiB when it calls heph from a thread of its own. A function that is called from inside one of the other side's has what is left there.
- Nothing is ever unloaded, so every function and table handed across stays valid until the process exits, during exit included. So a plugin's exit handlers and static destructors take nothing down that its functions use.
- The host's port and its `ctx` stay usable that long, and answer `HEPH_GONE` once they cannot serve. The plugin's port is not called after close.
- No function here unwinds: no exception, panic or `longjmp` leaves one.
- What goes wrong like that inside a `call` or a `poll` is answered with `HEPH_ERR`, and inside a `start` with a future whose first `poll` returns `HEPH_ERR`. The request's references are ended as with any status. A side that cannot even make the `Error` leaves the reply empty.
- `cancel`, `drop`, `release` and waker functions have no way to report a failure. They do as much as they can, and return.

## One process

- heph and the plugin are one process. Neither changes its environment, current directory, umask or locale, nor closes a descriptor that it did not open.
- A signal handler that a plugin or its language's runtime installs passes on what is not its own to the handler that was there before.
- Each side waits only for processes that it started. `wait()` or `waitpid(-1)` would take the exit status of the other side's children, and ignoring `SIGCHLD` would lose it.

## Who frees what

| Thing | Made by | Lifetime, and who frees it |
|---|---|---|
| Request `data` and `objs` arrays; `why`; the host's hello | caller | borrowed until the call returns |
| References in a request's `objs` | caller | pass to the callee when `call`/`start` is entered, polled or not. The callee ends them on **every** status except `HEPH_GONE`, also when it cannot dispatch |
| Reply `data` and `objs` arrays; the plugin's hello | callee | valid until the caller calls `release` on it, once |
| References in a reply's `objs` | callee | pass to the caller when `call` or `poll` returns `OK` or `ERR`. A reply that was ready but never returned by `poll` passes nothing. Void if the connection closed while the call ran |
| A future | callee | the caller drops it exactly once |
| The waker given to `poll` | caller | borrowed for that `poll`; each clone the callee makes is the callee's to end |
| An object | exporter | freed once its last reference is released or its connection closes, and no function or future uses it |
| The plugin's `ctx` | plugin | may be freed after close, once the plugin's own threads have left it |
| The host's port and `ctx`; every table and function | each side | never freed |

## What each status means for the messages

| Status | From | Reply written | Request references |
|---|---|---|---|
| `HEPH_OK` 0, `HEPH_ERR` 1 | `call`, `poll` | yes; the caller frees it | passed to the callee |
| `HEPH_NO_SUCH_OP` 2, `HEPH_BAD_OBJECT` 3, any other, known or not | `call`, `poll` | no | passed; the callee ended them |
| `HEPH_GONE` 4 | `call`, `poll` | no | passed; close ends those that the callee has not |
| `HEPH_PENDING` -1 | `poll` | no | already passed at `start` |
