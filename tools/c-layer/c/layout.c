/* Layout of the first header, asserted on every target. Compiled as C and as C++, against header 1 and header 2. */
#ifdef GROWN
#include "heph_plugin_2.h"
#else
#include "heph_plugin.h"
#endif
#include "heph_plugin.h"   /* twice: the guard holds (and header 2 shares it) */
#ifdef __cplusplus
#define SA(c) static_assert(c, #c)
#include <type_traits>
SA(std::is_trivially_copyable<heph_future>::value && std::is_standard_layout<heph_future>::value);
SA(std::is_trivially_copyable<heph_port>::value && std::is_standard_layout<heph_msg>::value);
#else
#define SA(c) _Static_assert(c, #c)
#endif
SA(sizeof(void *) == 8 && sizeof(size_t) == 8 && sizeof(void (*)(void)) == 8);
SA(sizeof(heph_msg) == 48 && _Alignof(heph_msg) == 8);
SA(offsetof(heph_msg, data) == 0 && offsetof(heph_msg, len) == 8 && offsetof(heph_msg, objs) == 16);
SA(offsetof(heph_msg, nobjs) == 24 && offsetof(heph_msg, owner) == 32 && offsetof(heph_msg, release) == 40);
SA(sizeof(heph_waker) == 16 && sizeof(heph_future) == 16 && sizeof(heph_port) == 16);
SA(offsetof(heph_waker, vt) == 8 && offsetof(heph_future, vt) == 8 && offsetof(heph_port, vt) == 8);
SA(offsetof(heph_waker_vt, size) == 0 && offsetof(heph_waker_vt, clone) == 8 && offsetof(heph_waker_vt, wake) == 16);
SA(offsetof(heph_waker_vt, wake_by_ref) == 24 && offsetof(heph_waker_vt, drop) == 32);
SA(offsetof(heph_future_vt, size) == 0 && offsetof(heph_future_vt, poll) == 8 && offsetof(heph_future_vt, cancel) == 16 && offsetof(heph_future_vt, drop) == 24);
SA(offsetof(heph_port_vt, size) == 0 && offsetof(heph_port_vt, call) == 8 && offsetof(heph_port_vt, start) == 16 && offsetof(heph_port_vt, release) == 24);
#ifdef GROWN
SA(sizeof(heph_waker_vt) == 48 && sizeof(heph_future_vt) == 40 && sizeof(heph_port_vt) == 40);
SA(offsetof(heph_port_vt, fd) == 32 && offsetof(heph_future_vt, progress) == 32 && offsetof(heph_waker_vt, wake_many) == 40);
#else
SA(sizeof(heph_waker_vt) == 40 && sizeof(heph_future_vt) == 32 && sizeof(heph_port_vt) == 32);
#endif
/* a use of every declaration, so -Wall has something to check */
static heph_future start_it(heph_port p, const heph_msg *m) { return p.vt->start(p.ctx, 0, 1, m); }
int layout_use(heph_port p, const heph_msg *m, heph_msg *r, heph_port *out) {
  heph_future f = start_it(p, m);
  heph_waker w = {0, 0};
  int32_t s = HEPH_HAS(heph_future_vt, f.vt, drop) ? f.vt->poll(f.data, &w, r) : HEPH_GONE;
  f.vt->drop(f.data);
  return s == HEPH_PENDING ? heph_plugin_connect(m, p, r, out) : s;
}
