/* Two threads write one variable; `c-tsan` must stop it, every time. TSan can miss two writes at the
 * same moment, so one comes after the other. The flag between them is relaxed and orders nothing:
 * to TSan they still race. The flag is far from the variable, as TSan remembers only the last few
 * accesses to each 8 bytes, and waiting reads the flag many times. */
#include <pthread.h>
#include <stdatomic.h>

static _Alignas(64) int shared;
static _Alignas(64) atomic_int turn;

static void wait_for(int whose) {
  while (atomic_load_explicit(&turn, memory_order_relaxed) != whose) {
  }
}

static void *first(void *arg) {
  (void)arg;
  shared++;
  atomic_store_explicit(&turn, 1, memory_order_relaxed);
  wait_for(2);
  return NULL;
}

int main(void) {
  pthread_t other;
  if (pthread_create(&other, NULL, first, NULL)) return 0;
  wait_for(1);
  shared++;
  atomic_store_explicit(&turn, 2, memory_order_relaxed);
  pthread_join(other, NULL);
  return 0;
}
