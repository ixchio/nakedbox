#!/usr/bin/env python3
"""End-to-end test: drive `nakedbox mcp` the way an AI agent would.

    python3 tests/e2e_mcp.py [path/to/nakedbox]
    NAKEDBOX_TEST_INTERNET=1 python3 tests/e2e_mcp.py   # also check real websites
"""
import json, os, re, subprocess, sys, tempfile, time, urllib.request

NB = sys.argv[1] if len(sys.argv) > 1 else "target/release/nakedbox"
share = tempfile.mkdtemp(prefix="nbshare-")
open(os.path.join(share, "notes.txt"), "w").write("hello from the host\n")
p = subprocess.Popen([NB, "mcp", "--share", share], stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)
n = 0
fails = []


def rpc(method, params=None):
    global n
    n += 1
    p.stdin.write(json.dumps({"jsonrpc": "2.0", "id": n, "method": method, "params": params or {}}) + "\n")
    p.stdin.flush()
    while True:
        line = p.stdout.readline()
        if not line:
            raise SystemExit("the MCP server stopped")
        v = json.loads(line)
        if v.get("id") == n:
            return v


def tool(_name, **args):
    t = time.time()
    r = rpc("tools/call", {"name": _name, "arguments": args})["result"]
    txt = r["content"][0]["text"]
    print(f"--- {_name} {json.dumps(args)[:90]} [{(time.time() - t) * 1000:.0f} ms]{' (error)' if r['isError'] else ''}")
    print("    " + txt[:400].replace("\n", "\n    "))
    return txt, r["isError"]


def check(cond, what):
    print(("  ok   " if cond else "  FAIL ") + what)
    if not cond:
        fails.append(what)


init = rpc("initialize", {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "e2e", "version": "1"}})
check(init["result"]["serverInfo"]["name"] == "nakedbox", "initialize answers as nakedbox")
names = [t["name"] for t in rpc("tools/list")["result"]["tools"]]
check(len(names) == 22 and "run" in names and "rewind" in names, f"22 tools listed ({len(names)})")

t, e = tool("run", command="echo hello > a.txt; mkdir -p src && printf 'line1\\nline2\\n' > src/app.txt; id -un")
check(not e and "exit code 0" in t and "+ /work/a.txt" in t and "agent" in t, "run works as the agent and reports created files")

tool("checkpoint", name="good")
t, e = tool("run", command="printf 'line1\\nCHANGED\\n' > src/app.txt; rm a.txt; echo junk > junk.bin; sleep 300 &")
check("~ /work/src/app.txt" in t and "- /work/a.txt" in t and "+ /work/junk.bin" in t, "run reports modified, deleted and added files")
t, e = tool("changes")
check("-line2" in t and "+CHANGED" in t, "changes shows a line diff")
t, e = tool("rewind")
check("rewound to good" in t and "stopped 1 program" in t, "rewind restores files and stops programs started after the checkpoint")
t, e = tool("read_file", path="src/app.txt")
check(t.strip() == "line1\nline2", "file content is back after rewind")

tool("write_file", path="notes/todo.md", content="- ship it\n")
t, e = tool("run", command="rm -rf /work/*; ls /work | wc -l")
check(t.splitlines()[1].strip() == "0", "agent can wreck its own work")
t, e = tool("undo")
t, e = tool("read_file", path="notes/todo.md")
check(t == "- ship it\n", "undo brings the files back")

t, e = tool("run", command="touch /etc/evil; echo rc=$?")
check("Permission denied" in t, "the agent is not root")

t, e = tool("run", command="wget -q -O- http://10.0.2.2:22; wget -q -O- http://192.168.1.1/; wget -q -O- http://127.1.2.3/")
check(t.count("BLOCKED") >= 2, "requests to the host and the home network are blocked")
t, e = tool("web_open", url="http://169.254.169.254/latest/meta-data/")
check(e and "169.254.169.254" in t, "cloud metadata address is blocked")

t, e = tool("run", command="mkdir -p /work/site && echo '<h1>from the box</h1>' > /work/site/index.html && httpd -p 0.0.0.0:8080 -h /work/site && sleep 0.3 && wget -q -O- http://127.0.0.1:8080/")
check("from the box" in t, "servers inside the box are reachable from the box")
t, e = tool("web_open", url="http://127.0.0.1:8080/")
check("from the box" in t, "nakedeye inside the box reads a local page")
t, e = tool("expose", port=8080)
m = re.search(r"http://127\.0\.0\.1:\d+", t)
body = b""
if m:
    try:
        body = urllib.request.build_opener(urllib.request.ProxyHandler({})).open(m.group(0), timeout=10).read()
    except Exception as ex:
        print("    host fetch failed:", ex)
check(b"from the box" in body, "expose opens the box's server on this computer")

t, e = tool("copy_in", **{"from": "notes.txt"})
t, e = tool("run", command="cat /work/notes.txt && echo built > /work/out.txt")
check("hello from the host" in t, "copy_in brings a file into the box")
t, e = tool("copy_out", **{"from": "/work/out.txt", "to": "result/out.txt"})
check(open(os.path.join(share, "result/out.txt")).read() == "built\n", "copy_out brings a file back")
t, e = tool("copy_out", **{"from": "/work/out.txt", "to": "../escape.txt"})
check(e and not os.path.exists(os.path.join(share, "..", "escape.txt")), "copy_out refuses paths outside the project folder")

t, e = tool("run", command="sleep 10", timeout_seconds=1)
check("timeout" in t, "long commands are stopped at the timeout")

if os.environ.get("NAKEDBOX_TEST_INTERNET"):
    t, e = tool("run", command="wget -q -O- https://pypi.org/simple/ | head -c 200")
    check("<!DOCTYPE html>" in t or "<html" in t, "https downloads work through the door")
    t, e = tool("web_open", url="https://example.com")
    check("Example Domain" in t, "nakedeye opens a real https site through the door")

t, e = tool("timeline")
check("rewind" in t and "checkpoint" in t, "timeline lists the steps")
t, e = tool("reset")
t, e = tool("run", command="ls /work | wc -l")
check(t.splitlines()[1].strip() == "0", "reset gives a fresh box")

p.stdin.close()
p.wait(timeout=30)
print(f"\n{len(fails)} failed" if fails else "\nall checks passed")
sys.exit(1 if fails else 0)
