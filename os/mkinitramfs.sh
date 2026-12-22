#!/bin/bash
# usage: mkinitramfs.sh OUT.cpio BUSYBOX NAKEDEYE NAKEDBOXD [EXTRA_DIR]
# The same input gives the same output: every file gets the one date in SOURCE_DATE_EPOCH, and
# rights do not depend on how the files lie here.
set -euo pipefail
OUT=$1; BB=$2; EYE=$3; NBD=$4; EXTRA=${5:-}
HERE=$(cd "$(dirname "$0")" && pwd)
GEN=${GEN_INIT_CPIO:?set GEN_INIT_CPIO to linux/usr/gen_init_cpio}
SRC=$HERE/rootfs
L=$(mktemp)
mode() { if [ -x "$1" ]; then echo 0755; else echo 0644; fi; }
{
for d in /bin /sbin /usr /usr/bin /usr/sbin /etc /proc /sys /dev /run /home /var /var/log /srv /mnt /opt /lib /nb; do echo "dir $d 0755 0 0"; done
echo "dir /tmp 1777 0 0"
echo "dir /root 0700 0 0"
echo "nod /dev/console 0600 0 0 c 5 1"
echo "nod /dev/null 0666 0 0 c 1 3"
echo "dir /home/agent 0755 1000 1000"
echo "dir /work 0755 1000 1000"
echo "dir /usr/local 0755 0 0"
echo "dir /usr/local/bin 0755 1000 1000"
echo "dir /usr/local/lib 0755 1000 1000"
echo "file /init $SRC/init 0755 0 0"
for f in passwd group hostname profile hosts motd; do echo "file /etc/$f $SRC/etc/$f 0644 0 0"; done
echo "dir /etc/nakedbox 0755 0 0"
echo "file /etc/nakedbox/console $SRC/etc/nakedbox/console 0755 0 0"
if [ -d "$SRC/overlay" ]; then
  (cd "$SRC/overlay" && find . -mindepth 1 | sort) | while read -r p; do
    q=${p#.}
    if [ -d "$SRC/overlay/$p" ]; then echo "dir $q 0755 0 0"
    else echo "file $q $SRC/overlay/$p $(mode "$SRC/overlay/$p") 0 0"; fi
  done
fi
echo "file /bin/busybox $BB 0755 0 0"
# its commands, from the box's busybox, or when that cannot run on this computer (an ARM box
# built on an Intel PC), from this computer's build of the same busybox
APPLETS=$("$BB" --list-full 2>/dev/null || "${BB_HOST:?$BB cannot run here: set BB_HOST to a busybox of the same version that can}" --list-full)
echo "$APPLETS" | while read -r p; do
  case "$p" in bin/busybox) continue;; esac
  echo "slink /$p /bin/busybox 0777 0 0"
done
echo "file /usr/bin/nakedeye $EYE 0755 0 0"
echo "file /sbin/nakedboxd $NBD 0755 0 0"
if [ -n "$EXTRA" ] && [ -d "$EXTRA" ]; then
  (cd "$EXTRA" && find . -mindepth 1 | sort) | while read -r p; do
    q=${p#.}
    if [ -d "$EXTRA/$p" ]; then echo "dir $q 0755 0 0"
    else echo "file $q $EXTRA/$p $(mode "$EXTRA/$p") 0 0"; fi
  done
fi
} | awk '!seen[$2]++' > "$L"
"$GEN" -t "${SOURCE_DATE_EPOCH:-1796083200}" "$L" > "$OUT"
rm -f "$L"
ls -la "$OUT"
