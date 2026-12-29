// Reads past a buffer; `c-asan` must stop it. C++, so that a C++ compiler that
// drops the flags shows too.
#include <vector>

int main(int argc, char **) {
  std::vector<int> v(4);
  const int *p = v.data();
  return p[argc + 3];
}
