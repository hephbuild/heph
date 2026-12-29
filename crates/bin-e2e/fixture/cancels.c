/* A plugin with one provider, whose `get` answers "cancelled" though nobody cancelled it. `plugin_dylib.rs`
 * compiles it with `DIGEST`, the digest of protocol number 1. The messages are written out as bytes; what
 * they mean is in `proto/protocol`. */
#include "heph_plugin.h"

#include <stdlib.h>
#include <string.h>

enum { ROOT = 0, PROVIDER = 1 };
enum { CREATE = 1, GET = 7 };

#define BYTES(reply, text) ((reply)->data = (const uint8_t *)(text), (reply)->len = sizeof(text) - 1)

/* `Hello`: `min` and `max` 1, `digests`, `provides` "provider", `software`. */
static const char HELLO[] = "\x08\x01\x10\x01\x1a\x08" DIGEST "\x22\x08" "provider" "\x32\x07" "cancels";
/* `Error`: the frame "giving up" over `cancelled`. */
static const char CANCELLED[] = "\x0a\x09" "giving up" "\x2a\x00";
/* `CreateReply`: after `agreed`, a component, which is the first object of `objs` and a provider. */
static const char COMPONENT[] = "\x12\x04\x10\x00\x22\x00";
enum { AGREED = 2 + 16, CREATED = AGREED + sizeof COMPONENT - 1 }; /* `agreed` as heph's request begins with it */

typedef struct {
  uint32_t op;
  uint8_t agreed[AGREED];
} op_future;

static void free_owner(heph_msg *msg) { free(msg->owner); }

static int32_t op_poll(void *data, const heph_waker *waker, heph_msg *reply) {
  static const uint64_t objs[] = {PROVIDER};
  op_future *f = data;
  (void)waker;
  switch (f->op) {
  case CREATE: {
    uint8_t *created = malloc(CREATED);
    if (!created) abort();
    memcpy(created, f->agreed, AGREED);
    memcpy(created + AGREED, COMPONENT, sizeof COMPONENT - 1);
    *reply = (heph_msg){created, CREATED, objs, 1, created, free_owner};
    return HEPH_OK;
  }
  case GET: return BYTES(reply, CANCELLED), HEPH_ERR;
  default: return HEPH_OK; /* an empty reply: it lists nothing and has no states */
  }
}
static void op_cancel(void *data, const heph_msg *why) { (void)data, (void)why; }
static const heph_future_vt OP = {sizeof OP, op_poll, op_cancel, free};

/* A connection's `ctx` is a copy of heph's port. */
static int32_t port_call(void *ctx, uint64_t obj, uint32_t op, const heph_msg *req, heph_msg *reply) {
  (void)ctx, (void)obj, (void)op, (void)req, (void)reply;
  return HEPH_OK; /* only the log filter comes this way */
}
static heph_future port_start(void *ctx, uint64_t obj, uint32_t op, const heph_msg *req) {
  heph_port *host = ctx;
  op_future *f = calloc(1, sizeof *f);
  if (!f || (op == CREATE && (obj != ROOT || req->len < AGREED))) abort();
  f->op = op;
  if (op == CREATE) memcpy(f->agreed, req->data, AGREED);
  /* It asks heph nothing. */
  for (size_t i = 0; i < req->nobjs; i++) host->vt->release(host->ctx, req->objs[i]);
  return (heph_future){f, &OP};
}
static void port_release(void *ctx, uint64_t obj) {
  if (obj == ROOT) free(ctx);
}
static const heph_port_vt PORT = {sizeof PORT, port_call, port_start, port_release};

int32_t heph_plugin_connect(const heph_msg *hello, heph_port host, heph_msg *reply, heph_port *plugin) {
  heph_port *ctx = malloc(sizeof *ctx);
  if (!ctx) abort();
  *ctx = host;
  (void)hello;
  BYTES(reply, HELLO);
  *plugin = (heph_port){ctx, &PORT};
  return 0;
}
