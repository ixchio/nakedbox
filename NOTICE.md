# Third-party software inside nakedbox

nakedbox's own code (`src/`, `guest/`, `os/`, `docs/index.html`) is MIT licensed (see LICENSE).
The box it carries is built from these projects, which keep their own licenses:

| Part | Where it is | License | Source |
|---|---|---|---|
| Linux 6.8.12 kernel | `image/bzImage` | GPL-2.0 | Ubuntu `linux-source-6.8.0` package (6.8.0-155.155), built with `os/kernel.config` by `os/build.sh` |
| BusyBox 1.36.1 | inside `image/initramfs.cpio.gz` | GPL-2.0 | Ubuntu `busybox-static` package (1:1.36.1-6ubuntu3.1, i386), unmodified; source: `apt-get source busybox` or https://busybox.net |
| nakedeye | inside `image/initramfs.cpio.gz` | MIT | https://github.com/ixchio/nakedeye |
| v86 (in-tab demo) | `docs/libv86.js`, `docs/v86.wasm` | BSD-2-Clause | https://github.com/copy/v86 (npm `v86` 0.5.494) |
| SeaBIOS (in-tab demo) | `docs/seabios.wasm`, `docs/vgabios.wasm` | LGPL-3.0 | from https://github.com/copy/v86/tree/master/bios |
| xterm.js (in-tab demo) | `docs/xterm.js`, `docs/xterm.css` | MIT | https://github.com/xtermjs/xterm.js (`@xterm/xterm` 5.5.0) |
| QEMU | not included: installed by you | GPL-2.0 | https://www.qemu.org |

The `.wasm` names in `docs/` are only file names: the kernel and disk there are the same files as in `image/`.
To get the exact source of the GPL parts, run `sudo os/build.sh deps` on Ubuntu 24.04: it fetches the same packages.
