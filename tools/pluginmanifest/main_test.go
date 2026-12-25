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

// fakeHeph writes a `heph` that answers `tool probe-native` with abi and kinds,
// and records its arguments to <dir>/args.
func fakeHeph(t *testing.T, abi string, kinds []string) (bin, argsFile string) {
	t.Helper()
	dir := t.TempDir()
	argsFile = filepath.Join(dir, "args")
	ks, err := json.Marshal(kinds)
	if err != nil {
		t.Fatal(err)
	}
	script := fmt.Sprintf("#!/bin/sh\nprintf '%%s\\n' \"$@\" > %q\necho '{\"abi\":\"%s\",\"kinds\":%s}'\n", argsFile, abi, ks)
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

// pluginmanifest_contract, the Go half: `requires` is the ABI the probe
// reads from the library, `entries` are its kinds, each naming `lib`; a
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

	heph, argsFile := fakeHeph(t, "0.24.1", []string{"providers", "drivers", "functions"})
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
	if m.Host != (host{Name: "core.native", Requires: "0.24.1"}) {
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
	heph, argsFile := fakeHeph(t, "0.24.0", []string{"drivers"})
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

// What would publish a wrong or empty manifest is refused: no library for
// this machine to probe, a probe that fails, a library with no components.
func TestRefusals(t *testing.T) {
	dir := t.TempDir()
	writeFile(t, filepath.Join(dir, "heph-x-plugin_plan9_mips.so"), "x")
	heph, _ := fakeHeph(t, "0.24.0", []string{"drivers"})
	if _, err := generate(config{heph: heph, name: "x", fromDir: dir, prefix: "heph-x-plugin"}); err == nil ||
		!strings.Contains(err.Error(), "the probe loads this machine's") {
		t.Errorf("no host library: %v", err)
	}

	writeFile(t, filepath.Join(dir, "heph-x-plugin_"+runtime.GOOS+"_"+runtime.GOARCH+"."+hostExt()), "x")
	empty, _ := fakeHeph(t, "0.24.0", []string{})
	if _, err := generate(config{heph: empty, name: "x", fromDir: dir, prefix: "heph-x-plugin"}); err == nil ||
		!strings.Contains(err.Error(), "creates no components") {
		t.Errorf("no kinds: %v", err)
	}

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
