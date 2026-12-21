package main

import (
	"fmt"
	"strings"
)

// check-scout checks one scout's answer against the plan and the pinned
// diff as soon as the scout returns, so a bad file goes back to that scout
// before the decider reads it. Render still runs its own checks.

// ScoutCheck is one file's refusals; none means it is clean.
type ScoutCheck struct {
	Path     string
	Refusals Refusals
}

// CheckScoutFiles checks every file, in order. A file that does not decode
// (an unknown field, a tier that is not one) is refused as a whole.
func (st *Stack) CheckScoutFiles(p *Plan, paths []string) []ScoutCheck {
	out := make([]ScoutCheck, 0, len(paths))
	seen := map[string]string{}
	for _, path := range paths {
		c := ScoutCheck{Path: path}
		var s Scout
		if err := readJSON(path, &s); err != nil {
			c.Refusals.add("not a scout file: %v", err)
			out = append(out, c)
			continue
		}
		if other, ok := seen[s.Agent]; ok && s.Agent != "" {
			c.Refusals.add("agent %q is also the agent of %s", s.Agent, other)
		}
		seen[s.Agent] = path
		c.Refusals = append(c.Refusals, st.CheckScout(p, &s)...)
		out = append(out, c)
	}
	return out
}

// CheckScout applies every check to one scout's answer: its format, that
// the plan has its agent on its layer, that its reads cover the ranges the
// plan gave it, and that every range it names is in its layer's diff.
func (st *Stack) CheckScout(p *Plan, s *Scout) Refusals {
	var ref Refusals
	checkScoutFormat(s, &ref)
	ps := p.scout(s.Agent)
	if ps == nil {
		var names []string
		for _, x := range p.Scouts {
			names = append(names, x.Agent)
		}
		ref.add("agent %q is not in the plan (its scouts are %s)", s.Agent, strings.Join(names, ", "))
	} else if ps.Layer != s.Layer {
		ref.add("scout %s: layer is #%d, but the plan gives it layer #%d", s.Agent, s.Layer, ps.Layer)
		ps = nil
	}
	d := st.layer(s.Layer)
	if d == nil {
		ref.add("scout %s: layer #%d is not in the stack", s.Agent, s.Layer)
		return ref
	}
	if pl := p.layer(s.Layer); pl != nil && pl.Head != d.Head {
		ref.add("the plan was cut from layer #%d at %s and the pin has %s: run brief plan again", s.Layer, short(pl.Head), short(d.Head))
		return ref
	}
	where := "scout " + s.Agent
	for _, r := range s.Reads {
		st.checkRange(d, r, where+": read", &ref)
	}
	if ps != nil && len(ps.Ranges) > 0 {
		if miss := uncoveredWithin(d, ps.Ranges, s.Reads); len(miss) > 0 {
			rs := collapse(miss)
			shown := make([]string, 0, 10)
			for i, r := range rs {
				if i == 10 {
					shown = append(shown, fmt.Sprintf("and %d more", len(rs)-10))
					break
				}
				shown = append(shown, r.String())
			}
			ref.add("%s: the reported reads miss %d of the %d live lines planned for it: %s", where, len(miss), ps.Live, strings.Join(shown, ", "))
		}
	}
	for i, c := range s.Candidates {
		cw := fmt.Sprintf("%s: candidate %d (%q)", where, i+1, c.Claim)
		if strings.TrimSpace(c.Claim) == "" {
			ref.add("%s: no claim", cw)
		}
		if c.Tier == TierNone {
			ref.add("%s: no tier (want scrutinize, glance or ai-cleared)", cw)
		}
		if c.Reason != "" {
			if _, ok := reasonTitle(c.Reason); !ok {
				ref.add("%s: reason %q is not in the closed list (%s)", cw, c.Reason, strings.Join(reasonSlugs(), ", "))
			}
		}
		if v := c.Verdict; v != nil {
			switch v.Kind {
			case VerdictCovered, VerdictAddTest, VerdictNotNeeded:
			default:
				ref.add("%s: verdict kind %q (want %s, %s or %s)", cw, v.Kind, VerdictCovered, VerdictAddTest, VerdictNotNeeded)
			}
		}
		if len(c.Ranges) == 0 {
			ref.add("%s: no ranges: a candidate is about code", cw)
		}
		for _, r := range c.Ranges {
			st.checkRange(d, r, cw, &ref)
		}
	}
	return ref
}
