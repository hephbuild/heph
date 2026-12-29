#ifndef HEPH_PLUGIN_H
#define HEPH_PLUGIN_H
#include <stddef.h>
#include <stdint.h>
#ifdef __cplusplus
extern "C" {
#endif
typedef struct heph_msg {                 /* fixed: this and the three handles never change */
  const uint8_t  *data; size_t len;       /* payload */
  const uint64_t *objs; size_t nobjs;     /* object references; the payload names them by position */
  void *owner;                            /* for release; opaque to the receiver */
  void (*release)(struct heph_msg *);     /* NULL: nothing to free */
} heph_msg;
typedef struct heph_waker_vt heph_waker_vt; typedef struct heph_future_vt heph_future_vt; typedef struct heph_port_vt heph_port_vt;
typedef struct heph_waker  { const void *data; const heph_waker_vt  *vt; } heph_waker;   /* handles: two words, */
typedef struct heph_future { void *data;       const heph_future_vt *vt; } heph_future;  /* passed and returned */
typedef struct heph_port   { void *ctx;        const heph_port_vt   *vt; } heph_port;    /* by value            */
struct heph_waker_vt {                    /* tables: the only things that grow, at the end */
  size_t size;                            /* sizeof this table in the header its owner was built with */
  heph_waker (*clone)(const void *data);
  void (*wake)(const void *data);         /* consumes */
  void (*wake_by_ref)(const void *data);
  void (*drop)(const void *data);
  void (*wake_many)(const void *data, uint32_t n);   /* test only: added in header 2 */
};
struct heph_future_vt {
  size_t size;
  int32_t (*poll)(void *data, const heph_waker *waker, heph_msg *reply);
  void (*cancel)(void *data, const heph_msg *why);   /* ask it to stop; keep polling */
  void (*drop)(void *data);                          /* abandon it */
  int32_t (*progress)(void *data);                   /* test only: added in header 2 */
};
struct heph_port_vt {
  size_t size;
  int32_t (*call)(void *ctx, uint64_t obj, uint32_t op, const heph_msg *req, heph_msg *reply);
  heph_future (*start)(void *ctx, uint64_t obj, uint32_t op, const heph_msg *req);
  void (*release)(void *ctx, uint64_t obj);
  int32_t (*fd)(void *ctx, uint64_t obj);            /* the worked example, feature "fd" */
};
/* True when table `vt` of type T has member m. Reads m only after `size` allows it. */
#define HEPH_HAS(T, vt, m) ((vt)->size >= offsetof(T, m) + sizeof(((const T *)0)->m) && (vt)->m != 0)
#define HEPH_PENDING     (-1)  /* poll only */
#define HEPH_OK            0   /* reply is the op's reply */
#define HEPH_ERR           1   /* reply is the protocol's Error message */
#define HEPH_NO_SUCH_OP    2
#define HEPH_BAD_OBJECT    3
#define HEPH_GONE          4   /* this connection is closed, or the peer is dead */
/* Opens one connection. `hello` and `*reply` are protobuf `Hello` messages. 0: connected, and `*plugin` is how
 * to call the plugin. Non-zero: refused, `*plugin` is not written. The plugin fills `*reply` either way. */
int32_t heph_plugin_connect(const heph_msg *hello, heph_port host, heph_msg *reply, heph_port *plugin);
#ifdef __cplusplus
}
#endif
#endif
