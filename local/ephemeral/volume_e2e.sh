#!/bin/bash
# As root: snapshot volume sets up a dm-thin pool on loop files, freezes its volume into a snapshot that keeps inodes and ctimes,
# refuses to drop a snapshot still mounted, and destroys everything it created.
set -euo pipefail
snapshot=$(realpath "$1")
# A random id, not $$: concurrent jobs on one node share the kernel's device names, and each container's PIDs start alike.
id=$(od -An -N4 -tx1 /dev/urandom | tr -d ' \n')
v=/tmp/ferris-volume-e2e
p=e2e-$id-pool
w=e2e-$id-work
s=e2e-$id-snap
rm -rf "$v"
mkdir -p "$v/snap"
volume() { "$snapshot" volume "$1" --dir "$v/state" --pool "$p" "${@:2}"; }
cleanup() {
  umount "$v/snap" 2> /dev/null || true
  volume destroy --device "$s" --device "$w" "$v/mnt" || true
  rm -rf "$v"
}
trap cleanup EXIT

volume setup --volume "$w" --size 2G --owner 1000:1000 "$v/mnt"
volume setup --volume "$w" --size 2G --owner 1000:1000 "$v/mnt"
[[ $(stat -c %u:%g "$v/mnt") == 1000:1000 ]] || { echo "the volume's owner is $(stat -c %u:%g "$v/mnt")"; exit 1; }
echo warm > "$v/mnt/file"
before=$(stat -c '%i %Z' "$v/mnt/file")

read -r thin device < <(volume freeze --volume "$w" --as "$s")
echo changed > "$v/mnt/file"
mount -o ro,noload "$device" "$v/snap"
if [[ $(stat -c '%i %Z' "$v/snap/file") != "$before" || $(cat "$v/snap/file") != warm ]]; then
  echo "the snapshot did not keep the file as it was: $(stat -c '%i %Z' "$v/snap/file") against $before"
  exit 1
fi
if volume drop --device "$s" "$thin" 2> /dev/null; then
  echo "a mounted snapshot was dropped"
  exit 1
fi
umount "$v/snap"
volume drop --device "$s" "$thin"
[[ ! -e /dev/mapper/$s ]] || { echo "the snapshot's device is still there"; exit 1; }

rm "$v/mnt/file"
"$snapshot" volume trim "$v/mnt"
backing="$(stat -c '%i %Hd:%Ld' "$v/state/pool/data.img")"
volume destroy --device "$w" "$v/mnt"
for gone in "$v/state/pool/data.img" "/dev/mapper/$w" "/dev/mapper/$p"; do
  [[ ! -e $gone ]] || { echo "$gone is still there after destroy"; exit 1; }
done
if losetup -l -n -O BACK-INO,BACK-MAJ:MIN | awk '{print $1, $2}' | grep -qx "$backing"; then
  echo "a loop device is still bound to the pool's files"
  exit 1
fi
echo "volume e2e: snapshot kept inode and ctime, a mounted snapshot stayed, destroy left nothing"
