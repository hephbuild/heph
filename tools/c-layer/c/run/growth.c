/* The growth sides in one program, so that the sanitizers see both: `../growth/side.c` against the first header and
 * against the grown one, in every pairing. Each table is a heap block of exactly its `size`, so AddressSanitizer
 * reports a read past it, and first it has to: the sides that skip the look at `size` run before the others.
 * What the sides see is compared in `capi::growth_tests`; exit code 0 here says that every step was taken. */
/* Before any name of `side.c` is a macro. */
#include <assert.h>
#include <fcntl.h>
#include <stdarg.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/wait.h>
#include <unistd.h>

/* The renamed types are two to the compiler, where separate libraries have one:
 * - UBSan's `function` compares the type of a function with that of the pointer it is called through, and would report
 *   every call from one side to the other. That check alone is off here; nix's clang on Linux has it, Apple's does not.
 * - Memory written as one side's type and read as the other's must not meet in one function, or the optimiser may take
 *   them for different memory. */
#pragma clang attribute push(__attribute__((no_sanitize("function"), noinline)), apply_to = function)

#define HEAP_TABLES
#include "../growth/names.h"

#define SIDE old
#include "../growth/side.c"
#undef SIDE
#undef HEPH_PLUGIN_H
#undef HEPH_HAS
#undef FIRST_PORT_SIZE
#undef DIE

#define SIDE grown
#define GROWN
#include "../growth/side.c"
#undef SIDE

static_assert(sizeof(old_heph_port_vt) == 32 && sizeof(grown_heph_port_vt) == 40, "the sides are what they say");

typedef int (*host_fn)(void *);
typedef struct { const char *name; int (*run)(void *entry); void (*set)(const char *); void *entry; } side;

static int old_run(void *entry) {
  return old_side_host((int32_t (*)(const old_heph_msg *, old_heph_port, old_heph_msg *, old_heph_port *))entry);
}
static int grown_run(void *entry) {
  return grown_side_host((int32_t (*)(const grown_heph_msg *, grown_heph_port, grown_heph_msg *, grown_heph_port *))entry);
}

#if defined(__has_feature)
#if __has_feature(address_sanitizer)
/* `odd` against the first header, in a process of its own: AddressSanitizer has to end it, with this report. */
static int is_caught(const side *heph, const side *plugin, const side *odd, const char *name) {
  FILE *log = tmpfile();
  if (!log) return 0;
  fflush(NULL);
  pid_t child = fork();
  if (child == 0) {
    dup2(fileno(log), 2);
    odd->set(name);
    _exit(heph->run(plugin->entry));
  }
  int status = 0;
  if (child < 0 || waitpid(child, &status, 0) != child) return 0;
  char text[4096];
  rewind(log);
  text[fread(text, 1, sizeof text - 1, log)] = 0;
  fclose(log);
  int caught = status != 0 && strstr(text, "AddressSanitizer: heap-buffer-overflow");
  fprintf(stderr, "%s, %s by %s: %s\n", name, plugin->name, heph->name, caught ? "caught" : text);
  return caught;
}
#define CONTROLS
#endif
#endif

int main(void) {
  const side sides[2] = {
      {"the first header", old_run, old_side_variant, (void *)old_heph_plugin_connect},
      {"the grown one", grown_run, grown_side_variant, (void *)grown_heph_plugin_connect},
  };
#ifdef CONTROLS
  const side *old = &sides[0], *grown = &sides[1];
  if (!is_caught(grown, old, grown, "broken-port") || !is_caught(grown, old, grown, "broken-future") ||
      !is_caught(old, grown, grown, "broken-port") || !is_caught(old, grown, grown, "broken-waker"))
    return 1;
#endif
  for (int heph = 0; heph < 2; heph++)
    for (int plugin = 0; plugin < 2; plugin++) {
      fprintf(stderr, "== heph against %s, the plugin against %s\n", sides[heph].name, sides[plugin].name);
      if (sides[heph].run(sides[plugin].entry)) return 1;
    }
  return 0;
}

#pragma clang attribute pop
