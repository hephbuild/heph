// pluginmanifest writes a native heph plugin's manifest (`manifest: 1`), so
// neither the CI workflow nor the devenv install scripts hand-roll JSON.
//
// What the manifest promises is read from the built library, never written by
// hand: `<heph> tool probe-native <library>` reports what the library requires
// of heph (the `core.native` host's `requires`, an object) and the component
// kinds its `create` returns (the `entries`, each naming the `lib` asset). So
// neither can drift from the library. An answer that heph would refuse in a
// manifest is an error, and nothing is written.
//
// Two modes:
//
//	# A release: every `<prefix>_<os>_<arch>.{so,dylib}` in a dir becomes one
//	# `lib` variant, its url relative (the files are published beside the
//	# manifest). A `.zst` beside a library is published too, and the variant
//	# names it (`encoding: zstd`); without one the variant is the plain file.
//	# The probe loads this machine's library from the dir.
//	go run . -heph ./heph -name go -version "$V" -options '{"gotool":"host"}' \
//	    -from-dir dist -prefix heph-go-plugin -out dist/heph-go-plugin.json
//
//	# A local install (devenv install-<name>-plugin): one `local` variant for
//	# this machine, the library beside the manifest, used in place. Only a
//	# `path:` entry in .hephconfig may name such a manifest.
//	go run . -heph ./heph -name go -local heph-go-plugin.dylib \
//	    -out ~/.heph/plugins/go/heph-go-plugin.json
//
// `os`/`arch` use Go's runtime spelling (darwin/linux, amd64/arm64), which is
// the manifest's.
//
// The manifest's own checksum, the value a `.hephconfig` `url:` entry pins as
// `checksum:`, goes to `<out>.sha256` and to stderr.
package main

import (
	"bytes"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"flag"
	"fmt"
	"math"
	"os"
	"os/exec"
	"path/filepath"
	"regexp"
	"runtime"
	"sort"
	"strings"
)

// libAsset is the asset every entry names: the library.
const libAsset = "lib"

// zstdSuffix is the suffix CI gives the zstd-compressed copy of a library.
const zstdSuffix = ".zst"

type host struct {
	Name string `json:"name"`
	// Requires is what the probe says, verbatim.
	Requires map[string]any `json:"requires"`
}

// variant is one `lib` variant: a url (with its checksum and encoding) or,
// for a local install, a file beside the manifest.
type variant struct {
	OS       string `json:"os"`
	Arch     string `json:"arch"`
	Encoding string `json:"encoding,omitempty"`
	Checksum string `json:"checksum,omitempty"`
	URL      string `json:"url,omitempty"`
	Local    string `json:"local,omitempty"`
}

type manifest struct {
	Manifest int                  `json:"manifest"`
	Name     string               `json:"name"`
	Version  string               `json:"version"`
	Host     host                 `json:"host"`
	Entries  map[string]string    `json:"entries"`
	Assets   map[string][]variant `json:"assets"`
}

// probe is what `heph tool probe-native` prints.
type probe struct {
	Requires map[string]any `json:"requires"`
	Kinds    []string       `json:"kinds"`
}

// featureName is how heph spells what a plugin needs of it.
var featureName = regexp.MustCompile(`^[a-z][a-z0-9_]*(\.[a-z][a-z0-9_]*)*$`)

// check says what heph would refuse in a manifest with p's answer (heph reads
// it in crates/plugin-abi/src/protocol/requires.rs).
func (p probe) check() error {
	protocol, _ := p.Requires["protocol"].([]any)
	last := 1.0
	for _, n := range protocol {
		n, ok := n.(float64)
		if !ok || n != math.Trunc(n) || n < last || n > math.MaxUint32 {
			protocol = nil
			break
		}
		last = n
	}
	if len(protocol) != 2 {
		return errors.New("requires.protocol is not the lowest and the highest number it speaks")
	}
	if needs, there := p.Requires["needs"]; there {
		names, ok := needs.([]any)
		for _, name := range names {
			name, isString := name.(string)
			ok = ok && isString && featureName.MatchString(name)
		}
		if !ok {
			return errors.New("requires.needs is not a list of features")
		}
	}
	if len(p.Kinds) == 0 {
		return errors.New("it creates no components")
	}
	return nil
}

type config struct {
	heph    string
	options string
	name    string
	version string
	fromDir string
	prefix  string
	local   string
	out     string
}

func main() {
	var c config
	flag.StringVar(&c.heph, "heph", "", "the heph binary whose `tool probe-native` reads the library (required)")
	flag.StringVar(&c.options, "options", "", "the plugin's options as JSON, for a library whose create needs some (e.g. go's {\"gotool\":\"host\"})")
	flag.StringVar(&c.name, "name", "", "plugin name (manifest `name`)")
	flag.StringVar(&c.version, "version", "dev", "plugin version")
	flag.StringVar(&c.fromDir, "from-dir", "", "release mode: dir of <prefix>_<os>_<arch>.{so,dylib} libraries")
	flag.StringVar(&c.prefix, "prefix", "", "release mode: library filename prefix (e.g. heph-go-plugin)")
	flag.StringVar(&c.local, "local", "", "local mode: the library's file name beside the manifest")
	flag.StringVar(&c.out, "out", "", "output file (default stdout)")
	flag.Parse()

	b, err := generate(c)
	if err != nil {
		fatal("%v", err)
	}
	if err := write(c.out, b); err != nil {
		fatal("%v", err)
	}
}

// generate builds the manifest bytes for c.
func generate(c config) ([]byte, error) {
	if c.name == "" {
		return nil, fmt.Errorf("missing -name")
	}
	if c.heph == "" {
		return nil, fmt.Errorf("missing -heph: the manifest's requires and entries are read from the library through it")
	}

	var lib []variant
	var probed string
	switch {
	case c.local != "" && c.fromDir != "":
		return nil, fmt.Errorf("-local and -from-dir are exclusive")
	case c.local != "":
		if strings.ContainsRune(c.local, '/') {
			return nil, fmt.Errorf("-local %q: the library must sit beside the manifest", c.local)
		}
		if c.out == "" || c.out == "-" {
			return nil, fmt.Errorf("-local needs -out: the library is found beside it")
		}
		lib = []variant{{OS: runtime.GOOS, Arch: runtime.GOARCH, Local: c.local}}
		probed = filepath.Join(filepath.Dir(c.out), c.local)
	case c.fromDir != "":
		if c.prefix == "" {
			return nil, fmt.Errorf("-from-dir requires -prefix")
		}
		var err error
		lib, probed, err = scan(c.fromDir, c.prefix)
		if err != nil {
			return nil, err
		}
	default:
		return nil, fmt.Errorf("need -local or -from-dir")
	}

	p, err := runProbe(c.heph, c.options, probed)
	if err != nil {
		return nil, err
	}
	entries := make(map[string]string, len(p.Kinds))
	for _, k := range p.Kinds {
		entries[k] = libAsset
	}

	m := manifest{
		Manifest: 1,
		Name:     c.name,
		Version:  c.version,
		Host:     host{Name: "core.native", Requires: p.Requires},
		Entries:  entries,
		Assets:   map[string][]variant{libAsset: lib},
	}
	b, err := json.MarshalIndent(m, "", "  ")
	if err != nil {
		return nil, fmt.Errorf("marshal: %w", err)
	}
	return append(b, '\n'), nil
}

// runProbe asks heph what the library at lib requires and creates.
func runProbe(heph, options, lib string) (probe, error) {
	args := []string{"tool", "probe-native"}
	if options != "" {
		args = append(args, "--options", options)
	}
	args = append(args, lib)
	cmd := exec.Command(heph, args...)
	var stderr bytes.Buffer
	cmd.Stderr = &stderr
	out, err := cmd.Output()
	if err != nil {
		return probe{}, fmt.Errorf("%s %s: %w\n%s", heph, strings.Join(args, " "), err, stderr.String())
	}
	out = bytes.TrimSpace(out)
	var p probe
	if err := json.Unmarshal(out, &p); err != nil {
		return probe{}, fmt.Errorf("reading the probe of %s: %w (got %s)", lib, err, out)
	}
	if err := p.check(); err != nil {
		return probe{}, fmt.Errorf("no manifest for %s: %w (got %s)", lib, err, out)
	}
	return p, nil
}

// write writes b to out (stdout for "" or "-"), and the `<out>.sha256`
// sidecar with the manifest's own checksum.
func write(out string, b []byte) error {
	sum := "sha256:" + hex.EncodeToString(sha256Bytes(b))
	fmt.Fprintf(os.Stderr, "pluginmanifest: manifest checksum %s\n", sum)
	if out == "" || out == "-" {
		_, err := os.Stdout.Write(b)
		return err
	}
	if dir := filepath.Dir(out); dir != "" {
		if err := os.MkdirAll(dir, 0o755); err != nil {
			return fmt.Errorf("mkdir %s: %w", dir, err)
		}
	}
	if err := os.WriteFile(out, b, 0o644); err != nil {
		return fmt.Errorf("write %s: %w", out, err)
	}
	if err := os.WriteFile(out+".sha256", []byte(sum+"\n"), 0o644); err != nil {
		return fmt.Errorf("write %s.sha256: %w", out, err)
	}
	return nil
}

// scan finds `<prefix>_<os>_<arch>.{so,dylib}` in dir: one variant per
// platform, sorted by platform, each url relative to the manifest. It returns
// the plain library of this machine's platform too, for the probe.
func scan(dir, prefix string) ([]variant, string, error) {
	des, err := os.ReadDir(dir)
	if err != nil {
		return nil, "", fmt.Errorf("read dir %s: %w", dir, err)
	}
	pre := prefix + "_"
	var lib []variant
	var probed string
	for _, de := range des {
		fn := de.Name()
		mid, ok := strings.CutPrefix(fn, pre)
		if !ok {
			continue
		}
		// Native extension per OS: `.so` (Linux) / `.dylib` (macOS). A `.zst`
		// ends in neither, so it is never a library of its own.
		var found bool
		for _, ext := range []string{".so", ".dylib"} {
			if mid, found = strings.CutSuffix(mid, ext); found {
				break
			}
		}
		if !found {
			continue
		}
		goos, arch, ok := strings.Cut(mid, "_")
		if !ok || goos == "" || arch == "" {
			continue
		}
		path := filepath.Join(dir, fn)
		v := variant{OS: goos, Arch: arch}
		zst := path + zstdSuffix
		exists, err := fileExists(zst)
		if err != nil {
			return nil, "", err
		}
		if exists {
			v.Encoding = "zstd"
			v.URL = fn + zstdSuffix
			v.Checksum, err = checksumFile(zst)
		} else {
			v.URL = fn
			v.Checksum, err = checksumFile(path)
		}
		if err != nil {
			return nil, "", err
		}
		lib = append(lib, v)
		if goos == runtime.GOOS && arch == runtime.GOARCH {
			probed = path
		}
	}
	if len(lib) == 0 {
		return nil, "", fmt.Errorf("no %s_<os>_<arch>.{so,dylib} libraries in %s", prefix, dir)
	}
	if probed == "" {
		return nil, "", fmt.Errorf("no %s_%s_%s library in %s: the probe loads this machine's", prefix, runtime.GOOS, runtime.GOARCH, dir)
	}
	sort.Slice(lib, func(i, j int) bool {
		return lib[i].OS+"/"+lib[i].Arch < lib[j].OS+"/"+lib[j].Arch
	})
	return lib, probed, nil
}

// checksumFile returns the `sha256:<hex>` digest of the file at path.
func checksumFile(path string) (string, error) {
	data, err := os.ReadFile(path)
	if err != nil {
		return "", fmt.Errorf("read %s for checksum: %w", path, err)
	}
	return "sha256:" + hex.EncodeToString(sha256Bytes(data)), nil
}

func sha256Bytes(data []byte) []byte {
	sum := sha256.Sum256(data)
	return sum[:]
}

func fileExists(path string) (bool, error) {
	info, err := os.Stat(path)
	if os.IsNotExist(err) {
		return false, nil
	}
	if err != nil {
		return false, fmt.Errorf("stat %s: %w", path, err)
	}
	return info.Mode().IsRegular(), nil
}

func fatal(format string, a ...any) {
	fmt.Fprintf(os.Stderr, "pluginmanifest: "+format+"\n", a...)
	os.Exit(1)
}
