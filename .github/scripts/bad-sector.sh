#!/usr/bin/env bash
# Runs a command with MMAP_IO_BAD_SECTOR set to a file whose block 10 cannot
# be read: an ext4 file system on a device-mapper device that returns an
# error for that one block. Needs Linux and root.
#
#   sudo -E bash bad-sector.sh <command> [args...]
set -euo pipefail
work=$(mktemp -d)
name="mmap-io-bad-$$"
loop=""
cleanup() {
  umount "$work/mnt" 2>/dev/null || true
  dmsetup remove "$name" 2>/dev/null || true
  [ -z "$loop" ] || losetup -d "$loop"
  rm -f "$work/disk.img"
  rmdir "$work/mnt" "$work" 2>/dev/null || true
}
trap cleanup EXIT

truncate -s 64M "$work/disk.img"
mkdir "$work/mnt"
loop=$(losetup --find --show "$work/disk.img")
size=$(blockdev --getsz "$loop")
dmsetup create "$name" --table "0 $size linear $loop 0"
dmsetup mknodes "$name"   # where no udev does it
mkfs.ext4 -q -b 4096 "/dev/mapper/$name"
mount "/dev/mapper/$name" "$work/mnt"
head -c 1048576 /dev/zero | tr '\0' A > "$work/mnt/file"
sync
# "ext: logical: physical: ...": where block 10 of the file is on the device.
physical=$(filefrag -b4096 -v "$work/mnt/file" | awk -F'[: .]+' '
  $2 ~ /^[0-9]+$/ && $3 <= 10 && $4 >= 10 { print $5 + 10 - $3; exit }')
[ -n "$physical" ] || { echo "block 10 not found"; exit 1; }
umount "$work/mnt"   # empties the page cache

bad=$((physical * 8))
dmsetup suspend "$name"
dmsetup load "$name" <<T
0 $bad linear $loop 0
$bad 8 error
$((bad + 8)) $((size - bad - 8)) linear $loop $((bad + 8))
T
dmsetup resume "$name"
mount -o ro "/dev/mapper/$name" "$work/mnt"
chmod 755 "$work"
MMAP_IO_BAD_SECTOR="$work/mnt/file" "$@"
