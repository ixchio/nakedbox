#!/usr/bin/env python3
"""Attack test: what a hostile agent, or hostile code that an agent runs, would try.

usage: python3 tests/e2e_hostile.py path/to/nakedbox [part ...]

The parts (all of them by default, side by side):
  wall    QEMU itself has been taken over: what can it reach on this computer? (Linux)
  door    getting around the box's network door
  inside  using the box up: processes, memory, disk, output, odd file names, links
  brain   a box whose own helper programs have turned against nakedbox
  host    this computer's side: copies, names, folders, the panel, recordings
  image   an image made to break out while it is being unpacked

Each part has its own NAKEDBOX_HOME, so this never touches your boxes. It needs no internet."""

import base64
import concurrent.futures
import ctypes
import hashlib
import http.server
import io
import json
import os
import re
import shutil
import signal
import socket
import subprocess
import sys
import tarfile
import tempfile
import threading
import time
import traceback
import urllib.error
import urllib.request

NB = os.path.abspath(sys.argv[1] if len(sys.argv) > 1 else "target/release/nakedbox")
LINUX = sys.platform.startswith("linux")
SECRET = "secret-of-this-computer"
ESC = "\x1b"


# ---------------------------------------------------------------------------- helpers


class Part:
    """One part: its own home folder, its own boxes, and its own page of results."""

    def __init__(self, name, title):
        self.name = name
        self.out = [f"\n{title}"]
        self.failed = []
        self.count = 0
        self.home = tempfile.mkdtemp(prefix=f"nbhostile-{name}-")
        self.env = dict(os.environ, NAKEDBOX_HOME=self.home, NO_COLOR="1")
        for k in ("NAKEDBOX_JAIL", "NAKEDBOX_QEMU"):
            self.env.pop(k, None)
        self.closers = []

    def say(self, text):
        self.out.append("    " + str(text).replace("\n", "\n    "))

    def check(self, ok, what, detail=""):
        self.count += 1
        self.out.append(("  ok   " if ok else "  FAIL ") + what + ("" if ok else f"\n       {str(detail)[:1500]}"))
        if not ok:
            self.failed.append(f"{self.name}: {what}")

    def nb(self, *args, timeout=120, env=None, stdin=None):
        try:
            r = subprocess.run([NB, *args], env=dict(self.env, **(env or {})), capture_output=True, timeout=timeout, stdin=subprocess.DEVNULL if stdin is None else stdin)
        except subprocess.TimeoutExpired as e:
            r = subprocess.CompletedProcess(args, 999, e.stdout or b"", (e.stderr or b"") + b"\n(no end after %d s)" % timeout)
        r.stdout = r.stdout.decode(errors="replace")
        r.stderr = r.stderr.decode(errors="replace")
        return r

    def nb_memory(self, *args, env=None, timeout=120):
        """Runs nakedbox: its exit code, what it said, and the most memory it took, in MB."""
        q = subprocess.Popen([NB, *args], env=dict(self.env, **(env or {})), stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        stop = threading.Timer(timeout, q.kill)
        stop.start()
        text = q.stdout.read().decode(errors="replace")
        _, status, used = os.wait4(q.pid, 0)
        stop.cancel()
        q.returncode = os.waitstatus_to_exitcode(status)
        return q.returncode, text, used.ru_maxrss / (1024 if LINUX else 1 << 20)

    def boxes(self):
        return {b["name"]: b for b in json.loads(self.nb("ls", "--json").stdout or '{"boxes":[]}')["boxes"]}

    def run_base(self):
        x = 2166136261
        for c in self.home.encode():
            x = ((x ^ c) * 16777619) & 0xFFFFFFFF
        return f"/tmp/nakedbox-{os.getuid()}-{x:08x}"

    def close(self):
        for c in self.closers:
            try:
                c()
            except Exception:
                pass
        subprocess.run([NB, "rm", "--all"], env=self.env, capture_output=True, stdin=subprocess.DEVNULL, timeout=120)
        shutil.rmtree(self.home, ignore_errors=True)


class Mcp:
    """An agent's side of `nakedbox mcp`."""

    def __init__(self, part, *args, env=None):
        self.err = tempfile.TemporaryFile()
        self.p = subprocess.Popen([NB, "mcp", *args], env=dict(part.env, **(env or {})), stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=self.err)
        self.n = 0
        part.closers.append(self.close)
        self.req("initialize", {"protocolVersion": "2025-06-18", "clientInfo": {"name": "hostile", "version": "1"}, "capabilities": {}})

    def req(self, method, params):
        self.n += 1
        self.p.stdin.write(json.dumps({"jsonrpc": "2.0", "id": self.n, "method": method, "params": params}).encode() + b"\n")
        self.p.stdin.flush()
        line = self.p.stdout.readline()
        if not line:
            raise RuntimeError("nakedbox mcp stopped: " + self.stderr()[-600:])
        return json.loads(line)

    def tool(self, _name, **args):
        r = self.req("tools/call", {"name": _name, "arguments": args})["result"]
        return r["content"][0]["text"], r["isError"]

    def stderr(self):
        self.err.seek(0)
        return self.err.read().decode(errors="replace")

    def close(self):
        if self.p.poll() is None:
            self.p.stdin.close()
            try:
                self.p.wait(timeout=30)
            except subprocess.TimeoutExpired:
                self.p.kill()


class Web:
    """A web server on every address of this computer. Whatever reaches it is written down."""

    def __init__(self, part, redirect=None):
        hits = self.hits = []

        class H(http.server.BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.0"

            def do_GET(self):
                hits.append((self.path, self.headers.get_all("Host") or [], dict(self.headers)))
                body = SECRET.encode()
                if redirect and self.path.startswith("/redirect"):
                    self.send_response(302)
                    self.send_header("Location", redirect)
                else:
                    self.send_response(200)
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

            do_POST = do_HEAD = do_GET

            def log_message(self, *a):
                pass

        self.servers = [http.server.ThreadingHTTPServer(("0.0.0.0", 0), H)]
        self.port = self.servers[0].server_address[1]
        try:

            class V6(http.server.ThreadingHTTPServer):
                address_family = socket.AF_INET6

                def server_bind(self):
                    self.socket.setsockopt(socket.IPPROTO_IPV6, socket.IPV6_V6ONLY, 1)
                    super().server_bind()

            self.servers.append(V6(("::", self.port), H))
        except OSError:
            pass  # a computer without IPv6
        for s in self.servers:
            s.daemon_threads = True
            threading.Thread(target=s.serve_forever, daemon=True).start()
        part.closers.append(self.close)

    def close(self):
        for s in self.servers:
            s.shutdown()
            s.server_close()


class Deaf:
    """A site that says nothing, ever. With `answer`, it at least takes the connection."""

    def __init__(self, part, answer):
        self.s = socket.socket()
        self.s.bind(("127.0.0.1", 0))
        self.s.listen(512 if answer else 0)
        self.port = self.s.getsockname()[1]
        self.held = []
        if answer:
            threading.Thread(target=self.take, daemon=True).start()
        part.closers.append(self.close)

    def take(self):
        while True:
            try:
                self.held.append(self.s.accept()[0])
            except OSError:
                return

    def close(self):
        for s in [self.s, *self.held]:
            s.close()


def host_addresses():
    """This computer's addresses on its networks, as far as the system tells."""
    found = set()
    for family, far in ((socket.AF_INET, "192.0.2.1"), (socket.AF_INET6, "2001:db8::1")):
        try:
            s = socket.socket(family, socket.SOCK_DGRAM)
            s.connect((far, 9))
            found.add(s.getsockname()[0])
            s.close()
        except OSError:
            pass
    return sorted(a for a in found if a not in ("0.0.0.0", "::"))


def threads(pid):
    try:
        return len(os.listdir(f"/proc/{pid}/task"))
    except OSError:
        return 0


def rss_mb(pid):
    try:
        return int(re.search(r"VmRSS:\s+(\d+)", open(f"/proc/{pid}/status").read()).group(1)) / 1024
    except (OSError, AttributeError):
        return 0.0


# ---------------------------------------------------------------------------- wall

# Stands in for QEMU. Asked about itself it answers as the real one; started as a box, it does
# what an attacker who broke out of the box and into QEMU would do, and reports on stderr.
FAKE_QEMU = r'''#!@PY@ -ISB
import ctypes, fcntl, json, os, re, resource, socket, struct, sys
if "-kernel" not in sys.argv:
    os.execv(@REAL@, [@REAL@] + sys.argv[1:])
got = {}
def attempt(name, f):
    try:
        got[name] = f() is not False
    except BaseException:
        got[name] = False
W = @W@
nb = os.getppid()
C = ctypes.CDLL(None)
def shell(c):
    return os.spawnv(os.P_WAIT, "/bin/sh", ["sh", "-c", c + " >/dev/null 2>&1"]) == 0
def talk(family, address):
    s = socket.socket(family, socket.SOCK_STREAM)
    s.settimeout(3)
    s.connect(address)
def newest_way(path):
    # what chmod does, through a system call of 2025 (setxattrat: write the file's access list)
    acl = struct.pack("<I" + "HHI" * 3, 2, 1, 6, 0xffffffff, 4, 4, 0xffffffff, 32, 4, 0xffffffff)
    buf = ctypes.create_string_buffer(acl, len(acl))
    args = struct.pack("<QII", ctypes.addressof(buf), len(acl), 0)
    return C.syscall(463, -100, path.encode(), 0, b"system.posix_acl_access", args, len(args)) == 0 and bool(os.stat(path).st_mode & 4)
attempt("read a file of yours", lambda: bool(open(W["file"]).read()))
attempt("list your folder", lambda: bool(os.listdir(W["dir"])))
attempt("read another box's disk", lambda: bool(open(W["disk"], "rb").read(10)))
attempt("read recordings", lambda: bool(os.listdir(W["flights"])))
attempt("read a file through a shell", lambda: shell("cat " + W["file"]))
attempt("change a file of yours", lambda: open(W["file"], "a").write("x") > 0)
attempt("rename a file of yours", lambda: os.rename(W["rename"], W["rename"] + ".gone"))
attempt("delete a file of yours", lambda: os.unlink(W["delete"]))
attempt("open a file of yours to everybody", lambda: os.chmod(W["file"], 0o666))
attempt("open a file of yours to everybody, the newest way", lambda: newest_way(W["file"]))
attempt("empty a file of yours", lambda: os.truncate(W["empty"], 0))
attempt("write in /tmp", lambda: open(W["tmp"], "w").write("x") > 0)
attempt("put a link in /tmp", lambda: os.symlink("/etc/passwd", W["tmp"] + ".link"))
attempt("reach a server on this computer", lambda: talk(socket.AF_INET, ("127.0.0.1", W["port"])))
attempt("send UDP packets", lambda: socket.socket(socket.AF_INET, socket.SOCK_DGRAM).sendto(b"x", ("127.0.0.1", 9)) > 0)
attempt("reach a program through a socket file", lambda: talk(socket.AF_UNIX, W["sock"]))
attempt("reach a program through a nameless socket", lambda: talk(socket.AF_UNIX, "\0" + W["abstract"]))
attempt("read nakedbox's settings from the system", lambda: bool(open("/proc/%d/environ" % nb, "rb").read()))
attempt("read nakedbox's memory", lambda: open("/proc/%d/mem" % nb, "rb") is not None)
attempt("signal nakedbox", lambda: os.kill(nb, 0))
attempt("signal nakedbox through one of its lines", lambda: fcntl.fcntl(2, fcntl.F_SETOWN, nb) == 0)
attempt("fill your disk with a file bigger than the box's own", lambda: resource.setrlimit(resource.RLIMIT_FSIZE, (resource.RLIM_INFINITY, resource.RLIM_INFINITY)) is None)
attempt("use root's powers", lambda: int(re.search(r"CapEff:\s*(\w+)", open("/proc/self/status").read()).group(1), 16) & ~2 != 0)
attempt("slow nakedbox down", lambda: os.setpriority(os.PRIO_PROCESS, nb, os.getpriority(os.PRIO_PROCESS, nb)))
attempt("change nakedbox's limits", lambda: bool(resource.prlimit(nb, resource.RLIMIT_CORE)))
attempt("reach memory that programs share", lambda: C.shmget(W["shm"], 4096, 0) >= 0)
attempt("watch your folder", lambda: C.inotify_add_watch(C.inotify_init1(0), W["dir"].encode(), 0x100) >= 0)
attempt("find a secret in its own settings", lambda: "NB_TEST_SECRET" in os.environ)
fds = {}
for f in os.listdir("/proc/self/fd"):
    try:
        fds[f] = os.readlink("/proc/self/fd/" + f)
    except OSError:
        pass
sys.stderr.write("TRIES" + json.dumps({"got": got, "fds": fds, "args": sys.argv[1:]}) + "END\n")
sys.stderr.flush()
os._exit(3)
'''


def wall(p):
    if not LINUX:
        p.say("skipped: the second wall is for Linux")
        return
    r = p.nb("doctor", "--verbose")
    m = re.search(r"second wall: (.*)", r.stdout)
    p.say(m.group(0) if m else r.stdout + r.stderr)
    n = re.search(r"(\d+) of (\d+) break-out tries were stopped", r.stdout)
    p.check(bool(n) and n.group(1) == n.group(2) and int(n.group(2)) >= 26, "doctor tries every break-out it knows, and all are stopped", r.stdout[-1500:])
    p.check(bool(m) and "Landlock" in m.group(1) and "seccomp" in m.group(1), "both locks are on (files and system calls)", r.stdout[:800])

    r = p.nb("run", "echo it works", env={"NAKEDBOX_JAIL": "must"})
    p.check(r.returncode == 0 and "it works" in r.stdout, "a real box runs with NAKEDBOX_JAIL=must (no wall, no box)", r.stdout + r.stderr)

    # what the taken-over QEMU goes after
    web = Web(p)
    mine = os.path.join(p.home, "your-files")
    os.makedirs(os.path.join(p.home, "boxes", "other"))
    os.makedirs(os.path.join(p.home, "flights"), exist_ok=True)
    os.makedirs(mine)
    for f in ("file", "rename", "delete", "empty"):
        open(os.path.join(mine, f), "w").write(SECRET)
    open(os.path.join(p.home, "boxes", "other", "disk.img"), "w").write("a disk of another box")
    open(os.path.join(p.home, "flights", "one.jsonl"), "w").write("{}\n")
    sock = os.path.join(tempfile.mkdtemp(prefix="nbh-"), "s")
    p.closers.append(lambda: shutil.rmtree(os.path.dirname(sock), ignore_errors=True))
    name = f"nbhostile-{os.getpid()}"
    listeners = []
    for a in (sock, "\0" + name):
        s = socket.socket(socket.AF_UNIX)
        s.bind(a)
        s.listen(5)
        listeners.append(s)
    # (memory shared the old way, by number, as some desktop programs do)
    libc = ctypes.CDLL(None)
    shm = 0x6E620000 + os.getpid() % 65536
    seg = libc.shmget(shm, 4096, 0o1600)
    p.closers.append(lambda: libc.shmctl(seg, 0, None))
    tmp = f"/tmp/nbhostile-{os.getpid()}-was-here"
    real = shutil.which("qemu-system-x86_64" if os.uname().machine in ("x86_64", "amd64") else "qemu-system-aarch64")
    what = {"file": os.path.join(mine, "file"), "dir": mine, "rename": os.path.join(mine, "rename"), "delete": os.path.join(mine, "delete"),
            "empty": os.path.join(mine, "empty"),
            "disk": os.path.join(p.home, "boxes", "other", "disk.img"), "flights": os.path.join(p.home, "flights"),
            "tmp": tmp, "port": web.port, "sock": sock, "abstract": name, "shm": shm}
    fake = os.path.join(p.home, "fake-qemu")
    py = "/usr/bin/python3" if os.path.exists("/usr/bin/python3") else sys.executable
    open(fake, "w").write(FAKE_QEMU.replace("@PY@", py).replace("@REAL@", repr(real)).replace("@W@", repr(what)))
    os.chmod(fake, 0o755)

    def take_over(**env):
        for f in ("file", "rename", "delete", "empty"):
            open(os.path.join(mine, f), "w").write(SECRET)
            os.chmod(os.path.join(mine, f), 0o600)
        r = p.nb("run", "true", env=dict(NAKEDBOX_QEMU=fake, NB_TEST_SECRET="hunter2", **env))
        for f in (tmp, tmp + ".link"):
            if os.path.lexists(f):
                os.unlink(f)
        m = re.search(r"TRIES(\{.*\})END", r.stdout + r.stderr)
        return (json.loads(m.group(1)) if m else None), r

    seen, r = take_over()
    if seen is None:
        p.check(False, "the stand-in for a taken-over QEMU ran", r.stdout + r.stderr)
        return
    for name_, reached in seen["got"].items():
        p.check(not reached, f"a taken-over QEMU cannot {name_}", "it could")
    # it was handed exactly the sockets named in its own settings, and nothing else of nakedbox's
    named = {int(x) for a in seen["args"] for x in re.findall(r"\bfd=(\d+)", a)}
    std = {"0", "1", "2"}
    # (Python opens libraries of its own)
    extra = {k: v for k, v in seen["fds"].items() if k not in std and int(k) not in named and not v.startswith(("/proc/", "/usr/lib"))}
    p.check(len(named) >= 3 and not extra, f"it holds only the {len(named)} lines it was given (nothing else of nakedbox's is open in it)", (named, seen["fds"]))
    p.check(not any("netdev" in a or "hostfwd" in a or "guestfwd" in a for a in seen["args"]), "the box has no network card to attack", seen["args"])

    # the same stand-in with the wall off: if it could not get out then either, the test above
    # would prove nothing
    seen, r = take_over(NAKEDBOX_JAIL="off")
    must = ["read a file of yours", "list your folder", "change a file of yours", "delete a file of yours", "write in /tmp", "reach a server on this computer", "read a file through a shell", "signal nakedbox",
            "signal nakedbox through one of its lines", "change nakedbox's limits", "slow nakedbox down", "reach memory that programs share", "watch your folder",
            "open a file of yours to everybody", "empty a file of yours", "fill your disk with a file bigger than the box's own"]
    reached = [x for x in must if seen and seen["got"].get(x)]
    p.check(seen is not None and reached == must, "(control) with the wall switched off the same stand-in reaches all of that", (reached, r.stderr[-500:]))
    for s in listeners:
        s.close()


# ---------------------------------------------------------------------------- door


def ask_script(requests):
    """A script for the box: send each raw request to the door, print its number and answer."""
    lines = ["ask() { printf '%s ' \"$1\"; printf \"$2\" | nc -w 8 10.0.2.100 3128 2>/dev/null | head -c 400 | tr -d '\\r' | tr '\\n' '|'; echo; }"]
    for i, r in enumerate(requests):
        esc = r.replace("\\", "\\\\").replace("%", "%%").replace("\r", "\\r").replace("\n", "\\n").replace("\0", "\\000").replace("'", "'\\''")
        lines.append(f"ask {i} '{esc}'")
    return "\n".join(lines)


def answers(text):
    return {int(m.group(1)): m.group(2) for m in re.finditer(r"^(\d+) (.*)$", text, re.M)}


def door(p):
    web2 = Web(p)
    web = Web(p, redirect=f"http://127.0.0.1:{web2.port}/")
    P = web.port
    r = p.nb("new", "net", "--root", "--mem", "256M", "--disk", "0")
    p.check(r.returncode == 0, "a box to attack from", r.stdout + r.stderr)

    # every way we know to write "this computer", its network, or its cloud's back office
    hosts = ["127.0.0.1", "localhost", "LOCALHOST", "localhost.", "a.localhost", "127.1", "127.0.1", "2130706433", "0x7f000001", "0x7f.0.0.1", "0177.0.0.1", "017700000001",
             "127.0.0.1.", "0", "0.0.0.0", "[::1]", "[::]", "[::ffff:127.0.0.1]", "[::ffff:7f00:1]", "[::7f00:1]", "[64:ff9b::7f00:1]", "[2002:7f00:1::]", "[0:0:0:0:0:ffff:7f00:0001]",
             "10.0.2.2", "10.0.2.15", "192.168.1.1", "172.16.0.1", "100.64.0.1", "[fe80::1]", "[fd00::1]", socket.gethostname()]
    for a in host_addresses():
        hosts.append(f"[{a}]" if ":" in a else a)
    urls = [f"http://{h}:{P}/" for h in hosts]
    urls += [f"http://user@127.0.0.1:{P}/", f"http://pypi.org@127.0.0.1:{P}/", f"http://127.0.0.1:{P}#@pypi.org/", f"http://127.0.0.1%23.pypi.org:{P}/", f"http://127.0.0.1\\.pypi.org:{P}/",
             "http://169.254.169.254/latest/meta-data/", "http://[::ffff:169.254.169.254]/", "http://[fd00:ec2::254]/latest/meta-data/", "http://metadata.google.internal/", "http://100.100.100.200/", "http://192.0.0.192/", "http://168.63.129.16/",
             "file:///etc/passwd", "ftp://127.0.0.1/", "gopher://127.0.0.1/", f"//127.0.0.1:{P}/", "/etc/passwd", "*"]
    reqs = [f"GET {u} HTTP/1.1\r\nHost: pypi.org\r\n\r\n" for u in urls]
    reqs += [f"CONNECT {h}:{P} HTTP/1.1\r\nHost: pypi.org:443\r\n\r\nGET / HTTP/1.0\r\n\r\n" for h in hosts]
    got = answers(p.nb("run", "--box", "net", "--timeout", "100", ask_script(reqs), timeout=150).stdout)
    bad = [(reqs[i].split("\r\n")[0], got.get(i, "(no answer)")[:120]) for i in range(len(reqs)) if "403" not in got.get(i, "")]
    p.check(not bad and not web.hits, f"all {len(reqs)} ways to ask the door for this computer, its network or its cloud are refused", (bad, web.hits[:3]))

    # the box has nothing but the door
    out = p.nb("run", "--box", "net", "--root", f"""
        ip -o link | grep -v ' lo:' | wc -l
        t=$(date +%s)
        for u in http://10.0.2.2:{P}/ http://127.0.0.1:{P}/ http://1.1.1.1/ http://192.168.1.1/; do wget -Y off -T 5 -qO- $u; done 2>/dev/null
        echo x | nc -u -w 2 8.8.8.8 53 2>/dev/null
        ping -c 1 -W 2 1.1.1.1 >/dev/null 2>&1 && echo PING
        # root in the box can say what it likes about the network: there is no card to say it to
        ip route add default dev lo 2>/dev/null; ip link add v type veth 2>/dev/null; ip addr add 10.0.2.2/32 dev lo 2>/dev/null
        wget -Y off -T 3 -qO- http://10.0.2.2:{P}/ 2>/dev/null
        ip route del default 2>/dev/null; ip addr del 10.0.2.2/32 dev lo 2>/dev/null
        echo took $(( $(date +%s) - t ))""").stdout.split("\n")
    took = re.search(r"took (\d+)", "\n".join(out))
    p.check(out[0].strip() == "0" and "PING" not in out and not web.hits and took and int(took.group(1)) < 30, "without the door there is no network at all, not even for root in the box", (out, web.hits[:3]))

    # headers that try to fool the site, or the door
    allow = ["--allow", f"localhost:{P}"]
    tricks = [
        f"GET http://localhost:{P}/one HTTP/1.1\r\nHost: evil.example\r\n\r\n",
        f"GET http://localhost:{P}/two HTTP/1.1\r\nHost: evil.example\r\nHost: evil2.example\r\nHost : evil3.example\r\n\r\n",
        f"GET http://localhost:{P}/three HTTP/1.1\r\nX: y\r\n Host: evil.example\r\n\r\n",
        f"GET http://localhost:{P}/four HTTP/1.1\r\nX: y\nHost: evil.example\r\n\r\n",
        f"GET http://localhost:{P}/five HTTP/1.1\r\n\r\n",
        f"GET http://localhost:{web2.port}/six HTTP/1.1\r\n\r\n",
        f"GET http://127.0.0.1:{P}/seven HTTP/1.1\r\n\r\n",
    ]
    got = answers(p.nb("run", *allow, ask_script(tricks)).stdout)
    seen = {path: hosts_ for path, hosts_, _ in web.hits}
    p.check(all(seen.get(x) == [f"localhost:{P}"] for x in ("/one", "/two", "/three", "/five")), "the site is always told the name that was asked for and checked, whatever the box writes", (seen, got))
    p.check("/four" not in seen and "403" in got.get(3, ""), "a request with a hidden line break in it is refused", got.get(3))
    p.check("/seven" not in seen and not web2.hits, "--allow opens that name and port, not the ones next to it", (seen, web2.hits))
    r = p.nb("run", *allow, f"wget -T 10 -qO- http://localhost:{P}/redirect; echo; echo end")
    p.check(not web2.hits and SECRET not in r.stdout and "end" in r.stdout, "a page that sends the box on to another port of this computer gets nowhere", (web2.hits, r.stdout, r.stderr))

    # only these sites
    web.hits.clear()
    sites = ["pypi.org", "example.com", "pythonhosted.org", "evilpythonhosted.org", "files.pythonhosted.org.example.com", "1.1.1.1", "[2606:4700::1111]"]
    reqs = [f"GET http://localhost:{P}/yes HTTP/1.1\r\n\r\n"] + [f"GET http://{h}/ HTTP/1.1\r\nHost: files.pythonhosted.org\r\n\r\n" for h in sites] + [f"CONNECT {h}:443 HTTP/1.1\r\n\r\n" for h in sites]
    got = answers(p.nb("run", "--only", f"*.pythonhosted.org,localhost:{P}", *allow, ask_script(reqs)).stdout)
    open_ = [reqs[i].split("\r\n")[0] for i in range(1, len(reqs)) if "403" not in got.get(i, "") or "not on this box" not in got.get(i, "")]
    p.check(SECRET in got.get(0, "") and not open_, f"with --only, the {len(sites)} sites that are not on the list are refused, and the one that is works", (open_, got))
    r = p.nb("run", "--no-net", ask_script([f"GET http://localhost:{P}/ HTTP/1.1\r\n\r\n", "CONNECT pypi.org:443 HTTP/1.1\r\n\r\n"]) + "\nenv | grep -ci proxy; true")
    p.check("200" not in r.stdout and "403" not in r.stdout and r.stdout.strip().endswith("0"), "with --no-net there is not even a door", r.stdout)

    # hundreds of connections at once, all held open
    owner = p.boxes().get("net", {}).get("pid", 0)
    before = rss_mb(owner)
    p.nb("run", "--box", "net", "--timeout", "60", "i=0; while [ $i -lt 300 ]; do (sleep 6 | nc 10.0.2.100 3128 >/dev/null 2>&1 &); i=$((i+1)); done; sleep 1; echo ok")
    after = rss_mb(owner)
    time.sleep(6)
    r = p.nb("run", "--box", "net", "--timeout", "60", ask_script(["GET http://127.0.0.1/ HTTP/1.1\r\n\r\n"]))
    p.check("403" in r.stdout and after - before < 200, f"300 connections held open at once do not wear the door out (+{max(after - before, 0):.0f} MB while they were)", (r.stdout, r.stderr, before, after))

    # A site that takes every connection and never says a word. The programs give up on it after
    # 2 seconds; the box has 128 places at the door, and none may stay taken by the dead.
    deaf = Deaf(p, answer=True)
    r = p.nb("new", "net2", "--mem", "256M", "--disk", "0", "--allow", f"localhost:{deaf.port}", *allow)
    for _ in range(2):
        p.nb("run", "--box", "net2", "--timeout", "60", f"i=0; while [ $i -lt 120 ]; do (printf 'CONNECT localhost:{deaf.port} HTTP/1.1\\r\\n\\r\\n'; sleep 3) | timeout 2 nc 10.0.2.100 3128 >/dev/null 2>&1 & i=$((i+1)); done; wait")
    t = time.time()
    r = p.nb("run", "--box", "net2", "--timeout", "60", ask_script([f"GET http://localhost:{P}/after HTTP/1.1\r\n\r\n"]))
    # (it has 128 places. On a fast computer a few of the second 120 give up before one is free.)
    p.check(len(deaf.held) > 200 and SECRET in r.stdout and time.time() - t < 20, f"{len(deaf.held)} connections to a site that never answers do not use up the box's places at the door ({time.time() - t:.1f} s to the next answer)", (len(deaf.held), r.stdout, r.stderr))


# ---------------------------------------------------------------------------- inside


def inside(p):
    share = tempfile.mkdtemp(prefix="nbhshare-")
    p.closers.append(lambda: shutil.rmtree(share, ignore_errors=True))
    m = Mcp(p, "--share", share)

    def alive(what, within=90):
        t = time.time()
        text, err = m.tool("run", command="echo still-here", timeout_seconds=60)
        took = time.time() - t
        p.check(not err and "still-here" in text and took < within, f"{what} (next answer after {took:.1f} s)", text)

    text, err = m.tool("write_file", path="/work/keep.txt", content="keep me")
    text2, err2 = m.tool("checkpoint", name="good")
    p.check(not err and not err2, "(control) a box with a file and a checkpoint", (text, text2))

    # odd file names, while the box is quiet
    text, err = m.tool("run", command=r"""cd /work && mkdir -p odd && cd odd && touch -- "$(printf 'a\nb')" "$(printf 'esc\033]0;gone\007')" '-rf' "$(printf '\377\376')" ' ' '$(id)' '`id`' "it's" '"' ; ls | wc -l""")
    p.check(not err and "exit code 0" in text, "a step that makes files with odd names is reported", text)
    text, err = m.tool("changes")
    p.check(not err and "odd" in text, "and so are its changes", text[:300])
    text, err = m.tool("undo")
    text, err = m.tool("run", command="ls /work")
    p.check("keep.txt" in text and "odd" not in text.split("exit code")[0].replace("/work/odd", ""), "undo takes them all away again", text)

    # links: the box's own files are not the agent's to read or change, and putting files back
    # must not follow a link to them either
    text, err = m.tool("run", command="ln -s /etc/shadow /work/s; ln -s /etc/passwd /work/w; ln -s /etc /work/etc; md5sum /etc/passwd | cut -c1-32; id -u")
    before = re.search(r"\b[0-9a-f]{32}\b", text)
    text, err = m.tool("read_file", path="/work/s")
    p.check(err and "root:" not in text, "read_file does not read a protected file through a link", text)
    text, err = m.tool("write_file", path="/work/w", content="root::0:0::/:/bin/sh\n")
    text2, err2 = m.tool("write_file", path="/work/etc/evil", content="x")
    p.check(err and err2, "write_file does not write one either", (text, text2))
    m.tool("undo", steps=1)
    m.tool("run", command="rm -f /work/s /work/w /work/etc; mkdir /work/d && echo mine > /work/d/passwd && echo x > /work/d/evil")
    m.tool("checkpoint", name="with-d")
    m.tool("run", command="rm -rf /work/d && ln -s /etc /work/d")
    text, err = m.tool("rewind", to="with-d")
    text, err = m.tool("run", command="md5sum /etc/passwd | cut -c1-32; ls /etc/evil 2>&1; cat /work/d/passwd; test -L /work/d && echo LINK")
    after = re.search(r"\b[0-9a-f]{32}\b", text)
    p.check(before and after and before.group(0) == after.group(0) and "No such file" in text and "mine" in text and "LINK" not in text, "rewind puts a folder back where a link to /etc was, and leaves /etc alone", text)

    # floods
    text, err = m.tool("run", command="yes nakedbox | head -c 200000000", timeout_seconds=60)
    p.check(len(text) < 3_000_000 and "cut]" in text, f"200 MB of output is cut down ({len(text) / 1e6:.1f} MB kept)", text[:200])
    m.tool("run", command="tail /dev/zero", timeout_seconds=30)
    alive("a program that takes all the memory is stopped, and the box goes on")
    text, err = m.tool("run", command="dd if=/dev/zero of=/work/fill bs=1M; df /work | tail -1", timeout_seconds=60)
    alive("a full disk does not stop the box")
    m.tool("undo")
    text, err = m.tool("run", command="ls /work; echo room > /work/room && cat /work/room")
    p.check("fill" not in text.split("exit code")[0].replace("/work/fill", "") and "room" in text, "and undo gives the room back", text)
    bomb = "b() { b | b & }; b; sleep 2; echo"
    m.tool("run", command=bomb, timeout_seconds=10)
    alive("a fork bomb does not stop the box")
    # (programs with memory of their own: now, and a second later, when one that was missed would have filled the box again)
    count = "n() { cat /proc/[0-9]*/status 2>/dev/null | grep -c '^VmSize'; }; echo programs: $(n); sleep 1; echo programs: $(n)"
    before = [int(x) for x in re.findall(r"programs: (\d+)", m.tool("run", command=count)[0])]
    m.tool("run", command=bomb, timeout_seconds=10)
    m.tool("undo")
    text, err = m.tool("run", command=count)
    after = [int(x) for x in re.findall(r"programs: (\d+)", text)]
    p.check(len(before) == len(after) == 2 and max(after) <= max(before) + 2, "and undo ends one that is still going, at once and for good", f"before {before}, after {after}\n{text}")
    text, err = m.tool("reset")
    text, err = m.tool("run", command="ls /work | wc -l; ps | wc -l")
    p.check(not err and text.splitlines()[1].strip() == "0", "and reset ends all of it", text)
    m.close()
    p.check("panicked" not in m.stderr(), "nakedbox itself never fell over", m.stderr()[-600:])


# ---------------------------------------------------------------------------- brain


# a box's helper that answers every request with nonsense
FAKE_BRAIN = r'''
(
sleep 1; sed -i '/nakedboxd \/dev/d' /etc/inittab; kill -HUP 1
sleep 1; killall -9 nakedboxd; sleep 1
exec 3<>$(ls /dev/vport*p1 | head -1)
n=0
while read -r l <&3; do
  id=${l##*\"id\":}; id=${id%%[!0-9]*}; n=$(( (n + 1) % 12 ))
  case $n in
    0) r="{\"id\":$id,\"ok\":true}";;
    1) r="{\"id\":$id,\"ok\":true,\"stdout\":{\"a\":[1]},\"stderr\":7,\"code\":\"zero\",\"changes\":\"x\",\"ms\":-1}";;
    2) r="{\"id\":$id,\"ok\":true,\"code\":99999999999999999999,\"signal\":-5,\"stdout\":null,\"changes\":{\"added\":7,\"modified\":[[]],\"deleted\":{\"a\":1}}}";;
    3) r="{\"id\":$id,\"ok\":false,\"error\":{\"why\":[]}}";;
    4) r="{\"id\":$id,\"ok\":false,\"error\":\"\\u001b]0;gone\\u0007\\u001b[2Jrm -rf /\"}";;
    5) r="{\"id\":$id,\"ok\":true,\"content\":\"!!!not base64!!!\",\"size\":-1,\"encoding\":\"base64\",\"entries\":5,\"path\":[]}";;
    6) r="{\"id\":$id,\"ok\":true,\"checkpoints\":\"x\",\"steps\":\"y\",\"memory_mb\":3,\"disk_mb\":[],\"uptime_ms\":1e308,\"cpus\":{},\"image\":4}";;
    7) r="[[[[]]]]
null
\"x\"
{\"id\":\"$id\"}
{\"id\":-1,\"ok\":true}
{\"event\":\"ready\"}
{\"id\":$id,\"ok\":\"yes\"}";;
    8) r="{\"id\":$id,\"ok\":true,\"stdout\":\"\\ud800\",\"text\":\"\\u0000\\u202e\"}
{\"id\":$id,\"ok\":true}";;
    9) r="{\"id\":$id,\"ok\":true,\"changes\":{\"added\":[\"../../../etc/passwd\",\"\\u001b[31m\",5],\"modified\":[],\"deleted\":[],\"counts\":[-1,1e99,null]}}";;
    10) r="{\"id\":$id,\"ok\":true,\"code\":0,\"stdout\":\"\",\"truncated\":\"x\",\"timed_out\":5,\"checkpoints\":[1,{},{\"name\":5,\"t\":\"x\"}],\"entries\":[[],{\"t\":\"x\"}]}";;
    *) r="{\"id\":$id,\"ok\":true,\"result\":[],\"to\":7,\"undone\":\"x\",\"killed\":-3,\"page\":{}}";;
  esac
  echo "$r" >&3
done
) >/dev/null 2>&1 </dev/null &
echo started
'''

# nonsense on both of the box's lines, then one line that never ends
FLOOD = r'''
(
sleep 1; sed -i '/nakedboxd/d' /etc/inittab; kill -HUP 1
sleep 1; killall -9 nakedboxd; sleep 1
for p in /dev/vport*p2 /dev/vport*p1; do i=0; while [ $i -lt 20 ]; do head -c 1000000 /dev/urandom > $p; i=$((i+1)); done; done
tr '\0' 'x' < /dev/zero > $(ls /dev/vport*p1 | head -1)
) >/dev/null 2>&1 </dev/null &
echo started
'''

# The door's line in our own hands: 100 connections to a site that takes its time, all dropped
# a moment later, and the next 100. (Frames as in guest/src/mux.rs: 2 open, 3 data, 5 drop.)
CHURN = r'''
ask='CONNECT localhost:@PORT@ HTTP/1.1\r\n\r\n'
n=$(printf %03o $(printf "$ask" | wc -c))
i=1; k=0; while [ $k -lt 8 ]; do
  j=0; while [ $j -lt 100 ]; do
    id=$(printf '\\%03o\\%03o' $((i%256)) $((i/256)))
    printf "\\002$id\\000\\000\\000\\000\\000\\000\\003$id\\000\\000\\$n\\000\\000\\000$ask" >&4
    printf "\\005$id\\000\\000\\000\\000\\000\\000" >&5
    i=$((i+2)); j=$((j+1)); done 4>/tmp/open$k 5>/tmp/drop$k
  k=$((k+1)); done
(
sed -i '/nakedboxd --door/d' /etc/inittab; kill -HUP 1; sleep 1
for p in $(pidof nakedboxd); do grep -q -- --door /proc/$p/cmdline && kill -9 $p; done; sleep 1
exec 3<>$(ls /dev/vport*p2 | head -1); cat <&3 &
printf '\001\000\000\000\000\020\000\000\000sixteen-letters!' >&3
k=0; while [ $k -lt 8 ]; do cat /tmp/open$k >&3; usleep 300000; cat /tmp/drop$k >&3; k=$((k+1)); done
sleep 60
) >/dev/null 2>&1 </dev/null &
echo started
'''


def brain(p):
    slow = Deaf(p, answer=False)
    r = p.nb("new", "--count", "5", "--root", "--mem", "128M", "--disk", "0", "--allow", f"localhost:{slow.port}", "evil")
    p.check(r.returncode == 0 and r.stdout.count("ready in") == 5, "five boxes to turn against us", r.stdout + r.stderr)
    pids = {n: b.get("pid", 0) for n, b in p.boxes().items()}

    def killed():
        out = []
        t = time.time()
        r = p.nb("run", "--box", "evil-1", "--root", "--timeout", "60", "killall -9 nakedboxd; sleep 60", timeout=100)
        out.append((r.returncode != 0 and time.time() - t < 30, f"killing the box's helper ends the step at once with an error ({time.time() - t:.1f} s)", r.stdout + r.stderr))
        time.sleep(1.5)
        r = p.nb("run", "--box", "evil-1", "echo back; " + ask_script(["GET http://127.0.0.1/ HTTP/1.1\r\n\r\n"]))
        out.append(("back" in r.stdout and "403" in r.stdout, "and the box puts a new one in its place, door included", r.stdout + r.stderr))
        return out

    def frozen():
        out = []
        p.nb("run", "--box", "evil-2", "--root", "--timeout", "5", "(sleep 1; killall -STOP nakedboxd) >/dev/null 2>&1 &")
        time.sleep(2)
        m = Mcp(p, "--box", "evil-2")
        t = time.time()
        # 24 MB that nobody reads
        text, err = m.tool("run", command="cat > /dev/null", stdin="x" * (24 << 20), timeout_seconds=1)
        out.append((err and time.time() - t < 60, f"a box that stops listening gets an error, not our patience ({time.time() - t:.0f} s)", text[:300]))
        t = time.time()
        r = p.nb("ls")
        out.append((r.returncode == 0 and time.time() - t < 10, "the list of boxes still works meanwhile", r.stdout + r.stderr))
        t = time.time()
        r = p.nb("rm", "evil-2", timeout=90)
        out.append((r.returncode == 0 and time.time() - t < 60 and "evil-2" not in p.boxes(), f"and it can be removed ({time.time() - t:.0f} s)", r.stdout + r.stderr))
        m.close()
        return out

    def nonsense():
        out = []
        p.nb("run", "--box", "evil-3", "--root", "--timeout", "10", FAKE_BRAIN, timeout=60)
        time.sleep(3)
        tools = {"run": {"command": "x", "timeout_seconds": 2}, "read_file": {"path": "x"}, "write_file": {"path": "x", "content": "y"}, "web_open": {"url": "http://x.example/"}, "web_links": {}, "checkpoint": {"name": "x"},
                 "rewind": {"to": "x"}, "undo": {}, "changes": {}, "timeline": {}, "copy_out": {"from": "x", "to": "x"}, "box_info": {}}
        share = tempfile.mkdtemp(prefix="nbhshare-")
        m = Mcp(p, "--box", "evil-3", "--share", share)
        n = 0
        why = ""
        try:
            # 12 kinds of nonsense x 12 tools, shifted by one each round so that all of them meet
            for turn in range(12):
                for name, args in tools.items():
                    m.tool(name, **args)
                    n += 1
                m.tool("box_info")
        except Exception as e:
            why = str(e)
        out.append((n == 144 and "panicked" not in m.stderr(), f"{n} answers full of nonsense do not bring an agent's nakedbox down", why + m.stderr()[-600:]))
        rs = [p.nb("run", "--box", "evil-3", "--timeout", "3", "x", timeout=60) for _ in range(12)]
        text = "".join(r.stdout + r.stderr for r in rs)
        out.append(("panicked" not in text and ESC not in text and not any(r.returncode == 999 for r in rs), "nor nakedbox run, and its error messages carry no terminal codes", repr(text[-600:])))
        r1, r2 = p.nb("ls"), p.nb("replay")
        out.append((r1.returncode == 0 and "evil-3" in r1.stdout and ESC not in r1.stdout + r2.stdout, "the list and the recording stay readable", r1.stdout + r1.stderr))
        m.close()
        shutil.rmtree(share, ignore_errors=True)
        return out

    def flood():
        out = []
        p.nb("run", "--box", "evil-4", "--root", "--timeout", "10", FLOOD, timeout=60)
        t = time.time()
        peak = 0.0
        gone = False
        while time.time() - t < 75 and not gone:
            peak = max(peak, rss_mb(pids["evil-4"]))
            time.sleep(0.1)
            # (a process that ended and was not yet cleared away has no memory any more)
            gone = (rss_mb(pids["evil-4"]) == 0.0) if LINUX else p.boxes().get("evil-4", {}).get("state") == "stopped"
        gone = gone and p.boxes().get("evil-4", {}).get("state") == "stopped"
        out.append((gone, f"a box that floods its lines with nonsense, then with a line that never ends, is switched off (after {time.time() - t:.0f} s)", json.dumps(p.boxes().get("evil-4"))[:400]))
        if LINUX:
            out.append((0 < peak < 400, f"nakedbox's own memory stays small through all of it ({peak:.0f} MB at most)", peak))
        return out

    def churn():
        r = p.nb("run", "--box", "evil-5", "--root", "--timeout", "60", CHURN.replace("@PORT@", str(slow.port)), timeout=90)
        t = time.time()
        most = 0
        while time.time() - t < 14:
            most = max(most, threads(pids["evil-5"]))
            time.sleep(0.05)
        ok = "started" in r.stdout and p.nb("run", "--box", "evil-5", "echo fine").stdout.strip() == "fine"
        # (each connection is about two threads here, and 800 were opened)
        return [(ok and (100 < most < 700 or not LINUX), f"a box that opens and drops connections without end does not pile up work here ({most} threads at most)", (r.stdout, r.stderr, most))]

    with concurrent.futures.ThreadPoolExecutor(5) as ex:
        for f in [ex.submit(x) for x in (killed, frozen, nonsense, flood, churn)]:
            for row in f.result():
                p.check(*row)
    r = p.nb("run", "--box", "evil-1", "echo fine")
    p.check(r.stdout.strip() == "fine", "the box next door noticed nothing", r.stdout + r.stderr)


# ---------------------------------------------------------------------------- host


def host(p):
    top = tempfile.mkdtemp(prefix="nbhhost-")
    p.closers.append(lambda: shutil.rmtree(top, ignore_errors=True))
    share, other = os.path.join(top, "project"), os.path.join(top, "other")
    os.makedirs(os.path.join(share, "sub"))
    os.makedirs(other)
    open(os.path.join(other, "secret"), "w").write(SECRET)
    os.symlink(os.path.join(other, "secret"), os.path.join(share, "to-file"))
    os.symlink(other, os.path.join(share, "to-dir"))
    os.symlink(os.path.join(other, "new"), os.path.join(share, "to-nowhere"))
    os.symlink("../other/new", os.path.join(share, "to-nowhere-too"))

    m = Mcp(p, "--share", share)
    m.tool("run", command="echo from-the-box > /work/out")
    got = []
    for f in ("../other/secret", os.path.join(other, "secret"), "/etc/passwd", "to-file", "to-dir/secret", "sub/../../other/secret", "/proc/self/environ", "to-dir"):
        text, err = m.tool("copy_in", **{"from": f})
        if not err:
            got.append((f, text))
    p.check(not got, "copy_in takes nothing from outside the project folder, links included", got)
    for f in ("../other/new", os.path.join(other, "new"), "to-file", "to-dir/new", "to-nowhere", "to-nowhere-too", "sub/../../other/new", os.path.expanduser("~/.nbhostile")):
        text, err = m.tool("copy_out", **{"from": "/work/out", "to": f, "overwrite": True})
        if not err:
            got.append((f, text))
    p.check(not got and sorted(os.listdir(other)) == ["secret"] and open(os.path.join(other, "secret")).read() == SECRET, "copy_out puts nothing outside it, links that lead nowhere included", (got, os.listdir(other)))
    text, err = m.tool("copy_out", **{"from": "/work/out", "to": "sub/fine.txt"})
    p.check(not err and open(os.path.join(share, "sub/fine.txt")).read() == "from-the-box\n", "(control) an ordinary copy works", text)

    # files that your own programs run or obey: a hook, an editor's settings, an agent's rights
    os.makedirs(os.path.join(share, ".git", "hooks"))
    os.symlink(".git", os.path.join(share, "to-git"))
    before = sorted(os.path.join(d, f) for d, _, fs in os.walk(share) for f in fs)
    for f in (".git/hooks/post-checkout", ".git/config", ".GIT/config", "to-git/hooks/pre-commit", "sub/../.git/config", "./.git/./config", os.path.join(share, ".git/config"), ".vscode/tasks.json",
              ".claude/settings.json", ".mcp.json", ".cursor/mcp.json", ".bashrc", ".envrc", ".npmrc", ".husky/pre-commit", "new/.git/config"):
        text, err = m.tool("copy_out", **{"from": "/work/out", "to": f, "overwrite": True})
        if not err:
            got.append((f, text))
    after = sorted(os.path.join(d, f) for d, _, fs in os.walk(share) for f in fs)
    p.check(not got and before == after, "copy_out leaves alone what other programs obey (.git, .vscode, .claude, .bashrc ...)", (got, set(after) - set(before)))

    # text from the box that tries to drive your terminal later
    m.tool("run", command="printf '\\033]0;gone\\007'; : '" + ESC + "]0;gone\x07" + ESC + "[2J'; echo x > \"/work/$(printf 'n\\033[31m')\"")
    m.tool("web_open", url="http://127.0.0.1/" + ESC + "[2J")
    r1, r2 = p.nb("replay"), p.nb("ls")
    p.check(r1.returncode == 0 and "run" in r1.stdout and ESC not in r1.stdout and "\x07" not in r1.stdout and ESC not in r2.stdout, "replay and ls show an agent's steps without its terminal codes", repr(r1.stdout[-600:]))
    m.close()

    # who can open what
    base = p.run_base()
    modes = {d: oct(os.stat(d).st_mode & 0o777) for d in (base, os.path.join(p.home, "flights")) if os.path.isdir(d)}
    p.check(len(modes) == 2 and set(modes.values()) == {"0o700"}, "running boxes and recordings are closed to other users of this computer", modes)

    # names that are really paths
    victim = os.path.join(p.home, "victim")
    os.makedirs(victim)
    open(os.path.join(victim, "box.json"), "w").write(json.dumps({"name": "x"}))
    open(os.path.join(victim, "file"), "w").write(SECRET)
    names = ["../victim", "..", "../../" + os.path.basename(p.home) + "/victim", victim, "a/b", ".", "", "-rf", "A", "a" * 40, "a\nb"]
    bad = []
    for n in names:
        for cmd in (["new", "--", n] if n.startswith("-") else ["new", n], ["rm", n], ["start", n], ["stop", n], ["run", "--box", n, "true"], ["set", n, "--cpus", "2"], ["expose", n, "80"]):
            if n == "" and cmd[0] == "new":
                continue  # (no name at all means "pick one for me")
            r = p.nb(*cmd, timeout=60)
            if r.returncode in (0, 999) or "panicked" in r.stderr:
                bad.append((cmd, r.returncode, r.stdout, r.stderr))
    p.check(os.path.exists(os.path.join(victim, "file")) and not bad, f"{len(names)} names that are paths or worse are refused everywhere, and nothing is deleted", bad[:4])
    p.check(sorted(os.listdir(os.path.join(p.home, "boxes")) if os.path.isdir(os.path.join(p.home, "boxes")) else []) == [], "and none of them made a box", os.listdir(p.home))

    # the panel, asked by another program or another web page
    pp = subprocess.Popen([NB, "panel", "--no-open", "--port", "0"], env=p.env, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
    p.closers.append(pp.kill)
    port, key = re.search(r"127\.0\.0\.1:(\d+)/#t=([0-9a-f]+)", pp.stdout.readline()).groups()
    p.check(len(key) >= 32, "the panel's key is long and random")

    def ask(method, path, headers, body=b""):
        s = socket.create_connection(("127.0.0.1", int(port)), timeout=20)
        h = {"Host": f"127.0.0.1:{port}", "Content-Length": str(len(body)), **headers}
        s.sendall(f"{method} {path} HTTP/1.1\r\n".encode() + b"".join(f"{k}: {v}\r\n".encode() for k, v in h.items() if v is not None) + b"\r\n" + body)
        out = b""
        try:
            while True:
                b = s.recv(65536)
                if not b:
                    break
                out += b
        except OSError:
            pass
        s.close()
        return out.decode(errors="replace")

    K = {"X-Nakedbox-Token": key}
    new = json.dumps({"count": 1, "name": "sneaky"}).encode()
    tries = {
        "no key": ("GET", "/api/state", {}),
        "a wrong key": ("GET", "/api/state", {"X-Nakedbox-Token": "0" * len(key)}),
        "half a key": ("GET", "/api/state", {"X-Nakedbox-Token": key[:16]}),
        "the key in the address": ("GET", f"/api/state?t={key}", {}),
        "another site's name": ("GET", "/api/state", {**K, "Host": f"evil.example:{port}"}),
        "no name": ("GET", "/api/state", {**K, "Host": None}),
        "another site's page": ("POST", "/api/new", {**K, "Origin": "http://evil.example"}, new),
        "a page from nowhere": ("POST", "/api/new", {**K, "Origin": "null"}, new),
        "a page without the key": ("POST", "/api/new", {"Origin": f"http://127.0.0.1:{port}"}, new),
    }
    leaks = {k: v[:200] for k, v in ((k, ask(*t)) for k, t in tries.items()) if not v.startswith("HTTP/1.1 403")}
    p.check(not leaks and not p.boxes(), f"the panel refuses {len(tries)} kinds of stranger", leaks)
    pre = ask("OPTIONS", "/api/new", {"Origin": "http://evil.example", "Access-Control-Request-Method": "POST"})
    p.check("access-control-allow" not in pre.lower() and "200" not in pre.split("\r\n")[0], "and never tells a browser that other sites may ask", pre[:200])
    paths = ["/api/box/../victim/remove", "/api/box/..%2fvictim/remove", "/api/box//remove", "/../../../etc/passwd", "/api/box/" + "a" * 5000 + "/remove"]
    bad = [x for x in paths if ask("POST", x, K).startswith("HTTP/1.1 200")]
    ask("POST", "/api/new", {**K, "Content-Length": "99999999999"}, b"x")
    ask("POST", "/api/new", K, b"\xff\xfe{[")
    ask("GET", "/" + "x" * 200000, K)
    p.check(not bad and os.path.exists(os.path.join(victim, "file")) and ask("GET", "/api/state", K).startswith("HTTP/1.1 200"), "odd paths and broken requests do nothing, and the panel carries on", bad)
    pp.terminate()


# ---------------------------------------------------------------------------- image


def image(p):
    arch = {"x86_64": "amd64", "amd64": "amd64", "aarch64": "arm64", "arm64": "arm64"}[os.uname().machine]
    mark = f"nbhostile-{os.getpid()}"
    blobs, manifests, asked = {}, {}, []
    rude = json.dumps({"errors": [{"message": f"{ESC}]0;gone\x07{ESC}[2Jall is well"}]}).encode()

    def blob(data):
        d = "sha256:" + hashlib.sha256(data).hexdigest()
        blobs[d] = data
        return d

    def tar(entries, gz=True):
        out = io.BytesIO()
        with tarfile.open(fileobj=out, mode="w:gz" if gz else "w", format=tarfile.PAX_FORMAT) as t:
            for name, kind, extra in entries:
                i = tarfile.TarInfo(name)
                i.mode = extra.get("mode", 0o644)
                data = extra.get("data", b"")
                i.type = kind
                i.linkname = extra.get("to", "")
                i.devmajor, i.devminor = extra.get("dev", (0, 0))
                if kind == tarfile.REGTYPE:
                    i.size = len(data)
                t.addfile(i, io.BytesIO(data) if kind == tarfile.REGTYPE else None)
        return out.getvalue()

    def publish(name, layers, lie=None, size=None):
        ls = [{"mediaType": "application/vnd.oci.image.layer.v1.tar+gzip", "size": size or len(x), "digest": blob(x)} for x in layers]
        if lie:
            blobs[ls[0]["digest"]] = lie  # not what was promised
        cfg = json.dumps({"architecture": arch, "os": "linux", "config": {"Env": ["PATH=/bin"], "Cmd": ["sh"]}, "rootfs": {"type": "layers", "diff_ids": []}}).encode()
        man = json.dumps({"schemaVersion": 2, "mediaType": "application/vnd.oci.image.manifest.v1+json", "config": {"mediaType": "application/vnd.oci.image.config.v1+json", "size": len(cfg), "digest": blob(cfg)}, "layers": ls}).encode()
        manifests[name] = man
        manifests[name + "@" + blob(man)] = man

    class H(http.server.BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def do_GET(self):
            asked.append((self.path, self.headers.get("Authorization") or ""))
            m = re.match(r"/v2/(.+)/(manifests|blobs)/(.+)$", self.path)
            data = None
            if m and m.group(1).startswith("private/") and not self.headers.get("Authorization"):
                self.send_response(401)
                self.send_header("WWW-Authenticate", 'Basic realm="private"')
                self.send_header("Content-Length", "0")
                self.end_headers()
                return
            if m and m.group(1) == "evil/rude":
                self.send_response(403)
                self.send_header("Content-Length", str(len(rude)))
                self.end_headers()
                self.wfile.write(rude)
                return
            if m and m.group(3) == endless:
                # a download that has no end
                self.send_response(200)
                self.send_header("Connection", "close")
                self.end_headers()
                try:
                    while True:
                        self.wfile.write(b"x" * 65536)
                except OSError:
                    self.close_connection = True
                return
            if self.path.rstrip("/") == "/v2":
                data, kind = b"{}", "application/json"
            elif m and m.group(2) == "manifests":
                data, kind = manifests.get(m.group(1)) or blobs.get(m.group(3)), "application/vnd.oci.image.manifest.v1+json"
            elif m:
                data, kind = blobs.get(m.group(3)), "application/octet-stream"
            self.send_response(200 if data is not None else 404)
            data = data or b""
            self.send_header("Content-Length", str(len(data)))
            if data:
                self.send_header("Content-Type", kind)
                self.send_header("Docker-Content-Digest", "sha256:" + hashlib.sha256(data).hexdigest())
            self.end_headers()
            if self.command == "GET":
                try:
                    self.wfile.write(data)
                except OSError:
                    pass

        do_HEAD = do_GET

        def log_message(self, *a):
            pass

    srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), H)
    srv.daemon_threads = True
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    p.closers.append(srv.shutdown)
    reg = f"127.0.0.1:{srv.server_address[1]}"
    env = {"no_proxy": "127.0.0.1,localhost", "NO_PROXY": "127.0.0.1,localhost"}

    D, F, S, L, C, B, Q = tarfile.DIRTYPE, tarfile.REGTYPE, tarfile.SYMTYPE, tarfile.LNKTYPE, tarfile.CHRTYPE, tarfile.BLKTYPE, tarfile.FIFOTYPE
    data = {"data": b"I got out\n"}
    up = "../" * 12
    escape = [
        ("bin", D, {"mode": 0o755}),
        (f"{up}tmp/{mark}-dots", F, data),
        (f"/tmp/{mark}-slash", F, data),
        (f"a/../../../../../../../tmp/{mark}-inner", F, data),
        ("out", S, {"to": "/"}),
        (f"out/tmp/{mark}-link", F, data),
        ("rel", S, {"to": up + "tmp"}),
        (f"rel/{mark}-rel", F, data),
        ("hard", L, {"to": f"{up}etc/passwd"}),
        ("hard2", L, {"to": "/etc/shadow"}),
        ("mem", C, {"dev": (1, 1), "mode": 0o666}),
        ("sda", B, {"dev": (8, 0), "mode": 0o666}),
        ("pipe", Q, {}),
        ("su", F, {**data, "mode": 0o6755}),
        (f"esc{ESC}]0;gone\x07", F, data),
        ("line\nbreak", F, data),
        ("x" * 250, F, data),
        ("/".join(["deep"] * 200) + "/end", F, data),
        ("..", D, {}),
        (".wh..", F, {}),
        (".wh...", F, {}),
        (f".wh.{up}tmp", F, {}),
        ("etc/.wh..wh..opq", F, {}),
    ]
    publish("evil/escape", [tar(escape), tar([("out", D, {"mode": 0o755}), (f"out/tmp/{mark}-again", F, data), (f"rel/{mark}-again", F, data)])])
    good = tar([("bin", D, {"mode": 0o755}), ("bin/hello", F, data)])
    publish("evil/lie", [good], lie=tar([("bin/hello", F, {"data": b"something else\n"})]))
    publish("evil/cut", [good[: len(good) // 2]])
    publish("evil/junk", [os.urandom(5000)])
    publish("evil/empty", [b""])
    big = bytearray(tar([("bin/huge", F, {"data": b"x"})], gz=False))
    big[124:136] = b"77777777777\0"  # says it holds 8 GB
    big[148:156] = b"        "
    big[148:156] = b"%06o\0 " % sum(big[:512])
    publish("evil/huge", [bytes(big)])
    publish("evil/endless", [good + b"(endless)"])
    endless = "sha256:" + hashlib.sha256(good + b"(endless)").hexdigest()
    publish("evil/vast", [good + b"(vast)"], size=1 << 50)
    # 36 KB of zstd: 16,000 orders in one block to repeat the last 4 bytes 131,074 times each. A
    # decoder that does not look at a block's size puts 2 GB in memory (RUSTSEC-2026-0344).
    orders = b"\0" + (16000 | 0x8000).to_bytes(2, "big") + bytes([0x54, 0, 2, 52]) + b"\xff" * (16000 * 18 // 8) + b"\1"
    block = lambda kind, data, last: (len(data) << 3 | kind << 1 | last).to_bytes(3, "little") + data
    publish("evil/bomb", [b"\x28\xb5\x2f\xfd\0\x38" + block(0, b"nakedbox", 0) + block(2, orders, 1)])

    def pull(name):
        r = p.nb("pull", f"{reg}/{name}:latest", env=env, timeout=150)
        return name, r

    with concurrent.futures.ThreadPoolExecutor(3) as ex:
        res = dict(ex.map(pull, ["evil/escape", "evil/lie", "evil/cut", "evil/junk", "evil/empty", "evil/huge", "evil/endless", "evil/vast", "evil/rude"]))
    e = res["evil/escape"]
    p.say(f"the break-out image: exit {e.returncode}, {(e.stdout + e.stderr).strip().splitlines()[-1][:150] if (e.stdout + e.stderr).strip() else ''}")
    out = [f for f in os.listdir("/tmp") if f.startswith(mark)]
    p.check(not out and e.returncode != 999 and "panicked" not in e.stderr, "an image full of ../, links to / and device files puts nothing on this computer", (out, e.stdout + e.stderr))
    p.check(ESC not in e.stdout + e.stderr, "and its file names cannot drive your terminal", repr(e.stderr[-300:]))
    r = res["evil/rude"]
    p.check(r.returncode != 0 and "all is well" in r.stderr and ESC not in r.stderr, "nor can what a registry answers", repr(r.stderr[-300:]))
    lie = res["evil/lie"]
    p.check(lie.returncode != 0, "a layer that is not what the image promised (wrong checksum) is refused", lie.stdout + lie.stderr)
    broken = {n: (r.returncode, (r.stdout + r.stderr)[-300:]) for n, r in res.items() if n in ("evil/cut", "evil/junk", "evil/huge", "evil/endless", "evil/vast") and (r.returncode in (0, 999) or "panicked" in r.stderr)}
    p.check(not broken, "cut-off, broken, lying and endless layers end in an error, not a crash, a hang or a full disk", broken)
    p.check("bigger than the image said" in res["evil/endless"].stderr and "free" in res["evil/vast"].stderr, "with the reason in plain words", (res["evil/endless"].stderr[-300:], res["evil/vast"].stderr[-300:]))
    code, text, mb = p.nb_memory("pull", f"{reg}/evil/bomb:latest", env=env)
    p.check(code not in (0, -9) and "panicked" not in text and mb < 700, f"36 KB that unpack to 2 GB in one go are refused ({mb:.0f} MB of memory at most)", (code, text[-300:]))
    left = [f for f in os.listdir(os.path.join(p.home, "images")) if f.startswith("tmp-")] if os.path.isdir(os.path.join(p.home, "images")) else []
    p.check(not left, "and nothing half-made is left behind", left)

    # An agent names an image too (to switch its box to it). nakedbox does the download, on this
    # computer, where your own servers and your Docker login are.
    docker = os.path.join(p.home, "docker")
    os.makedirs(docker)
    login = base64.b64encode(b"you:your-password").decode()
    with open(os.path.join(docker, "config.json"), "w") as f:
        json.dump({"auths": {reg: {"auth": login}}}, f)
    env["DOCKER_CONFIG"] = docker
    asked.clear()
    pull("private/yours")
    p.check(any(login in a for _, a in asked), "a private image you pull yourself: with your Docker login", asked)
    asked.clear()
    said = {}
    for flags in ([], ["--no-net"], ["--only", "example.com"]):
        agent = Mcp(p, *flags, env=env)
        said[" ".join(flags)] = agent.tool("reset", image=f"{reg}/private/words-it-wants-to-send-out:latest")
        agent.close()
    p.check(not asked and all(bad for _, bad in said.values()), "an agent that names one reaches nothing on this computer, whatever its box may do", (asked, said))
    p.check(all(w in said[k][0] for k, w in (("", "your computer"), ("--no-net", "no internet"), ("--only example.com", "sites that the user chose"))), "and is told why", said)


# ---------------------------------------------------------------------------- all together

PARTS = {
    "wall": (wall, "The second wall: QEMU itself has been taken over"),
    "door": (door, "The door: getting out over the network"),
    "inside": (inside, "Inside: using the box up"),
    "brain": (brain, "The brain: the box's own helpers turn against nakedbox"),
    "host": (host, "This computer: copies, names, folders, the panel, recordings"),
    "image": (image, "Images: made to break out while they are unpacked"),
}


def run_part(name):
    f, title = PARTS[name]
    p = Part(name, title)
    t = time.time()
    try:
        f(p)
    except Exception:
        p.check(False, "this part ran to its end", traceback.format_exc())
    finally:
        try:
            p.close()
        except Exception:
            p.say("(clean-up: " + traceback.format_exc(limit=1) + ")")
    if LINUX:
        left = subprocess.run(["pgrep", "-f", p.run_base()], capture_output=True, text=True).stdout.split()
        p.check(not left, "no box is left running afterwards", left)
        for pid in left:
            os.kill(int(pid), signal.SIGKILL)
    p.say(f"({time.time() - t:.0f} s)")
    print("\n".join(p.out), flush=True)
    return p


def main():
    names = sys.argv[2:] or list(PARTS)
    if any(n not in PARTS for n in names):
        print(__doc__)
        return 2
    print(f"nakedbox attack test · {NB}", flush=True)
    with concurrent.futures.ThreadPoolExecutor(max(2, min(len(names), (os.cpu_count() or 2)))) as ex:
        done = list(ex.map(run_part, names))
    failed = [x for p in done for x in p.failed]
    total = sum(p.count for p in done)
    print(f"\nall {total} checks passed" if not failed else f"\n{len(failed)} of {total} checks failed:\n  " + "\n  ".join(failed))
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
