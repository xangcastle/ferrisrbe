#!/usr/bin/env bash
# The large foreign repository on the instance `spike.sh graviton --yes` made (PLAN-FERRIS-SPIKES, step 2). It copies ../foreign and the
# binaries there and starts graviton-run.sh detached, as it takes hours and the connection may drop; `logs` and `status` follow it.
# Usage: graviton.sh start|logs|status <public ip> [name git-url ref targets build-targets]
# FERRIS_FOREIGN_FLOOR (40) is the cold analysis in seconds under which graviton-run.sh stops.
set -euo pipefail
here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
command=${1:?start, logs or status} ip=${2:?the public ip of spike.sh status}
shift 2
bin=${FERRIS_FOREIGN_BIN:-$HOME/.cache/ferris-foreign/bin}
key=${FERRIS_SPIKE_KEY_FILE:-$HOME/.ssh/ferris-criu-exp.pem}
host=fedora@$ip
options=(-i "$key" -o StrictHostKeyChecking=accept-new -o ConnectTimeout=15 -o ServerAliveInterval=30)
case $command in
  start)
    for tool in snapshot server criu; do [[ -x $bin/$tool ]] || { echo "no $bin/$tool" >&2; exit 1; }; done
    ssh "${options[@]}" "$host" 'for i in $(seq 60); do [[ -f /var/lib/ferris-spike.ready ]] && exit 0; sleep 10; done; echo "the instance is not ready" >&2; exit 1'
    ssh "${options[@]}" "$host" 'mkdir -p ferris/bin ferris/foreign'
    tar -C "$here/../foreign" -cf - . | ssh "${options[@]}" "$host" 'tar -xf - -C ferris/foreign'
    tar -C "$here" -cf - graviton-run.sh | ssh "${options[@]}" "$host" 'tar -xf - -C ferris'
    tar -C "$bin" -cf - snapshot server criu | ssh "${options[@]}" "$host" 'tar -xf - -C ferris/bin'
    args=
    (($# == 0)) || args=$(printf '%q ' "$@")
    # A run that failed leaves its unit behind, and another repository could not start; one still going is left alone.
    ssh "${options[@]}" "$host" "sudo systemctl reset-failed ferris-graviton 2> /dev/null; sudo systemd-run --quiet --unit ferris-graviton --uid fedora --working-directory /home/fedora/ferris --setenv=HOME=/home/fedora --setenv=FERRIS_FOREIGN_FLOOR=${FERRIS_FOREIGN_FLOOR:-40} --property=StandardOutput=append:/home/fedora/ferris/run.log --property=StandardError=append:/home/fedora/ferris/run.log bash ./graviton-run.sh $args"
    echo "started; follow it with: $0 logs $ip"
    ;;
  logs) ssh "${options[@]}" "$host" 'tail -n 60 ferris/run.log' ;;
  status) ssh "${options[@]}" "$host" 'systemctl is-active ferris-graviton; cat ferris/verdict 2> /dev/null; df -BG --output=avail / | tail -1; free -g | sed -n 2p' ;;
  *) echo "unknown command $command" >&2; exit 2 ;;
esac
