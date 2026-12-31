package main

// A canonical form for the gob stream of a facts file.
//
// unitchecker gob-encodes the facts it writes, and gob writes a map's entries
// in map iteration order, which Go randomizes. A fact holding a map
// (exhaustive's enum members, contextcheck's ctxFact, the inline analyzer's
// shadow maps) is therefore written differently on every run, though it
// decodes to the same value. heph caches the facts file and keys dependents on
// its bytes, so the same inputs must give the same bytes.
//
// canonicalGob walks a gob stream as encoding/gob's decoder does and rewrites,
// in place, the entries of every map in a fixed order: sorted by their encoded
// bytes. Nothing else changes: the type definitions, the type ids and every
// length are kept, so the result is a gob stream any decoder reads as the
// same value.
//
// A map entry can move only when its encoding is self-contained, so no interface
// may be reachable from the map's key or element type: an interface carries its
// concrete type's definition inline, the first time that type is sent.
// canonicalGob refuses a stream with such a map, and
// TestFactTypesHaveCanonicalGob fails on a fact type that could produce one.
//
// The format is encoding/gob's (its doc.go), read the way decoder.go and
// decode.go read it.

import (
	"bytes"
	"errors"
	"fmt"
	"slices"
)

// Predefined gob type ids (encoding/gob's type.go).
const (
	gobBool      = 1
	gobInt       = 2
	gobUint      = 3
	gobFloat     = 4
	gobBytes     = 5
	gobString    = 6
	gobComplex   = 7
	gobInterface = 8
)

// nestedGobTypes are the GobEncoder types whose payload is itself a gob
// stream, canonicalized in turn, by the name gob sends in the type's
// definition: reflect's Name of the type implementing GobEncode, empty for a
// pointer type. TestFactTypesHaveCanonicalGob pins the set: every GobEncoder,
// BinaryMarshaler and TextMarshaler a fact can hold is a known type with one
// of these names, so no fact carries bytes this file cannot see into.
var nestedGobTypes = map[string]bool{
	// x/tools' inline analyzer: (*Callee).GobEncode gob-encodes its gobCallee.
	"": true,
}

// gobKind is the shape of a user-defined wire type.
type gobKind uint8

const (
	gobArray gobKind = iota + 1
	gobSlice
	gobStruct
	gobMap
	gobEncoded // GobEncoder, BinaryMarshaler or TextMarshaler: a byte string
)

// gobWire is a user-defined type's definition, as much of it as the walk needs.
type gobWire struct {
	kind      gobKind
	name      string
	elem, key int   // array, slice and map element; map key
	length    int   // array length
	fields    []int // struct field type ids, by field number
}

// gobCanon walks one gob stream.
type gobCanon struct {
	data  []byte
	pos   int
	end   int // end of the current message
	types map[int]*gobWire
	inMap int // depth of map entries being walked
}

var errGobShort = errors.New("gob stream ends inside a value")

// canonicalGob rewrites the gob stream data in place so that every map's
// entries are in sorted order. It fails on a stream it cannot walk, and on a
// map whose entries could hold an interface.
func canonicalGob(data []byte) error {
	return newGobCanon(data).stream()
}

func newGobCanon(data []byte) *gobCanon {
	return &gobCanon{data: data, types: map[int]*gobWire{}}
}

// stream walks the whole stream: messages, each a type definition or a value.
func (c *gobCanon) stream() error {
	for c.pos < len(c.data) {
		if err := c.message(); err != nil {
			return err
		}
		id, err := c.int()
		if err != nil {
			return err
		}
		if id < 0 {
			// A type definition is a message of its own at the top level.
			if err := c.wireType(-id); err != nil {
				return err
			}
		} else if err := c.value(id); err != nil {
			return err
		}
		if c.pos != c.end {
			return fmt.Errorf("gob message has %d bytes left over", c.end-c.pos)
		}
	}
	return nil
}

// message reads a message's byte count and makes it the current message.
func (c *gobCanon) message() error {
	c.end = len(c.data)
	n, err := c.uint()
	if err != nil {
		return err
	}
	if n > uint64(len(c.data)-c.pos) {
		return fmt.Errorf("gob message of %d bytes overruns the stream", n)
	}
	c.end = c.pos + int(n)
	return nil
}

func (c *gobCanon) uint() (uint64, error) {
	if c.pos >= c.end {
		return 0, errGobShort
	}
	b := c.data[c.pos]
	c.pos++
	if b <= 0x7f {
		return uint64(b), nil
	}
	n := -int(int8(b))
	if n > 8 || n > c.end-c.pos {
		return 0, fmt.Errorf("bad gob unsigned integer: %d bytes", n)
	}
	var x uint64
	for _, d := range c.data[c.pos : c.pos+n] {
		x = x<<8 | uint64(d)
	}
	c.pos += n
	return x, nil
}

func (c *gobCanon) int() (int, error) {
	u, err := c.uint()
	if err != nil {
		return 0, err
	}
	if u&1 != 0 {
		return int(^(u >> 1)), nil
	}
	return int(u >> 1), nil
}

// count reads a length that must fit in what is left of the message.
func (c *gobCanon) count() (int, error) {
	n, err := c.uint()
	if err != nil {
		return 0, err
	}
	if n > uint64(c.end-c.pos) {
		return 0, fmt.Errorf("gob length %d overruns its message", n)
	}
	return int(n), nil
}

// elems reads an element count. Elements may span messages (an interface
// element can start a new one), but each takes at least a byte.
func (c *gobCanon) elems() (int, error) {
	n, err := c.uint()
	if err != nil {
		return 0, err
	}
	if n > uint64(len(c.data)-c.pos) {
		return 0, fmt.Errorf("gob count %d overruns the stream", n)
	}
	return int(n), nil
}

// skip reads a byte string, returning where it starts.
func (c *gobCanon) skip() (int, error) {
	n, err := c.count()
	if err != nil {
		return 0, err
	}
	start := c.pos
	c.pos += n
	return start, nil
}

// fields walks a struct's (delta, value) pairs up to the terminating zero,
// calling field with each field number.
func (c *gobCanon) fields(field func(int) error) error {
	num := -1
	for {
		delta, err := c.uint()
		if err != nil {
			return err
		}
		if delta == 0 {
			return nil
		}
		if delta > 1<<20 {
			return fmt.Errorf("gob field delta %d", delta)
		}
		num += int(delta)
		if err := field(num); err != nil {
			return err
		}
	}
}

// wireType reads the definition of type id (a wireType struct).
func (c *gobCanon) wireType(id int) error {
	if id < 64 {
		return fmt.Errorf("gob redefines predefined type %d", id)
	}
	if _, dup := c.types[id]; dup {
		return fmt.Errorf("gob defines type %d twice", id)
	}
	w := &gobWire{}
	err := c.fields(func(f int) error {
		if w.kind != 0 {
			return fmt.Errorf("gob type %d has two definitions", id)
		}
		switch f {
		case 0:
			w.kind = gobArray
			return c.fields(func(f int) error {
				switch f {
				case 0:
					return c.commonType(w)
				case 1:
					return c.intInto(&w.elem)
				case 2:
					return c.intInto(&w.length)
				}
				return fmt.Errorf("gob array type field %d", f)
			})
		case 1:
			w.kind = gobSlice
			return c.fields(func(f int) error {
				switch f {
				case 0:
					return c.commonType(w)
				case 1:
					return c.intInto(&w.elem)
				}
				return fmt.Errorf("gob slice type field %d", f)
			})
		case 2:
			w.kind = gobStruct
			return c.fields(func(f int) error {
				switch f {
				case 0:
					return c.commonType(w)
				case 1:
					n, err := c.count()
					if err != nil {
						return err
					}
					w.fields = make([]int, n)
					for i := range w.fields {
						err := c.fields(func(f int) error {
							switch f {
							case 0:
								_, err := c.skip() // name
								return err
							case 1:
								return c.intInto(&w.fields[i])
							}
							return fmt.Errorf("gob field type field %d", f)
						})
						if err != nil {
							return err
						}
					}
					return nil
				}
				return fmt.Errorf("gob struct type field %d", f)
			})
		case 3:
			w.kind = gobMap
			return c.fields(func(f int) error {
				switch f {
				case 0:
					return c.commonType(w)
				case 1:
					return c.intInto(&w.key)
				case 2:
					return c.intInto(&w.elem)
				}
				return fmt.Errorf("gob map type field %d", f)
			})
		case 4, 5, 6:
			w.kind = gobEncoded
			return c.fields(func(f int) error {
				if f == 0 {
					return c.commonType(w)
				}
				return fmt.Errorf("gob encoder type field %d", f)
			})
		}
		return fmt.Errorf("gob wire type field %d", f)
	})
	if err != nil {
		return fmt.Errorf("gob type %d: %w", id, err)
	}
	if w.kind == 0 {
		return fmt.Errorf("gob type %d has no definition", id)
	}
	c.types[id] = w
	return nil
}

// commonType reads a CommonType {Name string; Id int}, keeping the name.
func (c *gobCanon) commonType(w *gobWire) error {
	return c.fields(func(f int) error {
		switch f {
		case 0:
			start, err := c.skip()
			w.name = string(c.data[start:c.pos])
			return err
		case 1:
			_, err := c.int()
			return err
		}
		return fmt.Errorf("gob common type field %d", f)
	})
}

func (c *gobCanon) intInto(dst *int) error {
	v, err := c.int()
	*dst = v
	return err
}

// value walks a top-level value or an interface's concrete value: a struct
// is its fields, anything else a singleton (field delta 0, then the value).
func (c *gobCanon) value(id int) error {
	if w := c.types[id]; w != nil && w.kind == gobStruct {
		return c.elem(id)
	}
	delta, err := c.uint()
	if err != nil {
		return err
	}
	if delta != 0 {
		return fmt.Errorf("gob singleton has field delta %d", delta)
	}
	return c.elem(id)
}

// elem walks one value of type id.
func (c *gobCanon) elem(id int) error {
	switch id {
	case gobBool, gobInt, gobUint, gobFloat:
		_, err := c.uint()
		return err
	case gobComplex:
		if _, err := c.uint(); err != nil {
			return err
		}
		_, err := c.uint()
		return err
	case gobBytes, gobString:
		_, err := c.skip()
		return err
	case gobInterface:
		return c.iface()
	}
	w := c.types[id]
	if w == nil {
		return fmt.Errorf("gob value of undefined type %d", id)
	}
	switch w.kind {
	case gobStruct:
		return c.fields(func(f int) error {
			if f >= len(w.fields) {
				return fmt.Errorf("gob field %d of a %d-field struct", f, len(w.fields))
			}
			return c.elem(w.fields[f])
		})
	case gobArray, gobSlice:
		n, err := c.elems()
		if err != nil {
			return err
		}
		if w.kind == gobArray && n != w.length {
			return fmt.Errorf("gob array of length %d has %d elements", w.length, n)
		}
		for range n {
			if err := c.elem(w.elem); err != nil {
				return err
			}
		}
		return nil
	case gobMap:
		return c.mapValue(w)
	case gobEncoded:
		start, err := c.skip()
		if err != nil {
			return err
		}
		if nestedGobTypes[w.name] {
			if err := canonicalGob(c.data[start:c.pos]); err != nil {
				return fmt.Errorf("gob payload of %s: %w", w.name, err)
			}
		}
		return nil
	}
	return fmt.Errorf("gob type %d of unknown kind", id)
}

// mapValue walks a map and puts its entries in sorted order.
func (c *gobCanon) mapValue(w *gobWire) error {
	n, err := c.elems()
	if err != nil {
		return err
	}
	c.inMap++
	defer func() { c.inMap-- }()
	start := c.pos
	ends := make([]int, n)
	for i := range n {
		if err := c.elem(w.key); err != nil {
			return err
		}
		if err := c.elem(w.elem); err != nil {
			return err
		}
		ends[i] = c.pos
	}
	if n < 2 {
		return nil
	}
	// Each entry is self-contained (no interface, so no type definition, in
	// it), and nested maps are already sorted: order the entries by their bytes.
	entries := make([][]byte, n)
	from := start
	for i, end := range ends {
		entries[i] = bytes.Clone(c.data[from:end])
		from = end
	}
	slices.SortFunc(entries, bytes.Compare)
	at := start
	for _, e := range entries {
		at += copy(c.data[at:], e)
	}
	return nil
}

// iface walks an interface value: the concrete type's name, its definitions
// if not sent before, its id, then its value as a delimited message.
func (c *gobCanon) iface() error {
	start, err := c.skip()
	if err != nil {
		return err
	}
	if c.pos == start {
		return nil // nil interface
	}
	if c.inMap > 0 {
		return fmt.Errorf("gob map holds an interface (%s): its entries cannot be reordered", c.data[start:c.pos])
	}
	// decoder.go's decodeTypeSequence(isInterface=true).
	var id int
	for {
		if c.pos == c.end {
			if err := c.message(); err != nil {
				return err
			}
		}
		if id, err = c.int(); err != nil {
			return err
		}
		if id >= 0 {
			break
		}
		if err := c.wireType(-id); err != nil {
			return err
		}
		if c.pos < c.end {
			if _, err := c.uint(); err != nil { // the delimited value's count
				return err
			}
		}
	}
	n, err := c.count()
	if err != nil {
		return err
	}
	end := c.pos + n
	if err := c.value(id); err != nil {
		return err
	}
	if c.pos != end {
		return fmt.Errorf("gob interface value of %d bytes took %d", n, c.pos-(end-n))
	}
	return nil
}
