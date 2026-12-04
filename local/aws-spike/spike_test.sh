#!/usr/bin/env bash
# spike.sh with a fake aws and eksctl that record what they are called with: nothing is created without --yes, what is created carries the tag
# and turns itself off, the limit holds, and `down` only deletes what its tag or name finds.
set -uo pipefail
here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
t=$(mktemp -d)
trap 'rm -rf "$t"' EXIT
mkdir "$t/bin"
cat > "$t/bin/aws" <<'FAKE'
#!/usr/bin/env bash
printf '%s\n' "aws $*" >> "$FAKE_LOG"
case "$*" in
  *describe-images*RootDeviceName*) echo /dev/sda1 ;;
  *describe-images*) echo ami-fake ;;
  *get-caller-identity*) echo 123456789012 ;;
  *describe-instances*eks:cluster-name*) printf '%s' "${FAKE_NODES:-}" ;;
  *describe-instances*InstanceType*) [[ -z ${FAKE_DENIED:-} ]] && printf '%s' "${FAKE_RUNNING:-}" ;;
  *describe-volumes*status*) printf '%s' "${FAKE_VOLUMES:-}" ;;
  *list-clusters*) printf '%s' "${FAKE_CLUSTER:+ferris-spike}" ;;
  *describe-instances*InstanceId*) printf '%s' "${FAKE_IDS:-}" ;;
  *run-instances*) echo i-fake ;;
  *head-bucket*) [[ -n ${FAKE_BUCKET:-} ]] ;;
  *describe-repositories*) [[ -n ${FAKE_REPOS:-} ]] ;;
esac
FAKE
cat > "$t/bin/eksctl" <<'FAKE'
#!/usr/bin/env bash
printf '%s\n' "eksctl $*" >> "$FAKE_LOG"
[[ $1 != get ]] || [[ -n ${FAKE_CLUSTER:-} ]]
FAKE
chmod +x "$t/bin/aws" "$t/bin/eksctl"
export PATH=$t/bin:$PATH FAKE_LOG=$t/log
failed=0
check() { if [[ $2 == "$3" ]]; then echo "ok: $1"; else echo "FAIL: $1: got '$2', expected '$3'"; failed=1; fi; }
spike() { : > "$FAKE_LOG"; "$here/spike.sh" "$@" > "$t/out" 2>&1; }
mutations() { grep -cE 'run-instances|create-|put-|delete-|terminate|eksctl (create|delete)|s3 rb' "$FAKE_LOG" || true; }

for group in graviton amd64 eks; do
  spike "$group"
  check "$group without --yes succeeds" "$?" 0
  check "$group without --yes changes nothing" "$(mutations)" 0
  check "$group says what it costs" "$(grep -c '^estimated: [0-9.]* USD' "$t/out")" 1
  check "$group prints what it would run" "$([[ $(grep -c '^would run:' "$t/out") -gt 0 ]] && echo yes)" yes
done

spike graviton --yes
check "graviton --yes launches one instance" "$(grep -c run-instances "$FAKE_LOG")" 1
check "it is tagged" "$(grep -c 'purpose.*ferris-spike' "$FAKE_LOG")" 2
check "it turns itself off" "$(grep -c 'shutdown -h +240' "$FAKE_LOG")" 1
check "and turning off terminates it" "$(grep -c 'instance-initiated-shutdown-behavior terminate' "$FAKE_LOG")" 1
check "its disk goes with it" "$(grep -c 'DeleteOnTermination": true' "$FAKE_LOG")" 1
spike graviton --yes --hours 2
check "--hours 2 turns off sooner" "$(grep -c 'shutdown -h +120' "$FAKE_LOG")" 1
spike amd64 --yes
check "amd64 launches three instances" "$(grep -c run-instances "$FAKE_LOG")" 3
for type in c6i.2xlarge c7i.2xlarge c7a.2xlarge; do check "one is $type" "$(grep -c "instance-type $type" "$FAKE_LOG")" 1; done
spike eks --yes
check "eks makes a tagged bucket" "$(grep -c 'put-bucket-tagging.*ferris-spike' "$FAKE_LOG")" 1
check "a private one" "$(grep -c 'put-public-access-block.*RestrictPublicBuckets=true' "$FAKE_LOG")" 1
check "three image repositories" "$(grep -c 'create-repository.*purpose,Value=ferris-spike' "$FAKE_LOG")" 3
check "and the cluster" "$(grep -c 'eksctl create cluster' "$FAKE_LOG")" 1

many() { for n in $(seq 1 "$1"); do printf 'i-%s\tc7g.4xlarge\n' "$n"; done; }
FAKE_RUNNING=$(many 16) spike graviton --yes
check "16 running, under the limit" "$?" 0
FAKE_RUNNING=$(many 17) spike graviton --yes
check "17 running, over it: refused" "$?" 1
check "and launches nothing" "$(mutations)" 0
FAKE_RUNNING=$(many 16) FAKE_NODES=$(printf 'i-n1\tm7g.xlarge\n') FAKE_CLUSTER=1 spike graviton --yes
check "the cluster and its nodes count" "$?" 1
FAKE_RUNNING=$(many 16) FAKE_NODES=$(many 16) spike graviton --yes
check "an instance found twice counts once" "$?" 0
FAKE_DENIED=1 spike graviton --yes
check "not knowing what runs is refused" "$?" 1
check "and launches nothing either" "$(mutations)" 0
FAKE_RUNNING=$(printf 'i-1\tp5.48xlarge') spike graviton --yes
check "nor an instance with no known price" "$?" 1
FERRIS_SPIKE_MAX_USD=1 spike eks --yes
check "a lower limit holds for EKS too" "$(mutations)" 0
for bad in "--hours 0" "--hours 99" "--hours x"; do
  # shellcheck disable=SC2086
  spike graviton $bad --yes
  check "$bad is refused" "$?" 2
  check "$bad launches nothing" "$(mutations)" 0
done
spike nope
check "an unknown command" "$?" 2

FAKE_IDS="i-1 i-2" spike down graviton
check "down without --yes deletes nothing" "$(mutations)" 0
FAKE_IDS="i-1 i-2" spike down graviton --yes
check "down terminates what its tag finds" "$(grep -c 'terminate-instances --instance-ids i-1 i-2' "$FAKE_LOG")" 1
check "by tag and group" "$(grep -c 'tag:purpose,Values=ferris-spike.*tag:group,Values=graviton' "$FAKE_LOG")" 1
spike down graviton --yes
check "down with nothing left does nothing" "$(mutations)" 0
spike down eks --yes
check "down eks with nothing left does nothing" "$(mutations)" 0
FAKE_CLUSTER=1 FAKE_BUCKET=1 FAKE_REPOS=1 spike down eks --yes
check "down eks deletes the cluster" "$(grep -c 'eksctl delete cluster --name ferris-spike' "$FAKE_LOG")" 1
check "the bucket" "$(grep -c 's3 rb s3://ferris-spike-123456789012 --force' "$FAKE_LOG")" 1
check "and the repositories" "$(grep -c 'delete-repository --repository-name ferris-spike/.* --force' "$FAKE_LOG")" 3
FAKE_VOLUMES="vol-1 vol-2" spike down eks --yes
check "and the disks its claims left" "$(grep -c 'delete-volume --volume-id vol-[12]' "$FAKE_LOG")" 2
check "which it finds by tag, detached only" "$(grep -c 'describe-volumes.*purpose,Values=ferris-spike.*status,Values=available' "$FAKE_LOG")" 1
FAKE_IDS="i-1" spike down gravitn --yes
check "down of a group that does not exist is refused" "$?" 2
check "and deletes nothing" "$(mutations)" 0
FAKE_IDS="i-1" FAKE_VOLUMES="vol-1" spike down all
check "down all without --yes deletes nothing" "$(mutations)" 0
spike eks
check "the cluster gets this bucket's name" "$(grep -c 'arn:aws:s3:::ferris-spike-123456789012' "${TMPDIR:-/tmp}/ferris-spike-cluster.yaml")" 2
spike status
check "status changes nothing" "$(mutations)" 0
exit $failed
