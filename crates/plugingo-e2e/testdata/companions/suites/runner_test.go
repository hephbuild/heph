package suites

import (
	"testing"

	"github.com/stretchr/testify/suite"
)

// TestMath runs MathSuite, whose methods are in another file of the binary.
func TestMath(t *testing.T) {
	suite.Run(t, new(MathSuite))
}
