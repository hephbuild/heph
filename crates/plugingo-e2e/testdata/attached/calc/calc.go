// Package calc is a dependency of `two` for `test_debug` to step into. Sum
// is small enough that an optimized build inlines it and keeps no `total`;
// the debug tree's build, at -N -l, keeps both.
package calc

func Sum(a, b int) int {
	total := a + b
	return total // test_debug breaks here and reads `total`
}
