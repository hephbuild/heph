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

// drives is the probe's answer for a library with a driver.
const drives = `{"requires":{"protocol":[1,1]},"kinds":["drivers"]}`

// fakeHeph writes a `heph` that answers `tool probe-native` with answer, and
// records its arguments to <dir>/args.
func fakeHeph(t *testing.T, answer string) (bin, argsFile string) {
	t.Helper()
	dir := t.TempDir()
	argsFile = filepath.Join(dir, "args")
	script := fmt.Sprintf("#!/bin/sh\nprintf '%%s\\n' \"$@\" > %q\necho '%s'\n", argsFile, answer)
	bin = filepath.Join(dir, "heph")
	if err := os.WriteFile(bin, []byte(script), 0o755); err != nil {
		t.Fatal(err)
	}
	return bin, argsFile
}

func writeFile(t *testing.T, path, body string) {
	t.Helper()
	if err := os.WriteFile(path, []byte(body), 0o644); err != nil {
		t.Fatal(err)
	}
}

func hostExt() string {
	if runtime.GOOS == "darwin" {
		return "dylib"
	}
	return "so"
}

// pluginmanifest_contract, the Go half: `requires` is what the probe says of
// the library, `entries` are its kinds, each naming `lib`; a
// library with a `.zst` beside it is published as that (`encoding: zstd`,
// the compressed bytes' checksum), one without is plain; urls are relative;
// the probe loads this machine's plain library with the options given. The
// Rust half (`tests/root/pluginmanifest_contract.rs`) parses the output with
// heph's strict parser.
func TestPluginmanifestContract(t *testing.T) {
	dir := t.TempDir()
	mine := fmt.Sprintf("heph-x-plugin_%s_%s.%s", runtime.GOOS, runtime.GOARCH, hostExt())
	other := "heph-x-plugin_linux_riscv64.so"
	if runtime.GOOS == "linux" && runtime.GOARCH == "riscv64" {
		other = "heph-x-plugin_linux_amd64.so"
	}
	writeFile(t, filepath.Join(dir, mine), "mine")
	writeFile(t, filepath.Join(dir, mine+".zst"), "mine-zst")
	writeFile(t, filepath.Join(dir, other), "other")
	writeFile(t, filepath.Join(dir, "unrelated.so"), "x")

	heph, argsFile := fakeHeph(t, `{"requires":{"protocol":[1,2]},"kinds":["providers","drivers","functions"]}`)
	b, err := generate(config{
		heph: heph, options: `{"gotool":"host"}`, name: "x", version: "1.2.3",
		fromDir: dir, prefix: "heph-x-plugin",
	})
	if err != nil {
		t.Fatal(err)
	}

	var m manifest
	if err := json.Unmarshal(b, &m); err != nil {
		t.Fatal(err)
	}
	if m.Manifest != 1 || m.Name != "x" || m.Version != "1.2.3" {
		t.Errorf("header: %+v", m)
	}
	if m.Host.Name != "core.native" || fmt.Sprint(m.Host.Requires) != "map[protocol:[1 2]]" {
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
	if v := byURL[mine+".zst"]; v.Encoding != "zstd" || v.Checksum != sum(mine+".zst") || v.OS != runtime.GOOS {
		t.Errorf("this machine's library has a .zst: want it published as that, got %+v", v)
	}
	if v := byURL[other]; v.Encoding != "" || v.Checksum != sum(other) {
		t.Errorf("a library without a .zst is plain: %+v", v)
	}

	args, err := os.ReadFile(argsFile)
	if err != nil {
		t.Fatal(err)
	}
	wantArgs := strings.Join([]string{"tool", "probe-native", "--options", `{"gotool":"host"}`, filepath.Join(dir, mine)}, "\n") + "\n"
	if string(args) != wantArgs {
		t.Errorf("probe args:\n%s\nwant:\n%s", args, wantArgs)
	}
}

// A local install: one `local` variant for this machine, the library beside
// the manifest is what the probe loads, and no options are passed when none
// are given.
func TestLocalInstall(t *testing.T) {
	dir := t.TempDir()
	writeFile(t, filepath.Join(dir, "heph-x-plugin.so"), "lib")
	heph, argsFile := fakeHeph(t, drives)
	b, err := generate(config{heph: heph, name: "x", local: "heph-x-plugin.so", out: filepath.Join(dir, "m.json")})
	if err != nil {
		t.Fatal(err)
	}
	var m manifest
	if err := json.Unmarshal(b, &m); err != nil {
		t.Fatal(err)
	}
	wantLib := []variant{{OS: runtime.GOOS, Arch: runtime.GOARCH, Local: "heph-x-plugin.so"}}
	if fmt.Sprint(m.Assets["lib"]) != fmt.Sprint(wantLib) {
		t.Errorf("lib: %+v", m.Assets["lib"])
	}
	args, _ := os.ReadFile(argsFile)
	if want := "tool\nprobe-native\n" + filepath.Join(dir, "heph-x-plugin.so") + "\n"; string(args) != want {
		t.Errorf("probe args: %q, want %q", args, want)
	}
}

// The object that a library requires is written as the probe says it, with a key
// that this tool does not know. An answer that heph would refuse is an error
// that quotes it.
func TestRequiresObject(t *testing.T) {
	const protocol, needs = "requires.protocol is not", "requires.needs is not"
	for _, c := range []struct{ probe, want, refused string }{
		{probe: `{"requires":{"protocol":[1,14],"needs":["runtime_read"],"later":{"a":1}},"kinds":["drivers"]}`,
			want: `{"later":{"a":1},"needs":["runtime_read"],"protocol":[1,14]}`},
		{probe: `{"requires":{"protocol":[2,2],"needs":["a.b_1"]},"kinds":["drivers"]}`,
			want: `{"needs":["a.b_1"],"protocol":[2,2]}`},
		{probe: `{"abi":"0.28.1","kinds":["drivers"]}`, refused: protocol},
		{probe: `{"requires":"0.28.1","kinds":["drivers"]}`, refused: "reading the probe"},
		{probe: `{"kinds":["drivers"]}`, refused: protocol},
		{probe: `{"requires":{"protocol":1},"kinds":["drivers"]}`, refused: protocol},
		{probe: `{"requires":{"protocol":[1]},"kinds":["drivers"]}`, refused: protocol},
		{probe: `{"requires":{"protocol":[1,2,3]},"kinds":["drivers"]}`, refused: protocol},
		{probe: `{"requires":{"protocol":[0,1]},"kinds":["drivers"]}`, refused: protocol},
		{probe: `{"requires":{"protocol":[2,1]},"kinds":["drivers"]}`, refused: protocol},
		{probe: `{"requires":{"protocol":[1,1.5]},"kinds":["drivers"]}`, refused: protocol},
		{probe: `{"requires":{"protocol":[1,4294967296]},"kinds":["drivers"]}`, refused: protocol},
		{probe: `{"requires":{"protocol":[1,"2"]},"kinds":["drivers"]}`, refused: protocol},
		{probe: `{"requires":{"protocol":[1,1],"needs":null},"kinds":["drivers"]}`, refused: needs},
		{probe: `{"requires":{"protocol":[1,1],"needs":["Runtime read"]},"kinds":["drivers"]}`, refused: needs},
		{probe: `{"requires":{"protocol":[1,1],"needs":[1]},"kinds":["drivers"]}`, refused: needs},
		{probe: `{"requires":{"protocol":[1,1]},"kinds":[]}`, refused: "creates no components"},
		{probe: `{"requires":{"protocol":[1,1]}}`, refused: "creates no components"},
	} {
		heph, _ := fakeHeph(t, c.probe)
		b, err := generate(config{heph: heph, name: "x", local: "x.so", out: filepath.Join(t.TempDir(), "m.json")})
		if c.refused != "" {
			if err == nil || !strings.Contains(err.Error(), c.refused) || !strings.Contains(err.Error(), c.probe) {
				t.Errorf("%s: %v", c.probe, err)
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

// What would publish a wrong manifest is refused: no library for this machine
// to probe, a probe that fails.
func TestRefusals(t *testing.T) {
	dir := t.TempDir()
	writeFile(t, filepath.Join(dir, "heph-x-plugin_plan9_mips.so"), "x")
	heph, _ := fakeHeph(t, drives)
	if _, err := generate(config{heph: heph, name: "x", fromDir: dir, prefix: "heph-x-plugin"}); err == nil ||
		!strings.Contains(err.Error(), "the probe loads this machine's") {
		t.Errorf("no host library: %v", err)
	}

	writeFile(t, filepath.Join(dir, "heph-x-plugin_"+runtime.GOOS+"_"+runtime.GOARCH+"."+hostExt()), "x")
	failing := filepath.Join(t.TempDir(), "heph")
	writeFile(t, failing, "#!/bin/sh\necho boom >&2\nexit 3\n")
	if err := os.Chmod(failing, 0o755); err != nil {
		t.Fatal(err)
	}
	if _, err := generate(config{heph: failing, name: "x", fromDir: dir, prefix: "heph-x-plugin"}); err == nil ||
		!strings.Contains(err.Error(), "boom") {
		t.Errorf("failing probe: %v", err)
	}
}
