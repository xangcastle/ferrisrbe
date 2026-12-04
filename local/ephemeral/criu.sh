# Sourced by the harness scripts: @criu, the criu the runner image ships, built on this machine for their images.
criu_context() {
  local repo dir binary
  repo=$(git -C "$(dirname "${BASH_SOURCE[0]}")" rev-parse --show-toplevel)
  dir=$(mktemp -d)
  binary=$(cd "$repo" && bazel build --remote_download_toplevel --show_result=1 @criu 2>&1 | tee /dev/stderr | awk '/ up-to-date:$/ { getline; print $1; exit }')
  [[ -f $binary ]] || { echo "no criu binary from bazel build @criu" >&2; return 1; }
  cp -L "$binary" "$dir/criu"
  echo "$dir"
}
