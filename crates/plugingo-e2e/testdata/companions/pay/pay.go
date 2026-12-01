package pay

// Charge returns the amount charged for n units.
//
// Not inlined: the debug tests need code from this file in the test binary,
// and an inlined, constant-folded `Charge(1)` leaves none, so the binary
// would not name pay/pay.go at all.
//
//go:noinline
func Charge(n int) int {
	return n * 3
}
