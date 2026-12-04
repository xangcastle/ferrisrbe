# Sourced: the two networks foreign code runs on (PLAN-FERRIS-SPIKES D7). `open` reaches the Internet and nothing else: the VM drops what
# it forwards from there to private addresses, the Mac's host address and its LAN among them. `closed` is internal, with no way out. Neither
# reaches the machine itself, whose gateway address even an internal network has.
# shellcheck shell=bash
OPEN_NET=ferris-foreign-open
OPEN_SUBNET=10.213.0.0/24
CLOSED_NET=ferris-foreign-closed
CLOSED_SUBNET=10.214.0.0/24

# The machine the containers run on: podman's, or this one (FERRIS_FOREIGN_LOCAL=1, as on an EC2 of ../aws-spike, as a user with sudo).
local_host=${FERRIS_FOREIGN_LOCAL:-}
vm() {
  if [[ -n $local_host ]]; then sudo "$@"; else printf '%q ' "$@" | env -u CONTAINERS_CONF podman machine ssh -- sudo bash -s; fi
}
pod() { vm podman "$@"; }
# Unpacks the tar on standard input into a directory of that machine.
vm_untar() {
  if [[ -n $local_host ]]; then sudo tar -xf - -C "$1"; else env -u CONTAINERS_CONF podman machine ssh -- sudo tar -xf - -C "$1"; fi
}
# What the containers get, small as podman's machine is: a limit of memory and the heap of their Bazel servers.
memory=${FERRIS_FOREIGN_MEMORY:-7g}
heap=${FERRIS_FOREIGN_HEAP:-3g}

networks_up() {
  pod network exists "$OPEN_NET" || pod network create --subnet "$OPEN_SUBNET" "$OPEN_NET" > /dev/null
  pod network exists "$CLOSED_NET" || pod network create --internal --subnet "$CLOSED_SUBNET" "$CLOSED_NET" > /dev/null
  vm bash -c "nft list table inet ferris_foreign > /dev/null 2>&1 && nft delete table inet ferris_foreign
nft -f - <<NFT
table inet ferris_foreign {
  chain forward {
    type filter hook forward priority -10; policy accept;
    ip saddr $OPEN_SUBNET ip daddr { 10.0.0.0/8, 100.64.0.0/10, 169.254.0.0/16, 172.16.0.0/12, 192.168.0.0/16 } drop
  }
  chain input {
    type filter hook input priority -10; policy accept;
    ip saddr { $OPEN_SUBNET, $CLOSED_SUBNET } udp dport 53 accept
    ip saddr { $OPEN_SUBNET, $CLOSED_SUBNET } tcp dport 53 accept
    ip saddr { $OPEN_SUBNET, $CLOSED_SUBNET } drop
  }
}
NFT"
}

networks_down() {
  vm bash -c "nft delete table inet ferris_foreign 2> /dev/null; podman network rm -f $OPEN_NET $CLOSED_NET > /dev/null 2>&1; true"
}

# Stops a script that would leave less free space on this machine than this.
MIN_FREE_GIB=${FERRIS_MIN_FREE_GIB:-15}
free_gib() { if [[ -n $local_host ]]; then df -BG --output=avail / | tr -dc '0-9\n' | tail -1; else df -g /System/Volumes/Data | awk 'NR==2 {print $4}'; fi; }
room() { (($(free_gib) >= MIN_FREE_GIB)) || { echo "only $(free_gib) GiB free"; exit 1; }; }

# Fails unless `open` reaches the Internet but not a server listening on this machine, which podman's default network does reach, nor the
# cloud's metadata, and `closed` reaches none of them. The subshell owns the server and its directory, so they go with it whatever ends it.
networks_check() (
  image=$1 port=18999 failed=0 host=192.168.127.254 metadata=http://169.254.169.254/latest/meta-data/
  # host.containers.internal is the Mac, or on another virtual machine its host: what matters there is this machine's own address.
  local name=host.containers.internal
  [[ -z $local_host ]] || { host=$(ip -4 route get 1.1.1.1 | sed -n 's/.* src \([0-9.]*\).*/\1/p'); name=$host; }
  dir=$(mktemp -d)
  python3 -m http.server "$port" --bind 0.0.0.0 --directory "$dir" > /dev/null 2>&1 &
  listener=$!
  trap 'kill "$listener" 2> /dev/null; rm -rf "$dir"' EXIT
  trap 'exit 1' INT TERM
  sleep 1
  probe() { pod run --rm --network "$1" "$image" bash -c "curl -s -o /dev/null -m 8 -w '%{http_code}' $2 || true"; }
  expect() {
    local want=$1 what=$2 code
    code=$(probe "$3" "$4")
    [[ $code == "$want" ]] || { echo "$what ($code)"; failed=1; }
  }
  expect 200 "control: the default network does not reach this machine" podman "http://$name:$port"
  expect 200 "open: no Internet" "$OPEN_NET" https://github.com
  expect 000 "open: reaches this machine" "$OPEN_NET" "http://host.containers.internal:$port"
  expect 000 "open: reaches this machine by its address" "$OPEN_NET" "http://$host:$port"
  expect 000 "closed: reaches the Internet" "$CLOSED_NET" https://github.com
  expect 000 "closed: reaches this machine" "$CLOSED_NET" "http://host.containers.internal:$port"
  expect 000 "closed: reaches this machine by its address" "$CLOSED_NET" "http://$host:$port"
  [[ -z $local_host ]] || expect 000 "closed: reaches this machine by the gateway" "$CLOSED_NET" "http://${CLOSED_SUBNET%.*}.1:$port"
  [[ -z $local_host ]] || expect 000 "open: reaches this machine by the gateway" "$OPEN_NET" "http://${OPEN_SUBNET%.*}.1:$port"
  expect 000 "open: reaches the metadata" "$OPEN_NET" "$metadata"
  expect 000 "closed: reaches the metadata" "$CLOSED_NET" "$metadata"
  [[ -z $local_host ]] || [[ $(probe podman "$metadata") != 000 ]] || { echo "control: the default network does not reach the metadata"; failed=1; }
  exit "$failed"
)
