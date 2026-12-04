#!/bin/bash
# Turns the instance off on its own: it was launched with shutdown behavior "terminate". @MINUTES@ is filled in by spike.sh.
shutdown -h +@MINUTES@
setenforce 0
dnf -y install podman zstd tar python3 procps-ng jq git criu
modprobe dm-thin-pool
touch /var/lib/ferris-spike.ready
