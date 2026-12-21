package main

import (
	"fmt"
	"os"
	"path/filepath"
	"strings"
)

// The board numbers its items from 1 again each round, so a bare id names a
// different finding from one round to the next. Every id the brief uses is
// qualified with the code it was raised on, `<PR>@<short head>/<id>`: a card
// carried from a round at the same head still names its board item, and one
// whose layer moved names nothing in this round's surface.

// surfacePrefix starts every qualified id of layer pr's items at head.
func surfacePrefix(pr int, head string) string { return fmt.Sprintf("%d@%s/", pr, short(head)) }

// surfaceFile is where `/board review` writes layer pr's surface at head.
func surfaceFile(dir string, pr int, head string) string {
	return filepath.Join(dir, fmt.Sprintf("pr-%d-%s.json", pr, short(head)))
}

// DefaultSurfaceDir is where `/board review` writes its surface files.
func DefaultSurfaceDir() string {
	home, err := os.UserHomeDir()
	if err != nil {
		return ""
	}
	return filepath.Join(home, ".cache", "heph-briefs", "surface")
}

// LoadSurface merges each layer's surface file at its pinned head into one
// surface with qualified ids. A file at any other head is never read: its
// items are about code later fixes changed. missing names the layers with
// no file.
func (st *Stack) LoadSurface(dir string) (s *Surface, missing []string, err error) {
	s = &Surface{Format: surfaceFormat, Items: []SurfaceItem{}}
	var ref Refusals
	for _, d := range st.Layers {
		p := surfaceFile(dir, d.PR, d.Head)
		if !exists(p) {
			missing = append(missing, fmt.Sprintf("#%d at %s", d.PR, short(d.Head)))
			continue
		}
		var f Surface
		if err := readJSON(p, &f); err != nil {
			return nil, nil, fmt.Errorf("surface: %w", err)
		}
		if f.Format != surfaceFormat {
			ref.add("%s: format %q, want %q", p, f.Format, surfaceFormat)
			continue
		}
		seen := map[string]bool{}
		for _, it := range f.Items {
			switch {
			case strings.TrimSpace(it.ID) == "":
				ref.add("%s: an item of %s has no id", p, it.Agent)
				continue
			case seen[it.ID]:
				ref.add("%s: id %q is used twice: each agent numbers its own items, as %q", p, it.ID, "<agent>-<PR>-<n>")
				continue
			case it.Layer != d.PR:
				ref.add("%s: item %q says layer #%d, in #%d's file", p, it.ID, it.Layer, d.PR)
				continue
			}
			seen[it.ID] = true
			it.ID = surfacePrefix(d.PR, d.Head) + it.ID
			s.Items = append(s.Items, it)
		}
		s.Vouch = append(s.Vouch, f.Vouch...)
	}
	if len(ref) > 0 {
		return nil, nil, fmt.Errorf("surface refused (%d):\n  - %s", len(ref), strings.Join(ref, "\n  - "))
	}
	return s, missing, nil
}

// checkSurface refuses a surface that did not come from LoadSurface for this
// pin: an id that is not qualified with its layer's pinned head, or one
// used twice.
func (st *Stack) checkSurface(s *Surface, ref *Refusals) {
	if s.Format != surfaceFormat {
		ref.add("surface format %q, want %q", s.Format, surfaceFormat)
	}
	seen := map[string]bool{}
	for _, it := range s.Items {
		if seen[it.ID] {
			ref.add("board item %q is in the surface twice", it.ID)
		}
		seen[it.ID] = true
		d := st.layer(it.Layer)
		switch {
		case d == nil:
			ref.add("board item %q is on layer #%d, which is not in the stack", it.ID, it.Layer)
		case !strings.HasPrefix(it.ID, surfacePrefix(d.PR, d.Head)):
			ref.add("board item %q is not qualified with #%d's pinned head (%s): build surface.json with `brief surface`", it.ID, d.PR, surfacePrefix(d.PR, d.Head))
		}
	}
}
