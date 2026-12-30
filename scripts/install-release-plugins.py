#!/usr/bin/env python3
"""Install every plugin published in a heph release into the user-global plugin dir.

The `install-<name>-plugin` devenv scripts build a cdylib from *this tree* and
write a manifest whose artifact is a sibling file on disk. That is the right
thing while developing a plugin, and the wrong thing for an installed `heph`,
which does without whatever of this tree it does not know yet, or refuses the
plugin if that is a must (docs/PLUGIN_PROTOCOL.md).

This script takes the other route — it installs the manifests published
*alongside the binary that is running*, so host and plugins always come from one
build. A released `manifest: 1` names its assets by urls *relative to the
manifest* (`plugin-go-lib_darwin_arm64.zst`), each with a checksum.
Installed for a `path:` entry, those resolve beside the installed manifest on
disk, so the variant this host selects is downloaded there too, verified against
its checksum. So is every other asset, such as the go plugin's `heph-govet`
(`plugin-go-govet_darwin_arm64.tar.zst`), which a `url:` entry would only
download once something lints. heph checks each again and copies it into its
plugin store when it first needs it; the files are never used in place.

Which plugins get installed is not a list kept here — it is whatever the release
actually published (`plugin-<name>.json` assets), so a new plugin needs no
change to this script.

Usage:
    install-release-plugins [--version VER] [--dest DIR] [--bin HEPH] [--dry-run]

The version defaults to what `heph version` reports; `--bin` picks a different
binary to ask, and `--version` skips asking entirely. Set GITHUB_TOKEN (or
GH_TOKEN) to lift the unauthenticated GitHub API rate limit.
"""

import argparse
import hashlib
import json
import os
import platform
import re
import subprocess
import sys
import typing
import urllib.error
import urllib.parse
import urllib.request

REPO = "hephbuild/heph-artifacts-v1"
API = f"https://api.github.com/repos/{REPO}/releases/tags/"
# `plugin-<name>.json` — the `.sha256` sidecar is fetched by name, not matched.
MANIFEST_RE = re.compile(r"^plugin-([a-z_][a-z0-9_]*)\.json$")


def die(msg: str, *hints: str) -> typing.NoReturn:
    print(f"error: {msg}", file=sys.stderr)
    for hint in hints:
        print(f"  hint: {hint}", file=sys.stderr)
    sys.exit(1)


def heph_version(binary: str) -> str:
    """Ask a heph binary what release it is."""
    try:
        out = subprocess.run(
            [binary, "version"], capture_output=True, text=True, check=True
        ).stdout.strip()
    except FileNotFoundError:
        die(
            f"`{binary}` not found on PATH",
            "pass --bin to name the binary, or --version to skip asking it",
        )
    except subprocess.CalledProcessError as e:
        die(f"`{binary} version` failed: {e.stderr.strip() or e}")
    if not out:
        die(f"`{binary} version` printed nothing")
    return out


def check_version(version: str, binary: str) -> None:
    """Reject a version that no release can exist for.

    A source build reports `v0.0.0-dev`. Installing release plugins for it would
    404 here, and the plugins of some *other* release may need what this build
    does not have. Either way the answer is to build the plugins from the same
    tree instead.
    """
    if version.startswith("v0.0.0"):
        die(
            f"`{binary}` is a local build ({version}), not a release",
            "its plugins must come from the same tree: run install-go-plugin / "
            "install-devenv-plugin / install-oci-plugin / install-gh-plugin / "
            "install-aws-plugin / install-gcp-plugin / install-k8s-plugin / "
            "install-azure-plugin",
            "or install a released binary first, then re-run this",
        )


def fetch(url: str, accept: str | None = None) -> bytes:
    req = urllib.request.Request(url)
    if accept:
        req.add_header("Accept", accept)
    token = os.environ.get("GITHUB_TOKEN") or os.environ.get("GH_TOKEN")
    if token:
        req.add_header("Authorization", f"Bearer {token}")
    try:
        with urllib.request.urlopen(req) as resp:
            return resp.read()
    except urllib.error.HTTPError as e:
        if e.code == 404:
            die(f"not found: {url}")
        if e.code in (403, 429):
            die(
                f"GitHub refused the request ({e.code}): {url}",
                "set GITHUB_TOKEN or GH_TOKEN to lift the anonymous rate limit",
            )
        die(f"GET {url} failed: {e}")
    except urllib.error.URLError as e:
        die(f"GET {url} failed: {e.reason}")


def release_assets(version: str) -> dict[str, str]:
    """Map asset name -> download URL for one release tag."""
    # The tag carries `+` and `.` (`v1.0.0-alpha-build.391.1625+g0a03fc79`); both
    # are legal in a path segment, but `+` must not be left for a query parser.
    url = API + urllib.parse.quote(version, safe="")
    body = json.loads(fetch(url, accept="application/vnd.github+json"))
    return {a["name"]: a["browser_download_url"] for a in body.get("assets", [])}


def host_platform() -> tuple[str, str]:
    """This host's `os`/`arch`, in the manifest's (Go's) spelling."""
    system = platform.system()
    os_name = {"Darwin": "darwin", "Linux": "linux"}.get(system)
    machine = platform.machine().lower()
    arch = {"arm64": "arm64", "aarch64": "arm64", "x86_64": "amd64", "amd64": "amd64"}.get(
        machine
    )
    if os_name is None or arch is None:
        die(f"no heph release supports this host ({system}/{machine})")
    return os_name, arch


def select_variant(variants: list[dict], host: tuple[str, str]) -> dict | None:
    """The variant heph selects on `host`: this platform's, else the platform-less one."""
    for v in variants:
        if (v.get("os"), v.get("arch")) == host:
            return v
    for v in variants:
        if "os" not in v and "arch" not in v:
            return v
    return None


def local_downloads(
    manifest_name: str, manifest: bytes, manifest_url: str, host: tuple[str, str]
) -> list[tuple[str, str, str]]:
    """(file name, download url, checksum) of every asset this host selects
    whose url is relative to the manifest: the files a `path:` install needs
    beside it. An absolute url is left to heph, which fetches it on load."""
    try:
        doc = json.loads(manifest)
    except json.JSONDecodeError as e:
        die(f"{manifest_name}: not JSON: {e}")
    if doc.get("manifest") != 1:
        die(
            f"{manifest_name}: `manifest: {doc.get('manifest')}` is not one this script knows",
            "update this checkout, or install with a `url:` entry instead",
        )
    out = []
    for asset, variants in sorted(doc.get("assets", {}).items()):
        v = select_variant(variants, host)
        if v is None or ":" in v.get("url", ":"):
            continue
        rel = v["url"]
        # Released manifests name a sibling file. Anything else would land
        # outside the plugin's directory here.
        if "/" in rel or rel in (".", ".."):
            die(f"{manifest_name}: asset {asset!r} url {rel!r} is not a file beside the manifest")
        checksum = v.get("checksum", "")
        if not checksum.startswith("sha256:"):
            die(f"{manifest_name}: asset {asset!r} has no sha256 checksum")
        out.append((rel, urllib.parse.urljoin(manifest_url, rel), checksum))
    return out


def write_file(path: str, data: bytes) -> None:
    # Write-then-rename: a half-written file is a load failure, and this may be
    # overwriting the files of a plugin another process is loading.
    tmp = path + ".new"
    with open(tmp, "wb") as fh:
        fh.write(data)
    os.replace(tmp, path)


def install_one(
    name: str, assets: dict[str, str], dest: str, dry_run: bool, host: tuple[str, str]
) -> str:
    manifest_name = f"plugin-{name}.json"
    sidecar_name = manifest_name + ".sha256"
    manifest = fetch(assets[manifest_name])
    digest = "sha256:" + hashlib.sha256(manifest).hexdigest()

    # The sidecar is the manifest's own checksum — the value a workspace pins as
    # `plugins[].checksum`. Verify it here so a truncated download is caught now
    # rather than as an unexplained load failure later.
    if sidecar_name in assets:
        want = fetch(assets[sidecar_name]).decode().strip()
        if want != digest:
            die(
                f"{manifest_name}: checksum mismatch",
                f"published {want}, downloaded {digest}",
            )
    else:
        want = digest

    downloads = local_downloads(manifest_name, manifest, assets[manifest_name], host)
    plugin_dir = os.path.join(dest, name)
    if dry_run:
        for fname, _, _ in downloads:
            print(f"  would download {os.path.join(plugin_dir, fname)}")
        return plugin_dir

    # Every download is verified before anything is written, so a bad asset
    # leaves the previous install whole.
    files = []
    for fname, url, checksum in downloads:
        data = fetch(url)
        got = "sha256:" + hashlib.sha256(data).hexdigest()
        if got != checksum:
            die(f"{fname}: checksum mismatch", f"the manifest says {checksum}, downloaded {got}")
        files.append((fname, data))

    os.makedirs(plugin_dir, exist_ok=True)
    # The manifest goes after the files it names, and the old files go after
    # it: at every point, the manifest on disk names files that are there.
    for fname, data in [*files, (sidecar_name, want.encode() + b"\n"), (manifest_name, manifest)]:
        write_file(os.path.join(plugin_dir, fname), data)

    keep = {manifest_name, sidecar_name} | {fname for fname, _ in files}
    for f in sorted(os.listdir(plugin_dir)):
        if f in keep:
            continue
        path = os.path.join(plugin_dir, f)
        if f in (f"heph-{name}-plugin.json", f"heph-{name}-plugin.json.sha256"):
            # The manifest's name in older releases and dev installs.
            os.remove(path)
            if f.endswith(".json"):
                print(f"  note: {f} is now {manifest_name}; change the path: in your .hephconfig")
        elif f.startswith((f"plugin-{name}-", f"heph-{name}-plugin_")) and f.endswith(".zst"):
            # A previous release's download, written by this script.
            os.remove(path)
        elif f.endswith((".so", ".dylib")):
            # A dev install's cdylib, which a `local` manifest named. The new
            # manifest does not, so it is dead weight; say so rather than
            # deleting someone's build artifact.
            print(f"  note: {path} is now unused (built locally)")
    return plugin_dir


def main() -> None:
    ap = argparse.ArgumentParser(
        prog="install-release-plugins",
        description="Install every plugin published in a heph release.",
    )
    ap.add_argument(
        "--bin",
        default=os.environ.get("HEPH_BIN", "heph"),
        help="binary to ask for the version (default: $HEPH_BIN, else `heph`)",
    )
    ap.add_argument("--version", help="release tag to install from (default: `<bin> version`)")
    ap.add_argument(
        "--dest",
        default=os.path.join(os.path.expanduser("~"), ".heph", "plugins"),
        help="plugin root to install into (default: ~/.heph/plugins)",
    )
    ap.add_argument("--dry-run", action="store_true", help="print what would be installed")
    args = ap.parse_args()

    version = args.version
    if version is None:
        version = heph_version(args.bin)
        check_version(version, args.bin)
        print(f"{args.bin} reports {version}")

    assets = release_assets(version)
    names = sorted(
        {m.group(1) for m in (MANIFEST_RE.match(a) for a in assets) if m}
    )
    # A release named them so before heph's plugin protocol.
    if not names and any(re.fullmatch(r"heph-.*-plugin\.json", a) for a in assets):
        die(
            f"the plugins of release {version} were built before heph's plugin protocol, and heph "
            "refuses them now: upgrade heph, or give a newer release with --version"
        )
    if not names:
        die(
            f"release {version} publishes no plugin manifests",
            f"assets found: {', '.join(sorted(assets)) or '(none)'}",
        )

    host = host_platform()
    for name in names:
        where = install_one(name, assets, args.dest, args.dry_run, host)
        verb = "would install" if args.dry_run else "installed"
        print(f"  {verb} {name:<8} -> {where}")

    if not args.dry_run:
        print(
            f"{len(names)} plugin(s) from {version}. heph copies each into its plugin "
            "store on first load — `heph tool resolve-plugins` does it now."
        )


if __name__ == "__main__":
    main()
