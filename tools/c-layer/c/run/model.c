/* The plugin that authors copy from, under a heph that counts what it hands out and gets back, and checks where
 * it is called from. Prints every rule that is broken, and exits with 1 if there is one. */
#include "../../../../crates/plugin-link-native/fixture/plugin.c"

#include <stdio.h>

static const char *scene;
static int red;
static void same(const char *what, long got, long want) {
  if (got != want) red = 1, printf("%s: %s: %ld, not %ld\n", scene, what, got, want);
}

/* ---------- heph */
enum { THING = 7, WAITS = 100 }; /* WAITS: pending until it is cancelled */
static struct { long buffers, things, futures, wakers, cancels, polls; } out; /* what is out, or was called */
static int in_short;    /* a function of the plugin runs that may only release, drop and wake */
static int32_t answers; /* the status of heph's ASK, or WAITS */
static char last_why[16];

static void h_free(heph_msg *m) { out.buffers--, free(m->owner); }
static heph_waker w_clone(const void *d);
static void w_drop(const void *d) { (void)d, out.wakers--; }
static void w_wake(const void *d) { (void)d; }
static const heph_waker_vt WAKER = {sizeof WAKER, w_clone, w_drop, w_wake, w_drop};
static heph_waker w_clone(const void *d) { return out.wakers++, (heph_waker){d, &WAKER}; }

typedef struct { int32_t status; int cancelled; heph_waker waker; } asked;
static void h_unwait(asked *a) { if (a->waker.vt) a->waker.vt->drop(a->waker.data), a->waker.vt = 0; }
static int32_t h_poll(void *data, const heph_waker *waker, heph_msg *reply) {
  asked *a = data;
  same("poll from the wrong place", in_short, 0);
  out.polls++;
  if (a->status == WAITS && !a->cancelled) return h_unwait(a), a->waker = waker->vt->clone(waker->data), HEPH_PENDING;
  int32_t status = a->status == WAITS ? HEPH_ERR : a->status;
  if (status != HEPH_OK && status != HEPH_ERR) return status;
  /* "heph!", with an object of heph's and the greeter, which heph gives back. */
  struct { uint64_t objs[2]; char text[5]; } *memory = malloc(sizeof *memory);
  memcpy(memory, &(uint64_t[]){THING, OWN | THE_GREETER}, 16), memcpy(memory->text, "heph!", 5);
  out.buffers++, out.things++;
  *reply = (heph_msg){(uint8_t *)memory->text, 5, memory->objs, 2, memory, h_free};
  return status;
}
static void h_cancel(void *data, const heph_msg *why) {
  same("cancel from the wrong place", in_short, 0);
  out.cancels++, ((asked *)data)->cancelled = 1;
  snprintf(last_why, sizeof last_why, "%.*s", (int)why->len, (const char *)why->data);
}
static void h_drop(void *data) { h_unwait(data), free(data), out.futures--; }
static const heph_future_vt ASKED = {sizeof ASKED, h_poll, h_cancel, h_drop};

static int32_t h_call(void *ctx, uint64_t obj, uint32_t op, const heph_msg *req, heph_msg *reply) {
  (void)ctx, (void)obj, (void)op, (void)req, (void)reply;
  return HEPH_NO_SUCH_OP;
}
static heph_future h_start(void *ctx, uint64_t obj, uint32_t op, const heph_msg *req) {
  (void)ctx, (void)req;
  same("start from the wrong place", in_short, 0);
  same("asked on the root", obj == ROOT && op == ASK, 1);
  asked *a = calloc(1, sizeof *a);
  a->status = answers, out.futures++;
  return (heph_future){a, &ASKED};
}
static void h_release(void *ctx, uint64_t obj) { (void)ctx, same("released object", (long)obj, THING), out.things--; }
static const heph_port_vt HEPH = {sizeof HEPH, h_call, h_start, h_release};

/* ---------- what heph does with the plugin */
static void end(heph_msg *reply) { if (reply->release) reply->release(reply); *reply = (heph_msg){0}; }
static void says(const heph_msg *reply, const char *text) {
  /* `data` may be NULL when `len` is 0, and memcmp takes no NULL, not even for no bytes. */
  if (reply->len != strlen(text) || (reply->len && memcmp(reply->data, text, reply->len)))
    red = 1, printf("%s: it says \"%.*s\", not \"%s\"\n", scene, (int)reply->len, (const char *)reply->data, text);
}
static heph_port open_(const char *name) {
  heph_port plugin = {0};
  heph_msg hello = {0}, reply = {0};
  scene = name, memset(&out, 0, sizeof out);
  same("connected", heph_plugin_connect(&hello, (heph_port){0, &HEPH}, &reply, &plugin), 0);
  end(&reply);
  return plugin;
}
static void close_(heph_port p) {
  p.vt->release(p.ctx, ROOT);
  same("buffers left", out.buffers, 0), same("objects left", out.things, 0);
  same("futures left", out.futures, 0), same("wakers left", out.wakers, 0);
}
static heph_future start(heph_port p, uint64_t obj, uint32_t op, const char *text, const uint64_t *objs, size_t n) {
  char *lent = strdup(text); /* gone when `start` returns */
  heph_msg req = {.data = (uint8_t *)lent, .len = strlen(text), .objs = objs, .nobjs = n};
  in_short = 1;
  heph_future f = p.vt->start(p.ctx, obj, op, &req);
  return in_short = 0, free(lent), f;
}
static void cancel(heph_future f, const char *text) {
  char *lent = strdup(text);
  heph_msg why = {.data = (uint8_t *)lent, .len = strlen(text)};
  in_short = 1, f.vt->cancel(f.data, &why), in_short = 0, free(lent);
}
static int32_t poll_(heph_future f, heph_msg *reply) {
  heph_waker waker = {0, &WAKER};
  return f.vt->poll(f.data, &waker, reply);
}
static void drop(heph_future f) { in_short = 1, f.vt->drop(f.data), in_short = 0; }
/* `start`, one poll and `drop`. */
static int32_t run(heph_port p, uint64_t obj, uint32_t op, const uint64_t *objs, size_t n, heph_msg *reply) {
  heph_future f = start(p, obj, op, "you", objs, n);
  int32_t status = poll_(f, reply);
  return drop(f), status;
}
static void get_greeter(heph_port p) {
  heph_msg reply = {0};
  same("GREETER", run(p, ROOT, GREETER, 0, 0, &reply), HEPH_OK);
  same("a greeter", reply.nobjs == 1 && reply.objs[0] == THE_GREETER, 1), end(&reply);
}
/* The plugin says when nobody holds its greeter. No heph may count on that, but this one knows the plugin. */
static void greeter_is_held(heph_port p, int held) {
  heph_msg reply = {0};
  same("GREET", run(p, THE_GREETER, GREET, 0, 0, &reply), held ? HEPH_OK : HEPH_BAD_OBJECT);
  says(&reply, held ? "hello you" : ""), end(&reply);
}

static void heard(const char *name, int32_t status, const char *text) {
  heph_port p = open_(name);
  heph_msg reply = {0};
  answers = status;
  get_greeter(p);
  same("status", run(p, ROOT, ASK, 0, 0, &reply), status == HEPH_OK ? HEPH_OK : HEPH_ERR);
  says(&reply, text), end(&reply);
  greeter_is_held(p, status != HEPH_OK && status != HEPH_ERR);
  close_(p);
}

/* `before` cancels, one poll, and `after` cancels. */
static void cancelled(const char *name, int before, int after) {
  static const char *const why[] = {"stop", "timeout"};
  heph_port p = open_(name);
  heph_msg reply = {0};
  answers = WAITS;
  get_greeter(p);
  heph_future f = start(p, ROOT, ASK, "you", 0, 0);
  for (int i = 0; i < before; i++) cancel(f, why[i]);
  int32_t status = poll_(f, &reply);
  if (after) {
    same("the first poll", status, HEPH_PENDING);
    same("heph's waker is kept", out.wakers, 1);
    for (int i = 0; i < after; i++) cancel(f, why[i]);
    status = poll_(f, &reply);
  }
  same("status", status, HEPH_ERR), same("cancels", out.cancels, 1);
  same("the newest reason", strcmp(last_why, why[before + after - 1]), 0);
  drop(f), end(&reply), close_(p);
}

static void dropped(const char *name, int polls, int cancels) {
  heph_port p = open_(name);
  heph_msg reply = {0};
  answers = WAITS;
  heph_future f = start(p, ROOT, ASK, "you", 0, 0);
  for (int i = 0; i < polls; i++) same("poll", poll_(f, &reply), HEPH_PENDING);
  for (int i = 0; i < cancels; i++) cancel(f, "stop");
  drop(f), close_(p);
}

/* One of heph's objects and the greeter come with a request, whose op ends in `status`. */
static void refs(const char *name, int with_call, uint32_t op, int32_t status) {
  static const uint64_t objs[] = {THING, OWN | THE_GREETER};
  heph_port p = open_(name);
  heph_msg reply = {0}, req = {.objs = objs, .nobjs = 2};
  get_greeter(p);
  out.things++, answers = HEPH_NO_SUCH_OP;
  int32_t got;
  if (with_call) in_short = 1, got = p.vt->call(p.ctx, ROOT, op, &req, &reply), in_short = 0;
  else got = run(p, ROOT, op, objs, 2, &reply);
  same("status", got, status), end(&reply);
  same("objects left before the close", out.things, 0);
  greeter_is_held(p, op == GREETER); /* which hands out one more */
  close_(p);
}

static void broken(const char *name, heph_port_vt table, int32_t status) {
  heph_port plugin = {0};
  heph_msg hello = {0}, reply = {0};
  scene = name;
  same("status", heph_plugin_connect(&hello, (heph_port){0, &table}, &reply, &plugin), status);
  same("wrote its port", plugin.vt != 0, status == 0);
  says(&reply, status ? "this heph's port is broken" : "c"), end(&reply);
  if (plugin.vt) plugin.vt->release(plugin.ctx, ROOT);
}

int main(void) {
  heard("heph answers", HEPH_OK, "c heard heph!");
  heard("heph fails", HEPH_ERR, "heph did not answer");
  heard("heph has no such op", HEPH_NO_SUCH_OP, "heph did not answer");
  heard("heph is gone", HEPH_GONE, "heph did not answer");
  cancelled("cancelled while it waits", 0, 1);
  cancelled("cancelled twice", 0, 2);
  cancelled("cancelled before the first poll", 1, 0);
  dropped("dropped before the first poll", 0, 0);
  dropped("dropped while it waits", 2, 0);
  dropped("dropped after a cancel", 1, 1);
  refs("references of a call", 1, COUNT, HEPH_OK);
  refs("references of a call without an op", 1, 99, HEPH_NO_SUCH_OP);
  refs("references of a start", 0, GREETER, HEPH_OK);
  refs("references of a start that fails", 0, ASK, HEPH_ERR);
  refs("references of a start without an op", 0, 99, HEPH_NO_SUCH_OP);
  broken("a larger port", (heph_port_vt){sizeof HEPH + 8, h_call, h_start, h_release}, 0);
  broken("a short port", (heph_port_vt){sizeof HEPH - 1, h_call, h_start, h_release}, 1);
  broken("a port without call", (heph_port_vt){sizeof HEPH, 0, h_start, h_release}, 1);
  broken("a port without start", (heph_port_vt){sizeof HEPH, h_call, 0, h_release}, 1);
  broken("a port without release", (heph_port_vt){sizeof HEPH, h_call, h_start, 0}, 1);
  if (!red) puts("the plugin to copy from keeps the rules");
  return red;
}
