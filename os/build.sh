#!/bin/bash
# Rebuild the box itself from source: a 64-bit Linux kernel and the box's own files, for
# Intel/AMD computers (image/x86_64) and for ARM computers, Apple silicon Macs too
# (image/aarch64). Tested on Ubuntu 24.04 x86_64. Takes about 8 minutes on 4 cores.
#
#   sudo os/build.sh deps     # once: compilers, Linux source
#   os/build.sh               # both kinds, into image/
#   os/build.sh x86_64        # just one kind (or aarch64)
#   os/build.sh tab           # the 32-bit box of the browser tab demo, into docs/
#
# Then build nakedbox itself: cargo build --release
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/.." && pwd)
WORK=${WORK:-$ROOT/target/os}
KVER=6.8.0
BUSYBOX=1.36.1-6ubuntu3.1
NAKEDEYE=v0.3.0
# sha256 of the nakedeye release files the box carries (github.com/ixchio/nakedeye)
EYE_SHA_x86_64=558b5a4791d9c6c228233418666ea9c6f11dd09c2799673d12c85ae7add38a82
EYE_SHA_aarch64=47effd7b33517116ee3573c7bda028ee5257703c27dae486c928fc3a1e19b1b6
mkdir -p "$WORK"

if [ "${1:-}" = deps ]; then
  apt-get update
  apt-get install -y linux-source-$KVER flex bison bc libelf-dev cpio gzip patch curl gcc-aarch64-linux-gnu
  exit 0
fi

# Linux 6.8 source with nakedbox's two small changes (os/linux-nakedbox.patch says why)
src() {
  if [ ! -d "$WORK/linux" ]; then
    tar xjf /usr/src/linux-source-$KVER/linux-source-$KVER.tar.bz2 -C "$WORK"
    mv "$WORK/linux-source-$KVER" "$WORK/linux"
  fi
  if ! cmp -s "$ROOT/os/linux-nakedbox.patch" "$WORK/linux/.nakedbox-patch"; then
    if [ -f "$WORK/linux/.nakedbox-patch" ]; then
      echo "os/build.sh: os/linux-nakedbox.patch changed. Delete $WORK/linux and run this again." >&2
      exit 1
    fi
    patch -p1 --forward -d "$WORK/linux" < "$ROOT/os/linux-nakedbox.patch"
    cp "$ROOT/os/linux-nakedbox.patch" "$WORK/linux/.nakedbox-patch"
  fi
}

# Ubuntu's static BusyBox for amd64 or arm64, downloaded once: prints where it is.
busybox() {
  local BB="$WORK/busybox-$1/usr/bin/busybox"
  if [ ! -x "$BB" ]; then
    local deb="$WORK/busybox-static_${BUSYBOX}_$1.deb" url
    if [ "$1" = amd64 ]; then url=http://archive.ubuntu.com/ubuntu; else url=http://ports.ubuntu.com/ubuntu-ports; fi
    curl -fsSL -o "$deb" "$url/pool/main/b/busybox/busybox-static_${BUSYBOX}_$1.deb"
    dpkg-deb -x "$deb" "$WORK/busybox-$1"
  fi
  echo "$BB"
}

# One kind of box: x86_64 or aarch64.
build() {
  local A=$1 KARCH CROSS DEB TARGET OUT="$ROOT/image/$1" O="$WORK/k-$1"
  case $A in
    x86_64) KARCH=x86_64; CROSS=; DEB=amd64; TARGET=x86_64-unknown-linux-musl;;
    aarch64) KARCH=arm64; CROSS=aarch64-linux-gnu-; DEB=arm64; TARGET=aarch64-unknown-linux-musl;;
  esac
  mkdir -p "$O" "$OUT"

  # 1. the kernel: tinyconfig plus what os/kernel/*.config turns on
  make -C "$WORK/linux" O="$O" ARCH=$KARCH CROSS_COMPILE=$CROSS tinyconfig >/dev/null
  "$WORK/linux/scripts/kconfig/merge_config.sh" -m -O "$O" "$O/.config" "$ROOT/os/kernel/common.config" "$ROOT/os/kernel/$A.config" >/dev/null
  make -C "$WORK/linux" O="$O" ARCH=$KARCH CROSS_COMPILE=$CROSS olddefconfig >/dev/null
  # every setting asked for must really be there (Kconfig drops what it cannot satisfy)
  grep -hE '^CONFIG_' "$ROOT/os/kernel/common.config" "$ROOT/os/kernel/$A.config" | while IFS== read -r k v; do
    if [ "$v" = n ]; then
      ! grep -q "^$k=" "$O/.config" || { echo "os/build.sh: $A kernel: $k is on but should be off" >&2; exit 1; }
    else
      grep -qx "$k=$v" "$O/.config" || { echo "os/build.sh: $A kernel: $k is not $v" >&2; exit 1; }
    fi
  done
  if [ $A = x86_64 ]; then
    make -C "$WORK/linux" O="$O" ARCH=$KARCH -j"$(nproc)" bzImage
    cp "$O/arch/x86/boot/bzImage" "$OUT/kernel"
  else
    make -C "$WORK/linux" O="$O" ARCH=$KARCH CROSS_COMPILE=$CROSS -j"$(nproc)" Image
    gzip -9 -n -c "$O/arch/arm64/boot/Image" > "$OUT/kernel"
  fi

  # 2. BusyBox: Ubuntu's static build (and this computer's own build of it, which lists the
  #    same commands when the box's one cannot run here)
  local BB HOSTDEB
  BB=$(busybox $DEB)
  case $(uname -m) in x86_64) HOSTDEB=amd64;; aarch64|arm64) HOSTDEB=arm64;; *) HOSTDEB=;; esac
  if [ -n "$HOSTDEB" ]; then BB_HOST=$(busybox $HOSTDEB); export BB_HOST; fi

  # 3. nakedeye, the box's browser: its released file, checked
  local EYE="$WORK/nakedeye-$NAKEDEYE-$A" SHA="EYE_SHA_$A"
  if [ ! -x "$EYE" ]; then
    curl -fsSL -o "$EYE.part" "https://github.com/ixchio/nakedeye/releases/download/$NAKEDEYE/nakedeye-linux-$( [ $A = x86_64 ] && echo x86_64 || echo arm64 )"
    echo "${!SHA}  $EYE.part" | sha256sum -c - >/dev/null
    chmod +x "$EYE.part"
    mv "$EYE.part" "$EYE"
  fi

  # 4. nakedboxd, the brain inside the box
  rustup target add $TARGET >/dev/null
  (cd "$ROOT/guest" && CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER=aarch64-linux-gnu-gcc cargo build --release --target $TARGET)
  local NBD="$ROOT/guest/target/$TARGET/release/nakedboxd"

  # 5. the box's files: one cpio archive the kernel unpacks into memory
  GEN_INIT_CPIO="$O/usr/gen_init_cpio" "$ROOT/os/mkinitramfs.sh" "$WORK/initramfs-$A.cpio" "$BB" "$EYE" "$NBD"
  gzip -9 -n -c "$WORK/initramfs-$A.cpio" > "$OUT/initramfs.cpio.gz"
  ls -l "$OUT"
}

# The browser tab demo runs in v86, which emulates a 32-bit PC: its own small 32-bit box.
tab() {
  local O="$WORK/k-tab" TARGET=i686-unknown-linux-musl
  mkdir -p "$O"
  cp "$ROOT/os/tab-kernel.config" "$O/.config"
  make -C "$WORK/linux" O="$O" ARCH=i386 olddefconfig >/dev/null
  make -C "$WORK/linux" O="$O" ARCH=i386 -j"$(nproc)" bzImage
  local BB="$WORK/busybox-i386/usr/bin/busybox"
  if [ ! -x "$BB" ]; then
    curl -fsSL -o "$WORK/bb-i386.deb" "http://archive.ubuntu.com/ubuntu/pool/main/b/busybox/busybox-static_${BUSYBOX}_i386.deb"
    dpkg-deb -x "$WORK/bb-i386.deb" "$WORK/busybox-i386"
  fi
  export CC_i686_unknown_linux_musl=gcc CFLAGS_i686_unknown_linux_musl=-m32
  rustup target add $TARGET >/dev/null
  if [ ! -d "$WORK/nakedeye-src" ]; then
    git clone --depth 1 --branch v0.2.0 https://github.com/ixchio/nakedeye "$WORK/nakedeye-src"
  fi
  (cd "$WORK/nakedeye-src" && cargo build --release --target $TARGET)
  (cd "$ROOT/guest" && cargo build --release --target $TARGET)
  GEN_INIT_CPIO="$O/usr/gen_init_cpio" "$ROOT/os/mkinitramfs.sh" "$WORK/initramfs-tab.cpio" "$BB" \
    "$WORK/nakedeye-src/target/$TARGET/release/nakedeye" "$ROOT/guest/target/$TARGET/release/nakedboxd"
  cp "$O/arch/x86/boot/bzImage" "$ROOT/docs/nb-kernel.wasm"
  gzip -9 -n -c "$WORK/initramfs-tab.cpio" > "$ROOT/docs/nb-disk.wasm"
  # the tab demo shows download progress against these sizes
  sed -i "s/^const SIZES = {.*};$/const SIZES = {'nb-kernel.wasm': $(stat -c %s "$ROOT/docs/nb-kernel.wasm"), 'nb-disk.wasm': $(stat -c %s "$ROOT/docs/nb-disk.wasm")};/" "$ROOT/docs/index.html"
}

src
case "${1:-all}" in
  all) build x86_64; build aarch64;;
  x86_64|aarch64) build "$1";;
  tab) tab;;
  *) echo "usage: os/build.sh [deps|all|x86_64|aarch64|tab]" >&2; exit 2;;
esac
echo "Now build nakedbox itself: cargo build --release"
