package pay_test

import (
	"testing"

	"example.com/companions/pay"
)

func TestExternal(t *testing.T) {
	if got := pay.Charge(2); got != 6 {
		t.Fatalf("Charge(2) = %d, want 6", got)
	}
}
