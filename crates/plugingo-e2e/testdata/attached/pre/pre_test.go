package pre

import "testing"

func TestPre(t *testing.T) {
	if !Ready() {
		t.Fatal("not ready")
	}
}
