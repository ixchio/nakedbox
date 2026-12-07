#!/bin/bash
# Rebuild the box itself (image/bzImage and image/initramfs.cpio.gz) from source.
# Tested on Ubuntu 24.04 x86_64. Takes about 5 minutes on 4 cores.
# (deps installs gcc-multilib, which Ubuntu does not allow next to the arm64 cross compiler.)
#
#   sudo os/build.sh deps     # once: compilers, Linux source, BusyBox
#   os/build.sh               # build everything into image/ and docs/
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/.." && pwd)
WORK=${WORK:-$ROOT/target/os}
KVER=6.8.0
mkdir -p "$WORK"

if [ "${1:-}" = deps ]; then
  dpkg --add-architecture i386
  apt-get update
  apt-get install -y linux-source-$KVER gcc-multilib flex bison bc libelf-dev cpio gzip musl-tools patch
  (cd "$WORK" && apt-get download busybox-static:i386)
  exit 0
fi

# 1. Linux 6.8 for 32-bit x86, tiny config (see os/kernel-fragment.config for what is on)
if [ ! -d "$WORK/linux" ]; then
  tar xjf /usr/src/linux-source-$KVER/linux-source-$KVER.tar.bz2 -C "$WORK"
  mv "$WORK/linux-source-$KVER" "$WORK/linux"
fi
# Two small changes to the kernel's source, both for start-up time on computers without hardware
# speedup: the box is told its timer's speed instead of measuring it, and it keeps its start-up
# code instead of overwriting it. The reasons are written in os/linux-nakedbox.patch.
if ! cmp -s "$ROOT/os/linux-nakedbox.patch" "$WORK/linux/.nakedbox-patch"; then
  if [ -f "$WORK/linux/.nakedbox-patch" ]; then
    echo "os/build.sh: os/linux-nakedbox.patch changed. Delete $WORK/linux and run this again." >&2
    exit 1
  fi
  patch -p1 --forward -d "$WORK/linux" < "$ROOT/os/linux-nakedbox.patch"
  cp "$ROOT/os/linux-nakedbox.patch" "$WORK/linux/.nakedbox-patch"
  rm -f "$WORK/linux/arch/x86/boot/bzImage"
fi
if [ ! -f "$WORK/linux/arch/x86/boot/bzImage" ] || [ "$ROOT/os/kernel.config" -nt "$WORK/linux/arch/x86/boot/bzImage" ]; then
  cp "$ROOT/os/kernel.config" "$WORK/linux/.config"
  make -C "$WORK/linux" ARCH=i386 olddefconfig >/dev/null
  make -C "$WORK/linux" ARCH=i386 -j"$(nproc)" bzImage
fi

# 2. BusyBox (Ubuntu's static i386 build)
BB="$WORK/busybox/usr/bin/busybox"
if [ ! -x "$BB" ]; then
  deb=$(ls "$WORK"/busybox-static_*_i386.deb | head -1)
  dpkg-deb -x "$deb" "$WORK/busybox"
fi

# 3. nakedeye, the box's browser, for 32-bit x86
export CC_i686_unknown_linux_musl=gcc CFLAGS_i686_unknown_linux_musl=-m32
rustup target add i686-unknown-linux-musl >/dev/null
NAKEDEYE_VERSION=${NAKEDEYE_VERSION:-v0.2.0}
if [ ! -d "$WORK/nakedeye" ]; then
  git clone --depth 1 --branch "$NAKEDEYE_VERSION" https://github.com/ixchio/nakedeye "$WORK/nakedeye"
fi
(cd "$WORK/nakedeye" && cargo build --release --target i686-unknown-linux-musl)
EYE="$WORK/nakedeye/target/i686-unknown-linux-musl/release/nakedeye"

# 4. nakedboxd, the brain inside the box
(cd "$ROOT/guest" && cargo build --release --target i686-unknown-linux-musl)
NBD="$ROOT/guest/target/i686-unknown-linux-musl/release/nakedboxd"

# 5. the disk: one cpio archive the kernel unpacks into memory
GEN_INIT_CPIO="$WORK/linux/usr/gen_init_cpio" "$ROOT/os/mkinitramfs.sh" "$WORK/initramfs.cpio" "$BB" "$EYE" "$NBD"
gzip -9 -n -c "$WORK/initramfs.cpio" > "$ROOT/image/initramfs.cpio.gz"
cp "$WORK/linux/arch/x86/boot/bzImage" "$ROOT/image/bzImage"
cp "$ROOT/image/bzImage" "$ROOT/docs/nb-kernel.wasm"
cp "$ROOT/image/initramfs.cpio.gz" "$ROOT/docs/nb-disk.wasm"
# the tab demo shows download progress against these sizes
sed -i "s/^const SIZES = {.*};$/const SIZES = {'nb-kernel.wasm': $(stat -c %s "$ROOT/image/bzImage"), 'nb-disk.wasm': $(stat -c %s "$ROOT/image/initramfs.cpio.gz")};/" "$ROOT/docs/index.html"
ls -l "$ROOT/image"
echo "Now build nakedbox itself: cargo build --release"
