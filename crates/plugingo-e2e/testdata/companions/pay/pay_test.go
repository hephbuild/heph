package pay

import (
	"fmt"
	"os"
	"testing"
)

// record appends line to the file $HEPH_TEST_OUT names. An entrypoint runs on
// the caller's own fds, so this file is how the e2e test sees which tests ran
// and what they saw. Without the variable (the cached `:test`) it does nothing.
func record(t *testing.T, line string) {
	t.Helper()
	out := os.Getenv("HEPH_TEST_OUT")
	if out == "" {
		return
	}
	f, err := os.OpenFile(out, os.O_APPEND|os.O_CREATE|os.O_WRONLY, 0o644)
	if err != nil {
		t.Fatalf("open %s: %v", out, err)
	}
	defer f.Close()
	if _, err := fmt.Fprintln(f, line); err != nil {
		t.Fatalf("write %s: %v", out, err)
	}
}

// TestA and TestAB: `-test.run '^TestA$'` must select the first only.
func TestA(t *testing.T) {
	if Charge(1) != 3 {
		t.Fatal("Charge(1) != 3")
	}
	record(t, "TestA")
}

func TestAB(t *testing.T) {
	record(t, "TestAB")
}

// TestInputs reports what the test's inputs gave it: the state's `env` and
// `runtime_env`, the caller's `pass_env` variable, and the `go_test_data` dep.
func TestInputs(t *testing.T) {
	data, err := os.ReadFile("data.txt")
	got := string(data)
	if err != nil {
		got = "<" + err.Error() + ">"
	}
	record(t, fmt.Sprintf("inputs env=%s runtime_env=%s pass_env=%s data=%s",
		os.Getenv("FROM_ENV"), os.Getenv("FROM_RUNTIME_ENV"), os.Getenv("COMPANION_PASS"), got))
}
