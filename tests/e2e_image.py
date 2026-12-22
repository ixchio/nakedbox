#!/usr/bin/env python3
"""End-to-end test of image boxes: real Python, Node, pip and npm, the way an agent uses them.

    python3 tests/e2e_image.py [path/to/nakedbox]

Needs the internet (Docker Hub or its mirror, PyPI, npm).
"""
import json, os, re, subprocess, sys, tempfile, time

NB = sys.argv[1] if len(sys.argv) > 1 else "target/release/nakedbox"
PY = os.environ.get("NB_TEST_PY", "python:3.12-slim")
NODE = os.environ.get("NB_TEST_NODE", "node:22-slim")
fails = []


def check(cond, what):
    print(("  ok   " if cond else "  FAIL ") + what, flush=True)
    if not cond:
        fails.append(what)


def nb(*args, timeout=900):
    t = time.time()
    r = subprocess.run([NB, *args], capture_output=True, text=True, timeout=timeout)
    out = r.stdout + r.stderr
    print(f"--- nakedbox {' '.join(args)[:100]} [{time.time() - t:.1f} s, exit {r.returncode}]")
    print("    " + out.strip()[-600:].replace("\n", "\n    "), flush=True)
    return r.returncode, out


# ------------------------------------------------------------------ pulling
code, out = nb("pull", PY)
check(code == 0 and ("ready" in out or "up to date" in out), f"pull {PY}")
code, out = nb("images")
check(PY in out, "images lists it")

# ------------------------------------------------------------------ an agent in an image box
share = tempfile.mkdtemp(prefix="nbshare-")
p = subprocess.Popen([NB, "mcp", "--image", PY, "--share", share], stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)
n = 0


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
    print("    " + txt[:500].replace("\n", "\n    "), flush=True)
    return txt, r["isError"]


init = rpc("initialize", {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "e2e-image", "version": "1"}})
ins = init["result"]["instructions"]
check(PY in ins and "pip" in ins, "the agent is told it is in the image and can pip install")

t, e = tool("run", command="python3 --version; id -un; pwd")
check(not e and "Python 3." in t and "root" in t and "/work" in t, "python runs, as the image's own user, in /work")

tool("checkpoint", name="clean")
t, e = tool("run", command="pip install six==1.16.0 2>&1 | tail -1")
check(not e and "exit code 0" in t and "six.py" in t, "pip install works through the door and its files are listed")
t, e = tool("run", command="python3 -c 'import six; print(six.__version__)'")
check("1.16.0" in t, "the package imports")
t, e = tool("rewind", to="clean")
check(not e and "rewound to clean" in t, "rewind after an install")
t, e = tool("run", command="python3 -c 'import six' 2>&1 | tail -1")
check("No module named" in t, "the install is gone after rewind")

t, e = tool("run", command="pip install six==1.16.0 2>&1 | tail -1")
t, e = tool("undo")
t, e = tool("run", command="python3 -c 'import six' 2>&1 | tail -1")
check("No module named" in t, "undo takes back an install")

# a program that ignores the proxy fails at once, not after a minute
t, e = tool("run", command="""python3 - <<'EOF'
import socket, time
t = time.time()
try:
    socket.getaddrinfo("example.com", 443)
    print("dns answered")
except OSError as x:
    print("dns failed", type(x).__name__)
try:
    socket.create_connection(("1.1.1.1", 443), timeout=20)
    print("connected")
except OSError as x:
    print("connect failed", type(x).__name__)
print(f"took {time.time() - t:.2f} s")
EOF""")
m = re.search(r"took ([\d.]+) s", t)
check("dns failed" in t and "connect failed" in t and m and float(m.group(1)) < 3, "direct connections fail at once (only the door goes out)")

t, e = tool("box_info")
check(f"image: {PY}" in t, "box_info names the image")

# the agent switches systems by itself
t, e = tool("reset", image=NODE)
check(not e and NODE in t, f"reset into {NODE}")
t, e = tool("run", command="node --version && npm --version")
check(not e and re.search(r"v\d+\.", t) is not None, "node runs")
t, e = tool("run", command="npm init -y >/dev/null && npm install --no-audit left-pad@1.3.0 2>&1 | tail -1 && node -e 'console.log(require(\"left-pad\")(\"ok\", 5, \"-\"))'")
check(not e and "---ok" in t and "/work/node_modules/" in t and "node-compile-cache" not in t and "/.npm" not in t, "npm install works and lists its files, not npm's caches")
t, e = tool("run", command="node -e 'fetch(\"https://registry.npmjs.org/left-pad\").then(r => console.log(\"fetch\", r.status))'")
check("fetch 200" in t and "Warning" not in t, "Node's own fetch goes through the door, without warnings")

t, e = tool("reset", image="tiny")
check(not e and "tiny" in t, "reset back to the tiny box")
t, e = tool("run", command="id -un; command -v python3 || echo no python")
check("agent" in t and "no python" in t, "the tiny box is back")
p.stdin.close()
p.wait(timeout=60)

# a box without internet: the agent can switch to an image that is here, and downloads none
p = subprocess.Popen([NB, "mcp", "--no-net", "--share", share], stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)
rpc("initialize", {"protocolVersion": "2025-06-18", "clientInfo": {"name": "e2e", "version": "1"}, "capabilities": {}})
t, e = tool("reset", image="busybox:1.36.0-glibc")
check(e and "no internet" in t and "nakedbox pull docker.io/library/busybox:1.36.0-glibc" in t, "no download for an agent in a box without internet")
t, e = tool("reset", image=PY)
t2, e2 = tool("run", command="python3 -c 'print(6 * 7)'")
check(not e and not e2 and "42" in t2, "but an image that is already here works")
p.stdin.close()
p.wait(timeout=60)

# ------------------------------------------------------------------ another registry
if os.environ.get("NB_TEST_GHCR") == "1":
    GH = "ghcr.io/astral-sh/uv:python3.12-bookworm-slim"
    code, out = nb("run", "--image", GH, "uv --version && uv pip install --system -q six==1.16.0 && python3 -c 'import six; print(\"uv ok\", six.__version__)'")
    check(code == 0 and "uv ok 1.16.0" in out, "an image from ghcr.io, and uv installs through the door")
    nb("rmi", GH)

# ------------------------------------------------------------------ a box you keep
nb("rm", "e2e-py")
code, out = nb("new", "e2e-py", "--image", PY)
check(code == 0, "a named box from an image")
code, out = nb("run", "--box", "e2e-py", "pip install six==1.16.0 >/dev/null 2>&1; python3 -c 'import six; print(six.__version__)'")
check("1.16.0" in out, "install in the named box")
code, out = nb("restart", "e2e-py")
check(code == 0, "restart it")
code, out = nb("run", "--box", "e2e-py", "python3 -c 'import six; print(\"still\", six.__version__)'")
check("still 1.16.0" in out, "installs survive a restart")
code, out = nb("ls")
check(re.search(r"e2e-py\s+running\s+" + re.escape(PY), out) is not None, "ls shows the box's image")
code, out = nb("rmi", PY)
check(code != 0 and "e2e-py" in out, "an image in use is not removed")
nb("rm", "e2e-py")
code, out = nb("rmi", PY)
check(code == 0, "an unused image is removed")

print()
if fails:
    print(f"{len(fails)} FAILED:")
    for f in fails:
        print("  - " + f)
    sys.exit(1)
print("all image checks passed")
