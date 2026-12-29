/* Two threads write one variable; `c-tsan` must stop it. */
#include <pthread.h>

static int shared;

static void *write_it(void *arg) {
  (void)arg;
  shared++;
  return NULL;
}

int main(void) {
  pthread_t other;
  if (pthread_create(&other, NULL, write_it, NULL)) return 0;
  shared++;
  pthread_join(other, NULL);
  return 0;
}
