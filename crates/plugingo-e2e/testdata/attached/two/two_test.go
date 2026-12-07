package two

import (
	"os"
	"path/filepath"
	"testing"
)

// record appends name to `ran` in the directory $HEPH_TEST_OUT names. An
// entrypoint runs on the caller's own fds, so this file is how a test sees
// which tests ran. Without the variable (the cached `:test`, or the binary
// run by hand) it does nothing. A benchmark records once per call, so
// several times.
func record(t testing.TB, name string) {
	t.Helper()
	out := os.Getenv("HEPH_TEST_OUT")
	if out == "" {
		return
	}
	f, err := os.OpenFile(filepath.Join(out, "ran"), os.O_APPEND|os.O_CREATE|os.O_WRONLY, 0o644)
	if err != nil {
		t.Fatalf("open: %v", err)
	}
	defer f.Close()
	if _, err := f.WriteString(name + "\n"); err != nil {
		t.Fatalf("write: %v", err)
	}
}

func TestA(t *testing.T) {
	t.Run("sub", func(t *testing.T) {})
	if Two() != 2 {
		t.Fatal("Two() != 2")
	}
	record(t, "TestA")
}

// TestAB is TestA's near miss: `^(?:TestA)$` must not select it.
func TestAB(t *testing.T) { record(t, "TestAB") }

func TestB(t *testing.T) { record(t, "TestB") }

func BenchmarkB(b *testing.B) {
	record(b, "BenchmarkB")
	for i := 0; i < b.N; i++ {
		_ = Two()
	}
}

func BenchmarkA(b *testing.B) {
	record(b, "BenchmarkA")
	for i := 0; i < b.N; i++ {
		_ = Two()
	}
}

// BenchmarkAB is BenchmarkA's near miss: `^(?:BenchmarkA)$` must not select
// it.
func BenchmarkAB(b *testing.B) { record(b, "BenchmarkAB") }
