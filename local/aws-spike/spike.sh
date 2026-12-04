#!/usr/bin/env bash
# The AWS session of PLAN-FERRIS-SPIKES: a Graviton instance for the large foreign repository, three x86 ones for CRIU, and a clean EKS cluster
# with a bucket and image repositories of its own. Every command only prints what it would do, with its cost, until --yes; everything carries
# the tag purpose=ferris-spike, and `down` deletes by it.
#
# Usage: spike.sh graviton|amd64|eks [--yes] [--hours N]
#        spike.sh down graviton|amd64|eks|all [--yes]
#        spike.sh status
#
# Instances turn themselves off after --hours (4) and are terminated with their disks. EKS cannot: its cost runs until `down eks`, so the
# limit (FERRIS_SPIKE_MAX_USD, 40) is on this estimate plus what is running over the same hours: it does not know what was already spent. Needs credentials that may create these.
set -euo pipefail
here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
export AWS_DEFAULT_REGION=us-east-1 AWS_PAGER=
tag=ferris-spike
max_usd=${FERRIS_SPIKE_MAX_USD:-40}
key=${FERRIS_SPIKE_KEY:-ferris-criu-exp}
sg=${FERRIS_SPIKE_SG:-sg-017127b3f1d4ec743}
subnet=${FERRIS_SPIKE_SUBNET:-subnet-07ecf981e82696bc5}
cluster=ferris-spike
hours=4 yes=

# USD per hour on demand, 2026-12-01, us-east-1 (`aws pricing`).
price() {
  case $1 in
    c7g.4xlarge) echo 0.58 ;;
    c6i.2xlarge) echo 0.34 ;;
    c7i.2xlarge) echo 0.357 ;;
    c7a.2xlarge) echo 0.41 ;;
    m7g.xlarge) echo 0.1632 ;;
    eks-control-plane) echo 0.10 ;;
    *) echo "no price for $1" >&2; return 1 ;;
  esac
}
# One GB-month of gp3, over the hours it lives.
gp3_hour=0.0001096

types_of() {
  case $1 in
    graviton) echo c7g.4xlarge ;;
    amd64) echo c6i.2xlarge c7i.2xlarge c7a.2xlarge ;;
    eks) echo m7g.xlarge m7g.xlarge ;;
    *) return 1 ;;
  esac
}
disk_of() { case $1 in graviton) echo 300 ;; amd64) echo 60 ;; eks) echo 60 ;; esac; }

# What `group` costs over the hours.
cost_of() {
  local group=$1 total=0 t
  for t in $(types_of "$group"); do total=$(awk -v a="$total" -v p="$(price "$t")" -v d="$(disk_of "$group")" -v g="$gp3_hour" -v h="$hours" 'BEGIN {printf "%.2f", a + (p + d * g) * h}'); done
  [[ $group != eks ]] || total=$(awk -v a="$total" -v p="$(price eks-control-plane)" -v h="$hours" 'BEGIN {printf "%.2f", a + p * h}')
  echo "$total"
}

# What the spike's instances already running cost per hour with the control plane of its cluster. EKS does not promise to hand a node group's
# tags to its instances, so those are found by the cluster. Fails when it cannot know, as a limit checked against nothing is no limit.
running_per_hour() {
  local total=0 filter types t p clusters
  for filter in "Name=tag:purpose,Values=$tag" "Name=tag:eks:cluster-name,Values=$cluster"; do
    types+=" $(aws ec2 describe-instances --filters "$filter" Name=instance-state-name,Values=pending,running \
      --query 'Reservations[].Instances[].[InstanceId,InstanceType]' --output text | tr '\t' ':')" || return 1
  done
  for t in $(tr ' ' '\n' <<< "$types" | sort -u); do
    p=$(price "${t#*:}") || return 1
    total=$(awk -v a="$total" -v p="$p" 'BEGIN {printf "%.3f", a + p}')
  done
  clusters=$(aws eks list-clusters --query 'clusters[]' --output text) || return 1
  if tr '\t' '\n' <<< "$clusters" | grep -qx "$cluster"; then total=$(awk -v a="$total" -v p="$(price eks-control-plane)" 'BEGIN {printf "%.3f", a + p}'); fi
  echo "$total"
}

# Runs a command, or prints it until --yes.
run() {
  if [[ -n $yes ]]; then "$@"; else printf 'would run:'; printf ' %q' "$@"; echo; fi
}

parse() {
  while (($#)); do
    case $1 in
      --yes) yes=1 ;;
      --hours) hours=$2; shift ;;
      *) echo "unknown option $1" >&2; exit 2 ;;
    esac
    shift
  done
  [[ $hours =~ ^[1-9][0-9]?$ ]] && ((hours <= 12)) || { echo "--hours from 1 to 12" >&2; exit 2; }
}

budget() {
  local group=$1 new old rate
  new=$(cost_of "$group")
  rate=$(running_per_hour) || { echo "cannot tell what is already running" >&2; exit 1; }
  old=$(awk -v r="$rate" -v h="$hours" 'BEGIN {printf "%.2f", r * h}')
  echo "estimated: $new USD for $group in $hours h; already running: $old USD over the same hours; limit $max_usd USD"
  awk -v n="$new" -v o="$old" -v m="$max_usd" 'BEGIN {exit !(n + o <= m)}' || { echo "over the limit" >&2; exit 1; }
}

ami_of() { # arch
  aws ec2 describe-images --owners 125523088429 --filters "Name=name,Values=Fedora-Cloud-Base-AmazonEC2.$1-44-*" --query 'sort_by(Images,&CreationDate)[-1].ImageId' --output text
}

instances() {
  local group=$1 arch=x86_64 t ami root
  [[ $group != graviton ]] || arch=aarch64
  ami=$(ami_of "$arch")
  root=$(aws ec2 describe-images --image-ids "$ami" --query 'Images[0].RootDeviceName' --output text)
  for t in $(types_of "$group"); do
    run aws ec2 run-instances --image-id "$ami" --instance-type "$t" --key-name "$key" --security-group-ids "$sg" --subnet-id "$subnet" \
      --associate-public-ip-address --instance-initiated-shutdown-behavior terminate --user-data "$(sed "s/@MINUTES@/$((hours * 60))/" "$here/user-data.sh")" \
      --block-device-mappings "[{\"DeviceName\": \"$root\", \"Ebs\": {\"VolumeSize\": $(disk_of "$group"), \"VolumeType\": \"gp3\", \"DeleteOnTermination\": true}}]" \
      --tag-specifications "[{\"ResourceType\": \"instance\", \"Tags\": [{\"Key\": \"Name\", \"Value\": \"$tag-$group-$t\"}, {\"Key\": \"purpose\", \"Value\": \"$tag\"}, {\"Key\": \"group\", \"Value\": \"$group\"}]}, {\"ResourceType\": \"volume\", \"Tags\": [{\"Key\": \"purpose\", \"Value\": \"$tag\"}]}]" \
      --query 'Instances[0].InstanceId' --output text
  done
}

account() { aws sts get-caller-identity --query Account --output text; }
bucket() { echo "ferris-spike-$(account)"; }

eks_up() {
  local b r
  b=$(bucket)
  run aws s3api create-bucket --bucket "$b" --region us-east-1
  run aws s3api put-public-access-block --bucket "$b" --public-access-block-configuration BlockPublicAcls=true,IgnorePublicAcls=true,BlockPublicPolicy=true,RestrictPublicBuckets=true
  run aws s3api put-bucket-tagging --bucket "$b" --tagging "TagSet=[{Key=purpose,Value=$tag}]"
  for r in server worker runner; do
    run aws ecr create-repository --repository-name "ferris-spike/$r" --tags "Key=purpose,Value=$tag"
  done
  sed "s/@BUCKET@/$b/" "$here/cluster.yaml" > "${TMPDIR:-/tmp}/ferris-spike-cluster.yaml"
  run eksctl create cluster -f "${TMPDIR:-/tmp}/ferris-spike-cluster.yaml" --kubeconfig "${TMPDIR:-/tmp}/ferris-spike-kubeconfig"
  [[ -z $yes ]] || echo "the cluster keeps costing until: spike.sh down eks --yes"
}

# Deletes what `group` made. Each resource is found by its tag or its name, so it also clears what an interrupted `up` left.
down() {
  local group=$1 ids b r vol
  # A group that does not exist finds nothing to delete, which would look like everything being gone.
  [[ $group =~ ^(graviton|amd64|eks|all)$ ]] || { echo "graviton, amd64, eks or all, not $group" >&2; exit 2; }
  if [[ $group == all ]]; then
    for r in graviton amd64 eks; do down "$r"; done
    return
  fi
  if [[ $group == eks ]]; then
    if eksctl get cluster --name "$cluster" > /dev/null 2>&1; then run eksctl delete cluster --name "$cluster" --wait --disable-nodegroup-eviction; fi
    # The cluster's going leaves the disks of its volume claims behind.
    for vol in $(aws ec2 describe-volumes --filters "Name=tag:purpose,Values=$tag" Name=status,Values=available --query 'Volumes[].VolumeId' --output text); do
      run aws ec2 delete-volume --volume-id "$vol"
    done
    b=$(bucket)
    if aws s3api head-bucket --bucket "$b" 2> /dev/null; then run aws s3 rb "s3://$b" --force; fi
    for r in server worker runner; do
      if aws ecr describe-repositories --repository-names "ferris-spike/$r" > /dev/null 2>&1; then run aws ecr delete-repository --repository-name "ferris-spike/$r" --force; fi
    done
    return
  fi
  ids=$(aws ec2 describe-instances --filters "Name=tag:purpose,Values=$tag" "Name=tag:group,Values=$group" Name=instance-state-name,Values=pending,running,stopping,stopped --query 'Reservations[].Instances[].InstanceId' --output text)
  # shellcheck disable=SC2086
  [[ -z $ids ]] || run aws ec2 terminate-instances --instance-ids $ids
}

status() {
  aws ec2 describe-instances --filters "Name=tag:purpose,Values=$tag" Name=instance-state-name,Values=pending,running,stopping,stopped \
    --query 'Reservations[].Instances[].[InstanceId,InstanceType,State.Name,LaunchTime,PublicIpAddress]' --output text
  aws ec2 describe-instances --filters "Name=tag:eks:cluster-name,Values=$cluster" Name=instance-state-name,Values=pending,running,stopping,stopped \
    --query 'Reservations[].Instances[].[InstanceId,InstanceType,State.Name,LaunchTime]' --output text
  aws ec2 describe-volumes --filters "Name=tag:purpose,Values=$tag" --query 'Volumes[].[VolumeId,Size,State]' --output text
  eksctl get cluster --name "$cluster" 2> /dev/null || echo "no EKS cluster"
  aws s3api head-bucket --bucket "$(bucket)" 2> /dev/null && echo "bucket $(bucket)"
  aws ecr describe-repositories --query 'repositories[?starts_with(repositoryName,`ferris-spike/`)].repositoryName' --output text
  echo "running: $(running_per_hour) USD/h"
}

command=${1:?graviton, amd64, eks, down or status}
shift
case $command in
  graviton | amd64) parse "$@"; budget "$command"; instances "$command" ;;
  eks) parse "$@"; budget eks; eks_up ;;
  down) group=${1:?graviton, amd64, eks or all}; shift; parse "$@"; down "$group" ;;
  status) status ;;
  *) echo "unknown command $command" >&2; exit 2 ;;
esac
