//! A workspace that pins plugins released before heph's plugin protocol: what
//! the built `heph` binary tells its user, and how the user replaces them.

use std::collections::{BTreeSet, HashMap};
use std::io::{BufRead as _, BufReader, Write as _};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use serde_json::{Value, json};

/// A manifest heph released before the protocol, `go`'s.
const RELEASED: &str = include_str!(
    "../../crates/engine/src/engine/plugin_load/manifest/testdata/released_before_protocol.json"
);

/// [`RELEASED`] as the plugin `name`'s.
fn released(name: &str) -> String {
    let named = RELEASED.replacen("\"name\": \"go\"", &format!("\"name\": \"{name}\""), 1);
    assert_ne!(named, RELEASED);
    named
}

const VERSION: &str = "v1.0.0-alpha-build.675.4635+g0a5ff686";

const FUNCTIONS: &str =
    "def app(name):\n    target(name = name, driver = \"textfile\", text = name)\n";

fn sum(bytes: &[u8]) -> String {
    use sha2::Digest as _;
    format!("sha256:{}", hex::encode(sha2::Sha256::digest(bytes)))
}

/// Serves `files` by path for the rest of the process; returns `http://<addr>`.
fn serve(files: HashMap<String, Vec<u8>>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let base = format!("http://{}", listener.local_addr().expect("addr"));
    std::thread::spawn(move || {
        for sock in listener.incoming() {
            let mut sock = sock.expect("accept");
            let mut lines = BufReader::new(sock.try_clone().expect("clone")).lines();
            let request = lines.next().expect("a request").expect("read");
            while lines.next().is_some_and(|l| l.is_ok_and(|l| !l.is_empty())) {}
            let path = request.split(' ').nth(1).unwrap_or_default();
            let (status, body) = match files.get(path) {
                Some(body) => ("200 OK", body.as_slice()),
                None => ("404 Not Found", &[][..]),
            };
            let head = format!(
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            // A client that went away is its own test's failure.
            drop(sock.write_all(&[head.as_bytes(), body].concat()));
        }
    });
    base
}

/// `path` of each file published: an old release of `gcp` and `azure`, a new
/// one of each and of `node` under `/v2`, and new ones of `gcp` that cannot be
/// installed.
fn published() -> HashMap<String, Vec<u8>> {
    let mut tar = tar::Builder::new(Vec::new());
    let mut header = tar::Header::new_gnu();
    header.set_size(FUNCTIONS.len() as u64);
    header.set_mode(0o644);
    tar.append_data(&mut header, "functions.star", FUNCTIONS.as_bytes())
        .expect("tar");
    let src = tar.into_inner().expect("tar");
    let manifest = |name: &str, requires: u32, checksum: &str| {
        json!({
            "manifest": 1, "name": name, "version": "2.0.0",
            "host": {"name": "buildfile.starlark", "requires": requires},
            "entries": {"functions": "src/functions.star"},
            "assets": {"src": [{"url": "src.tar", "encoding": "tar", "checksum": checksum}]},
        })
        .to_string()
        .into_bytes()
    };
    let checksum = sum(&src);
    [
        ("/gcp-plugin.json", released("gcp").into_bytes()),
        ("/azure-plugin.json", released("azure").into_bytes()),
        ("/v2/gcp-plugin.json", manifest("gcp", 1, &checksum)),
        ("/v2/azure-plugin.json", manifest("azure", 1, &checksum)),
        ("/v2/node-plugin.json", manifest("node", 1, &checksum)),
        ("/v2/too-new.json", manifest("gcp", 99, &checksum)),
        ("/v2/bad-checksum.json", manifest("gcp", 1, "sha256:12")),
        ("/v2/no-manifest.json", b"<html>".to_vec()),
        ("/v2/src.tar", src),
    ]
    .into_iter()
    .map(|(path, body)| (path.to_owned(), body))
    .collect()
}

/// A workspace with the good plugin `node`, by path, between `gcp` and
/// `azure`, by url. The profile `ci` has `azure` again, with other options.
struct Ws {
    dir: tempfile::TempDir,
    base: String,
    files: HashMap<String, Vec<u8>>,
}

impl Ws {
    /// Pinned at the old releases.
    fn new() -> Self {
        let files = published();
        let ws = Self {
            dir: tempfile::tempdir().expect("tempdir"),
            base: serve(files.clone()),
            files,
        };
        let node = json!({
            "manifest": 1, "name": "node", "version": "dev",
            "host": {"name": "buildfile.starlark", "requires": 1},
            "entries": {"functions": "src/functions.star"},
            "assets": {"src": [{"local": "src"}]},
        });
        ws.write(".hephconfig", &ws.config("", ""));
        ws.write("ci.hephconfig", &ws.ci_config(""));
        ws.write("node/plugin.json", &node.to_string());
        ws.write("node/src/functions.star", FUNCTIONS);
        ws.write("BUILD", "heph.node.app(name = \"a\")\n");
        ws
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base)
    }

    /// The url and the checksum of `name`'s release under `/v2`, or the old one.
    fn pin(&self, release: &str, name: &str) -> (String, String) {
        let path = format!("{release}/{name}-plugin.json");
        (self.url(&path), sum(&self.files[&path]))
    }

    /// `.hephconfig` with these releases. Its comments have the old urls.
    fn config(&self, gcp: &str, azure: &str) -> String {
        let old = self.url("/gcp-plugin.json");
        let ((gcp, gcp_sum), (azure, azure_sum)) = (self.pin(gcp, "gcp"), self.pin(azure, "azure"));
        format!(
            "# {old}\nplugins:\n  - builtin: buildfile\n  - builtin: bash\n  \
             - url: {gcp} # not {old}\n    \
             checksum: {gcp_sum}\n    # of the tests\n    options:\n      project: mine\n  \
             - path: node/plugin.json\n  - checksum: \"{azure_sum}\"\n    url: '{azure}'\n\n\
             telemetry:\n  enabled: false\n"
        )
    }

    fn ci_config(&self, azure: &str) -> String {
        let (url, sum) = self.pin(azure, "azure");
        format!("plugins:\n- {{url: \"{url}\", checksum: {sum}, options: {{cloud: eu}}}} # ci\n")
    }

    fn root(&self) -> PathBuf {
        self.dir.path().join("ws")
    }

    fn write(&self, path: &str, text: &str) {
        let path = self.root().join(path);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        std::fs::write(path, text).expect("write");
    }

    /// The two config files as they are.
    fn configs(&self) -> [String; 2] {
        [".hephconfig", "ci.hephconfig"]
            .map(|file| std::fs::read_to_string(self.root().join(file)).expect("read"))
    }

    fn heph(&self, args: &[&str]) -> Output {
        self.heph_as("", args)
    }

    fn heph_as(&self, profiles: &str, args: &[&str]) -> Output {
        // Canonical, as heph shows it.
        let root = self.root().canonicalize().expect("canonicalize");
        Command::new(env!("CARGO_BIN_EXE_heph"))
            .args(args)
            .current_dir(&root)
            .env("HOME", self.dir.path().join("home"))
            .env("HEPH_CWD", &root)
            .env("HEPH_PROFILES", profiles)
            .env("HEPH_NO_SELF_UPDATE", "1")
            .env("HEPH_DISABLE_TELEMETRY", "1")
            .env("HEPH_ADDED_CAS", "off")
            .env("HEPH_NO_SESSION", "1")
            .stdin(Stdio::null())
            .output()
            .expect("run heph")
    }

    /// What heph says of the old plugin `name`, pinned in `files`.
    fn refusal(&self, name: &str, files: &str) -> String {
        format!(
            "plugin \"{name}\" {VERSION} (manifest {}/{name}-plugin.json) was built before heph's \
             plugin protocol. Replace its entry in {files}: heph tool plugin add <url of a \
             release made for this heph>",
            self.base
        )
    }

    /// `out` failed, naming every one of `refusals` once.
    fn assert_refused(&self, out: &Output, refusals: &[(&str, &str)]) {
        let said = text(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{said}");
        for (name, files) in refusals {
            let refusal = self.refusal(name, files);
            assert_eq!(said.matches(&refusal).count(), 1, "{refusal}\n{said}");
        }
        let all = said
            .matches("was built before heph's plugin protocol")
            .count();
        assert_eq!(all, refusals.len(), "{said}");
    }

    /// The last line of `add`, which replaced the entry of `name` in `files`.
    fn replaced(&self, name: &str, files: &[&str]) -> String {
        let root = self.root().canonicalize().expect("canonicalize");
        let files: Vec<String> = (files.iter())
            .map(|file| root.join(file).display().to_string())
            .collect();
        let (url, checksum) = self.pin("/v2", name);
        format!(
            "replaced in {}: url {url}, checksum {checksum}\n",
            files.join(" and ")
        )
    }
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// All that a command said.
fn text_of(out: &Output) -> String {
    text(&out.stdout) + &text(&out.stderr)
}

/// The stdout of a command that succeeded.
fn stdout(out: &Output) -> String {
    assert!(out.status.success(), "{}", text(&out.stderr));
    text(&out.stdout)
}

/// Every file under `dir`.
fn files_under(dir: &Path) -> BTreeSet<PathBuf> {
    let mut files = BTreeSet::new();
    for entry in std::fs::read_dir(dir).expect("read_dir") {
        let path = entry.expect("entry").path();
        match path.is_dir() {
            true => files.extend(files_under(&path)),
            false => drop(files.insert(path)),
        }
    }
    files
}

#[test]
fn list_has_a_row_for_each_old_plugin_beside_the_good_ones() {
    let ws = Ws::new();
    let listed: Value =
        serde_json::from_str(&stdout(&ws.heph(&["tool", "plugin", "list", "--json"])))
            .expect("json");
    let rows = listed.as_array().expect("rows");
    let names: Vec<&str> = rows.iter().filter_map(|r| r["name"].as_str()).collect();
    assert!(names.is_sorted(), "{names:?}");
    let row = |name: &str| rows.iter().find(|r| r["name"] == name).expect("a row");
    for name in ["azure", "gcp"] {
        let row = row(name);
        assert_eq!(row["version"], VERSION);
        assert_eq!(
            row["manifest"],
            format!("{}/{name}-plugin.json", ws.base).as_str()
        );
        assert_eq!(
            row["refused"],
            json!({"reason": "built_before_protocol", "feature": null, "upgrade": "plugin",
                   "message": ws.refusal(name, ".hephconfig")})
        );
        assert_eq!(row["drivers"], json!([]));
        assert_eq!(row["status"], "refused");
    }
    assert_eq!(row("node")["status"], "ok");
    // Its host has no protocol number to agree on with it.
    let host = &row("node")["runs_on"][0];
    assert_eq!(host["name"], "buildfile.starlark");
    assert_eq!(host["protocol"], Value::Null);
    assert_eq!(row("node")["functions"], json!(["heph.node.app"]));
    assert_eq!(row("node")["refused"], Value::Null);

    let shown = stdout(&ws.heph(&["tool", "plugin", "list"]));
    for name in ["azure", "gcp"] {
        let manifest = format!("{}/{name}-plugin.json", ws.base);
        let want = format!(
            "{name}  {VERSION}\n  manifest   {manifest}\n  refused    {}\n",
            ws.refusal(name, ".hephconfig")
        );
        assert!(shown.contains(&want), "{shown}");
    }
    assert!(shown.contains("  function   heph.node.app"), "{shown}");
}

/// Nobody answers at the url, and there is no file at the path. `list` says so
/// for each, beside the good plugin, and leaves out the secret part of the url.
#[test]
fn list_has_a_row_for_each_plugin_whose_manifest_cannot_be_read() {
    let ws = Ws::new();
    // Bound and released again, so nobody listens there.
    let port = TcpListener::bind("127.0.0.1:0").expect("bind");
    let host = port.local_addr().expect("addr");
    drop(port);
    let url = format!("http://{host}/gone-plugin.json");
    let config = format!(
        "plugins:\n  - builtin: buildfile\n  - url: http://me:hunter2@{host}/gone-plugin.json?token=s3cret\n    \
         checksum: {}\n  - path: missing/plugin.json\n  - path: node/plugin.json\n\
         telemetry:\n  enabled: false\n",
        sum(b"")
    );
    ws.write(".hephconfig", &config);

    let json = ws.heph(&["tool", "plugin", "list", "--json"]);
    let listed: Value = serde_json::from_str(&stdout(&json)).expect("json");
    let rows = listed.as_array().expect("rows");
    let row = |name: &str| rows.iter().find(|r| r["name"] == name).expect("a row");
    let mut errors = Vec::new();
    for (manifest, why) in [
        (url.as_str(), "gone-plugin.json"),
        ("missing/plugin.json", "No such file or directory"),
    ] {
        let row = row(manifest);
        assert_eq!(row["status"], "failed", "{row}");
        assert_eq!(row["manifest"], manifest);
        assert_eq!([&row["version"], &row["refused"]], [&Value::Null; 2]);
        assert_eq!(row["drivers"], json!([]));
        // The same object as in `plugin check`.
        let error = row["error"]["message"].as_str().expect("why");
        assert_eq!(
            row["error"],
            json!({"at": null, "module": null, "missing_host": null, "message": error})
        );
        assert!(error.contains(why) && !error.contains('\n'), "{error}");
        errors.push((manifest, error));
    }
    let node = row("node");
    assert_eq!(
        [&node["status"], &node["error"]],
        [&json!("ok"), &Value::Null]
    );
    assert_eq!(node["functions"], json!(["heph.node.app"]));

    let text = ws.heph(&["tool", "plugin", "list"]);
    let shown = stdout(&text);
    for (manifest, error) in errors {
        let want = format!("{manifest}  (manifest not read)\n  failed     {error}\n");
        assert!(shown.contains(&want), "{shown}");
    }
    assert!(shown.contains("  function   heph.node.app"), "{shown}");
    for out in [&json, &text] {
        let said = text_of(out);
        for secret in ["hunter2", "s3cret"] {
            assert!(!said.contains(secret), "{said}");
        }
    }

    // Any other command still fails with all of them.
    let run = ws.heph(&["run", "//:a"]);
    let said = text_of(&run);
    assert!(!run.status.success(), "{said}");
    assert!(said.contains("gone-plugin.json"), "{said}");
    assert!(said.contains("missing/plugin.json"), "{said}");
}

/// A plugin by path whose host comes from an old plugin is refused for that
/// reason, and `add` can still replace the old plugin.
#[test]
fn a_plugin_on_an_old_plugins_host_is_told_so_and_add_works() {
    let ws = Ws::new();
    let guest = json!({
        "manifest": 1, "name": "guest", "version": "dev",
        "host": {"name": "gcp.module", "requires": 1},
        "entries": {"functions": "src/functions.star"},
        "assets": {"src": [{"local": "src"}]},
    });
    ws.write("guest/plugin.json", &guest.to_string());
    ws.write("guest/src/functions.star", FUNCTIONS);
    let entry = "  - path: guest/plugin.json\n  - path: node/plugin.json\n";
    let with_guest = |config: String| config.replace("  - path: node/plugin.json\n", entry);
    ws.write(".hephconfig", &with_guest(ws.config("", "/v2")));

    let listed: Value =
        serde_json::from_str(&stdout(&ws.heph(&["tool", "plugin", "list", "--json"])))
            .expect("json");
    let rows = listed.as_array().expect("rows");
    let refused = |name: &str| {
        let row = rows.iter().find(|r| r["name"] == name).expect("a row");
        &row["refused"]
    };
    assert_eq!(refused("gcp")["reason"], "built_before_protocol");
    assert_eq!(refused("guest")["reason"], "host_refused");
    let message = refused("guest")["message"].as_str().expect("a message");
    let says = "runs on host \"gcp.module\", whose plugin \"gcp\" is not loaded. Nothing is \
                known to be wrong with \"guest\" itself: fix \"gcp\" first.";
    assert!(message.ends_with(says), "{message}");
    assert_eq!(refused("node"), &Value::Null);

    let said = stdout(&ws.heph(&["tool", "plugin", "add", &ws.url("/v2/gcp-plugin.json")]));
    assert!(
        said.ends_with(&ws.replaced("gcp", &[".hephconfig"])),
        "{said}"
    );
    assert_eq!(ws.configs()[0], with_guest(ws.config("/v2", "/v2")));
}

/// `check` takes the name of a configured plugin. Then the user follows the
/// text of the refusal: one `add` per plugin replaces its entry in every file
/// that has it, and everything else in those files stays.
#[test]
fn check_takes_a_configured_plugin_by_name() {
    let ws = Ws::new();
    // Not the directory of that name, which is empty here.
    std::fs::create_dir(ws.root().join("gcp")).expect("mkdir");
    let old = ws.heph(&["tool", "plugin", "check", "gcp", "--json"]);
    ws.assert_refused(&old, &[("gcp", ".hephconfig")]);
    let row: serde_json::Value = serde_json::from_slice(&old.stdout).expect("json");
    let message = ws.refusal("gcp", ".hephconfig");
    assert_eq!(
        [
            &row["name"],
            &row["version"],
            &row["status"],
            &row["runs_on"]
        ],
        [
            &json!("gcp"),
            &json!(VERSION),
            &json!("refused"),
            &json!([])
        ]
    );
    assert_eq!(
        row["refused"],
        json!({"reason": "built_before_protocol", "feature": null, "upgrade": "plugin",
               "message": message})
    );
    assert_eq!(row["error"]["message"], json!(message));

    let good = ws.heph(&["tool", "plugin", "check", "node"]);
    let said = stdout(&good);
    assert!(
        said.ends_with("loads, and every module evaluates\n"),
        "{said}"
    );

    let path = ws.heph(&["tool", "plugin", "check", "./gcp"]);
    assert_eq!(path.status.code(), Some(1));
    let said = text(&path.stderr);
    assert!(said.contains("holds no plugin manifest"), "{said}");

    let nobody = ws.heph(&["tool", "plugin", "check", "nobody"]);
    assert_eq!(nobody.status.code(), Some(1));
    let said = text(&nobody.stderr);
    assert!(
        said.contains("no plugin with a manifest is called \"nobody\""),
        "{said}"
    );
}

#[test]
fn one_add_per_old_plugin_and_run_works() {
    let ws = Ws::new();
    ws.write(
        "BUILD",
        "heph.gcp.app(name = \"g\")\nheph.azure.app(name = \"z\")\nheph.node.app(name = \"n\")\n",
    );
    let both = ".hephconfig and ci.hephconfig";
    let run = ws.heph_as("ci", &["run", "//:z"]);
    ws.assert_refused(&run, &[("gcp", ".hephconfig"), ("azure", both)]);

    let add = |name| {
        let (url, _) = ws.pin("/v2", name);
        stdout(&ws.heph_as("ci", &["tool", "plugin", "add", &url]))
    };
    let said = add("gcp");
    assert!(
        said.ends_with(&ws.replaced("gcp", &[".hephconfig"])),
        "{said}"
    );
    assert_eq!(ws.configs(), [ws.config("/v2", ""), ws.ci_config("")]);
    let run = ws.heph_as("ci", &["run", "//:z"]);
    ws.assert_refused(&run, &[("azure", both)]);

    let said = add("azure");
    let files = [".hephconfig", "ci.hephconfig"];
    assert!(said.ends_with(&ws.replaced("azure", &files)), "{said}");
    assert_eq!(ws.configs(), [ws.config("/v2", "/v2"), ws.ci_config("/v2")]);
    for target in ["//:g", "//:z", "//:n"] {
        stdout(&ws.heph_as("ci", &["run", target]));
        stdout(&ws.heph(&["run", target]));
    }
}

/// A profile that is not in use keeps the old entry. `add` says so, and the
/// same command under that profile replaces the entry there.
#[test]
fn add_names_the_profile_that_still_has_the_old_release() {
    let ws = Ws::new();
    ws.write(".hephconfig", &ws.config("/v2", ""));
    let (url, _) = ws.pin("/v2", "azure");
    let add = ["tool", "plugin", "add", &url];
    let said = stdout(&ws.heph(&add));
    let want = ws.replaced("azure", &[".hephconfig"])
        + "the profile \"ci\" still has the old entry; run this again with HEPH_PROFILES=ci\n";
    assert!(said.ends_with(&want), "{said}");
    stdout(&ws.heph(&["run", "//:a"]));

    let run = ws.heph_as("ci", &["run", "//:a"]);
    ws.assert_refused(&run, &[("azure", "ci.hephconfig")]);
    let said = stdout(&ws.heph_as("ci", &add));
    assert!(
        said.ends_with(&ws.replaced("azure", &["ci.hephconfig"])),
        "{said}"
    );
    assert_eq!(ws.configs(), [ws.config("/v2", "/v2"), ws.ci_config("/v2")]);
    stdout(&ws.heph_as("ci", &["run", "//:a"]));
}

/// A `.hephconfig` in the form that a heph from before the protocol accepts:
/// the entries of `gcp` and `azure`, at `urls`, have only the checksums in
/// `sums`.
fn without_checksums(urls: [&str; 2], sums: [Option<&str>; 2]) -> String {
    let [gcp_sum, azure_sum] =
        sums.map(|sum| sum.map_or_else(String::new, |sum| format!("    checksum: {sum}\n")));
    let [gcp, azure] = urls;
    format!(
        "# {gcp}\nplugins:\n  - builtin: buildfile\n  - url: {gcp} # mine\n{gcp_sum}    \
         options:\n      project: mine\n\n  - path: node/plugin.json\n  - url: \"{azure}\"\n\
         {azure_sum}\ntelemetry:\n  enabled: false\n"
    )
}

/// The arguments of the command in heph's refusal of the entry for `url`, the
/// only one that `out` has.
fn command_for(out: &Output, url: &str) -> Vec<String> {
    let said = text(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{said}");
    let start = format!("plugins entry {url} has no checksum; run heph ");
    let (_, rest) = said.split_once(&start).expect(&said);
    let (command, rest) = rest.split_once(", or copy").expect(&said);
    assert!(rest.contains("or remove the entry"), "{said}");
    command.split(' ').map(str::to_owned).collect()
}

/// Two entries with no checksum: each build names the command that fixes the
/// next one. `list` works the whole time, and nothing else in the file changes.
#[test]
fn entries_without_checksum_are_mended_one_by_one() {
    let ws = Ws::new();
    let ((gcp, gcp_sum), (azure, azure_sum)) = (ws.pin("/v2", "gcp"), ws.pin("/v2", "azure"));
    let config = |sums| without_checksums([&gcp, &azure], sums);
    ws.write(".hephconfig", &config([None, None]));
    ws.write(
        "BUILD",
        "heph.gcp.app(name = \"g\")\nheph.azure.app(name = \"z\")\n",
    );
    let statuses = || {
        let listed = stdout(&ws.heph(&["tool", "plugin", "list", "--json"]));
        let rows: Vec<Value> = serde_json::from_str(&listed).expect("json");
        let of = |url: &String| {
            let row = rows.iter().find(|r| r["manifest"] == url.as_str());
            let row = row.unwrap_or_else(|| panic!("{url}: {listed}"));
            let says = row["error"].to_string().contains("has no checksum");
            assert_eq!(says, row["status"] == "failed", "{row}");
            row["status"].as_str().expect("a status").to_owned()
        };
        [of(&gcp), of(&azure)]
    };
    let mend = |url: &str| {
        let command = command_for(&ws.heph(&["run", "//:z"]), url);
        assert_eq!(command, ["tool", "plugin", "add", url]);
        let command: Vec<&str> = command.iter().map(String::as_str).collect();
        stdout(&ws.heph(&command))
    };

    assert_eq!(statuses(), ["failed", "failed"]);
    let said = mend(&gcp);
    let want = ws.replaced("gcp", &[".hephconfig"])
        + &format!(
            "plugins entry {azure} still has no checksum; run heph tool plugin add {azure}, or \
             remove the entry\n"
        );
    assert!(said.ends_with(&want), "{said}");
    assert_eq!(ws.configs()[0], config([Some(&gcp_sum), None]));

    assert_eq!(statuses(), ["ok", "failed"]);
    let said = mend(&azure);
    assert!(
        said.ends_with(&ws.replaced("azure", &[".hephconfig"])),
        "{said}"
    );
    assert_eq!(ws.configs()[0], config([Some(&gcp_sum), Some(&azure_sum)]));
    assert_eq!(statuses(), ["ok", "ok"]);
    for target in ["//:g", "//:z"] {
        stdout(&ws.heph(&["run", target]));
    }
}

/// The entry's plugin was built before the protocol. The command in the refusal
/// says so and changes nothing, and `add` of a new release replaces the entry.
#[test]
fn an_entry_without_checksum_of_an_old_plugin_is_replaced() {
    let ws = Ws::new();
    let ((gcp, gcp_sum), (azure, azure_sum)) = (ws.pin("/v2", "gcp"), ws.pin("/v2", "azure"));
    let old = ws.url("/gcp-plugin.json");
    let before = without_checksums([&old, &azure], [None, Some(&azure_sum)]);
    ws.write(".hephconfig", &before);
    let command = command_for(&ws.heph(&["run", "//:a"]), &old);
    let command: Vec<&str> = command.iter().map(String::as_str).collect();
    let out = ws.heph(&command);
    let said = text(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{said}");
    assert!(
        said.contains("Use the URL of a release made for this heph."),
        "{said}"
    );
    assert_eq!(ws.configs()[0], before);

    let said = stdout(&ws.heph(&["tool", "plugin", "add", &gcp]));
    assert!(
        said.ends_with(&ws.replaced("gcp", &[".hephconfig"])),
        "{said}"
    );
    // The comment keeps the old url.
    let after = without_checksums([&gcp, &azure], [Some(&gcp_sum), Some(&azure_sum)])
        .replacen(&gcp, &old, 1);
    assert_eq!(ws.configs()[0], after);
    stdout(&ws.heph(&["run", "//:a"]));
}

/// Only the builds under the profile are refused. `add` without the profile
/// names the entry, and the command that it gives fixes the entry.
#[test]
fn an_entry_without_checksum_in_a_profile_is_mended_there() {
    let ws = Ws::new();
    let (azure, azure_sum) = ws.pin("/v2", "azure");
    ws.write(".hephconfig", &ws.config("", "/v2"));
    let ci = |sum: &str| format!("plugins:\n- {{url: '{azure}'{sum}, options: {{a: 1}}}} # ci\n");
    ws.write("ci.hephconfig", &ci(""));
    let (gcp, _) = ws.pin("/v2", "gcp");
    let said = stdout(&ws.heph(&["tool", "plugin", "add", &gcp]));
    let want = ws.replaced("gcp", &[".hephconfig"])
        + &format!(
            "plugins entry {azure} of the profile \"ci\" still has no checksum; run \
             HEPH_PROFILES=ci heph tool plugin add {azure}, or remove the entry\n"
        );
    assert!(said.ends_with(&want), "{said}");
    stdout(&ws.heph(&["run", "//:a"]));

    let command = command_for(&ws.heph_as("ci", &["run", "//:a"]), &azure);
    let command: Vec<&str> = command.iter().map(String::as_str).collect();
    stdout(&ws.heph_as("ci", &command));
    assert_eq!(
        ws.configs(),
        [
            ws.config("/v2", "/v2"),
            ci(&format!(", checksum: {azure_sum}"))
        ]
    );
    stdout(&ws.heph_as("ci", &["run", "//:a"]));
}

/// A config with another error: every command reports that error, and not the
/// missing checksum.
#[test]
fn a_config_broken_in_another_way_says_so() {
    let ws = Ws::new();
    let (gcp, _) = ws.pin("/v2", "gcp");
    let config = format!("plugins:\n  - url: {gcp}\nbogus: 1\n");
    ws.write(".hephconfig", &config);
    for args in [
        &["run", "//:a"][..],
        &["tool", "plugin", "list"],
        &["tool", "plugin", "add", &gcp],
    ] {
        let out = ws.heph(args);
        let said = text(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{args:?}: {said}");
        assert!(said.contains("unknown field `bogus`"), "{args:?}: {said}");
        assert!(!said.contains("has no checksum"), "{args:?}: {said}");
    }
    assert_eq!(ws.configs()[0], config);
}

/// A release that cannot be installed, a plugin that works and one by path:
/// the config stays as it is.
#[test]
fn add_that_fails_leaves_the_config() {
    let ws = Ws::new();
    let fails = |ws: &Ws, path: &str, want: &str| {
        let before = ws.configs();
        let out = ws.heph_as("ci", &["tool", "plugin", "add", &ws.url(path)]);
        let said = text(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{path}: {said}");
        assert!(said.contains(want), "{path}: {said}");
        assert_eq!(ws.configs(), before, "{path}");
    };
    for (path, want) in [
        (
            "/gcp-plugin.json",
            "Use the URL of a release made for this heph.",
        ),
        ("/v2/too-new.json", "99"),
        ("/v2/bad-checksum.json", "sha256:12"),
        ("/v2/no-manifest.json", "/v2/no-manifest.json"),
        ("/v2/gone.json", "404"),
        ("/v2/node-plugin.json", "plugin node is already installed"),
    ] {
        fails(&ws, path, want);
    }

    ws.write("gcp.json", &text(&ws.files["/gcp-plugin.json"]));
    ws.write(".hephconfig", "plugins:\n  - path: gcp.json\n");
    let want = "Rebuild or repack it. To use a release instead, remove its `path:` entry";
    fails(&ws, "/v2/gcp-plugin.json", want);
}

#[test]
fn check_says_that_a_plugin_is_from_before_the_protocol() {
    let ws = Ws::new();
    ws.write("azure.json", &released("azure"));
    for (manifest, help) in [
        (
            ws.url("/azure-plugin.json"),
            "Use the URL of a release made for this heph.",
        ),
        ("azure.json".to_owned(), "Rebuild or repack it."),
    ] {
        let out = ws.heph(&["tool", "plugin", "check", &manifest]);
        let said = text(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{said}");
        let want = format!("was built before heph's plugin protocol. {help}");
        assert!(said.contains(&want), "{said}");
    }
}

/// Without its plugin, a target looks as if nothing declares it. So `gc` does
/// not start while a plugin is refused. `resolve-plugins --force` removes no
/// plugin that it could not load again.
#[test]
fn gc_and_resolve_plugins_remove_nothing_beside_an_old_plugin() {
    let ws = Ws::new();
    ws.write(
        "BUILD",
        "heph.gcp.app(name = \"g\")\ntarget(name = \"t\", driver = \"bash\", \
         run = \"echo $$-$RANDOM-$RANDOM > $OUT\", out = \"t.txt\")\n",
    );
    ws.write(".hephconfig", &ws.config("/v2", "/v2"));
    let result = || stdout(&ws.heph(&["run", "--cat-out", "//:t"]));
    let built = result();
    assert_eq!(built, result(), "cached");
    let store = ws.dir.path().join("home/.heph/plugins");
    let stored = files_under(&store);
    assert!(!stored.is_empty());

    ws.write(".hephconfig", &ws.config("", "/v2"));
    for command in [&["tool", "gc"][..], &["tool", "resolve-plugins", "--force"]] {
        ws.assert_refused(&ws.heph(command), &[("gcp", ".hephconfig")]);
        let left = files_under(&store);
        let gone: Vec<_> = stored.difference(&left).collect();
        assert!(gone.is_empty(), "{command:?}: {gone:?}");
    }
    ws.write(".hephconfig", &ws.config("/v2", "/v2"));
    assert_eq!(built, result(), "still cached");
}
