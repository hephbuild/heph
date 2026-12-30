/* Loses an allocation; `c-asan` must report it where the leak checker exists,
 * which is Linux: Apple's clang has none. */
#include <stdlib.h>

void *volatile kept;

int main(void) {
  kept = malloc(100);
  kept = NULL;
  return 0;
}
