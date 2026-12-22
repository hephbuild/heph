package main

import (
	"bytes"
	"os"
	"path/filepath"
	"strings"
	"testing"
)

// The committed THIRD_PARTY_NOTICES is exactly what the generator writes from
// the modules heph-govet links today: a new or bumped dependency, or one that
// left, fails here until `go generate` is re-run. It reads the module cache
// only, as building heph-govet does.
func TestThirdPartyNoticesMatchLinkedModules(t *testing.T) {
	dir := filepath.Join("..", "..")
	want, err := generate(dir)
	if err != nil {
		t.Fatal(err)
	}
	got, err := os.ReadFile(filepath.Join(dir, "THIRD_PARTY_NOTICES"))
	if err != nil {
		t.Fatal(err)
	}
	if bytes.Equal(got, want) {
		return
	}
	gotMods, wantMods := moduleLines(got), moduleLines(want)
	for l := range wantMods {
		if !gotMods[l] {
			t.Errorf("linked but missing from THIRD_PARTY_NOTICES: %s", l)
		}
	}
	for l := range gotMods {
		if !wantMods[l] {
			t.Errorf("in THIRD_PARTY_NOTICES but not linked as listed: %s", l)
		}
	}
	t.Errorf("THIRD_PARTY_NOTICES is stale; run `go generate` in tools/heph-govet")
}

func moduleLines(notices []byte) map[string]bool {
	lines := map[string]bool{}
	in := false
	for _, l := range strings.Split(string(notices), "\n") {
		switch {
		case l == "== Modules ==":
			in = true
		case strings.HasPrefix(l, "== Text "):
			return lines
		case in && l != "":
			lines[l] = true
		}
	}
	return lines
}

func TestLicenseClassify(t *testing.T) {
	gpl3 := "GNU GENERAL PUBLIC LICENSE\n Version 3, 29 June 2007\n ... the GNU Affero General Public License ..."
	for _, tc := range []struct {
		name, text, want string
	}{
		{"mit", "Copyright (c) 2020 X\n\nPermission is hereby granted, free of charge, to any person", "MIT"},
		{"bsd2", "Redistribution and use in source and binary forms, with or without modification", "BSD-2-Clause"},
		{"bsd3", "Redistribution and use in source and binary forms ... Neither the name of X nor", "BSD-3-Clause"},
		{"bsd4", "Redistribution and use in source and binary forms ... All advertising materials mentioning features", "BSD-4-Clause"},
		{"apache", "Apache License\n Version 2.0, January 2004", "Apache-2.0"},
		{"isc", "Permission to use, copy, modify, and/or distribute this software for any purpose with or without fee", "ISC"},
		// GPL-3.0's §13 names the AGPL: the title decides.
		{"gpl3 names the agpl", gpl3, "GPL-3.0"},
		{"agpl", "GNU AFFERO GENERAL PUBLIC LICENSE\n Version 3, 19 November 2007", "AGPL"},
		{"gpl2 only", "GNU GENERAL PUBLIC LICENSE\n Version 2, June 1991", "GPL-2.0-only"},
		{"gpl2 or later", "GNU GENERAL PUBLIC LICENSE\n Version 2, June 1991 ... either version 2 of the License, or (at your option) any later version.", "GPL-2.0-or-later"},
		// MPL-2.0 lists the GNU licenses as secondary licenses.
		{"mpl names the gnu licenses", "Mozilla Public License Version 2.0\n ... GNU General Public License, Version 2.0, the GNU Lesser General Public License ... GNU Affero", "MPL-2.0"},
		{"unlicense", "This is free and unencumbered software released into the public domain.", "Unlicense"},
		{"empty", "", "other"},
		{"proprietary", "All rights reserved. Do not redistribute.", "other"},
	} {
		if got := classify(tc.text); got != tc.want {
			t.Errorf("%s: classify = %q, want %q", tc.name, got, tc.want)
		}
	}
}

func TestLicenseCompatible(t *testing.T) {
	for license, want := range map[string]bool{
		"MIT":                  true,
		"BSD-3-Clause AND MIT": true,
		"MIT OR Unlicense":     true,
		"GPL-2.0-only OR MIT":  true,
		"GPL-2.0-only":         false,
		"AGPL":                 false,
		"BSD-4-Clause":         false,
		"MIT AND other":        false,
		"none":                 false,
	} {
		if got := isCompatible(license); got != want {
			t.Errorf("isCompatible(%q) = %v, want %v", license, got, want)
		}
	}
}
