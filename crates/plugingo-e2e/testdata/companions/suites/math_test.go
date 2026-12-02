package suites

import (
	"fmt"
	"os"
	"testing"

	"github.com/stretchr/testify/suite"
)

// record appends line to the file $HEPH_TEST_OUT names, as pay's tests do.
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

// MathSuite's one runner, TestMath, is in runner_test.go: its methods get
// buttons. TestAdd and TestAddZero: `-testify.m '^TestAdd$'` must select the
// first only.
type MathSuite struct {
	suite.Suite
}

func (s *MathSuite) TestAdd() {
	s.Equal(3, Add(1, 2))
	record(s.T(), "MathSuite.TestAdd")
}

func (s *MathSuite) TestAddZero() {
	s.Equal(1, Add(1, 0))
	record(s.T(), "MathSuite.TestAddZero")
}

// OrphanSuite is built by a helper: no runner is found, so no button.
type OrphanSuite struct {
	suite.Suite
}

func (s *OrphanSuite) TestOrphan() {
	record(s.T(), "OrphanSuite.TestOrphan")
}

func newOrphan() *OrphanSuite {
	return &OrphanSuite{}
}

func TestOrphan(t *testing.T) {
	suite.Run(t, newOrphan())
}

// TwiceSuite has two runners: which one a button should run is a guess, so
// no button.
type TwiceSuite struct {
	suite.Suite
}

func (s *TwiceSuite) TestTwice() {
	record(s.T(), "TwiceSuite.TestTwice")
}

func TestTwiceA(t *testing.T) {
	suite.Run(t, new(TwiceSuite))
}

func TestTwiceB(t *testing.T) {
	suite.Run(t, &TwiceSuite{})
}

// PairASuite and PairBSuite share one runner, so `-testify.m '^TestSame$'`
// on it would run both suites' TestSame: neither gets a button.
type PairASuite struct {
	suite.Suite
}

func (s *PairASuite) TestSame() {
	record(s.T(), "PairASuite.TestSame")
}

type PairBSuite struct {
	suite.Suite
}

func (s *PairBSuite) TestSame() {
	record(s.T(), "PairBSuite.TestSame")
}

func TestPair(t *testing.T) {
	suite.Run(t, new(PairASuite))
	suite.Run(t, new(PairBSuite))
}

func TestPlain(t *testing.T) {
	record(t, "TestPlain")
}
