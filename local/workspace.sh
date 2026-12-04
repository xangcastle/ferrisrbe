ferris_root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
if grep -qs 'module_name = "ferrisrbe"' "$ferris_root/../../MODULE.bazel"; then
  ferris_workspace=$(cd "$ferris_root/../.." && pwd)
  ferris=@ferrisrbe
  ferris_bin=external/ferrisrbe+
else
  ferris_workspace=$ferris_root
  ferris=
  ferris_bin=.
fi
