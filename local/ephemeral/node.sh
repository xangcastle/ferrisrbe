#!/bin/bash
# Runs on the host as root: a dm-thin pool (what LVM thin uses underneath) with a golden volume and its variants.
set -euo pipefail
E=/var/ferris-ephemeral
size=$((6 << 21))
case $1 in
setup)
  mkdir -p $E
  truncate -s 6G $E/data.img
  truncate -s 128M $E/meta.img
  data=$(losetup -f --show $E/data.img)
  meta=$(losetup -f --show $E/meta.img)
  dd if=/dev/zero of="$meta" bs=4096 count=1 status=none
  dmsetup create eph-pool --table "0 $size thin-pool $meta $data 128 0"
  dmsetup message eph-pool 0 "create_thin 0"
  dmsetup create eph-golden --table "0 $size thin /dev/mapper/eph-pool 0"
  mkfs.ext4 -q /dev/mapper/eph-golden
  mkdir -p $E/golden
  mount /dev/mapper/eph-golden $E/golden
  ;;
variants)
  sync
  umount $E/golden
  dmsetup suspend eph-golden
  for i in 1 2 3 4; do dmsetup message eph-pool 0 "create_snap $i 0"; done
  dmsetup resume eph-golden
  for i in 1 2 3 4; do
    dmsetup create eph-c$i --table "0 $size thin /dev/mapper/eph-pool $i"
    mkdir -p $E/clone$i
    mount /dev/mapper/eph-c$i $E/clone$i
  done
  mkdir -p $E/lower $E/copy
  mount -o ro /dev/mapper/eph-golden $E/lower
  cp -a $E/lower/. $E/copy/
  for xino in on off; do
    mkdir -p $E/up-$xino $E/work-$xino $E/overlay-$xino
    mount -t overlay overlay -o lowerdir=$E/lower,upperdir=$E/up-$xino,workdir=$E/work-$xino,xino=$xino $E/overlay-$xino
  done
  ;;
teardown)
  for m in $E/overlay-on $E/overlay-off $E/lower $E/clone1 $E/clone2 $E/clone3 $E/clone4 $E/golden; do umount $m 2>/dev/null || true; done
  for d in eph-c1 eph-c2 eph-c3 eph-c4 eph-golden eph-pool; do dmsetup remove $d 2>/dev/null || true; done
  for l in $(losetup -j $E/data.img -O NAME -n 2>/dev/null) $(losetup -j $E/meta.img -O NAME -n 2>/dev/null); do losetup -d "$l"; done
  rm -rf $E
  ;;
esac
