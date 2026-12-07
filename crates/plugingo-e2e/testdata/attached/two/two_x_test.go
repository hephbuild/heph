package two_test

import (
	"os"
	"path/filepath"
	"testing"

	"example.com/attached/two"
)

func TestX(t *testing.T) {
	if two.Two() != 2 {
		t.Fatal("Two() != 2")
	}
}

// BenchmarkX records itself in `ran` under $HEPH_TEST_OUT, like the
// internal package's `record`, which this package cannot see.
func BenchmarkX(b *testing.B) {
	if out := os.Getenv("HEPH_TEST_OUT"); out != "" {
		f, err := os.OpenFile(filepath.Join(out, "ran"), os.O_APPEND|os.O_CREATE|os.O_WRONLY, 0o644)
		if err != nil {
			b.Fatalf("open: %v", err)
		}
		defer f.Close()
		if _, err := f.WriteString("BenchmarkX\n"); err != nil {
			b.Fatalf("write: %v", err)
		}
	}
}
