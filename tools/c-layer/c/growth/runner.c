/* Loads two sides and lets the first be heph to the second:
 *   runner <heph's library> <variant> <the plugin's library> <variant>
 * A process of its own, so that a side which dies is a result. Exits with what `side_host` returned. */
#include <dlfcn.h>
#include <stdio.h>
#include <stdlib.h>

static void *side(const char *path, const char *variant) {
  void *library = dlopen(path, RTLD_NOW | RTLD_LOCAL);
  if (!library) {
    fprintf(stderr, "%s\n", dlerror());
    exit(64);
  }
  void (*set)(const char *) = (void (*)(const char *))dlsym(library, "side_variant");
  if (!set) exit(64);
  set(variant);
  return library;
}

int main(int argc, char **argv) {
  if (argc != 5) return 64;
  void *heph = side(argv[1], argv[2]), *plugin = side(argv[3], argv[4]);
  int (*host)(void *) = (int (*)(void *))dlsym(heph, "side_host");
  void *entry = dlsym(plugin, "heph_plugin_connect");
  return host && entry ? host(entry) : 64;
}
