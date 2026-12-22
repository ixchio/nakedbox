#!/bin/bash
# Rebuild the box itself from source: a 64-bit Linux kernel and the box's own files, for
# Intel/AMD computers (image/x86_64) and for ARM computers, Apple silicon Macs too
# (image/aarch64). For Ubuntu 24.04 on x86_64. Takes about 8 minutes on 4 cores.
#
#   sudo os/build.sh deps     # once: compilers
#   os/build.sh               # both kinds, into image/
#   os/build.sh x86_64        # just one kind (or aarch64)
#   os/build.sh tab           # the 32-bit box of the browser tab demo, into docs/
#
# Then build nakedbox itself: cargo build --release
#
# You get the same files as the ones in this repository, byte for byte, so nobody has to
# believe that they are what they say: everything that goes in is named here with its version
# and checksum, and no build times, user names or folders come out. GitHub builds the box again
# and compares whenever something in it changes (.github/workflows/box.yml).
# shellcheck disable=SC2034 # (the checksums are looked up by name)
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/.." && pwd)
WORK=${WORK:-$ROOT/target/os}
# Ubuntu's source of Linux 6.8.12, and Ubuntu's static BusyBox. Where they are when Ubuntu
# has moved on to newer ones: its archive as it was on that day.
KVER=6.8.0
KPKG=6.8.0-163.163
KSHA=2c5503b9f1e8a7793371e1dfba3def3e6fca7b20e51528ee53e3c96adea79a45
BUSYBOX=1.36.1-6ubuntu3.1
BB_SHA_amd64=944b2728f53ceb3916cec2c962873c9951e612408099601751db2a0a5d81e0ed
BB_SHA_arm64=d96535e0402c011e0ee43449799df2f4504d44b842e4f2b3a6cbc845508eaafc
BB_SHA_i386=39c410d5bc570ce2a4e14055bcf021afbae75bc0efe850634138234828b3416a
SNAPSHOT=https://snapshot.ubuntu.com/ubuntu/20261222T060000Z
# the nakedeye release files the box carries (github.com/ixchio/nakedeye)
NAKEDEYE=v0.3.0
EYE_SHA_x86_64=558b5a4791d9c6c228233418666ea9c6f11dd09c2799673d12c85ae7add38a82
EYE_SHA_aarch64=47effd7b33517116ee3573c7bda028ee5257703c27dae486c928fc3a1e19b1b6
# the Rust that builds nakedboxd (rustup fetches it when it is not here)
RUST=1.97.0

if [ "${1:-}" = deps ]; then
  apt-get update
  apt-get install -y gcc make flex bison bc libelf-dev cpio bzip2 gzip patch curl gcc-aarch64-linux-gnu
  exit 0
fi
mkdir -p "$WORK"

# what would otherwise differ from one build to the next
export LC_ALL=C TZ=UTC SOURCE_DATE_EPOCH=1796083200
export KBUILD_BUILD_TIMESTAMP="@$SOURCE_DATE_EPOCH" KBUILD_BUILD_USER=nakedbox KBUILD_BUILD_HOST=nakedbox KBUILD_BUILD_VERSION=1
export RUSTUP_TOOLCHAIN=$RUST
export RUSTFLAGS="--remap-path-prefix=${CARGO_HOME:-$HOME/.cargo}=/cargo --remap-path-prefix=$ROOT/guest=/nakedboxd"
GCC=$(gcc -dumpversion)
[ "${GCC%%.*}" = 13 ] || echo "os/build.sh: this is gcc $GCC, not Ubuntu 24.04's gcc 13: the kernels will work, but not be the same byte for byte" >&2

# fetch FILE SHA256 ADDRESS...: get it from the first address that has it, and check it
fetch() {
  local file=$1 sha=$2 url
  shift 2
  if [ ! -f "$file" ]; then
    for url in "$@"; do
      if curl -fsSL --retry 2 -o "$file.part" "$url"; then break; fi
    done
    if ! echo "$sha  $file.part" | sha256sum -c - >/dev/null; then
      echo "os/build.sh: ${file##*/} could not be downloaded, or is not the file it should be" >&2
      exit 1
    fi
    mv "$file.part" "$file"
  fi
}

# Linux 6.8 source with nakedbox's two small changes (os/linux-nakedbox.patch says why)
src() {
  if [ -d "$WORK/linux" ] && [ "$(cat "$WORK/linux/.nakedbox-source" 2>/dev/null)" != $KPKG ]; then
    echo "os/build.sh: $WORK/linux is another version of Linux. Delete it and run this again." >&2
    exit 1
  fi
  if [ ! -d "$WORK/linux" ]; then
    local deb="$WORK/linux-source_$KPKG.deb" pool="pool/main/l/linux/linux-source-${KVER}_${KPKG}_all.deb"
    fetch "$deb" $KSHA "http://archive.ubuntu.com/ubuntu/$pool" "$SNAPSHOT/$pool"
    dpkg-deb --fsys-tarfile "$deb" | tar xO ./usr/src/linux-source-$KVER/linux-source-$KVER.tar.bz2 | tar xj -C "$WORK"
    echo $KPKG > "$WORK/linux-source-$KVER/.nakedbox-source"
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

# Ubuntu's static BusyBox for amd64, arm64 or i386, downloaded once: prints where it is.
busybox() {
  local BB="$WORK/busybox-$1/usr/bin/busybox"
  if [ ! -x "$BB" ]; then
    local deb="$WORK/busybox-static_${BUSYBOX}_$1.deb" pool="pool/main/b/busybox/busybox-static_${BUSYBOX}_$1.deb" url sha="BB_SHA_$1"
    if [ "$1" = arm64 ]; then url=http://ports.ubuntu.com/ubuntu-ports; else url=http://archive.ubuntu.com/ubuntu; fi
    fetch "$deb" "${!sha}" "$url/$pool" "$SNAPSHOT/$pool"
    dpkg-deb -x "$deb" "$WORK/busybox-$1"
  fi
  echo "$BB"
}

# One kind of box: x86_64 or aarch64.
build() {
  local A=$1 KARCH CROSS DEB TARGET DLARCH OUT="$ROOT/image/$1" O="$WORK/k-$1"
  case $A in
    x86_64) KARCH=x86_64; CROSS=""; DEB=amd64; DLARCH=x86_64; TARGET=x86_64-unknown-linux-musl;;
    aarch64) KARCH=arm64; CROSS="aarch64-linux-gnu-"; DEB=arm64; DLARCH=arm64; TARGET=aarch64-unknown-linux-musl;;
  esac
  mkdir -p "$O" "$OUT"
  # (the kernel notes which compiler built it: without Ubuntu's package number, which changes)
  local KMAKE=(make -C "$WORK/linux" O="$O" ARCH="$KARCH" CROSS_COMPILE="$CROSS" CC_VERSION_TEXT="gcc $GCC")

  # 1. the kernel: tinyconfig plus what os/kernel/*.config turns on
  "${KMAKE[@]}" tinyconfig >/dev/null
  "$WORK/linux/scripts/kconfig/merge_config.sh" -m -O "$O" "$O/.config" "$ROOT/os/kernel/common.config" "$ROOT/os/kernel/$A.config" >/dev/null
  "${KMAKE[@]}" olddefconfig >/dev/null
  # every setting asked for must really be there (Kconfig drops what it cannot satisfy)
  grep -hE '^CONFIG_' "$ROOT/os/kernel/common.config" "$ROOT/os/kernel/$A.config" | while IFS='=' read -r k v; do
    if [ "$v" = n ]; then
      ! grep -q "^$k=" "$O/.config" || { echo "os/build.sh: $A kernel: $k is on but should be off" >&2; exit 1; }
    else
      grep -qx "$k=$v" "$O/.config" || { echo "os/build.sh: $A kernel: $k is not $v" >&2; exit 1; }
    fi
  done
  if [ "$A" = x86_64 ]; then
    "${KMAKE[@]}" -j"$(nproc)" bzImage
    cp "$O/arch/x86/boot/bzImage" "$OUT/kernel"
  else
    "${KMAKE[@]}" -j"$(nproc)" Image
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
  fetch "$EYE" "${!SHA}" "https://github.com/ixchio/nakedeye/releases/download/$NAKEDEYE/nakedeye-linux-$DLARCH"

  # 4. nakedboxd, the brain inside the box
  rustup target add $TARGET >/dev/null
  (cd "$ROOT/guest" && CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER=aarch64-linux-gnu-gcc cargo build --release --locked --target $TARGET)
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
  local BB
  BB=$(busybox i386)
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
