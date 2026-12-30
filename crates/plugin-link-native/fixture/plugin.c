/* A plugin in C, to copy from. It is written from `heph_plugin.h` and `heph_plugin.rules.md` alone, and
 * `tools/c-layer/c/run/model.c` holds it to them. Its ops are those of `ops.rs`. To keep it short, its messages
 * are plain text, where a real plugin's are protobuf, and running out of memory ends the process. */
#include "heph_plugin.h"

#include <stdatomic.h>
#include <stdlib.h>
#include <string.h>

enum { COUNT = 1, ASK = 2, GREETER = 3, GREET = 4 };
enum { ROOT = 0, THE_GREETER = 1 };
#define OWN (UINT64_C(1) << 63) /* in `objs`: an object of the receiver's, given back */

/* The `ctx` of our port. heph closes a connection only when nothing of our port runs and every future it
 * started here is dropped, so all of those may use this. */
typedef struct {
  heph_port host;
  atomic_uint greeters; /* references to the greeter that heph holds. A close ends them all */
} connection;

static void port_release(void *ctx, uint64_t obj) {
  connection *c = ctx;
  if (obj == ROOT) free(c);               /* the close */
  else atomic_fetch_sub(&c->greeters, 1); /* an object with memory of its own is freed at 0 */
}

static void *allocate(size_t n) {
  void *memory = calloc(1, n ? n : 1);
  if (!memory) abort();
  return memory;
}

/* Each entry of `objs` is a reference that the receiver has to end, also one it has no use for. */
static void end_refs(connection *c, const heph_msg *msg) {
  for (size_t i = 0; i < msg->nobjs; i++) {
    uint64_t obj = msg->objs[i];
    if (obj & OWN) port_release(c, obj & ~OWN);
    else c->host.vt->release(c->host.ctx, obj);
  }
}

static void free_owner(heph_msg *msg) { free(msg->owner); }

/* Fills `reply` with `prefix`, then `n` bytes, in memory that heph gives back through `release`. */
static void answer(heph_msg *reply, const char *prefix, const void *bytes, size_t n) {
  size_t p = strlen(prefix);
  uint8_t *data = allocate(p + n);
  memcpy(data, prefix, p);
  if (n) memcpy(data + p, bytes, n); /* with a length of 0, `bytes` may be NULL */
  *reply = (heph_msg){.data = data, .len = p + n, .owner = data, .release = free_owner};
}

/* An op that heph started. Its functions never run at the same time, so it needs no lock. */
typedef struct {
  connection *conn;
  uint32_t op;
  int32_t status;    /* not HEPH_OK: there is nothing to run, and this is the answer */
  heph_future asked; /* for ASK: heph's own future, from the first poll on */
  int cancelled;     /* heph's future has not been told yet */
  heph_msg why;      /* our copy of the newest reason */
  size_t len;
  uint8_t data[];    /* our copy of the request */
} op_future;

/* heph is asked the same question, and its answer is passed on. */
static int32_t ask(op_future *f, const heph_waker *waker, heph_msg *reply) {
  heph_port host = f->conn->host;
  if (!f->asked.vt) {
    heph_msg question = {.data = f->data, .len = f->len};
    f->asked = host.vt->start(host.ctx, ROOT, ASK, &question);
  }
  if (f->cancelled) {
    f->cancelled = 0;
    f->asked.vt->cancel(f->asked.data, &f->why);
  }
  heph_msg heard = {0};
  int32_t status = f->asked.vt->poll(f->asked.data, waker, &heard);
  /* heph keeps a clone of the waker and wakes it. A plugin that waits for something else does that itself. */
  if (status == HEPH_PENDING) return HEPH_PENDING;
  if (status == HEPH_OK) answer(reply, "c heard ", heard.data, heard.len);
  else answer(reply, "heph did not answer", NULL, 0);
  /* HEPH_ERR comes with a reply, too. With any other failure `heard` is still empty. */
  end_refs(f->conn, &heard);
  if (heard.release) heard.release(&heard);
  return status == HEPH_OK ? HEPH_OK : HEPH_ERR;
}

static int32_t op_poll(void *data, const heph_waker *waker, heph_msg *reply) {
  static const uint64_t greeter[] = {THE_GREETER};
  op_future *f = data;
  if (f->status != HEPH_OK) return f->status;
  switch (f->op) {
  case ASK: return ask(f, waker, reply);
  case GREETER:
    /* Counted here and not in `start`: a reply that is never polled passes no reference. */
    atomic_fetch_add(&f->conn->greeters, 1);
    *reply = (heph_msg){.objs = greeter, .nobjs = 1}; /* static memory, so no `release` */
    return HEPH_OK;
  default: answer(reply, "hello ", f->data, f->len); return HEPH_OK; /* GREET */
  }
}

/* May come before the first poll, and again. It must not call heph's `cancel` from in here, so the next poll
 * does. heph polls after a cancel without being woken. */
static void op_cancel(void *data, const heph_msg *why) {
  op_future *f = data;
  free(f->why.owner);
  uint8_t *copy = allocate(why->len);
  if (why->len) memcpy(copy, why->data, why->len);
  f->why = (heph_msg){.data = copy, .len = why->len, .owner = copy};
  f->cancelled = 1;
}

/* Also comes when the op is not done: then heph's future is abandoned, too. */
static void op_drop(void *data) {
  op_future *f = data;
  if (f->asked.vt) f->asked.vt->drop(f->asked.data);
  free(f->why.owner);
  free(f);
}
static const heph_future_vt OP = {sizeof OP, op_poll, op_cancel, op_drop};

/* COUNT is the only op that is sent with `call`. */
static int32_t port_call(void *ctx, uint64_t obj, uint32_t op, const heph_msg *req, heph_msg *reply) {
  static atomic_uint counted; /* any thread may call, also several at once */
  end_refs(ctx, req);         /* whatever the status will be */
  if (obj != ROOT || op != COUNT) return HEPH_NO_SUCH_OP;
  uint32_t count = atomic_fetch_add(&counted, 1) + 1;
  answer(reply, "", &count, sizeof count);
  return HEPH_OK;
}

/* Whether `obj` has `op`, sent with `start`. Nobody has to notice a bad object. */
static int32_t find(connection *c, uint64_t obj, uint32_t op) {
  if (obj == ROOT) return op == ASK || op == GREETER ? HEPH_OK : HEPH_NO_SUCH_OP;
  if (obj != THE_GREETER || !atomic_load(&c->greeters)) return HEPH_BAD_OBJECT;
  return op == GREET ? HEPH_OK : HEPH_NO_SUCH_OP;
}

static heph_future port_start(void *ctx, uint64_t obj, uint32_t op, const heph_msg *req) {
  op_future *f = allocate(sizeof *f + req->len);
  f->conn = ctx;
  f->op = op;
  f->status = find(ctx, obj, op); /* `start` itself never fails: the first poll says so */
  f->len = req->len;
  if (req->len) memcpy(f->data, req->data, req->len); /* the request is only lent */
  end_refs(ctx, req);
  return (heph_future){f, &OP};
}
static const heph_port_vt PORT = {sizeof PORT, port_call, port_start, port_release};

/* heph's port is only looked at in here: it may be used from heph's first `call` or `start` on. */
int32_t heph_plugin_connect(const heph_msg *hello, heph_port host, heph_msg *reply, heph_port *plugin) {
  const char *refusal = NULL;
  if (hello->len == 6 && !memcmp(hello->data, "refuse", 6)) refusal = "not with this heph";
  /* A larger table is fine. One that lacks a function of the first version is not. */
  if (!HEPH_HAS(heph_port_vt, host.vt, call) || !HEPH_HAS(heph_port_vt, host.vt, start) ||
      !HEPH_HAS(heph_port_vt, host.vt, release))
    refusal = "this heph's port is broken";
  answer(reply, refusal ? refusal : "c", NULL, 0);
  if (refusal) return 1; /* `*plugin` stays as it is */
  connection *c = allocate(sizeof *c);
  c->host = host;
  atomic_init(&c->greeters, 0);
  *plugin = (heph_port){c, &PORT};
  return 0;
}
