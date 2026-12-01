package pre

import (
	"fmt"
	"os"
	"testing"
)

// TestPre records what the `pre_run` line exported, to the file
// $HEPH_TEST_OUT names (nothing without it).
func TestPre(t *testing.T) {
	if !Ready() {
		t.Fatal("not ready")
	}
	out := os.Getenv("HEPH_TEST_OUT")
	if out == "" {
		return
	}
	line := fmt.Sprintf("TestPre pre_run=%s\n", os.Getenv("FROM_PRE_RUN"))
	if err := os.WriteFile(out, []byte(line), 0o644); err != nil {
		t.Fatalf("write %s: %v", out, err)
	}
}

func TestPreOther(t *testing.T) {
	out := os.Getenv("HEPH_TEST_OUT")
	if out == "" {
		return
	}
	if err := os.WriteFile(out+".other", []byte("TestPreOther\n"), 0o644); err != nil {
		t.Fatalf("write %s: %v", out, err)
	}
}
