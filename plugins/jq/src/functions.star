# The plugin's `jq` asset for this platform, downloaded when a target first runs it.
_JQ = heph.plugin.file("jq")

def jq_value(name: str, src: str, spec: str) -> str:
    """Runs a jq filter over a JSON file. Returns the address of the result.

    The result is one file with what `jq --raw-output` prints: a string without
    its quotes, and `null` for a field that is not there. Another target reads
    it as an option's value with `${read://pkg:name}`.

    Args:
        name: The target's name, and the name of its output file.
        src: The JSON: a file of the calling package (`package.json`, the same
            as `file("package.json")`), or a target's address. When it is
            several files, as with `glob("*.json")`, the filter runs on each,
            in the order of their paths, and the results follow each other.
        spec: The jq filter, such as `.version`.
    """
    # An address is `//pkg:name`, `:name`, `./pkg:name` or `../pkg:name`.
    if not src.startswith(("//", ":")) and not (src.startswith(("./", "../")) and ":" in src):
        src = file(src)
    return target(
        name = name,
        driver = "bash",
        deps = src,
        # In a variable and not in the script, so that bash never parses it.
        env = {"JQ_FILTER": spec},
        run = 'jq --raw-output -- "$JQ_FILTER" $SRC > $OUT',
        tools = [_JQ],
        out = name,
        cache = {
            "enabled": True,
            "remote": False,
        },
    )
