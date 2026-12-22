#!/usr/bin/env python3
"""Boxes made with an older nakedbox must carry on in this one: with their files, their installs
and their settings. And back again, for somebody who has to go back a version.

usage: python3 tests/e2e_upgrade.py path/to/older/nakedbox path/to/nakedbox

It has a NAKEDBOX_HOME of its own, so it never touches your boxes. NB_TEST_IMAGE=off leaves out
the image box (it needs the internet)."""

import json
import os
import shutil
import subprocess
import sys
import tempfile

OLD, NEW = (os.path.abspath(p) for p in sys.argv[1:3])
HOME = tempfile.mkdtemp(prefix="nbupgrade-")
ENV = dict(os.environ, NAKEDBOX_HOME=HOME, NO_COLOR="1")
IMAGE = os.environ.get("NB_TEST_IMAGE", "python:3.12-slim")
FAILED = []


def nb(which, *args, timeout=300):
    r = subprocess.run([which, *args], env=ENV, stdin=subprocess.DEVNULL, capture_output=True, text=True, errors="replace", timeout=timeout)
    return r.returncode, r.stdout, r.stderr


def check(ok, what, detail=""):
    print(("  ok   " if ok else "  FAIL ") + what + ("" if ok else f"\n       {str(detail)[:1200]}"), flush=True)
    if not ok:
        FAILED.append(what)


def boxes(which):
    return {b["name"]: b for b in json.loads(nb(which, "ls", "--json")[1])["boxes"]}


def main():
    v_old, v_new = nb(OLD, "--version")[1].strip(), nb(NEW, "--version")[1].strip()
    print(f"{v_old} -> {v_new}")
    names = ["keep"]
    r = nb(OLD, "new", "keep", "--cpus", "2", "--mem", "300M", "--disk", "3G")
    check(r[0] == 0, f"a box made with {v_old}", r)
    nb(OLD, "run", "--box", "keep", "mkdir -p /work/deep/er; echo from-before | tee /work/note > /work/deep/er/note")
    if IMAGE != "off":
        names.append("img")
        r = nb(OLD, "new", "img", "--image", IMAGE)
        check(r[0] == 0, f"and one from {IMAGE}", r)
        nb(OLD, "run", "--box", "img", "echo from-before > /etc/note")

    def same(which, when):
        r = nb(which, "run", "--box", "keep", "cat /work/note /work/deep/er/note")
        check(r[1].split() == ["from-before"] * 2, f"{when}: the box still has its files", r)
        if IMAGE != "off":
            r = nb(which, "run", "--box", "img", "cat /etc/note")
            check(r[1].split() == ["from-before"], f"{when}: so does the image box", r)

    before = boxes(OLD)
    now = boxes(NEW)
    check(all(now.get(n, {}).get("state") == "running" for n in names), "the new nakedbox sees them running", now)
    same(NEW, "while they still run on the old one")
    r = nb(NEW, "restart", "--all")
    now = boxes(NEW)
    check(r[0] == 0 and all(now[n]["state"] == "running" for n in names), "restarted by the new one", r)
    keys = ("cpus", "mem_mb", "disk_mb", "image")
    check(all(now[n].get(k) == before[n].get(k) for n in names for k in keys), "with the same CPUs, memory, disk and image", (before, now))
    same(NEW, "in the new one")
    r = nb(NEW, "run", "--box", "keep", "echo from-now > /work/later; nproc")
    check(r[1].strip() == "2", "and works", r)
    nb(NEW, "stop", "--all")
    r = nb(OLD, "start", "--all")
    check(r[0] == 0, "back to the old one: they start there too", r)
    same(OLD, "back in the old one")
    r = nb(OLD, "run", "--box", "keep", "cat /work/later")
    check(r[1].strip() == "from-now", "with what the new one wrote", r)


try:
    main()
finally:
    nb(NEW, "rm", "--all")
    shutil.rmtree(HOME, ignore_errors=True)
print(f"\n{len(FAILED)} checks failed: {'; '.join(FAILED)}" if FAILED else "\nall upgrade checks passed")
sys.exit(1 if FAILED else 0)
