package two_test

import (
	"testing"

	"example.com/attached/two"
)

func TestX(t *testing.T) {
	if two.Two() != 2 {
		t.Fatal("Two() != 2")
	}
}
