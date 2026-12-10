package main

import (
	"os"
	"path/filepath"
	"testing"
)

// A `.zst` beside an artifact becomes its compressed copy, with the checksum of
// the compressed bytes; an artifact without one stays plain; and the `.zst`
// file is never mistaken for an artifact of its own.
func TestScanListsCompressedCopies(t *testing.T) {
	dir := t.TempDir()
	write := func(name, body string) {
		if err := os.WriteFile(filepath.Join(dir, name), []byte(body), 0o644); err != nil {
			t.Fatal(err)
		}
	}
	write("heph-go-plugin_linux_amd64.so", "linux")
	write("heph-go-plugin_linux_amd64.so.zst", "linux-zst")
	write("heph-go-plugin_darwin_arm64.dylib", "darwin")

	arts := scan(dir, "heph-go-plugin", "https://x/v1/")
	if len(arts) != 2 {
		t.Fatalf("want 2 artifacts, got %+v", arts)
	}

	darwin, linux := arts[0], arts[1]
	if darwin.OS != "darwin" || len(darwin.Compressed) != 0 {
		t.Errorf("darwin has no .zst, want it plain: %+v", darwin)
	}
	if linux.URL != "https://x/v1/heph-go-plugin_linux_amd64.so" {
		t.Errorf("linux url: %s", linux.URL)
	}
	want := compressed{
		Encoding: "zstd",
		URL:      "https://x/v1/heph-go-plugin_linux_amd64.so.zst",
		Checksum: checksumFile(filepath.Join(dir, "heph-go-plugin_linux_amd64.so.zst")),
	}
	if len(linux.Compressed) != 1 || linux.Compressed[0] != want {
		t.Errorf("linux compressed: got %+v, want [%+v]", linux.Compressed, want)
	}
	if linux.Compressed[0].Checksum == linux.Checksum {
		t.Errorf("the compressed checksum must be of the compressed bytes")
	}
}
