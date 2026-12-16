#!/bin/sh
# nakedbox installer: picks the right download for your computer.
# curl -fsSL https://raw.githubusercontent.com/ixchio/nakedbox/main/install.sh | sh
set -e
REPO="ixchio/nakedbox"
os=$(uname -s); arch=$(uname -m)
case "$os" in
  Linux) os=linux ;;
  Darwin) os=macos ;;
  *) echo "nakedbox runs on Linux and macOS for now (you have $os)."; exit 1 ;;
esac
case "$arch" in
  x86_64|amd64) arch=x86_64 ;;
  arm64|aarch64) arch=arm64 ;;
  *) echo "Unsupported CPU: $arch"; exit 1 ;;
esac
url="https://github.com/$REPO/releases/latest/download/nakedbox-$os-$arch"
dir="${NAKEDBOX_DIR:-$HOME/.local/bin}"
mkdir -p "$dir"
echo "Downloading $url"
curl -fsSL "$url" -o "$dir/nakedbox"
chmod +x "$dir/nakedbox"
if [ "$os" = macos ]; then xattr -d com.apple.quarantine "$dir/nakedbox" 2>/dev/null || true; fi
echo "Installed nakedbox to $dir/nakedbox ($(wc -c < "$dir/nakedbox" | tr -d ' ') bytes)"
case ":$PATH:" in *":$dir:"*) ;; *) echo "Add it to your PATH:  export PATH=\"$dir:\$PATH\"" ;; esac
# the box is a 64-bit Linux of the same kind as this computer, so QEMU for this kind of CPU
if [ "$arch" = x86_64 ]; then qemu=qemu-system-x86_64; apt=qemu-system-x86; other=qemu-system-x86
else qemu=qemu-system-aarch64; apt=qemu-system-arm; other=qemu-system-aarch64; fi
if ! command -v $qemu >/dev/null 2>&1; then
  echo
  echo "nakedbox needs QEMU to run its tiny computers:"
  if [ "$os" = macos ]; then echo "  brew install qemu"; else echo "  sudo apt install $apt   (Fedora: sudo dnf install $other, Arch: sudo pacman -S $other)"; fi
fi
echo
echo "Try it:                  nakedbox"
echo "With Python and pip:     nakedbox --image python:3.12"
echo "Give it to Claude Code:  claude mcp add nakedbox -- $dir/nakedbox mcp --image python:3.12"
