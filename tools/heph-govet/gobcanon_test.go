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

// canonCallee mirrors x/tools' inline.Callee (internal/refactor/inline,
// callee.go): a GobEncoder on the pointer, so gob sends it under the name ""
// (nestedGobTypes), whose payload is a gob stream of its own, of an
// unexported struct holding maps.
type canonCallee struct{ impl canonCalleeImpl }

type canonCalleeImpl struct {
	Name    string
	Params  map[string]int
	Shadows map[string]map[string]bool
}

func (c *canonCallee) GobEncode() ([]byte, error) {
	var buf bytes.Buffer
	err := gob.NewEncoder(&buf).Encode(c.impl)
	return buf.Bytes(), err
}

func (c *canonCallee) GobDecode(data []byte) error {
	return gob.NewDecoder(bytes.NewReader(data)).Decode(&c.impl)
}

// canonInlineFact mirrors the inline analyzer's fact, which holds a Callee.
type canonInlineFact struct{ Callee *canonCallee }

func init() {
	gob.Register(&canonFact{})
	gob.Register(canonSetFact{})
	gob.Register(&canonPlainFact{})
	gob.Register(&canonMapOfAny{})
	gob.Register(&canonInlineFact{})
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

// TestCanonicalGobNestedPayload: the maps inside a GobEncoder's payload (the
// inline analyzer's Callee) are put in order too, and the stream still
// decodes to the fact.
func TestCanonicalGobNestedPayload(t *testing.T) {
	impl := canonCalleeImpl{Name: "f", Params: map[string]int{}, Shadows: map[string]map[string]bool{}}
	for i, n := range []string{"a", "b", "c", "d", "e", "f", "g", "h", "i", "j"} {
		impl.Params[n] = i
		impl.Shadows[n] = map[string]bool{n + "1": true, n + "2": false, n + "3": true}
	}
	want := []canonGobFact{
		{PkgPath: "p", Object: "F", Fact: &canonInlineFact{Callee: &canonCallee{impl: impl}}},
		{PkgPath: "p", Object: "G", Fact: &canonPlainFact{Name: "g"}},
	}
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
		} else if !bytes.Equal(first, data) {
			t.Fatalf("encoding %d canonicalized to different bytes: the payload's maps were not ordered", i)
		}
	}
	if len(raw) < 2 {
		t.Fatal("gob wrote the same bytes 50 times: the payload does not exercise map order")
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
