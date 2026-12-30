/* The C functions between heph and a plugin. A plugin is a shared library that exports `heph_plugin_connect`.
 *
 * This header says what each thing is. `heph_plugin.rules.md`, beside it, has the rules: who owns which memory,
 * what may be called from where, and what may be added later. Both are frozen, and a plugin needs both.
 *
 * What crosses is bytes, op numbers and object references. The bytes are protobuf messages, and an op is one
 * thing that can be asked of an object. The `.proto` files define both. The caller is the side that calls a
 * function of this header, the callee the side that made it. heph and the plugin are each both. */
#ifndef HEPH_PLUGIN_H
#define HEPH_PLUGIN_H
#include <stddef.h>
#include <stdint.h>
#ifdef __cplusplus
extern "C" {
#endif
/* A request or a reply. An empty one is all zero. */
typedef struct heph_msg {                 /* fixed: this and the three handles never change */
  const uint8_t  *data; size_t len;       /* payload; not read when `len` is 0 */
  const uint64_t *objs; size_t nobjs;     /* object references; the payload names them by position, from 0 */
  void *owner;                            /* for release; opaque to the receiver */
  void (*release)(struct heph_msg *);     /* frees a reply. NULL: nothing to free. Never called on a request */
} heph_msg;
/* The first word of a handle is its maker's: any value, NULL included. The receiver only passes it
 * back, to functions of that handle's own table. */
typedef struct heph_waker_vt heph_waker_vt; typedef struct heph_future_vt heph_future_vt; typedef struct heph_port_vt heph_port_vt;
typedef struct heph_waker  { const void *data; const heph_waker_vt  *vt; } heph_waker;   /* handles: two words, */
typedef struct heph_future { void *data;       const heph_future_vt *vt; } heph_future;  /* passed and returned */
typedef struct heph_port   { void *ctx;        const heph_port_vt   *vt; } heph_port;    /* by value            */
struct heph_waker_vt {                    /* tables: the only things that grow, at the end */
  /* A waker tells the caller of `poll` that polling again can get further. */
  size_t size;                            /* sizeof this table in the header its owner was built with */
  heph_waker (*clone)(const void *data);  /* a waker of one's own, to keep; it ends in one `wake` or one `drop` */
  void (*wake)(const void *data);         /* consumes: wakes, and ends this clone */
  void (*wake_by_ref)(const void *data);  /* wakes, and ends nothing */
  void (*drop)(const void *data);         /* ends this clone without a wake */
};
struct heph_future_vt {
  /* An op that `start` began. One function of it runs at a time. */
  size_t size;
  /* Goes on with the op. HEPH_PENDING: not done, and the waker is woken later. Anything else is the op's
   * status, and then only `drop` may follow. */
  int32_t (*poll)(void *data, const heph_waker *waker, heph_msg *reply);
  void (*cancel)(void *data, const heph_msg *why);   /* ask it to stop; keep polling. `why`: `cancel.proto` */
  void (*drop)(void *data);                          /* abandon it, or free it once it is done. Exactly once */
};
struct heph_port_vt {
  /* How to call one side of one connection. Any thread may, also several at once. */
  size_t size;
  /* An op that completes without waiting, on object `obj`. Returns its status. */
  int32_t (*call)(void *ctx, uint64_t obj, uint32_t op, const heph_msg *req, heph_msg *reply);
  /* An op that may take time. Never fails: whatever goes wrong, the future's `poll` says so. */
  heph_future (*start)(void *ctx, uint64_t obj, uint32_t op, const heph_msg *req);
  /* Ends one reference to `obj`. On the plugin's port, `obj` 0 closes the connection. */
  void (*release)(void *ctx, uint64_t obj);
};
/* True when table `vt` of type T has member m. Reads m only after `size` allows it. */
#define HEPH_HAS(T, vt, m) ((vt)->size >= offsetof(T, m) + sizeof(((const T *)0)->m) && (vt)->m != 0)
/* What `call` and `poll` return. A value that is not listed is a failed op without a reply. */
#define HEPH_PENDING     (-1)  /* poll only */
#define HEPH_OK            0   /* reply is the op's reply */
#define HEPH_ERR           1   /* reply is the protocol's Error message (`error.proto`) */
#define HEPH_NO_SUCH_OP    2   /* the object has no op `op`, or it has to come by the other of call and start; no reply */
#define HEPH_BAD_OBJECT    3   /* `obj`, or an entry of `objs`, names no object; no reply. Nobody has to notice that */
#define HEPH_GONE          4   /* this connection is closed, or the peer is dead; no reply */
/* Opens one connection. `hello` and `*reply` are protobuf `Hello` messages (`hello.proto`). 0: connected, and
 * `*plugin` is how to call the plugin. Non-zero: refused, `*plugin` is not written. The plugin fills `*reply`
 * either way. `host` is how the plugin calls heph, from heph's first call on. The plugin defines this function,
 * and heph finds it in the library by this name. */
int32_t heph_plugin_connect(const heph_msg *hello, heph_port host, heph_msg *reply, heph_port *plugin);
#ifdef __cplusplus
}
#endif
#endif
