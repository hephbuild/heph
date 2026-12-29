/* Either side of a connection, in C and in C++: a plugin, and a heph that drives one through every step and writes
 * down what it saw. `../../rs/growth/side.rs` is the same over the real SDK, and `capi::growth_tests` compares what
 * they write. -DGROWN builds it against `heph_plugin_2.h`.
 *
 * `../run/growth.c` includes this file twice, so every name at file scope is on the list in `names.h`. For the same
 * reason the plugin keeps its state in its `ctx`, and heph's starts anew with each `side_host`.
 *
 * Odd sides, by `side_variant`; all but the first are for a grown one:
 *   short          a port table without its last function of the first version
 *   null           heph: `fd` is NULL though its feature is on
 *   provides       plugin: has the feature too, and the function
 *   hollow         plugin: has the feature, and NULL
 *   broken-port, broken-future, broken-waker    reads an added function without a look at `size` */
#ifdef GROWN
#include "../heph_plugin_2.h"
#else
#include "heph_plugin.h"
#endif
#include <fcntl.h>
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <unistd.h>

/* What a port's table has to cover. */
#define FIRST_PORT_SIZE (offsetof(heph_port_vt, release) + sizeof(void (*)(void)))
#define DIE(...) do { fprintf(stderr, "died: " __VA_ARGS__); fputc('\n', stderr); abort(); } while (0)

enum {
  ECHO = 1,
  TWICE = 2, /* pending once, then "done" */
  READ = 3,  /* reads the descriptor it is given */
  FILE_ID = 7
};

static const char *variant = "";
static int is(const char *name) { return !strcmp(variant, name); }

/* A copy of a table, right before memory that cannot be read. */
static const void *place(const void *table, size_t size) {
#ifdef HEAP_TABLES
  void *at = malloc(size); /* to the byte, so AddressSanitizer sees a read past it */
  if (!at) abort();
  return memcpy(at, table, size);
#else
  size_t page = 65536; /* a multiple of every page size heph runs on */
  char *base = (char *)mmap(NULL, 2 * page, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANON, -1, 0);
  if (base == (char *)MAP_FAILED || mprotect(base + page, page, PROT_NONE)) abort();
  return memcpy(base + page - size, table, size);
#endif
}

/* A message whose memory is static or the caller's. */
static heph_msg lend(const char *text) {
  heph_msg msg;
  memset(&msg, 0, sizeof msg);
  msg.data = (const uint8_t *)text;
  msg.len = strlen(text);
  return msg;
}
static void free_reply(heph_msg *msg) { free(msg->owner); }
static void answer(heph_msg *reply, const void *data, size_t len) {
  void *own = malloc(len + 1);
  if (!own) abort();
  if (len) memcpy(own, data, len);
  reply->data = (const uint8_t *)own;
  reply->len = len;
  reply->owner = own;
  reply->release = free_reply;
}

/* A hello: the highest protocol number, and then the features this side provides. `fd` came with number 2. */
static int fd_is_on(const heph_msg *provider, const heph_msg *other) {
  return provider->len == 3 && other->len >= 1 && provider->data[0] >= 2 && other->data[0] >= 2 &&
         !memcmp(provider->data + 1, "fd", 2);
}

#ifdef GROWN
/* Whether a port has the function `fd`. */
static int has_fd(const heph_port_vt *vt) {
  if (is("broken-port")) return vt->fd != 0; /* the mistake that the rules forbid */
  return HEPH_HAS(heph_port_vt, vt, fd);
}
#endif

static const heph_port_vt *place_port(heph_port_vt vt) {
  if (is("short")) vt.size = offsetof(heph_port_vt, release);
  return (const heph_port_vt *)place(&vt, vt.size);
}

/* ---- The plugin. */

typedef struct { heph_port heph; int fd; } conn;
typedef struct { int polls; } twice;

static int32_t twice_poll(void *data, const heph_waker *waker, heph_msg *reply) {
  if (((twice *)data)->polls++) {
    answer(reply, "done", 4);
    return HEPH_OK;
  }
  heph_waker mine = waker->vt->clone(waker->data);
  mine.vt->wake(mine.data); /* ends it */
#ifdef GROWN
  mine = waker->vt->clone(waker->data);
  if (is("broken-waker") ? mine.vt->wake_many != 0 : HEPH_HAS(heph_waker_vt, mine.vt, wake_many))
    mine.vt->wake_many(mine.data, 1);
  mine.vt->drop(mine.data);
#endif
  return HEPH_PENDING;
}
static void twice_cancel(void *data, const heph_msg *why) { (void)data; (void)why; }
static void twice_drop(void *data) { free(data); }
#ifdef GROWN
static int32_t twice_progress(void *data) { (void)data; return 7; }
#endif

static const heph_future_vt *twice_vt(void) {
  static const heph_future_vt *placed;
  if (!placed) {
    heph_future_vt vt;
    vt.size = sizeof vt;
    vt.poll = twice_poll;
    vt.cancel = twice_cancel;
    vt.drop = twice_drop;
#ifdef GROWN
    vt.progress = twice_progress;
#endif
    placed = (const heph_future_vt *)place(&vt, sizeof vt);
  }
  return placed;
}

static void plugin_read(conn *c, const heph_msg *req, heph_msg *reply) {
#ifdef GROWN
  if (c->fd || is("broken-port")) {
    if (!has_fd(c->heph.vt) || req->nobjs != 1) DIE("the feature is on, but there is no descriptor");
    int fd = c->heph.vt->fd(c->heph.ctx, req->objs[0]);
    char text[64];
    ssize_t len = read(fd, text, sizeof text);
    if (len < 0 || close(fd)) DIE("cannot read the descriptor");
    answer(reply, text, (size_t)len);
    return;
  }
#endif
  (void)c;
  if (req->nobjs) DIE("a descriptor without the feature");
  answer(reply, "the older way", 13);
}

static int32_t plugin_call(void *ctx, uint64_t obj, uint32_t op, const heph_msg *req, heph_msg *reply) {
  conn *c = (conn *)ctx;
  int32_t status = HEPH_OK;
  if (obj) DIE("an object that was never given");
  switch (op) {
  case ECHO: answer(reply, req->data, req->len); break;
  case READ: plugin_read(c, req, reply); break;
  default: status = HEPH_NO_SUCH_OP;
  }
  /* The references have passed to the plugin, whatever the status. None is one of its own. */
  for (size_t i = 0; i < req->nobjs; i++) c->heph.vt->release(c->heph.ctx, req->objs[i]);
  return status;
}
static heph_future plugin_start(void *ctx, uint64_t obj, uint32_t op, const heph_msg *req) {
  (void)ctx;
  if (obj || op != TWICE || req->nobjs) DIE("an op that is never started");
  heph_future future;
  future.data = calloc(1, sizeof(twice));
  future.vt = twice_vt();
  if (!future.data) abort();
  return future;
}
static void plugin_release(void *ctx, uint64_t obj) {
  if (obj) DIE("an object that was never given");
  free(ctx); /* close */
}
#ifdef GROWN
static int32_t plugin_fd(void *ctx, uint64_t obj) { (void)ctx; (void)obj; return -1; }
#endif

static const heph_port_vt *plugin_vt(void) {
  static const heph_port_vt *placed;
  if (!placed) {
    heph_port_vt vt;
    vt.size = sizeof vt;
    vt.call = plugin_call;
    vt.start = plugin_start;
    vt.release = plugin_release;
#ifdef GROWN
    vt.fd = is("provides") ? plugin_fd : 0; /* no feature, no function */
#endif
    placed = place_port(vt);
  }
  return placed;
}

int32_t heph_plugin_connect(const heph_msg *hello, heph_port host, heph_msg *reply, heph_port *plugin) {
#ifdef GROWN
  heph_msg mine = lend(is("provides") || is("hollow") ? "\2fd" : "\2");
#else
  heph_msg mine = lend("\1");
#endif
  if (host.vt->size < FIRST_PORT_SIZE) {
    *reply = lend("the table of heph's port is too short");
    return 1;
  }
  int fd = fd_is_on(hello, &mine);
#ifdef GROWN
  if (fd && !HEPH_HAS(heph_port_vt, host.vt, fd)) {
    *reply = lend("heph has no fd");
    return 1;
  }
#endif
  conn *c = (conn *)calloc(1, sizeof *c);
  if (!c) abort();
  c->heph = host;
  c->fd = fd;
  *reply = mine;
  plugin->ctx = c;
  plugin->vt = plugin_vt();
  return 0;
}

/* ---- heph. Its port has one object, FILE_ID: the read end of a pipe. */

static int woken, woken_many, held, file;

static const heph_waker_vt *waker_vt(void);
static heph_waker waker_clone(const void *data) {
  heph_waker waker;
  waker.data = data;
  waker.vt = waker_vt();
  return waker;
}
static void waker_wake(const void *data) { (void)data; woken++; }
static void waker_drop(const void *data) { (void)data; }
#ifdef GROWN
static void waker_wake_many(const void *data, uint32_t n) { (void)data; woken_many += (int)n; }
#endif

static const heph_waker_vt *waker_vt(void) {
  static const heph_waker_vt *placed;
  if (!placed) {
    heph_waker_vt vt;
    vt.size = sizeof vt;
    vt.clone = waker_clone;
    vt.wake = waker_wake;
    vt.wake_by_ref = waker_wake;
    vt.drop = waker_drop;
#ifdef GROWN
    vt.wake_many = waker_wake_many;
#endif
    placed = (const heph_waker_vt *)place(&vt, sizeof vt);
  }
  return placed;
}

static int32_t heph_call(void *ctx, uint64_t obj, uint32_t op, const heph_msg *req, heph_msg *reply) {
  (void)ctx; (void)obj; (void)op; (void)req; (void)reply;
  DIE("no plugin calls heph here");
}
static heph_future heph_start(void *ctx, uint64_t obj, uint32_t op, const heph_msg *req) {
  (void)ctx; (void)obj; (void)op; (void)req;
  DIE("no plugin calls heph here");
}
static void heph_release(void *ctx, uint64_t obj) {
  (void)ctx;
  if (obj != FILE_ID || held != 1) DIE("a reference that the plugin does not hold");
  held--;
}
#ifdef GROWN
static int32_t heph_fd(void *ctx, uint64_t obj) {
  (void)ctx;
  return obj == FILE_ID && held ? fcntl(file, F_DUPFD_CLOEXEC, 3) : -1;
}
#endif

static const heph_port_vt *heph_vt(void) {
  static const heph_port_vt *placed;
  if (!placed) {
    heph_port_vt vt;
    vt.size = sizeof vt;
    vt.call = heph_call;
    vt.start = heph_start;
    vt.release = heph_release;
#ifdef GROWN
    vt.fd = is("null") ? 0 : heph_fd;
#endif
    placed = place_port(vt);
  }
  return placed;
}

static void line(const char *format, ...) {
  va_list args;
  va_start(args, format);
  vfprintf(stderr, format, args); /* unbuffered */
  va_end(args);
  fputc('\n', stderr);
}
/* Writes what a reply says, and ends it. */
static void line_reply(const char *what, heph_msg *reply, const char *more) {
  line("%s: %.*s%s", what, (int)reply->len, (const char *)reply->data, more);
  if (reply->nobjs) DIE("no plugin gives heph an object here");
  if (reply->release) reply->release(reply);
  memset(reply, 0, sizeof *reply);
}

#ifdef __cplusplus
extern "C" {
#endif
void side_variant(const char *name);
int side_host(int32_t (*entry)(const heph_msg *, heph_port, heph_msg *, heph_port *));
#ifdef __cplusplus
}
#endif

void side_variant(const char *name) { variant = name; }

/* Runs every step against a plugin's entry. 0: all of them; 3: no connection. */
int side_host(int32_t (*entry)(const heph_msg *, heph_port, heph_msg *, heph_port *)) {
#ifdef GROWN
  heph_msg mine = lend("\2fd");
#else
  heph_msg mine = lend("\1");
#endif
  const heph_msg empty = lend("");
  heph_msg reply = empty;
  heph_port host, plugin;
  woken = woken_many = held = 0;
  host.ctx = NULL;
  host.vt = heph_vt();
  memset(&plugin, 0, sizeof plugin);

  if (entry(&mine, host, &reply, &plugin)) {
    line_reply("refused", &reply, "");
    return 3;
  }
  if (plugin.vt->size < FIRST_PORT_SIZE) {
    line("broken: the table of its port is too short");
    return 3;
  }
  int fd_on = fd_is_on(&mine, &reply), plugins_fd_on = fd_is_on(&reply, &mine);
  if (reply.release) reply.release(&reply);
  reply = empty;
#ifdef GROWN
  if (plugins_fd_on && !HEPH_HAS(heph_port_vt, plugin.vt, fd)) {
    plugin.vt->release(plugin.ctx, 0);
    line("broken: the plugin has no fd");
    return 3;
  }
#else
  if (plugins_fd_on) DIE("a feature above the number of this side");
#endif
  line("connected");
#ifdef GROWN
  line("fd in the plugin's port: %s", has_fd(plugin.vt) ? "true" : "false");
#endif

  heph_msg request = lend("ping");
  if (plugin.vt->call(plugin.ctx, 0, ECHO, &request, &reply) != HEPH_OK) DIE("echo");
  line_reply("echo", &reply, "");
  if (plugin.vt->call(plugin.ctx, 0, 99, &empty, &reply) != HEPH_NO_SUCH_OP) DIE("no such op");
  line("no such op");

  heph_waker waker = waker_clone(NULL);
  heph_future future = plugin.vt->start(plugin.ctx, 0, TWICE, &empty);
  if (future.vt->poll(future.data, &waker, &reply) != HEPH_PENDING) DIE("not pending");
  line("pending, woken %d", woken);
#ifdef GROWN
  line("wake_many: %d", woken_many);
#endif
  if (future.vt->poll(future.data, &waker, &reply) != HEPH_OK) DIE("not ready");
  future.vt->drop(future.data);
  line_reply("ready", &reply, ""); /* the reply outlives its future */
#ifdef GROWN
  future = plugin.vt->start(plugin.ctx, 0, TWICE, &empty);
  if (is("broken-future") ? future.vt->progress != 0 : HEPH_HAS(heph_future_vt, future.vt, progress))
    line("progress: Some(%d)", future.vt->progress(future.data));
  else
    line("progress: None");
  future.vt->drop(future.data);
#endif

  int ends[2];
  const uint64_t ids[1] = {FILE_ID};
  if (pipe(ends) || write(ends[1], "hello-fd", 8) != 8 || close(ends[1])) DIE("no pipe");
  file = ends[0];
  request = empty;
  if (fd_on) {
    request.objs = ids;
    request.nobjs = 1;
    held = 1;
  }
  if (plugin.vt->call(plugin.ctx, 0, READ, &request, &reply) != HEPH_OK) DIE("read");
  char more[32];
  snprintf(more, sizeof more, ", held %d", held);
  line_reply("read", &reply, more);
  close(file);

  plugin.vt->release(plugin.ctx, 0);
  line("closed");
  return 0;
}
