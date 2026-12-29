// pluginmanifest writes a native heph plugin's manifest (`manifest: 1`), so
// neither the CI workflow nor the devenv install scripts hand-roll JSON.
//
// It runs neither heph nor the plugin. What the manifest promises comes from
// the sources that the library is built from:
//
//   - `entries`, each naming the `lib` asset, are the `kinds` in the plugin
//     crate's heph-plugin.json;
//   - `requires.protocol` is the lowest and the highest number that the library
//     speaks: 1 (or the crate's `min_protocol`), and the last one in the
//     protocol's ledger;
//   - `requires.needs` is the crate's `needs`, left out if there are none;
//   - `description` is the crate's, left out if it has none.
//
// Every plugin crate has a test (`plugin_testkit::release_manifest`) that runs
// this tool and holds the manifest to what the plugin itself says and creates.
//
// Two modes:
//
//	# A release: every `<prefix>_<os>_<arch>.{so,dylib}` in a dir becomes one
//	# `lib` variant, its url relative (the files are published beside the
//	# manifest). A `.zst` beside a library is published too, and the variant
//	# names it (`encoding: zstd`); without one the variant is the plain file.
//	go run . -crate ../../crates/plugin-go-cdylib -name go -version "$V" \
//	    -from-dir dist -prefix heph-go-plugin -out dist/heph-go-plugin.json
//
//	# A local install (devenv install-<name>-plugin): one `local` variant for
//	# this machine, the library beside the manifest, used in place. Only a
//	# `path:` entry in .hephconfig may name such a manifest.
//	go run . -crate ../../crates/plugin-go-cdylib -name go \
//	    -local heph-go-plugin.dylib -out ~/.heph/plugins/go/heph-go-plugin.json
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
	"io"
	"os"
	"path/filepath"
	"runtime"
	"sort"
	"strconv"
	"strings"
)

// libAsset is the asset every entry names: the library.
const libAsset = "lib"

// zstdSuffix is the suffix CI gives the zstd-compressed copy of a library.
const zstdSuffix = ".zst"

// declarationFile is what a plugin's crate says of the plugin, beside its
// Cargo.toml. JSON rather than Cargo metadata: Go reads it without a module.
const declarationFile = "heph-plugin.json"

type host struct {
	Name     string   `json:"name"`
	Requires requires `json:"requires"`
}

// requires is written as heph writes it: the keys in this order.
type requires struct {
	Needs    []string  `json:"needs,omitempty"`
	Protocol [2]uint32 `json:"protocol"`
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
	Manifest    int                  `json:"manifest"`
	Name        string               `json:"name"`
	Version     string               `json:"version"`
	Description string               `json:"description,omitempty"`
	Host        host                 `json:"host"`
	Entries     map[string]string    `json:"entries"`
	Assets      map[string][]variant `json:"assets"`
}

// declaration is a crate's heph-plugin.json.
type declaration struct {
	// Description is one line that says what the plugin is.
	Description string `json:"description"`
	// Kinds are the component kinds that the plugin creates, as a manifest's
	// `entries` name them.
	Kinds []string `json:"kinds"`
	// MinProtocol is for a plugin that needs more than the first protocol.
	MinProtocol uint32 `json:"min_protocol"`
	// Needs are the features of heph's in the crate's `PluginDef::needs`.
	Needs []string `json:"needs"`
}

// readDeclaration reads what the plugin crate in dir says of its plugin.
func readDeclaration(dir string) (declaration, error) {
	d := declaration{MinProtocol: 1}
	path := filepath.Join(dir, declarationFile)
	b, err := os.ReadFile(path)
	if err != nil {
		return d, fmt.Errorf("reading what the plugin has: %w", err)
	}
	dec := json.NewDecoder(bytes.NewReader(b))
	dec.DisallowUnknownFields()
	if err := dec.Decode(&d); err != nil {
		return d, fmt.Errorf("reading %s: %w", path, err)
	}
	if _, err := dec.Token(); err != io.EOF {
		return d, fmt.Errorf("reading %s: there is more after the object", path)
	}
	if len(d.Kinds) == 0 {
		return d, fmt.Errorf("%s: no kinds, and a manifest needs at least one entry", path)
	}
	if d.MinProtocol == 0 {
		return d, fmt.Errorf("%s: min_protocol is 0, and the first protocol is 1", path)
	}
	sort.Strings(d.Needs)
	return d, nil
}

// lastProtocol is the number that the last line of the ledger at path begins
// with: the highest one that a library built beside it speaks.
func lastProtocol(path string) (uint32, error) {
	b, err := os.ReadFile(path)
	if err != nil {
		return 0, fmt.Errorf("reading the protocol's ledger: %w", err)
	}
	lines := strings.Split(strings.TrimSuffix(string(b), "\n"), "\n")
	last := lines[len(lines)-1]
	number, _, _ := strings.Cut(last, " ")
	n, err := strconv.ParseUint(number, 10, 32)
	if err != nil || n == 0 {
		return 0, fmt.Errorf("%s: the last line begins with no protocol number: %q", path, last)
	}
	return uint32(n), nil
}

type config struct {
	crate   string
	ledger  string
	name    string
	version string
	fromDir string
	prefix  string
	local   string
	out     string
}

func main() {
	var c config
	flag.StringVar(&c.crate, "crate", "", "the plugin's crate, whose "+declarationFile+" says what the plugin has (required)")
	flag.StringVar(&c.ledger, "ledger", "../../crates/plugin-abi/protocol/ledger.txt", "the ledger of the protocol that the library is built with")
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
	if c.crate == "" {
		return nil, errors.New("missing -crate: the manifest's requires and entries are read from its " + declarationFile)
	}
	d, err := readDeclaration(c.crate)
	if err != nil {
		return nil, err
	}
	last, err := lastProtocol(c.ledger)
	if err != nil {
		return nil, err
	}
	if d.MinProtocol > last {
		return nil, fmt.Errorf("%s needs protocol %d, and the last one in %s is %d", c.crate, d.MinProtocol, c.ledger, last)
	}

	var lib []variant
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
		path := filepath.Join(filepath.Dir(c.out), c.local)
		if exists, err := fileExists(path); err != nil {
			return nil, err
		} else if !exists {
			return nil, fmt.Errorf("no library %s", path)
		}
		lib = []variant{{OS: runtime.GOOS, Arch: runtime.GOARCH, Local: c.local}}
	case c.fromDir != "":
		if c.prefix == "" {
			return nil, fmt.Errorf("-from-dir requires -prefix")
		}
		lib, err = scan(c.fromDir, c.prefix)
		if err != nil {
			return nil, err
		}
	default:
		return nil, fmt.Errorf("need -local or -from-dir")
	}

	entries := make(map[string]string, len(d.Kinds))
	for _, k := range d.Kinds {
		entries[k] = libAsset
	}

	m := manifest{
		Manifest:    1,
		Name:        c.name,
		Version:     c.version,
		Description: d.Description,
		Host: host{Name: "core.native", Requires: requires{
			Needs:    d.Needs,
			Protocol: [2]uint32{d.MinProtocol, last},
		}},
		Entries: entries,
		Assets:  map[string][]variant{libAsset: lib},
	}
	b, err := json.MarshalIndent(m, "", "  ")
	if err != nil {
		return nil, fmt.Errorf("marshal: %w", err)
	}
	return append(b, '\n'), nil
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
// platform, sorted by platform, each url relative to the manifest.
func scan(dir, prefix string) ([]variant, error) {
	des, err := os.ReadDir(dir)
	if err != nil {
		return nil, fmt.Errorf("read dir %s: %w", dir, err)
	}
	pre := prefix + "_"
	var lib []variant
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
			return nil, err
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
			return nil, err
		}
		lib = append(lib, v)
	}
	if len(lib) == 0 {
		return nil, fmt.Errorf("no %s_<os>_<arch>.{so,dylib} libraries in %s", prefix, dir)
	}
	sort.Slice(lib, func(i, j int) bool {
		return lib[i].OS+"/"+lib[i].Arch < lib[j].OS+"/"+lib[j].Arch
	})
	return lib, nil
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
