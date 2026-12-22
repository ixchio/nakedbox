# Third-party software inside nakedbox

nakedbox's own code (`src/`, `guest/`, `os/`, `docs/index.html`) is MIT licensed (see LICENSE).
The box it carries is built from these projects, which keep their own licenses:

| Part | Where it is | License | Source |
|---|---|---|---|
| Linux 6.8.12 kernel | `image/x86_64/kernel`, `image/aarch64/kernel` | GPL-2.0 | Ubuntu `linux-source-6.8.0` package (6.8.0-163.163) with `os/linux-nakedbox.patch`, built with `os/kernel/*.config` by `os/build.sh` |
| BusyBox 1.36.1 | inside `image/*/initramfs.cpio.gz` | GPL-2.0 | Ubuntu `busybox-static` package (1:1.36.1-6ubuntu3.1, amd64 and arm64), unmodified; source: `apt-get source busybox` or https://busybox.net |
| nakedeye 0.3.0 | inside `image/*/initramfs.cpio.gz` | MIT | https://github.com/ixchio/nakedeye (its released files, checked by sha256 in `os/build.sh`) |
| 32-bit Linux 6.8.12 kernel (in-tab demo) | `docs/nb-kernel.wasm` | GPL-2.0 | Ubuntu `linux-source-6.8.0` package (6.8.0-155.155) with the same patch, built with `os/tab-kernel.config` by `os/build.sh tab` |
| BusyBox 1.36.1 (in-tab demo) | inside `docs/nb-disk.wasm` | GPL-2.0 | Ubuntu `busybox-static` package (1:1.36.1-6ubuntu3.1, i386), unmodified |
| v86 (in-tab demo) | `docs/libv86.js`, `docs/v86.wasm` | BSD-2-Clause | https://github.com/copy/v86 (npm `v86` 0.5.494) |
| SeaBIOS (in-tab demo) | `docs/seabios.wasm`, `docs/vgabios.wasm` | LGPL-3.0 | from https://github.com/copy/v86/tree/master/bios |
| xterm.js (in-tab demo) | `docs/xterm.js`, `docs/xterm.css` | MIT | https://github.com/xtermjs/xterm.js (`@xterm/xterm` 5.5.0) |
| QEMU | not included: installed by you | GPL-2.0 | https://www.qemu.org |
| Docker images you pull | not included: downloaded by you, from their registry | their own | each image's own page |

The `.wasm` names in `docs/` are only file names: they are the 32-bit kernel and disk of the in-tab demo.
To get the exact source of the GPL parts, run `os/build.sh` on Ubuntu 24.04: it downloads the same packages, each checked against its checksum (older versions are kept at https://snapshot.ubuntu.com).
