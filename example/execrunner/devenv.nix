# The build toolchain, pinned.
#
# Nothing here is installed on a developer's machine: `jq` and `yq-go` exist
# only inside this environment. That is the point of the example. The targets
# in `app/BUILD` use both tools, and work on a laptop that has neither.
{ pkgs, ... }: {
  packages = [ pkgs.jq pkgs.yq-go ];

  # Reaches every target that runs under this runner. The runner target's output
  # is hashed, so a change here changes the cache key of all of them.
  env.APP_CHANNEL = "stable";
}
