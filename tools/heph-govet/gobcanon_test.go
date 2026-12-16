package main

import (
	"bytes"
	"encoding/gob"
	"reflect"
	"strings"
	"testing"
)

type canonPoint struct{ X, Y int }

type canonMembers struct {
	Names        []string
	NameToValue  map[string]string
	ValueToNames map[string][]string
	Nested       map[string]map[int]canonPoint
	Pairs        [2]canonPoint
	Floats       map[float64]bool
	Ratio        complex128
	Raw          []byte
}

type canonFact struct {
	Members canonMembers
	Empty   map[string]int
	One     map[string]int
}

type canonSetFact map[string]bool

type canonPlainFact struct{ Name string }

type canonMapOfAny struct{ M map[string]any }

// canonGobFact mirrors unitchecker's gobFact: facts behind an interface.
type canonGobFact struct {
	PkgPath string
	Object  string
	Fact    any
}

func init() {
	gob.Register(&canonFact{})
	gob.Register(canonSetFact{})
	gob.Register(&canonPlainFact{})
	gob.Register(&canonMapOfAny{})
}

func canonSample() []canonGobFact {
	names := []string{"A", "B", "C", "D", "E", "F", "G", "H", "I", "J"}
	m := canonMembers{
		Names:        names,
		NameToValue:  map[string]string{},
		ValueToNames: map[string][]string{},
		Nested:       map[string]map[int]canonPoint{},
		Pairs:        [2]canonPoint{{1, 2}, {0, -3}},
		Floats:       map[float64]bool{1.5: true, -2: false, 0: true, 1e300: true},
		Ratio:        complex(1, -1),
		Raw:          []byte{0, 1, 2, 255},
	}
	for i, n := range names {
		v := strings.Repeat("v", i%3+1)
		m.NameToValue[n] = v
		m.ValueToNames[v] = append(m.ValueToNames[v], n)
		m.Nested[n] = map[int]canonPoint{i: {i, -i}, -i - 1: {}, 1000 + i: {X: 7}}
	}
	facts := []canonGobFact{
		{PkgPath: "p", Object: "T", Fact: &canonFact{Members: m, Empty: map[string]int{}, One: map[string]int{"x": 1}}},
		{PkgPath: "p", Object: "U", Fact: &canonPlainFact{Name: "u"}},
		{PkgPath: "p", Fact: canonSetFact{"a": true, "b": false, "c": true, "d": true}},
		{PkgPath: "q", Object: "V", Fact: &canonFact{Members: m}},
		{PkgPath: "q", Object: "W", Fact: nil},
	}
	// Over 127 facts: a multi-byte count, for a slice whose elements span
	// messages (each concrete type's first definition starts a new one).
	for i := range 200 {
		facts = append(facts, canonGobFact{PkgPath: "r", Object: strings.Repeat("o", i%7+1), Fact: &canonPlainFact{Name: "n"}})
	}
	return facts
}

func canonEncode(t *testing.T, v any) []byte {
	t.Helper()
	var buf bytes.Buffer
	if err := gob.NewEncoder(&buf).Encode(v); err != nil {
		t.Fatal(err)
	}
	return buf.Bytes()
}

// TestCanonicalGobIsDeterministic: gob writes the sample's maps in a different
// order on (nearly) every encoding; canonicalGob makes every encoding the same
// bytes, which still decode to the sample.
func TestCanonicalGobIsDeterministic(t *testing.T) {
	want := canonSample()
	raw := map[string]bool{}
	var first []byte
	for i := range 50 {
		data := canonEncode(t, want)
		raw[string(data)] = true
		if err := canonicalGob(data); err != nil {
			t.Fatalf("canonicalGob: %v", err)
		}
		if i == 0 {
			first = data
			continue
		}
		if !bytes.Equal(first, data) {
			t.Fatalf("encoding %d canonicalized to different bytes", i)
		}
	}
	if len(raw) < 2 {
		t.Fatal("gob wrote the same bytes 50 times: the sample does not exercise map order")
	}
	var got []canonGobFact
	if err := gob.NewDecoder(bytes.NewReader(first)).Decode(&got); err != nil {
		t.Fatalf("decode canonical stream: %v", err)
	}
	if !reflect.DeepEqual(got, want) {
		t.Errorf("canonical stream decodes to\n%#v\nwant\n%#v", got, want)
	}
}

// TestCanonicalGobRefuses: a map that can hold an interface cannot be
// reordered safely, and a stream that is not gob is an error, not a no-op.
func TestCanonicalGobRefuses(t *testing.T) {
	withAny := canonEncode(t, []canonGobFact{{PkgPath: "p", Fact: &canonMapOfAny{M: map[string]any{"a": 1, "b": "x"}}}})
	if err := canonicalGob(withAny); err == nil || !strings.Contains(err.Error(), "interface") {
		t.Errorf("interface in a map: err = %v, want a refusal naming the interface", err)
	}
	good := canonEncode(t, canonSample())
	for name, data := range map[string][]byte{
		"truncated": good[:len(good)-3],
		"garbage":   []byte("not a gob stream at all"),
	} {
		if err := canonicalGob(bytes.Clone(data)); err == nil {
			t.Errorf("%s: canonicalGob accepted it", name)
		}
	}
	if err := canonicalGob(nil); err != nil {
		t.Errorf("empty stream: %v", err)
	}
}
