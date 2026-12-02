package suites_test

import (
	"testing"

	"github.com/stretchr/testify/suite"

	"example.com/companions/suites"
)

// ExtSuite is the external test binary's: its buttons are on xtest_run and
// xtest_debug, never on the internal binary's companions.
type ExtSuite struct {
	suite.Suite
}

func (s *ExtSuite) TestExtAdd() {
	s.Equal(5, suites.Add(2, 3))
}

func TestExt(t *testing.T) {
	suite.Run(t, &ExtSuite{})
}
