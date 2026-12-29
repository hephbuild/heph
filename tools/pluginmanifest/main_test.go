package main

import (
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"
	"runtime"
	"strings"
	"testing"
)

const (
	drives = `{"kinds":["drivers"]}`
	first  = "1 a9782f60e92f1855 the first protocol\n"
	second = first + "2 0000000000000000 12 more things\n"
)

// source writes a plugin's crate, whose heph-plugin.json is declared, and a
// ledger.
func source(t *testing.T, declared, ledger string) (crate, ledgerFile string) {
	t.Helper()
	crate = t.TempDir()
	writeFile(t, filepath.Join(crate, declarationFile), declared)
	ledgerFile = filepath.Join(crate, "ledger.txt")
	writeFile(t, ledgerFile, ledger)
	return crate, ledgerFile
}

func writeFile(t *testing.T, path, body string) {
	t.Helper()
	if err := os.WriteFile(path, []byte(body), 0o644); err != nil {
		t.Fatal(err)
	}
}

// local generates a local install's manifest of a plugin that is declared so.
func local(t *testing.T, declared, ledger string) ([]byte, error) {
	t.Helper()
	crate, ledgerFile := source(t, declared, ledger)
	dir := t.TempDir()
	writeFile(t, filepath.Join(dir, "x.so"), "lib")
	return generate(config{crate: crate, ledger: ledgerFile, name: "x", local: "x.so", out: filepath.Join(dir, "m.json")})
}

// pluginmanifest_contract, the Go half: `requires` is 1 and the ledger's last
// number, `entries` are the declared kinds, each naming `lib`; a library with
// a `.zst` beside it is published as that (`encoding: zstd`, the compressed
// bytes' checksum), one without is plain; urls are relative; and none of the
// libraries has to be this machine's. The Rust half
// (`tests/root/pluginmanifest_contract.rs`) parses the output with heph's
// parser.
func TestPluginmanifestContract(t *testing.T) {
	dir := t.TempDir()
	zipped, plain := "heph-x-plugin_plan9_mips.so", "heph-x-plugin_linux_riscv64.so"
	writeFile(t, filepath.Join(dir, zipped), "zipped")
	writeFile(t, filepath.Join(dir, zipped+".zst"), "zipped-zst")
	writeFile(t, filepath.Join(dir, plain), "plain")
	writeFile(t, filepath.Join(dir, "unrelated.so"), "x")

	crate, ledger := source(t, `{"description":"Does x","kinds":["providers","drivers","functions"]}`, second)
	b, err := generate(config{
		crate: crate, ledger: ledger, name: "x", version: "1.2.3",
		fromDir: dir, prefix: "heph-x-plugin",
	})
	if err != nil {
		t.Fatal(err)
	}

	var m manifest
	if err := json.Unmarshal(b, &m); err != nil {
		t.Fatal(err)
	}
	if m.Manifest != 1 || m.Name != "x" || m.Version != "1.2.3" || m.Description != "Does x" {
		t.Errorf("header: %+v", m)
	}
	if m.Host.Name != "core.native" || m.Host.Requires.Protocol != [2]uint32{1, 2} {
		t.Errorf("host: %+v", m.Host)
	}
	want := map[string]string{"providers": "lib", "drivers": "lib", "functions": "lib"}
	if fmt.Sprint(m.Entries) != fmt.Sprint(want) {
		t.Errorf("entries: %v, want %v", m.Entries, want)
	}
	lib := m.Assets["lib"]
	if len(m.Assets) != 1 || len(lib) != 2 {
		t.Fatalf("assets: %+v", m.Assets)
	}
	sum := func(name string) string {
		s, err := checksumFile(filepath.Join(dir, name))
		if err != nil {
			t.Fatal(err)
		}
		return s
	}
	byURL := map[string]variant{}
	for _, v := range lib {
		byURL[v.URL] = v
	}
	if v := byURL[zipped+".zst"]; v.Encoding != "zstd" || v.Checksum != sum(zipped+".zst") || v.OS != "plan9" {
		t.Errorf("a library that has a .zst: want it published as that, got %+v", v)
	}
	if v := byURL[plain]; v.Encoding != "" || v.Checksum != sum(plain) {
		t.Errorf("a library without a .zst is plain: %+v", v)
	}
}

// A local install: one `local` variant for this machine.
func TestLocalInstall(t *testing.T) {
	b, err := local(t, drives, first)
	if err != nil {
		t.Fatal(err)
	}
	if strings.Contains(string(b), "description") {
		t.Errorf("a description that nobody wrote: %s", b)
	}
	var m manifest
	if err := json.Unmarshal(b, &m); err != nil {
		t.Fatal(err)
	}
	wantLib := []variant{{OS: runtime.GOOS, Arch: runtime.GOARCH, Local: "x.so"}}
	if fmt.Sprint(m.Assets["lib"]) != fmt.Sprint(wantLib) {
		t.Errorf("lib: %+v", m.Assets["lib"])
	}
}

// What a crate declares and the ledger make the object that the manifest
// requires, or an error that says which file is wrong.
func TestRequires(t *testing.T) {
	for _, c := range []struct{ declared, ledger, want, refused string }{
		{declared: drives, ledger: first, want: `{"protocol":[1,1]}`},
		{declared: drives, ledger: second, want: `{"protocol":[1,2]}`},
		{declared: `{"kinds":["drivers"],"min_protocol":2,"needs":["b","a.b_1"]}`, ledger: second,
			want: `{"needs":["a.b_1","b"],"protocol":[2,2]}`},
		{declared: `{"kinds":["drivers"],"min_protocol":3}`, ledger: second, refused: "needs protocol 3"},
		{declared: `{"kinds":["drivers"],"min_protocol":0}`, ledger: first, refused: "min_protocol is 0"},
		{declared: `{"kinds":[]}`, ledger: first, refused: "no kinds"},
		{declared: `{}`, ledger: first, refused: "no kinds"},
		{declared: `{"kinds":["drivers"],"need":["a"]}`, ledger: first, refused: `unknown field "need"`},
		{declared: drives + drives, ledger: first, refused: "more after the object"},
		{declared: ``, ledger: first, refused: declarationFile},
		{declared: drives, ledger: "", refused: "no protocol number"},
		{declared: drives, ledger: first + "\n", refused: "no protocol number"},
		{declared: drives, ledger: first + "0 0000000000000000 none\n", refused: "no protocol number"},
		{declared: drives, ledger: first + "4294967296 0000000000000000 too many\n", refused: "no protocol number"},
	} {
		b, err := local(t, c.declared, c.ledger)
		if c.refused != "" {
			if err == nil || !strings.Contains(err.Error(), c.refused) {
				t.Errorf("%s with %q: %v", c.declared, c.ledger, err)
			}
			continue
		}
		if err != nil {
			t.Fatal(err)
		}
		var m manifest
		if err := json.Unmarshal(b, &m); err != nil {
			t.Fatal(err)
		}
		if got, _ := json.Marshal(m.Host.Requires); string(got) != c.want {
			t.Errorf("requires: %s, want %s", got, c.want)
		}
	}
}

// What would publish a wrong manifest is refused: no library, no declaration.
func TestRefusals(t *testing.T) {
	crate, ledger := source(t, drives, first)
	dir := t.TempDir()
	for _, c := range []struct {
		config config
		want   string
	}{
		{config{crate: crate, fromDir: dir, prefix: "heph-x-plugin"}, "no heph-x-plugin_<os>_<arch>"},
		{config{crate: crate, local: "x.so", out: filepath.Join(dir, "m.json")}, "no library"},
		{config{crate: dir, local: "x.so", out: filepath.Join(dir, "m.json")}, declarationFile},
		{config{local: "x.so", out: filepath.Join(dir, "m.json")}, "missing -crate"},
	} {
		c.config.name, c.config.ledger = "x", ledger
		if _, err := generate(c.config); err == nil || !strings.Contains(err.Error(), c.want) {
			t.Errorf("%+v: %v", c.config, err)
		}
	}
}
