#!/usr/bin/env bash
# Runs on the instance, started by graviton.sh: measures a repository, and only if its cold analysis is worth warming, resumes it 20 times and
# compares its actions with a fresh server's over 3 later commits. One line per stage is added to ./verdict, and the
# logs carry the repository's name, so another can run after it.
# Usage: graviton-run.sh [name git-url ref targets build-targets]; the defaults are the provisional large repository.
set -uo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")"
export FERRIS_FOREIGN_LOCAL=1 FERRIS_FOREIGN_BIN=$PWD/bin FERRIS_FOREIGN_MEMORY=${FERRIS_FOREIGN_MEMORY:-26g}
export FERRIS_FOREIGN_HEAP=${FERRIS_FOREIGN_HEAP:-12g} FERRIS_FOREIGN_POOL=${FERRIS_FOREIGN_POOL:-100G} DEPTH=4
name=${1:-xla} url=${2:-https://github.com/openxla/xla} ref=${3:-509109e8ec2e2e9d66b412589b87a066328db48e} targets=${4:-//xla/...} build_targets=${5:-//xla/tsl/lib/...}
floor=${FERRIS_FOREIGN_FLOOR:-40}
say() { echo "$(date -u +%H:%M:%S) $name: $*" | tee -a verdict; }
./foreign/measure.sh "$name" "$url" "$ref" "$targets" > "$name-measure.log" 2>&1
rc=$?
tail -25 "$name-measure.log"
((rc == 0)) || { say "measure failed ($rc): see $name-measure.log"; exit 1; }
version=$(sed -n 's/^bazel \([0-9.]*\)$/\1/p' "$name-measure.log" | tail -1)
cold=$(sed -n 's/^rc=.* seconds=\([0-9.]*\).*/\1/p' "$name-measure.log" | sort -n | head -1)
say "cold analysis: $(sed -n 's/^\(rc=.*\)/\1/p' "$name-measure.log" | tr '\n' ' '), Bazel ${version:-unknown}"
[[ -n $version && -n $cold ]] || { say "measure said no version or time"; exit 1; }
awk -v c="$cold" -v f="$floor" 'BEGIN {exit !(c >= f)}' || { say "under $floor s of cold analysis: the repository does not qualify, nothing was warmed"; exit 3; }
RESUMES=20 ./foreign/warm.sh "$name" "$targets" "$version" > "$name-warm.log" 2>&1
rc=$?
tail -15 "$name-warm.log"
say "warm ($rc): $(grep -E '^resumed ' "$name-warm.log" | tail -1)"
((rc == 0)) || exit 1
SCRIPT=inside_commits.sh COMMITS=3 ./foreign/warm.sh "$name" "$build_targets" "$version" > "$name-commits.log" 2>&1
rc=$?
tail -10 "$name-commits.log"
say "commits ($rc): $(grep -cE '^commit .*actions same' "$name-commits.log") of 4 with the same actions"
exit "$rc"
