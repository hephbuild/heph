/* A host and a plugin in C, against the grown header (the port table has `fd`): close against running calls on
 * both sides, references across threads, futures, wake ordering. Without arguments it runs all four scenarios;
 * argv[1] picks one, argv[2] its rounds. Exit code 0: the rules held.
 * -DCTRL=n builds a deliberately broken side, which the program itself, a sanitizer or a hang must give away:
 *  1 close ignores running uses of the plugin's port   2 gives back the reference its own call uses
 *  3 releases while `fd` on it runs                     4 reply lives in the future's state
 *  5 future goes pending and never wakes (allowed by the frozen text)
 *  6 close answers GONE but wakes nobody (allowed by the frozen text)
 *  7 wake publishes with relaxed ordering
 *  8 plugin takes GONE to void everything it exported (reading of the status table, GONE row)
 *  9 host ends the request's references although it answers GONE (reading of the ownership table, "every status")
 * 11 on GONE the plugin strikes the message's references off its record ("none passes, nobody ends any"; close ends only "every reference the host held")
 * 12 after close the plugin still ends an own reference that came back in a reply ("the receiver ends every entry")
 * 13 an op that stops after cancel does not wake
 * 10 plugin leaves the request's references to the host on GONE (same reading, other side) */
#include "heph_plugin_2.h"
#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <sched.h>
#include <stdatomic.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/wait.h>
#include <unistd.h>
#ifndef CTRL
#define CTRL 0
#endif
#define OWN (1ull << 63)
#define CLOSED (1l << 40)
#define DIE(...) do { fprintf(stderr, "VIOLATION: " __VA_ARGS__); fputc('\n', stderr); exit(9); } while (0)
enum { OP_DUP = 1, OP_SINK, OP_LOG, OP_ASYNC, OP_CREATE, OP_ECHO, OP_SLOWSTOP };

/* ---------- objects: pointer ids, ext = references the peer holds */
typedef struct obj { struct obj *next, *prev; long ext; atomic_long rc; long canary; int fd; } obj;
typedef struct { pthread_mutex_t m; obj head; int closed; } exports;
static atomic_long live;
static void ex_init(exports *x) { pthread_mutex_init(&x->m, 0); x->head.next = x->head.prev = &x->head; }
static obj *obj_new(void) { obj *o = calloc(1, sizeof *o); atomic_init(&o->rc, 1); o->canary = 7; o->fd = -1; live++; return o; }
static void obj_put(obj *o) { if (atomic_fetch_sub_explicit(&o->rc, 1, memory_order_acq_rel) == 1) { o->canary = 0; if (o->fd >= 0) close(o->fd); free(o); live--; } }
static uint64_t ex_give(exports *x, obj *o) {              /* one more reference for the peer */
  pthread_mutex_lock(&x->m);
  if (x->closed && CTRL != 10) { pthread_mutex_unlock(&x->m); return (uint64_t)(uintptr_t)o; }   /* after close nothing is passed */
  if (o->ext++ == 0) { atomic_fetch_add_explicit(&o->rc, 1, memory_order_relaxed); o->next = x->head.next; o->prev = &x->head; o->next->prev = o; x->head.next = o; }
  pthread_mutex_unlock(&x->m); return (uint64_t)(uintptr_t)o;
}
static void ex_end(exports *x, uint64_t id) {
  obj *o = (obj *)(uintptr_t)id; int last;
  pthread_mutex_lock(&x->m);
  if (x->closed && CTRL != 12) { pthread_mutex_unlock(&x->m); return; }   /* after close: ignored, not even looked at */
  if (o->canary != 7 || o->ext <= 0) DIE("reference ended twice");
  last = --o->ext == 0; if (last) { o->next->prev = o->prev; o->prev->next = o->next; }
  pthread_mutex_unlock(&x->m); if (last) obj_put(o);
}
static void ex_void(exports *x, int closing) {             /* close voids every reference */
  for (;;) { pthread_mutex_lock(&x->m); x->closed |= closing; obj *o = x->head.next; if (o == &x->head) { pthread_mutex_unlock(&x->m); return; }
    o->ext = 0; o->next->prev = o->prev; o->prev->next = o->next; pthread_mutex_unlock(&x->m); obj_put(o); }
}
static void ex_strike(exports *x, uint64_t id) { obj *o = (obj *)(uintptr_t)id; pthread_mutex_lock(&x->m); if (!x->closed && --o->ext == 0) { o->next->prev = o->prev; o->prev->next = o->next; } pthread_mutex_unlock(&x->m); }
static int ex_closed(exports *x) { pthread_mutex_lock(&x->m); int c = x->closed; pthread_mutex_unlock(&x->m); return c; }
static void arr_free(heph_msg *m) { free(m->owner); }
static void reply_ref(heph_msg *r, uint64_t id) { uint64_t *a = malloc(8); *a = id; r->objs = a; r->nobjs = 1; r->owner = a; r->release = arr_free; }

/* ---------- a waker: refcounted cell, woken flag plus data the waker wrote before waking */
typedef struct { atomic_int rc; atomic_int woken; long data; } cell;
static atomic_long cells;
static const heph_waker_vt WVT;
static cell *cell_new(void) { cell *c = calloc(1, sizeof *c); atomic_init(&c->rc, 1); cells++; return c; }
static void w_drop(const void *d) { cell *c = (cell *)d; if (atomic_fetch_sub_explicit(&c->rc, 1, memory_order_acq_rel) == 1) { free(c); cells--; } }
static heph_waker w_clone(const void *d) { atomic_fetch_add_explicit(&((cell *)d)->rc, 1, memory_order_relaxed); return (heph_waker){ d, &WVT }; }
static void w_wake_by_ref(const void *d) { atomic_store_explicit(&((cell *)d)->woken, 1, CTRL == 7 ? memory_order_relaxed : memory_order_release); }
static void w_wake(const void *d) { w_wake_by_ref(d); w_drop(d); }
static const heph_waker_vt WVT = { sizeof WVT, w_clone, w_wake, w_wake_by_ref, w_drop, 0 };
static int cell_wait(cell *c, int ms) { for (int i = 0; i < ms * 20; i++) { if (atomic_exchange_explicit(&c->woken, 0, memory_order_acquire)) return 1; usleep(50); } return 0; }

/* ---------- the host side */
typedef struct hfut hfut;
typedef struct hconn { atomic_long gate; heph_port plugin; exports ex; pthread_mutex_t fm; hfut *futs; atomic_int torn; struct hconn *older; } hconn;
static hconn *hconns;                                      /* the host's `ctx` is never freed (the rules); kept here, so that LeakSanitizer finds only what is lost */
struct hfut { hfut *next; atomic_int rc; pthread_mutex_t m; heph_waker w; int has; uint64_t kept; atomic_int ready; hconn *h; };
static void hfut_put(hfut *f) { if (atomic_fetch_sub_explicit(&f->rc, 1, memory_order_acq_rel) == 1) free(f); }
static void hfut_wake(hfut *f) { heph_waker w; int has; pthread_mutex_lock(&f->m); w = f->w; has = f->has; f->has = 0; pthread_mutex_unlock(&f->m); if (has) w.vt->wake(w.data); }
static void h_teardown(hconn *h) {                         /* exactly once: the gate reached CLOSED with no user left */
  if (atomic_exchange(&h->torn, 1)) DIE("torn down twice");
  h->plugin.vt->release(h->plugin.ctx, 0);
  ex_void(&h->ex, 1);
  pthread_mutex_lock(&h->fm); hfut *l = h->futs; h->futs = 0; pthread_mutex_unlock(&h->fm);
  while (l) { hfut *n = l->next; if (CTRL != 6) hfut_wake(l); hfut_put(l); l = n; }
}
static int enter(hconn *h) { long g = atomic_load_explicit(&h->gate, memory_order_relaxed);
  do { if (g & CLOSED) return 0; } while (!atomic_compare_exchange_weak_explicit(&h->gate, &g, g + 1, memory_order_acquire, memory_order_relaxed)); return 1; }
static void leave(hconn *h) { if (atomic_fetch_sub_explicit(&h->gate, 1, memory_order_acq_rel) == (CLOSED | 1) && CTRL != 1) h_teardown(h); }
static void h_close(hconn *h) { long g = atomic_fetch_or_explicit(&h->gate, CLOSED, memory_order_acq_rel); if (g == 0 || CTRL == 1) h_teardown(h); }
static void h_end_refs(hconn *h, const heph_msg *q) { for (size_t i = 0; i < q->nobjs; i++) { uint64_t e = q->objs[i];
  if (e & OWN) ex_end(&h->ex, e & ~OWN); else h->plugin.vt->release(h->plugin.ctx, e); } }
static int32_t h_call(void *c, uint64_t id, uint32_t op, const heph_msg *q, heph_msg *r) {
  hconn *h = c; if (!enter(h)) { if (CTRL == 9) h_end_refs(h, q); return HEPH_GONE; }   /* touch nothing */
  if (rand() % 8 == 0) sched_yield();
  if (op == OP_ECHO) { reply_ref(r, q->objs[0] | OWN); leave(h); return HEPH_OK; }   /* the plugin's own reference, handed back */
  h_end_refs(h, q);
  if (id && ((obj *)(uintptr_t)id)->canary != 7) DIE("host object used after free");
  if (op == OP_DUP) reply_ref(r, ex_give(&h->ex, (obj *)(uintptr_t)id));
  leave(h); return HEPH_OK;
}
static int32_t hf_poll(void *d, const heph_waker *w, heph_msg *r) { hfut *f = d; (void)r;
  if (atomic_load(&f->h->torn)) return HEPH_GONE;
  if (atomic_load_explicit(&f->ready, memory_order_acquire)) return HEPH_OK;
  heph_waker n = w->vt->clone(w->data), old; int had; pthread_mutex_lock(&f->m); old = f->w; had = f->has; f->w = n; f->has = 1; pthread_mutex_unlock(&f->m); if (had) old.vt->drop(old.data);
  if (atomic_load(&f->h->torn)) return HEPH_GONE;          /* close may have raced with storing the waker */
  return atomic_load_explicit(&f->ready, memory_order_acquire) ? HEPH_OK : HEPH_PENDING; }
static void hf_cancel(void *d, const heph_msg *w) { (void)d; (void)w; }
static void hf_drop(void *d) { hfut *f = d; heph_waker w; int has; pthread_mutex_lock(&f->m); w = f->w; has = f->has; f->has = 0; pthread_mutex_unlock(&f->m); if (has) w.vt->drop(w.data);
  if (f->kept && enter(f->h)) { f->h->plugin.vt->release(f->h->plugin.ctx, f->kept); leave(f->h); }   /* after close: void, untouched */
  hfut_put(f); }
static const heph_future_vt HFVT = { sizeof HFVT, hf_poll, hf_cancel, hf_drop, 0 };
static int32_t gone_poll(void *d, const heph_waker *w, heph_msg *r) { (void)d; (void)w; (void)r; return HEPH_GONE; }
static void gone_drop(void *d) { (void)d; }
static const heph_future_vt GONE_VT = { sizeof GONE_VT, gone_poll, hf_cancel, gone_drop, 0 };
static heph_future h_start(void *c, uint64_t id, uint32_t op, const heph_msg *q) { (void)id; (void)op;
  hconn *h = c; if (!enter(h)) return (heph_future){ 0, &GONE_VT };
  hfut *f = calloc(1, sizeof *f); f->kept = q->nobjs ? q->objs[0] : 0; atomic_init(&f->rc, 2); pthread_mutex_init(&f->m, 0); f->h = h;
  pthread_mutex_lock(&h->fm); f->next = h->futs; h->futs = f; pthread_mutex_unlock(&h->fm);
  leave(h); return (heph_future){ f, &HFVT }; }
static void h_release(void *c, uint64_t id) { hconn *h = c; if (id == 0) return;   /* the root is not counted */
  if (!enter(h)) return; ex_end(&h->ex, id); leave(h); }
static int32_t h_fd(void *c, uint64_t id) { hconn *h = c; if (!enter(h)) return -1; obj *o = (obj *)(uintptr_t)id; if (CTRL == 3) usleep(100);
  if (o->canary != 7) DIE("fd on a freed object"); int r = o->fd < 0 ? -1 : fcntl(o->fd, F_DUPFD_CLOEXEC, 3); leave(h); return r; }
static const heph_port_vt HPVT = { sizeof HPVT, h_call, h_start, h_release, h_fd };

/* ---------- the plugin side: its own threads keep ctx alive with a count, close takes the connection's */
typedef struct { atomic_long rc; heph_port host; exports ex; long canary; } pconn;
static atomic_long pconns;
static void pc_put(pconn *p) { if (atomic_fetch_sub_explicit(&p->rc, 1, memory_order_acq_rel) == 1) { p->canary = 0; free(p); pconns--; } }
static int32_t p_call(void *c, uint64_t id, uint32_t op, const heph_msg *q, heph_msg *r) { pconn *p = c; if (p->canary != 7) DIE("plugin ctx used after close");
  for (size_t i = 0; i < q->nobjs; i++) { uint64_t e = q->objs[i]; if (e & OWN) ex_end(&p->ex, e & ~OWN); else p->host.vt->release(p->host.ctx, e); }
  if (id && ((obj *)(uintptr_t)id)->canary != 7) DIE("plugin object used after free");
  if (op == OP_DUP) reply_ref(r, ex_give(&p->ex, (obj *)(uintptr_t)id));
  if (op == OP_CREATE) { obj *o = obj_new(); reply_ref(r, ex_give(&p->ex, o)); obj_put(o); }
  return HEPH_OK; }
/* a future with one pending round; finished by its own thread; cancel answers ERR at the next poll */
typedef struct { atomic_int rc; pthread_mutex_t m; heph_waker w; int has; atomic_int cancelled, done; int slow; long payload; cell *obs; char inbuf[16]; int wakes; } pfut;
static atomic_long pfuts;
static void pf_put(pfut *f) { if (atomic_fetch_sub_explicit(&f->rc, 1, memory_order_acq_rel) == 1) { free(f); pfuts--; } }
static void *pf_run(void *d) { pfut *f = d; usleep(rand() % 60); f->payload = 42;
  heph_waker w; int has; pthread_mutex_lock(&f->m); atomic_store_explicit(&f->done, 1, memory_order_relaxed); w = f->w; has = f->has; f->has = 0; pthread_mutex_unlock(&f->m);
  if (CTRL != 5 && has) w.vt->wake(w.data); else if (has) w.vt->drop(w.data);
  pf_put(f); return 0; }
static int32_t pf_poll(void *d, const heph_waker *w, heph_msg *r) { pfut *f = d;
  if (atomic_load(&f->cancelled)) return HEPH_GONE + 1;     /* any status it does not know: a failed call */
  heph_waker n = w->vt->clone(w->data), old; int had; pthread_mutex_lock(&f->m); old = f->w; had = f->has; f->w = n; f->has = 1; if (atomic_load(&f->cancelled)) { f->has = 0; pthread_mutex_unlock(&f->m); n.vt->drop(n.data); if (had) old.vt->drop(old.data); return HEPH_ERR; } int done = atomic_load_explicit(&f->done, memory_order_relaxed); pthread_mutex_unlock(&f->m);
  if (had) old.vt->drop(old.data);
  if (!done) return HEPH_PENDING;
  if (f->payload != 42) DIE("write before wake not seen");
  if (CTRL == 4) { strcpy(f->inbuf, "reply"); r->data = (uint8_t *)f->inbuf; } else { char *b = malloc(6); memcpy(b, "reply", 6); r->data = (uint8_t *)b; r->owner = b; r->release = arr_free; }
  r->len = 5; return HEPH_OK; }
static void *pf_stop(void *d) { pfut *f = d; usleep(200); heph_waker w; int has; atomic_store(&f->cancelled, 1); pthread_mutex_lock(&f->m); w = f->w; has = f->has; f->has = 0; pthread_mutex_unlock(&f->m);
  if (has) { if (CTRL == 13) w.vt->drop(w.data); else w.vt->wake(w.data); } pf_put(f); return 0; }
static void pf_cancel(void *d, const heph_msg *w) { (void)w; pfut *f = d; if (!f->slow) { atomic_store(&f->cancelled, 1); return; }
  if (f->slow++ == 1) { atomic_fetch_add(&f->rc, 1); pthread_t t; pthread_create(&t, 0, pf_stop, f); pthread_detach(t); } }
static void pf_drop(void *d) { pfut *f = d; heph_waker w; int has; pthread_mutex_lock(&f->m); w = f->w; has = f->has; f->has = 0; pthread_mutex_unlock(&f->m); if (has) w.vt->drop(w.data); pf_put(f); }
static const heph_future_vt PFVT = { sizeof PFVT, pf_poll, pf_cancel, pf_drop, 0 };
static heph_future p_start(void *c, uint64_t id, uint32_t op, const heph_msg *q) { (void)c; (void)id; (void)q; pfut *f = calloc(1, sizeof *f); pfuts++; atomic_init(&f->rc, 1); pthread_mutex_init(&f->m, 0);
  f->slow = op == OP_SLOWSTOP;
  if (op == OP_ASYNC) { atomic_store(&f->rc, 2); pthread_t t; pthread_create(&t, 0, pf_run, f); pthread_detach(t); }   /* op 0: never finishes by itself */
  return (heph_future){ f, &PFVT }; }
static void p_release(void *c, uint64_t id) { pconn *p = c; if (p->canary != 7) DIE("plugin ctx used after close"); if (id) { ex_end(&p->ex, id); return; } ex_void(&p->ex, 1); pc_put(p); }
static const heph_port_vt PPVT = { sizeof PPVT, p_call, p_start, p_release, 0 };

static hconn *connect_(pconn **pp) { hconn *h = calloc(1, sizeof *h); h->older = hconns; hconns = h; ex_init(&h->ex); pthread_mutex_init(&h->fm, 0);
  pconn *p = calloc(1, sizeof *p); pconns++; atomic_init(&p->rc, 1); p->canary = 7; ex_init(&p->ex); p->host = (heph_port){ h, &HPVT }; h->plugin = (heph_port){ p, &PPVT }; *pp = p; return h; }

/* ---------- scenario close */
typedef struct { pconn *p; uint64_t ref; unsigned seed; long gone, ok, hung, fds; } worker;
static void *plugin_thread(void *a) { worker *w = a; heph_port H = w->p->host; uint64_t held[8]; int n = 0, after = 0, keep = -1; held[n++] = w->ref;
  while (after < 20) { heph_msg q = {0}, r = {0}; int32_t s = HEPH_OK; uint64_t e;
    switch (rand_r(&w->seed) % 8) {
    case 0: if (n < 8) { s = H.vt->call(H.ctx, held[0], OP_DUP, &q, &r); if (s == HEPH_OK) { held[n++] = r.objs[0]; r.release(&r); } } break;
    case 1: if (n > 1) H.vt->release(H.ctx, held[--n]); break;
    case 2: if (n > 1) { e = held[--n] | OWN; q.objs = &e; q.nobjs = 1; s = H.vt->call(H.ctx, held[0], OP_SINK, &q, &r); } break;
    case 3: { obj *o = obj_new(); e = ex_give(&w->p->ex, o); q.objs = &e; q.nobjs = 1; s = H.vt->call(H.ctx, 0, OP_LOG, &q, &r);
              obj_put(o); if (CTRL == 8 && s == HEPH_GONE) ex_void(&w->p->ex, 0);
              if (CTRL == 11 && s == HEPH_GONE) ex_strike(&w->p->ex, e); } break;
    case 6: { obj *o = obj_new(); e = ex_give(&w->p->ex, o); q.objs = &e; q.nobjs = 1; obj_put(o); s = H.vt->call(H.ctx, held[0], OP_ECHO, &q, &r);
              if (s == HEPH_OK) { uint64_t b = r.objs[0]; r.release(&r); if (!(b & OWN)) DIE("not handed back"); if (rand_r(&w->seed) % 4 == 0) sched_yield(); ex_end(&w->p->ex, b & ~OWN); }
              if (CTRL == 11 && s == HEPH_GONE) ex_strike(&w->p->ex, e); } break;
    case 7: { H.vt->release(H.ctx, 0); if (!ex_closed(&w->p->ex)) break;      /* the host's root: nothing. After close: any id */
              e = 0xdead0 | OWN; q.objs = &e; q.nobjs = 1; s = H.vt->call(H.ctx, 0xbeef0, OP_DUP, &q, &r); H.vt->release(H.ctx, 0xbeef0);
              if (s != HEPH_GONE || H.vt->fd(H.ctx, 0xbeef0) != -1) DIE("a stale id was not answered with GONE"); } break;
    case 4: { int fd = H.vt->fd(H.ctx, held[0]); if (fd >= 0) { w->fds++; if (fd < 3 || !(fcntl(fd, F_GETFD) & FD_CLOEXEC)) DIE("descriptor %d not close-on-exec from birth", fd);
              if (keep < 0) keep = fd; else close(fd); } } break;
    case 5: { obj *o = obj_new(); e = ex_give(&w->p->ex, o); obj_put(o); q.objs = &e; q.nobjs = 1; heph_future f = H.vt->start(H.ctx, held[0], OP_ASYNC, &q); cell *c = cell_new(); heph_waker k = { c, &WVT };
              s = f.vt->poll(f.data, &k, &r);
              if (s == HEPH_PENDING && rand_r(&w->seed) % 40 == 0) { if (!cell_wait(c, 3000)) { w->hung++; f.vt->drop(f.data); w_drop(c); return 0; } s = f.vt->poll(f.data, &k, &r); if (s != HEPH_GONE) DIE("open future gave %d after close", s); }
              f.vt->drop(f.data); w_drop(c); if (s == HEPH_PENDING) s = HEPH_OK; } break;
    }
    if (s == HEPH_GONE) { w->gone++; after++; } else w->ok++;
    if (atomic_load(&((hconn *)H.ctx)->torn)) after++;
  }
  if (keep >= 0) { if (write(keep, "x", 1) != 1) DIE("the descriptor did not outlive its connection"); close(keep); }
  while (n) H.vt->release(H.ctx, held[--n]);                /* later releases with void ids: nothing */
  pc_put(w->p); return 0; }
typedef struct { hconn *h; uint64_t ref; int closes; } hthread;
static void *host_thread(void *a) { hthread *t = a; hconn *h = t->h; for (int i = 0; i < 60; i++) { if (!enter(h)) return 0; heph_msg q = {0}, r = {0};
    h->plugin.vt->call(h->plugin.ctx, t->ref, OP_DUP, &q, &r); uint64_t d = r.objs[0]; r.release(&r); h->plugin.vt->release(h->plugin.ctx, d);
    if (t->closes && i == 30) h_close(h);                   /* asks to close from inside its own use of the port */
    leave(h); } return 0; }
static void scenario_close(int rounds) { long gone = 0, ok = 0, hung = 0, fds = 0;
  for (int k = 0; k < rounds; k++) { pconn *p; hconn *h = connect_(&p); worker w[4]; pthread_t pt[4], ht[2]; heph_msg q = {0}, r = {0};
    h->plugin.vt->call(h->plugin.ctx, 0, OP_CREATE, &q, &r); uint64_t pref = r.objs[0]; r.release(&r);
    obj *o = obj_new(); o->fd = open("/dev/null", O_WRONLY | O_CLOEXEC);
    atomic_fetch_add(&p->rc, 4); for (int i = 0; i < 4; i++) w[i] = (worker){ p, ex_give(&h->ex, o), (unsigned)(k * 7 + i), 0, 0, 0, 0 }; obj_put(o);
    for (int i = 0; i < 4; i++) pthread_create(pt + i, 0, plugin_thread, w + i);
    hthread t[2] = { { h, pref, 0 }, { h, pref, k % 2 } }; for (int i = 0; i < 2; i++) pthread_create(ht + i, 0, host_thread, t + i);
    usleep(rand() % 400); if (k % 2 == 0) h_close(h);
    for (int i = 0; i < 2; i++) pthread_join(ht[i], 0);
    for (int i = 0; i < 4; i++) { pthread_join(pt[i], 0); gone += w[i].gone; ok += w[i].ok; hung += w[i].hung; fds += w[i].fds; }
    if (hung) break; }
  printf("close: ok calls %ld, GONE %ld, fds %ld, hung %ld, live objects %ld, plugin ctx %ld, waker cells %ld\n", ok, gone, fds, hung, (long)live, (long)pconns, (long)cells);
  if (hung) DIE("an open future was never woken by close");
  if (live || pconns || cells) DIE("leak"); }

/* ---------- scenario refs */
static hconn *RH;
static void *ref_thread(void *a) { worker *w = a; heph_port H = { RH, &HPVT }; uint64_t held[8]; int n = 0; held[n++] = w->ref;
  for (int i = 0; i < 100000; i++) { heph_msg q = {0}, r = {0}; uint64_t e; switch (rand_r(&w->seed) % 3) {
    case 0: if (n < 8) { H.vt->call(H.ctx, held[0], OP_DUP, &q, &r); held[n++] = r.objs[0]; r.release(&r); } break;
    case 1: if (n > 1) H.vt->release(H.ctx, held[--n]); break;
    case 2: if (n > 1) { e = held[--n] | OWN; q.objs = &e; q.nobjs = 1; H.vt->call(H.ctx, held[0], OP_SINK, &q, &r); } break; } }
  while (n > 1) H.vt->release(H.ctx, held[--n]);
  if (CTRL == 2) { heph_msg q = {0}, r = {0}; uint64_t e = held[0] | OWN; q.objs = &e; q.nobjs = 1; H.vt->call(H.ctx, held[0], OP_SINK, &q, &r); } else H.vt->release(H.ctx, held[0]);
  return 0; }
static void *fd_thread(void *a) { heph_port H = { RH, &HPVT }; H.vt->fd(H.ctx, *(uint64_t *)a); return 0; }
static void scenario_refs(void) { pconn *p; RH = connect_(&p); obj *o = obj_new(); worker w[8]; pthread_t t[8];
  for (int i = 0; i < 8; i++) w[i] = (worker){ p, ex_give(&RH->ex, o), (unsigned)i + 1, 0, 0, 0, 0 };
  uint64_t x = ex_give(&RH->ex, o); obj_put(o); if (CTRL == 2) h_release(RH, x);
  if (CTRL == 3) { for (int i = 0; i < 8; i++) ex_end(&RH->ex, w[i].ref); pthread_create(t, 0, fd_thread, &x); usleep(30); h_release(RH, x); pthread_join(t[0], 0); }
  else { for (int i = 0; i < 8; i++) pthread_create(t + i, 0, ref_thread, w + i); for (int i = 0; i < 8; i++) pthread_join(t[i], 0); if (CTRL != 2) h_release(RH, x); }
  h_close(RH); printf("refs: live objects %ld\n", (long)live); if (live) DIE("leak"); }

/* ---------- scenario futures: wake race, cancel, reply outliving future and connection */
static void scenario_futures(int rounds) { for (int k = 0; k < 100; k++) { pconn *p; h_close(connect_(&p)); if (pconns) DIE("close before any call"); }
  long ready = 0, cancelled = 0, extra = 0;
  for (int k = 0; k < rounds; k++) { pconn *p; hconn *h = connect_(&p); heph_msg q = {0}, r = {0}, why = {0}; cell *c = cell_new(); heph_waker w = { c, &WVT }; int32_t s;
    int mode = k % 6; heph_future f = h->plugin.vt->start(h->plugin.ctx, 0, mode == 0 || mode == 4 ? OP_ASYNC : mode == 5 ? OP_SLOWSTOP : 0, &q);
    if (mode == 1) f.vt->cancel(f.data, &why);              /* before the first poll */
    s = f.vt->poll(f.data, &w, &r);
    if (mode == 2) { if (s != HEPH_PENDING) DIE("not pending"); f.vt->cancel(f.data, &why); f.vt->cancel(f.data, &why); if (cell_wait(c, 0)) DIE("woken?"); s = f.vt->poll(f.data, &w, &r); extra++; }
    if (mode == 5) { f.vt->cancel(f.data, &why); f.vt->cancel(f.data, &why); s = f.vt->poll(f.data, &w, &r); }   /* polls once; a pending answer must be followed by a wake */
    if (mode == 3) { f.vt->drop(f.data); w_drop(c); h_close(h); continue; }        /* abandoned while pending */
    while (s == HEPH_PENDING) { if (!cell_wait(c, 3000)) DIE("HANG: pending, no wake for 3 s"); s = f.vt->poll(f.data, &w, &r); }
    f.vt->drop(f.data); w_drop(c); h_close(h);              /* the future, then the connection, end before the reply does */
    if (s == HEPH_OK) { char b[6] = {0}; memcpy(b, r.data, r.len); heph_msg moved = r; memset(&r, 0, sizeof r); if (strcmp(b, "reply")) DIE("reply changed: %s", b); if (moved.release) moved.release(&moved); ready++; } else cancelled++; }
  for (int i = 0; i < 200 && (pfuts || cells); i++) usleep(1000);
  printf("futures: ready %ld, cancelled %ld (extra poll without a wake %ld), futures left %ld, waker cells left %ld\n", ready, cancelled, extra, (long)pfuts, (long)cells);
  if (pfuts || cells || pconns) DIE("leak"); }

/* ---------- scenario ordering: the wake alone carries the write */
static cell *OC; static void *ord_thread(void *a) { heph_waker w = *(heph_waker *)a; OC->data = 42; w.vt->wake(w.data); return 0; }
static void scenario_order(int rounds) { for (int k = 0; k < rounds; k++) { OC = cell_new(); heph_waker b = { OC, &WVT }, w = b.vt->clone(b.data); pthread_t t; pthread_create(&t, 0, ord_thread, &w); while (!atomic_exchange_explicit(&OC->woken, 0, memory_order_acquire)) sched_yield(); if (OC->data != 42) DIE("stale"); pthread_detach(t); w_drop(OC); } puts("order: ok"); }

int main(int argc, char **argv) {
  srand(1);
  const char *only = argc > 1 ? argv[1] : "";
  int n = argc > 2 ? atoi(argv[2]) : 500, ran = 0;
  if (!*only || !strcmp(only, "close")) { scenario_close(n); ran++; }
  if (!*only || !strcmp(only, "refs")) { scenario_refs(); ran++; }
  if (!*only || !strcmp(only, "futures")) { scenario_futures(n); ran++; }
  if (!*only || !strcmp(only, "order")) { scenario_order(n); ran++; }
  if (!ran) DIE("no scenario %s", only);
  return 0;
}
