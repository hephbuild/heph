/* Overflows a signed integer; `c-asan` (UBSan) must stop it. */
#include <limits.h>

int main(int argc, char **argv) {
  (void)argv;
  volatile int sum = INT_MAX;
  sum = sum + argc;
  return 0;
}
