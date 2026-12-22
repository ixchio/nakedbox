#!/usr/bin/env python3
"""End-to-end test of many boxes: sizes, background boxes, restart, pause,
agents (own box and --box NAME), isolation between boxes, and the panel API.

usage: python3 tests/e2e_fleet.py path/to/nakedbox
Runs in its own NAKEDBOX_HOME, so it never touches your boxes."""

import json
import os
import re
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request

NB = os.path.abspath(sys.argv[1] if len(sys.argv) > 1 else "target/release/nakedbox")
HOME = tempfile.mkdtemp(prefix="nbfleet-")
ENV = dict(os.environ, NAKEDBOX_HOME=HOME, NO_COLOR="1")
failed = []
PANELS = []


def run_base():
    x = 2166136261
    for c in HOME.encode():
        x ^= c
        x = (x * 16777619) & 0xFFFFFFFF
    return f"/tmp/nakedbox-{os.getuid()}-{x:08x}"


def check(ok, what, detail=""):
    print(("  ok   " if ok else "  FAIL ") + what + ("" if ok else f"\n       {detail}"))
    if not ok:
        failed.append(what)


def nb(*args, timeout=300, check_ok=True):
    r = subprocess.run([NB, *args], env=ENV, capture_output=True, text=True, timeout=timeout)
    if check_ok and r.returncode != 0:
        print(f"    $ nakedbox {' '.join(args)} -> {r.returncode}\n{r.stdout}{r.stderr}")
    return r


def boxes():
    return {b["name"]: b for b in json.loads(nb("ls", "--json").stdout)["boxes"]}


def run_in(name, cmd, **kw):
    return nb("run", "--box", name, cmd, **kw)


class Mcp:
    def __init__(self, *args, client="e2e-agent"):
        self.p = subprocess.Popen([NB, "mcp", *args], env=ENV, stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True, bufsize=1)
        self.n = 0
        self.req("initialize", {"protocolVersion": "2025-06-18", "clientInfo": {"name": client, "version": "1.0"}, "capabilities": {}})

    def req(self, method, params):
        self.n += 1
        self.p.stdin.write(json.dumps({"jsonrpc": "2.0", "id": self.n, "method": method, "params": params}) + "\n")
        self.p.stdin.flush()
        return json.loads(self.p.stdout.readline())

    def tool(self, name, **args):
        r = self.req("tools/call", {"name": name, "arguments": args})["result"]
        return r["content"][0]["text"], r["isError"]

    def close(self):
        self.p.stdin.close()
        self.p.wait(timeout=30)


def main():
    print(f"nakedbox fleet test · {NB} · home {HOME}")

    print("\n1. make three boxes with chosen sizes, all at once")
    t = time.time()
    r = nb("new", "--count", "3", "--cpus", "2", "--mem", "512M", "--disk", "1G")
    check(r.returncode == 0 and r.stdout.count("ready in") == 3, "nakedbox new --count 3 starts three boxes", r.stdout + r.stderr)
    print(f"    three boxes ready in {time.time() - t:.1f} s")
    b = boxes()
    check(sorted(b) == ["box-1", "box-2", "box-3"], "they are named box-1..box-3", str(sorted(b)))
    check(all(x["state"] == "running" and x["cpus"] == 2 and x["mem_mb"] == 512 and x["disk_mb"] == 1024 for x in b.values()), "ls shows them running with the sizes asked for", json.dumps(b)[:500])
    out = run_in("box-1", "nproc; sed -n 's/MemTotal: *//p' /proc/meminfo; df -m /work | tail -1; hostname; cat /run/disk").stdout.split()
    check(out[0] == "2", "the box has 2 CPUs", out)
    check(450 * 1024 < int(out[1]) <= 512 * 1024, "the box has about 512 MB of memory", out)
    check("/dev/vda" in out and out[-2] == "box-1" and out[-1] == "disk", "/work is on its own disk and the hostname is its name", out)

    print("\n2. files survive a restart; sizes can change")
    run_in("box-2", "echo kept > /work/keep.txt; seq 1 5000 > /work/nums")
    r = nb("set", "box-2", "--cpus", "1", "--mem", "256M")
    check(r.returncode == 0 and "restart" in r.stdout, "set changes sizes and says a restart is needed", r.stdout)
    r = nb("restart", "box-2")
    check(r.returncode == 0, "restart works", r.stdout + r.stderr)
    out = run_in("box-2", "cat /work/keep.txt; wc -l < /work/nums; nproc").stdout.split()
    check(out == ["kept", "5000", "1"], "files are still there after the restart, with the new size", out)

    print("\n2b. what a finished step wrote survives the box being cut off")
    run_in("box-2", "echo durable > /work/durable.txt; seq 1 20000 > /work/big")
    os.kill(boxes()["box-2"]["qemu_pid"], signal.SIGKILL)
    t = time.time()
    while time.time() - t < 20 and boxes()["box-2"]["state"] != "stopped":
        time.sleep(0.2)
    check(boxes()["box-2"]["state"] == "stopped", "ls notices that the box is off", json.dumps(boxes()["box-2"])[:300])
    r = nb("start", "box-2")
    out = run_in("box-2", "cat /work/durable.txt; wc -l < /work/big; cat /work/keep.txt").stdout.split()
    check(r.returncode == 0 and out == ["durable", "20000", "kept"], "its files are all there when it starts again", out)

    print("\n3. pause and resume")
    nb("pause", "box-3")
    check(boxes()["box-3"]["state"] == "paused", "box-3 shows as paused")
    r = run_in("box-3", "echo hi", check_ok=False)
    check(r.returncode != 0 and "paused" in r.stderr, "a paused box refuses new work with a clear message", r.stderr)
    nb("resume", "box-3")
    check(run_in("box-3", "echo back").stdout.strip() == "back", "after resume it works again")

    print("\n4. boxes are sealed off from each other")
    run_in("box-1", "mkdir -p /work/site; echo secret-of-box-1 > /work/site/index.html; (httpd -p 0.0.0.0:8000 -h /work/site &); sleep 0.3")
    s = socket.socket()
    s.bind(("127.0.0.1", 0))
    hp = s.getsockname()[1]
    s.close()
    r = nb("expose", "box-1", "8000", str(hp))
    body = urllib.request.urlopen(f"http://127.0.0.1:{hp}/", timeout=10).read().decode()
    check("secret-of-box-1" in body, "your computer can open a port a box exposes", body)
    probe = f"for u in http://127.0.0.1:{hp}/ http://10.0.2.2:{hp}/ http://10.0.2.2:8000/; do wget -q -T 5 -O- $u 2>/dev/null; done; wget -Y off -q -T 4 -O- http://10.0.2.2:{hp}/ 2>/dev/null; echo done"
    out = run_in("box-2", probe).stdout
    check("secret-of-box-1" not in out and "done" in out, "another box cannot reach it (through the door or directly)", out)

    print("\n5. an agent's own box shows up in ls and can be paused and removed")
    m = Mcp()
    text, err = m.tool("run", command="echo agent-was-here > /work/a.txt; hostname")
    check(not err and "e2e-agent-1" in text, "the agent's box is named after the agent", text)
    b = boxes()
    check(b.get("e2e-agent-1", {}).get("kind") == "agent" and b["e2e-agent-1"]["state"] == "running", "nakedbox ls lists the agent's box", json.dumps(b.get("e2e-agent-1"))[:300])
    nb("pause", "e2e-agent-1")
    text, err = m.tool("run", command="echo hi")
    check(err and "paused" in text, "pausing it from outside makes the agent's next step say it is paused", text)
    nb("resume", "e2e-agent-1")
    text, err = m.tool("read_file", path="/work/a.txt")
    check(not err and "agent-was-here" in text, "after resume the agent carries on with its files", text)
    nb("rm", "e2e-agent-1")
    text, err = m.tool("run", command="ls /work | wc -l")
    check("removed your box" in text and text.strip().endswith("0"), "after removal the agent is told and gets a fresh, empty box", text)
    m.close()
    time.sleep(0.5)
    check("e2e-agent-1" not in boxes(), "when the agent quits, its box is gone from ls")

    print("\n6. an agent working in a named box (nakedbox mcp --box)")
    m = Mcp("--box", "box-2", client="claude-code")
    text, err = m.tool("read_file", path="/work/keep.txt")
    check(not err and "kept" in text, "the agent sees the named box's files", text)
    text, err = m.tool("write_file", path="/work/from-agent.txt", content="hello")
    check(not err, "the agent can write there", text)
    text, err = m.tool("box_info")
    check("box box-2" in text and "survives restarts" in text, "box_info names the box and its disk", text)
    # this box's /work is on a disk, which keeps time stamps to the second only:
    # same-size edits a few milliseconds apart must still be seen, or undo would be wrong
    bad = []
    for rnd in range(4):
        for word in ("aaa", "bbb", "ccc"):
            m.tool("run", command=f"printf {word} > /work/quick.txt")
        m.tool("undo")
        got, _ = m.tool("read_file", path="/work/quick.txt")
        if "bbb" not in got:
            bad.append((rnd, got))
    check(not bad, "undo is exact after quick same-size edits on a disk", bad)
    text, err = m.tool("reset")
    check(err and "own box" in text, "reset is refused on the user's named box", text)
    m.close()
    check("box-2" in boxes() and boxes()["box-2"]["state"] == "running", "the named box keeps running after the agent leaves")
    rec = boxes()["box-2"].get("flight")
    lines = [json.loads(x) for x in open(rec)] if rec and os.path.exists(rec) else []
    tools = [x.get("tool") for x in lines]
    who = {x.get("who") for x in lines if x.get("who")}
    check("write_file" in tools and any("claude-code" in w for w in who) and any("nakedbox run" in w for w in who),
          "the box's flight recording has the agent's steps and yours, with who did them", f"{tools} {who}")

    print("\n7. the panel")
    pp = subprocess.Popen([NB, "panel", "--no-open", "--port", "0"], env=ENV, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
    PANELS.append(pp)
    line = pp.stdout.readline()
    mt = re.search(r"http://127\.0\.0\.1:(\d+)/#t=([0-9a-f]+)", line)
    check(mt is not None, "nakedbox panel prints its link", line)
    port, tok = mt.group(1), mt.group(2)
    base = f"http://127.0.0.1:{port}"

    def call(method, path, body=None, token=tok, host=None):
        req = urllib.request.Request(base + path, method=method, data=json.dumps(body).encode() if body is not None else None)
        if token:
            req.add_header("X-Nakedbox-Token", token)
        if host:
            req.add_header("Host", host)
        req.add_header("Content-Type", "application/json")
        try:
            with urllib.request.urlopen(req, timeout=60) as r:
                code, raw = r.status, r.read()
        except urllib.error.HTTPError as e:
            code, raw = e.code, e.read()
        try:
            return code, json.loads(raw or b"{}")
        except ValueError:
            return code, {"text": raw.decode(errors="replace")}

    page = urllib.request.urlopen(base + "/", timeout=10).read().decode()
    check("nakedbox panel" in page, "the page loads")
    code, _ = call("GET", "/api/state", token=None)
    check(code == 403, "without the key there is no data", code)
    code, _ = call("GET", "/api/state", host=f"evil.example:{port}")
    check(code == 403, "requests that name another host are refused (DNS rebinding)", code)
    code, st = call("GET", "/api/state")
    check(code == 200 and {"box-1", "box-2", "box-3"} <= {b["name"] for b in st["boxes"]} and st["host"]["cpus"] >= 1, "with the key it lists every box and this computer", str(st)[:300])
    code, r = call("POST", "/api/new", {"count": 2, "cpus": 1, "mem_mb": 128, "disk_mb": 0, "name": "panel"})
    check(code == 200 and r["names"] == ["panel-1", "panel-2"], "the panel makes boxes", r)
    t0 = time.time()
    while time.time() - t0 < 120:
        st = call("GET", "/api/state")[1]
        if sum(1 for b in st["boxes"] if b["name"].startswith("panel-") and b["state"] == "running") == 2:
            break
        time.sleep(0.5)
    check(sum(1 for b in st["boxes"] if b["name"].startswith("panel-") and b["state"] == "running") == 2, "both panel boxes start", [(b["name"], b["state"]) for b in st["boxes"]])
    code, r = call("POST", "/api/box/panel-1/run", {"cmd": "echo one > /work/x; echo hi"})
    check(code == 200 and r.get("stdout") == "hi\n", "run from the panel", r)
    code, r = call("POST", "/api/box/panel-1/checkpoint", {"name": "before"})
    check(code == 200 and r.get("name") == "before", "checkpoint from the panel", r)
    call("POST", "/api/box/panel-1/run", {"cmd": "echo two > /work/x; rm -f /work/x2"})
    code, r = call("GET", "/api/box/panel-1/checkpoints")
    check(code == 200 and any(c["name"] == "before" for c in r["checkpoints"]), "the panel lists checkpoints", r)
    code, r = call("POST", "/api/box/panel-1/rewind", {"to": "before"})
    out = call("POST", "/api/box/panel-1/run", {"cmd": "cat /work/x"})[1].get("stdout")
    check(code == 200 and out == "one\n", "rewind from the panel puts files back", (r, out))
    code, _ = call("POST", "/api/box/panel-2/pause", {})
    check(code == 200 and any(b["name"] == "panel-2" and b["state"] == "paused" for b in call("GET", "/api/state")[1]["boxes"]), "pause from the panel")
    call("POST", "/api/box/panel-2/resume", {})
    code, r = call("GET", "/api/box/panel-1/log")
    check(code == 200 and any(e.get("who") == "you (panel)" for e in r["entries"]), "the panel shows the box's recording", str(r)[:300])
    code, _ = call("POST", "/api/box/panel-2/remove", {})
    check(code == 200 and "panel-2" not in boxes(), "delete from the panel")
    code, r = call("POST", "/api/new", {"count": 1, "cpus": 99})
    check(code == 400 and "CPUs" in r.get("error", ""), "the panel refuses impossible sizes", r)
    pp.terminate()
    pp.wait(timeout=10)
    check(boxes()["panel-1"]["state"] == "running", "boxes keep running after the panel closes")

    print("\n8. many at once, where nakedbox never ran before")
    fresh = dict(ENV, XDG_CACHE_HOME=os.path.join(HOME, "cache"))
    many = [subprocess.Popen([NB, "run", "--mem", "128M", "echo box-ok"], env=fresh, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True) for _ in range(12)]
    said = [p.communicate(timeout=120)[0] for p in many]
    check(all("box-ok" in s for s in said), "12 boxes that start at the same moment all start", [s for s in said if "box-ok" not in s][:2])

    print("\n9. clean up")
    r = nb("rm", "--all")
    check(r.returncode == 0 and boxes() == {}, "rm --all deletes every box", r.stdout + r.stderr)
    time.sleep(1)
    left = subprocess.run(["pgrep", "-f", run_base()], capture_output=True, text=True).stdout.split()
    check(not left, "no box processes are left behind", left)

    shutil.rmtree(HOME, ignore_errors=True)
    print("\nall checks passed" if not failed else f"\n{len(failed)} check(s) failed: {failed}")
    return 1 if failed else 0


if __name__ == "__main__":
    try:
        sys.exit(main())
    finally:
        for p in PANELS:
            if p.poll() is None:
                p.kill()
        subprocess.run([NB, "rm", "--all"], env=ENV, capture_output=True)
