#!/usr/bin/env python3
"""The installer, tried against good and bad downloads: python3 tests/test_install.py

It runs the real install.sh with every shell found here (dash, bash, zsh), with stand-ins for curl,
wget and uname, so nothing is downloaded and nothing outside a temporary folder changes.
"""
import hashlib, os, shutil, stat, subprocess, sys, tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
SCRIPT = (ROOT / "install.sh").read_bytes()
GOOD = b"#!/bin/sh\necho this is nakedbox\n"
OLD = b"#!/bin/sh\necho an older nakedbox\n"
FAILED = []
SYSTEM = "/usr/bin:/bin:/usr/sbin:/sbin"

# a stand-in for curl and wget: takes the last part of the address from the folder $SHELF
FETCH = """#!/bin/sh
out=; url=
while [ $# -gt 0 ]; do
  case "$1" in
    -o|-O) out=$2; shift ;;
    --proto) shift ;;
    http*) url=$1 ;;
  esac
  shift
done
echo "$url" >> "$SHELF/asked"
f="$SHELF/${url##*/}"
[ -f "$f" ] || exit 22
cat "$f" > "$out"
[ ! -f "$f.cut" ] || exit 18
"""


def check(ok, what, detail=None):
    print(f"  {'ok  ' if ok else 'FAIL'} {what}")
    if not ok:
        FAILED.append(what)
        if detail is not None:
            print("       " + str(detail)[:1500])


class Try:
    """One run of the installer, on a made-up computer."""

    def __init__(self, shell, tmp, *, os_name="Linux", arch="x86_64", files=None, env=None, script=SCRIPT,
                 fetcher="curl", without=(), old=None):
        self.home = Path(tempfile.mkdtemp(dir=tmp))
        shelf, self.bin, fake = self.home / "shelf", self.home / "bin", self.home / "fake"
        for d in (shelf, self.bin, fake):
            d.mkdir()
        for name, data in (files or {}).items():
            (shelf / name).write_bytes(data)
        if old is not None:
            (self.bin / "nakedbox").write_bytes(old)
        # only what a small system has, so a tool that is missing is really missing
        for t in "sh cat cut awk sed mktemp mkdir mv rm chmod wc tr sha256sum shasum openssl perl xattr".split():
            real = shutil.which(t, path=SYSTEM)
            if real and t not in without:
                (fake / t).symlink_to(real)
        (fake / fetcher).write_text(FETCH)
        (fake / "uname").write_text(f'#!/bin/sh\n[ "$1" = -s ] && echo {os_name} || echo {arch}\n')
        for t in (fetcher, "uname"):
            (fake / t).chmod(0o755)
        e = {"PATH": str(fake), "HOME": str(self.home), "SHELF": str(shelf), "NAKEDBOX_DIR": str(self.bin), **(env or {})}
        r = subprocess.run(shell, input=script, capture_output=True, env=e, cwd=self.home, timeout=60)
        self.code, self.text = r.returncode, (r.stdout + r.stderr).decode(errors="replace")
        self.asked = (shelf / "asked").read_text().split() if (shelf / "asked").exists() else []
        f = self.bin / "nakedbox"
        self.got = f.read_bytes() if f.exists() else None
        self.left = sorted(p.name for p in self.bin.iterdir() if p.name != "nakedbox")
        self.mode = stat.S_IMODE(f.stat().st_mode) if f.exists() else 0

    def refused(self, old=None):
        """It stopped with an error, and what was there before is still what is there."""
        return self.code != 0 and self.got == old and self.left == [] and "Installed" not in self.text

    def __repr__(self):
        return f"exit {self.code}, installed {self.got!r}, left {self.left}, asked {self.asked}\n{self.text}"


def main():
    shells = {}
    for s in ("sh", "dash", "bash", "zsh"):
        if p := shutil.which(s, path=SYSTEM):
            shells.setdefault(os.path.realpath(p), [p])
    name = "nakedbox-linux-x86_64"
    line = hashlib.sha256(GOOD).hexdigest().encode() + b"  " + name.encode() + b"\n"
    others = hashlib.sha256(b"x").hexdigest().encode() + b"  nakedbox-macos-arm64\n"
    fine = {name: GOOD, "SHA256SUMS": others + line}
    with tempfile.TemporaryDirectory(prefix="nbinstall-") as tmp:
        for sh in shells.values():
            print(f"\n{' '.join(sh)}")
            t = Try(sh, tmp, files=fine)
            check(t.code == 0 and t.got == GOOD and t.mode == 0o755 and t.left == [] and "Checked" in t.text, "a good download is checked and installed", t)
            t = Try(sh, tmp, files=fine, old=OLD)
            check(t.code == 0 and t.got == GOOD, "and replaces an older one", t)
            t = Try(sh, tmp, files={**fine, name: GOOD + b"#"}, old=OLD)
            check(t.refused(OLD) and "not the file the release promises" in t.text, "one byte too many: refused, the older one stays", t)
            t = Try(sh, tmp, files={name: GOOD}, old=OLD)
            check(t.refused(OLD), "no list of checksums: refused", t)
            t = Try(sh, tmp, files={name: GOOD, "SHA256SUMS": others}, old=OLD)
            check(t.refused(OLD), "a file the list does not name: refused", t)
            t = Try(sh, tmp, files={name: GOOD, "SHA256SUMS": b"<html>not found</html>\n"})
            check(t.refused(), "a web page in place of the list: refused", t)
            t = Try(sh, tmp, files={**fine, name: GOOD[:9], name + ".cut": b""}, old=OLD)
            check(t.refused(OLD), "a download that breaks off: refused", t)
            t = Try(sh, tmp, files={"SHA256SUMS": line})
            check(t.refused(), "nothing there to download: an error", t)
            t = Try(sh, tmp, files=fine, without=("sha256sum", "shasum", "openssl"))
            check(t.refused() and "to check the download with" in t.text, "no tool here to check with: refused, not skipped", t)
            for tool in ("sha256sum", "shasum", "openssl"):
                if shutil.which(tool, path=SYSTEM):
                    rest = [x for x in ("sha256sum", "shasum", "openssl") if x != tool]
                    good = Try(sh, tmp, files=fine, without=rest)
                    bad = Try(sh, tmp, files={**fine, name: GOOD + b"#"}, without=rest)
                    check(good.got == GOOD and bad.refused(), f"checks with {tool} alone", (good, bad))
            t = Try(sh, tmp, files=fine, fetcher="wget")
            check(t.code == 0 and t.got == GOOD, "works with wget too", t)

            urls = {}
            for o, a, want in (("Linux", "aarch64", "nakedbox-linux-arm64"), ("Darwin", "arm64", "nakedbox-macos-arm64"), ("Darwin", "x86_64", "nakedbox-macos-x86_64")):
                t = Try(sh, tmp, os_name=o, arch=a, files={want: GOOD, "SHA256SUMS": line.replace(name.encode(), want.encode())})
                urls[want] = t.got == GOOD and t.asked[0].endswith("/releases/latest/download/" + want)
            check(all(urls.values()), "takes the right file on ARM and on Macs", urls)
            t1 = Try(sh, tmp, os_name="Plan9", files=fine)
            t2 = Try(sh, tmp, arch="riscv64", files=fine)
            check(t1.refused() and t2.refused() and not t1.asked + t2.asked, "says so on a computer it has nothing for", (t1, t2))

            t1 = Try(sh, tmp, files=fine, env={"NAKEDBOX_VERSION": "v0.4.0"})
            t2 = Try(sh, tmp, files=fine, env={"NAKEDBOX_VERSION": "0.4.0"})
            t3 = Try(sh, tmp, files=fine, env={"NAKEDBOX_VERSION": "../../../../someone/else"})
            want = "https://github.com/ixchio/nakedbox/releases/download/v0.4.0/" + name
            check(t1.asked[:1] == t2.asked[:1] == [want] and t3.refused() and not t3.asked, "a certain release can be asked for", (t1, t2, t3))

            # curl | sh hands the shell the script as it comes in: a connection that breaks off
            # must not leave half an installer running
            lines = SCRIPT.splitlines(keepends=True)
            cuts = [b"".join(lines[:n]) for n in range(1, len(lines))] + [SCRIPT[: -len(b"main\n") + n] for n in range(3)]
            did = [n for n, part in enumerate(cuts) if (t := Try(sh, tmp, files=fine, script=part)).got is not None or t.left or t.asked]
            check(not did, f"cut off at any of {len(cuts)} places, it does nothing at all", did)
    print()
    if FAILED:
        print(f"{len(FAILED)} checks failed: " + "; ".join(FAILED))
        sys.exit(1)
    print("all installer checks passed")


main()
