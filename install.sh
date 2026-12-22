#!/bin/sh
# nakedbox installer: picks the right download for your computer, checks it against the
# release's list of checksums, and only then puts it in place.
#
#   curl -fsSL https://raw.githubusercontent.com/ixchio/nakedbox/main/install.sh | sh
#
# Settings, if you want them:
#   NAKEDBOX_VERSION=v0.4.0     a certain release (otherwise the newest)
#   NAKEDBOX_DIR=/some/folder   where it goes (otherwise ~/.local/bin)
set -eu

REPO="ixchio/nakedbox"
tmp=""

fail() {
  echo "nakedbox installer: $*" >&2
  exit 1
}

# get URL FILE
get() {
  if command -v curl >/dev/null 2>&1; then
    curl -fsSL --proto '=https' --tlsv1.2 -o "$2" "$1"
  elif command -v wget >/dev/null 2>&1; then
    wget -q -O "$2" "$1"
  else
    fail "this needs curl or wget"
  fi
}

# sha256 FILE: prints its checksum, or nothing when this computer has no tool for it
sha256() {
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum < "$1" | cut -d' ' -f1
  elif command -v shasum >/dev/null 2>&1; then
    shasum -a 256 < "$1" | cut -d' ' -f1
  elif command -v openssl >/dev/null 2>&1; then
    openssl dgst -sha256 < "$1" | sed 's/^.*= *//'
  fi
}

main() {
  os=$(uname -s)
  arch=$(uname -m)
  case "$os" in
    Linux) os=linux ;;
    Darwin) os=macos ;;
    *) fail "nakedbox runs on Linux and macOS for now (you have $os)." ;;
  esac
  case "$arch" in
    x86_64|amd64) arch=x86_64 ;;
    arm64|aarch64) arch=arm64 ;;
    *) fail "there is no nakedbox for this kind of CPU yet: $arch" ;;
  esac

  file="nakedbox-$os-$arch"
  version="${NAKEDBOX_VERSION:-latest}"
  case "$version" in
    latest) from="https://github.com/$REPO/releases/latest/download" ;;
    v[0-9]*) from="https://github.com/$REPO/releases/download/$version" ;;
    [0-9]*) from="https://github.com/$REPO/releases/download/v$version" ;;
    *) fail "NAKEDBOX_VERSION should look like v0.4.0, not $version" ;;
  esac

  dir="${NAKEDBOX_DIR:-$HOME/.local/bin}"
  mkdir -p "$dir"
  # in the same folder, so the last step is one move: never half a file, and boxes that are
  # running keep the program they were started with
  tmp=$(mktemp -d "$dir/.nakedbox-install.XXXXXX")
  trap 'rm -rf "$tmp"' EXIT
  trap 'exit 1' HUP INT TERM

  echo "Downloading $from/$file"
  get "$from/$file" "$tmp/nakedbox" || fail "could not download it. Is this computer online?"
  get "$from/SHA256SUMS" "$tmp/SHA256SUMS" || fail "could not download the list of checksums, so nothing was installed."

  want=$(awk -v f="$file" '$2 == f || $2 == "*" f { print $1; exit }' "$tmp/SHA256SUMS")
  got=$(sha256 "$tmp/nakedbox")
  [ -n "$got" ] || fail "this computer has no sha256sum, shasum or openssl to check the download with, so nothing was installed."
  [ -n "$want" ] || fail "$file is not in the release's list of checksums, so nothing was installed."
  if [ "$got" != "$want" ]; then
    echo "  the release says: $want" >&2
    echo "  this file is:     $got" >&2
    fail "the download is not the file the release promises, so nothing was installed. Try again; if it stays like this, tell us: https://github.com/$REPO/issues"
  fi
  echo "Checked: it is the file the release promises (sha256 $got)"

  chmod 755 "$tmp/nakedbox"
  if [ "$os" = macos ]; then xattr -d com.apple.quarantine "$tmp/nakedbox" 2>/dev/null || true; fi
  mv -f "$tmp/nakedbox" "$dir/nakedbox"
  echo "Installed nakedbox to $dir/nakedbox ($(wc -c < "$dir/nakedbox" | tr -d ' ') bytes)"
  case ":$PATH:" in
    *":$dir:"*) ;;
    *) echo "Add it to your PATH:  export PATH=\"$dir:\$PATH\"" ;;
  esac

  # the box is a 64-bit Linux of the same kind as this computer, so QEMU for this kind of CPU
  if [ "$arch" = x86_64 ]; then
    qemu="qemu-system-x86_64"; apt="qemu-system-x86"; other="qemu-system-x86"
  else
    qemu="qemu-system-aarch64"; apt="qemu-system-arm"; other="qemu-system-aarch64"
  fi
  if ! command -v $qemu >/dev/null 2>&1; then
    echo
    echo "nakedbox needs QEMU to run its tiny computers:"
    if [ "$os" = macos ]; then
      echo "  brew install qemu"
    else
      echo "  sudo apt install $apt   (Fedora: sudo dnf install $other, Arch: sudo pacman -S $other)"
    fi
  fi
  echo
  echo "Check that it works:     nakedbox doctor"
  echo "Try it:                  nakedbox"
  echo "With Python and pip:     nakedbox --image python:3.12"
  echo "Give it to Claude Code:  claude mcp add nakedbox -- $dir/nakedbox mcp --image python:3.12"
}

# On the last line on purpose: if this script was cut off on its way to you, nothing runs.
main
