package two

import "testing"

func TestA(t *testing.T) {
	t.Run("sub", func(t *testing.T) {})
	if Two() != 2 {
		t.Fatal("Two() != 2")
	}
}

func TestB(t *testing.T) {}

func BenchmarkB(b *testing.B) {
	for i := 0; i < b.N; i++ {
		_ = Two()
	}
}
