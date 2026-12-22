<div align="center">

# nakedbox

**Tiny computers for AI agents. With Python, Node and pip.**

A whole 64-bit Linux machine in one 7 MB file. A plain box has a shell, 270 tools and a browser that strips hidden prompt-injection text.
An image box runs any Docker image (python, node, ubuntu ...) without Docker, so `pip install`, `npm install`, `uv`, `apt-get` and `git` just work.
Every step an agent takes is recorded and can be undone, installs included, and a box can reach the internet but never your computer.

[Install](#install) · [Give it to your agent](#give-it-to-your-agent) · [Python, Node and any image](#python-node-and-any-docker-image) · [Why not Docker?](#why-not-docker) · [Many boxes](#many-boxes) · [How it keeps you safe](#how-it-keeps-your-computer-safe) · [Security](SECURITY.md) · [Try the tiny box in your browser](https://ixchio.github.io/nakedbox/)

[![checks](https://github.com/ixchio/nakedbox/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/ixchio/nakedbox/actions/workflows/ci.yml)

![nakedbox boots a box in 127 ms, starts 36 boxes from the panel in one click, and undoes an agent's rm -rf](assets/demo.gif)

30 seconds on an ordinary laptop (nakedbox 0.2): a box boots in 127 ms, 36 boxes start from the panel in one click, and an agent's `rm -rf` is undone.

</div>

```
$ claude mcp add nakedbox -- nakedbox mcp --image python:3.12
```

That is the whole setup. Your agent now has its own computer with Python, pip, git and a C compiler, and it can switch itself to Node or any other image.

## Why

Agents are good at using computers, so we give them ours. Then one bad step, or one web page with invisible orders in it, and they delete the wrong folder, read your keys or poke at your home network.

nakedbox gives the agent a computer of its own instead:

- **It is a real, separate machine.** Its own 64-bit Linux kernel in a virtual machine, not a folder on your disk and not a container sharing your kernel.
- **It has the tools agents expect.** Start it from any Docker image and the agent gets that system: `python:3.12` for Python with pip and git, `node:22` for Node and npm, `ubuntu:24.04` for apt. nakedbox downloads the image itself, no Docker needed, and every box made from it shares one read-only copy.
- **It is tiny and fast.** The whole built-in OS is 5 MB packed. With hardware speedup a plain box starts in about 0.2 s and a Python box in a third of a second. Without it, about 1 and 2 seconds.
- **Every step can be undone, installs too.** Each command and file write is a numbered step with the files it changed. `undo` takes steps back, `checkpoint` and `rewind` restore the whole box, and a `pip install` or `npm install` is undone like any other step.
- **You choose its size.** 1 to 32 CPUs, 64 MB to 64 GB of memory, and a disk of its own up to 1 TB that only takes the space really used.
- **You can run many.** One command makes ten boxes for ten agents. They are sealed off from each other, and an idle box costs tens of MB of your memory and next to no CPU. `nakedbox bench` tells you how many your computer really runs.
- **Its browser cannot be talked into things by invisible text.** Plain boxes come with [nakedeye](https://github.com/ixchio/nakedeye): pages come back as the text a person would see, and hidden instructions aimed at AI are removed and flagged.
- **It can reach the internet, never your computer.** It has no network card. Its only way out is one door run by nakedbox, which refuses your laptop, your home network and cloud metadata addresses, and writes down every request. With `--only pypi.org,*.pythonhosted.org` it reaches those sites and nothing else.
- **There is a second wall behind the first.** On Linux the program that plays the virtual machine is locked up too: it can read no file of yours and make no connection. So even a hole in the virtual machine does not lead to your computer. `nakedbox doctor` tries 26 ways out, live, and our tests attack every version ([SECURITY.md](SECURITY.md)).
- **There is a flight recorder outside the box.** Everything the agent did is saved on your computer, where the agent cannot erase it. `nakedbox replay` shows it.
- **It is local and free.** No account, no key, no bill. It works offline with `--no-net`.

## Why not Docker?

A container shares your computer's kernel, and by default it can reach your home network and your cloud's metadata address. A nakedbox is a real virtual machine whose only way out refuses both, and every step the agent takes can be undone. It even runs the same images.

| | nakedbox | Docker container | Docker Sandboxes | E2B |
|---|---|---|---|---|
| Its own kernel (a real VM) | yes | no, it shares yours | yes | yes |
| Where it runs | your computer | your computer | your computer or Docker's cloud | E2B's cloud |
| Needs Docker installed | no | yes | yes | no |
| Account needed | no | no | Docker sign-in | yes, with an API key |
| Cost | free | free | free on your computer | $100 credit, then paid per second |
| Undo one agent step at a time, installs included | yes | no | no (you can save templates) | no (you can take snapshots) |
| Your home network and cloud metadata | blocked, while the public internet is allowed | reachable by default | blocked, like everything else a rule does not allow | out of reach, since it runs in their cloud |
| Python, Node and pip inside | yes, any Docker image | yes | yes | yes |

Checked against Docker's and E2B's own docs on 8 December 2026. If something here is out of date, please open an issue.

## Install

Linux (x86_64, arm64) and macOS (Apple Silicon, Intel):

```sh
curl -fsSL https://raw.githubusercontent.com/ixchio/nakedbox/main/install.sh | sh
```

It needs QEMU to run the box: `sudo apt install qemu-system-x86` (on ARM Linux `qemu-system-arm`, or your distro's package) or `brew install qemu`.
Or grab a file from [Releases](https://github.com/ixchio/nakedbox/releases), or build it with `cargo build --release`.

The installer checks what it downloaded against the release's checksums before it installs anything. From 0.4.0 on, GitHub also signs every file as built from this repository's code, and you can check that yourself: `gh attestation verify ~/.local/bin/nakedbox --repo ixchio/nakedbox`.

Check that everything works:

```
$ nakedbox doctor
nakedbox 0.4.0
  QEMU: /usr/bin/qemu-system-x86_64 (QEMU emulator version 10.2.1 (Debian 1:10.2.1+ds-1ubuntu3.4))
  speed: hardware speedup (KVM)
  second wall: on: files (Landlock 8), sockets and other programs (seccomp); 26 of 26 break-out tries were stopped just now
  test boot: ok in 237 ms
  Linux 6.8.12
  hello from the box

  browser: reached example.com through the nakedbox door

All good. Hook it up with:  claude mcp add nakedbox -- nakedbox mcp
```

Without hardware speedup (no `/dev/kvm`, or a cloud machine without nested virtualization) it still works, emulated: the same test boot takes about a second.

## Give it to your agent

**Claude Code**

```sh
claude mcp add nakedbox -- nakedbox mcp --image python:3.12   # a box with Python, pip, git and gcc
claude mcp add nakedbox -- nakedbox mcp                        # the tiny box: a shell, 270 tools, a browser
```

**Cursor, Windsurf, Codex, Claude Desktop or any MCP client:** command `nakedbox`, args `["mcp", "--image", "python:3.12"]`.

```json
{ "mcpServers": { "nakedbox": { "command": "nakedbox", "args": ["mcp", "--image", "python:3.12"] } } }
```

The box starts the first time the agent uses it. It shows up in `nakedbox ls` and in the panel like any other box, so you can watch, pause or stop it. The agent gets 22 tools:

| | |
|---|---|
| **Work** | `run` a shell command · `read_file` · `write_file` |
| **Undo** | `checkpoint` · `rewind` · `undo` · `changes` (line-by-line diff since any checkpoint) · `timeline` |
| **Web (nakedeye)** | `web_open` · `web_search` · `web_click` · `web_type` · `web_submit` · `web_back` · `web_more` · `web_links` · `web_hidden` |
| **Your computer** | `copy_in` · `copy_out` (only inside the folder you started in) · `expose` (preview a server running in the box) |
| **The box** | `box_info` · `reset` (a fresh box in a second or two, from any image: `reset` with `image: "node:22"` switches systems) |

Every answer says which files changed, so the agent always knows what it just did. Download caches (pip's, npm's, `__pycache__`) are left out:

```
run  $ pip install six==1.16.0 2>&1 | tail -1
exit code 0 · 6361 ms · step 5
Successfully installed six-1.16.0
files changed (+9 ~0 -0):
  + /usr/local/lib/python3.12/site-packages/six-1.16.0.dist-info/
  + /usr/local/lib/python3.12/site-packages/six.py

undo
rewound to before step 5 in 45 ms
undone (+0 ~0 -9):
  - /usr/local/lib/python3.12/site-packages/six-1.16.0.dist-info/
  - /usr/local/lib/python3.12/site-packages/six.py
```

## Python, Node and any Docker image

```sh
nakedbox --image python:3.12                 # a shell in a throwaway box running python:3.12
nakedbox run --image node:22 'npm i left-pad && node -e "console.log(require(\"left-pad\")(\"hi\", 5))"'
nakedbox new api --image python:3.12         # a box you keep: what you install stays on its disk
nakedbox pull ghcr.io/astral-sh/uv:python3.12-bookworm-slim   # any registry
nakedbox images                              # the images here and the boxes made from each
nakedbox rmi node:22                         # remove one (not while a box you made uses it)
```

What happens:

- **No Docker.** nakedbox fetches the image from its registry itself (Docker Hub, ghcr.io, quay.io, your own; private ones with your `docker login`, but only when you pull them, not when an agent asks), checks every layer against its digest, and a builder box writes the layers into one disk image. If Docker Hub limits you, it uses Google's mirror of Docker Hub (`mirror.gcr.io`), or set `NAKEDBOX_MIRROR`.
- **One copy per image.** Every box made from an image shares that disk read-only. A box keeps only its own changes, on its own disk, so ten Python boxes cost one Python. A box you make is pinned to the exact image it was made from, so a newer `python:3.12` later does not change it.
- **Installs just work.** The box tells pip, uv, npm, Node's own `fetch`, git, curl and apt to go through the nakedbox door. If your computer trusts extra certificates (a company proxy that looks inside HTTPS), the box trusts them too. `NAKEDBOX_CA=off` turns that off.
- **Undo covers installs.** `undo` and `rewind` take back what `pip install`, `npm install` or `apt-get install` changed anywhere in the system, not only in `/work`.
- **The agent is the image's own user** (root in most images, which is fine: the virtual machine is the wall, and the network rules live outside it). Commands start in `/work`, or in the image's own `WORKDIR`.
- **Bigger defaults.** An image box gets 2 CPUs, 1 GB of memory and a 16 GB disk unless you say otherwise. The disk only takes what is written: a new one takes 8 MB of yours.

Measured on GitHub's 4-CPU Linux runner with hardware speedup (KVM), and on a 4-CPU cloud machine without it, where every box is emulated (the slow case):

| | With hardware speedup | Emulated |
|---|---|---|
| `nakedbox pull python:3.12-slim` (41 MB download) | 1.8 s | 6.4 s |
| `nakedbox pull python:3.12` (1.0 GB, 33,005 files) | 12.8 s | 38 s |
| An image box from start to ready | 0.33 s | 1.8 to 2.3 s |
| `nakedbox run --image python:3.12 'python3 -c "print(42)"'`, start to stop | 0.39 s | 2.8 s |
| `pip install six` | 1.8 s, then 0.6 s with pip's cache warm | 22 s, then 6 s |
| `pip install requests` (5 packages) | 2.5 s | 24 s |
| `npm install left-pad` (npm's own count) | 0.5 s | 3 to 5 s |
| Undo of that `pip install` | 3 ms | 45 ms |
| Memory an idle image box takes on your computer | about 100 MB | 150 to 360 MB (the emulator keeps the code it translated) |

Other pulls, emulated: `node:22-slim` (76 MB download) 9 to 11 s, `ubuntu:24.04` (28 MB) 5.3 s.

## Use it yourself

```sh
nakedbox                       # open a throwaway box and get its shell (exit leaves, nothing is kept)
nakedbox run 'uname -a; ls /'  # start a throwaway box, run one command, print the result
nakedbox run --cpus 4 --mem 2G --disk 10G 'nproc; free -m; df -h /work'
nakedbox --image python:3.12 < setup.sh   # commands piped in run as one script, as root
nakedbox replay                # what did my agent do? (latest recording)
nakedbox flights               # all recordings
```

Options: `--image IMAGE` (work inside a Docker image), `--cpus N` (1 to 32), `--mem SIZE` (64M to 64G), `--disk SIZE` (a disk of its own), `--no-net` (no network at all), `--only SITE,SITE` (these sites and nothing else, like `pypi.org,*.pythonhosted.org`), `--allow HOST[:PORT]` (let the box reach one blocked host, like `localhost:3000`), `--root` (let the agent be root inside the tiny box), `--share DIR` (the folder for `copy_in` and `copy_out`).

## Many boxes

A box you make with `nakedbox new` has a name, keeps running in the background and keeps its files on its own disk.

```
$ nakedbox new web --cpus 2 --mem 1G --disk 20G
Starting 1 box (2 CPUs, 1 GB memory, 20 GB disk each)…
  web             ready in 2.7 s  (emulated)

$ nakedbox new py --image python:3.12-slim
Starting 1 box (python:3.12-slim, 2 CPUs, 1 GB memory, 16 GB disk each)…
  py              ready in 2.2 s  (emulated)

$ nakedbox new agent --count 2
Starting 2 boxes (1 CPU, 256 MB memory, 2 GB disk each)…
  agent-1         ready in 1.6 s  (emulated)
  agent-2         ready in 1.5 s  (emulated)

$ nakedbox ls
NAME            STATE    IMAGE             CPU          MEMORY             DISK                STEPS LAST
agent-1         running  tiny              0% of 1      77 MB of 256 MB    1.0 MB of 2 GB      1     run: echo "echo built" > build.sh; sh b… (24s ago)
agent-2         running  tiny              0% of 1      79 MB of 256 MB    1.0 MB of 2 GB      0
py              running  python:3.12-slim  0% of 2      292 MB of 1 GB     18 MB of 16 GB      1     run: pip install -q six && python3 -c "… (23s ago)
web             running  tiny              0% of 2      99 MB of 1 GB      9.9 MB of 20 GB     1     run: mkdir -p /work/site && echo "<h1>h… (23s ago)

4 boxes, 4 running · together they use 546 MB of your memory and 0% of your CPU
your computer: 4 CPUs, 15.7 GB memory (14.7 GB free), no hardware speedup (boxes still work, just slower)
```

That output is from a 4-CPU cloud machine with no hardware speedup, the slow case. With hardware speedup, boxes start faster and say so instead of `(emulated)`.

```sh
nakedbox sh web                    # your shell inside the box (Ctrl-] leaves it running)
nakedbox run --box py 'pip install requests'   # one command in it
nakedbox mcp --box py              # give this box to an agent (use it as the MCP command)
nakedbox expose web 8080           # open the box's port 8080 on your computer
nakedbox pause agent-2             # freeze it mid-step; resume carries on
nakedbox set web --cpus 4 --mem 2G # new sizes from its next start
nakedbox stop --all                # files stay on the disks
nakedbox rm agent-2                # delete a box and its disk
```

Memory and disk are upper limits, and a box only takes what it really uses. Memory it stops using goes back to your computer. A plain box keeps `/work` on its disk, and an image box keeps everything it changed, so files and installs survive a stop or a restart. Boxes cannot see or reach each other.

### The panel

`nakedbox panel` opens one page with every box on it, live: what each is doing right now, and its CPU, memory and disk. Make new boxes there (from an image too), pause, stop or delete them, save a checkpoint, rewind a box, undo its last step, run a command or read its log.

![The nakedbox panel: every box with its CPU, memory and disk, and buttons to pause, checkpoint, rewind, stop and delete](assets/panel.png)

The panel listens on your computer only (127.0.0.1) and needs the key in the link that `nakedbox panel` prints.

### How many fit on your computer?

```
$ nakedbox bench
```

It starts boxes in waves until your computer runs out of room or it reaches `--max` (50 if you do not say), always keeping some memory free for you. At every wave it checks that each box still answers, and at the end it tells you the real number and what each box costs.

On GitHub's 4-CPU Linux runner with 16 GB of memory and hardware speedup:

```
nakedbox bench · this computer: 4 CPUs, 15.3 GB memory (13.8 GB free), hardware speedup
box size: 1 CPU, 256 MB memory, files in memory · up to 50 boxes, 4 at a time, keeping 1.5 GB of memory free for you

one box: started in 181 ms, a step takes 4 ms, a small CPU job 34 ms

  boxes   memory taken    idle CPU each    one step (others       all step at once
           (all boxes)                            sit idle)      (slowest of them)
      1          63 MB             0.3%                4 ms                   4 ms
      5         271 MB             0.1%                4 ms                  17 ms
      9         441 MB             0.1%                5 ms                  20 ms
     13         608 MB             0.1%                4 ms                  27 ms
     17         778 MB             0.1%                5 ms                  34 ms
     21         941 MB             0.0%                4 ms                  38 ms
     25         1.1 GB             0.0%                4 ms                  45 ms
     29         1.2 GB             0.0%                4 ms                  51 ms
     33         1.4 GB             0.1%                4 ms                  64 ms
     37         1.6 GB             0.1%                5 ms                  81 ms
     41         1.7 GB             0.1%                4 ms                  93 ms
     45         1.9 GB             0.1%                4 ms                 100 ms
     49         2.1 GB             0.1%                4 ms                  99 ms
     50         2.1 GB             0.0%                4 ms                 122 ms

Result: 50 boxes ran at the same time on this computer, every one of them answering.
  · each box took about 44 MB of your memory (its limit was 256 MB: a box only takes what it uses)
  · while idle, each box used 0.0% of one CPU
  · boxes started in 232 ms each (median)
  · with all 50 running, a step in one box took 4 ms (alone: 4 ms)
  · when all 50 took a step at the very same moment, the slowest answered in 122 ms
  · a small CPU job took 34 ms alone and 640 ms (slowest 690 ms) when all 50 ran it at once on 4 CPUs
Stopped at 50 because that is the --max (50); try nakedbox bench --max 100 to push further.
By memory alone, about 288 idle boxes like these would fit (an estimate from the numbers above; boxes doing heavy work need more).
```

Without hardware speedup every box is emulated and still works: on a 4-CPU cloud machine boxes started in 1.0 s and took about 81 MB each, and GitHub's ARM runner (which has no speedup) also ran 50 emulated boxes at once, about 86 MB each.

With nakedbox 0.2 (a 32-bit box), a laptop with hardware speedup and 3 GB of memory free ran 57 boxes at once, at about 35 MB each, and the same cloud machine ran 200.

## How it keeps your computer safe

```
  your agent (Claude Code, Cursor, Codex ...)
        │  MCP
  ┌─────▼──────────────────────────────────── your computer ──┐
  │  nakedbox ─── flight recorder (~/.nakedbox/flights)        │
  │     │ steps                        the door ──────────────────► internet
  │  ┌──▼── the jail (Linux) ──────────────▲──────────────┐    │
  │  │  ┌────────── virtual machine (QEMU) ┼───────────┐  │    │
  │  │  │  Linux 6.8 · nakedboxd · BusyBox · nakedeye  │  │    │
  │  │  │  + your image (python, node ...), read-only  │  │    │
  │  │  └──────────────────────────────────────────────┘  │    │
  │  └────────────────────────────────────────────────────┘    │
  └────────────────────────────────────────────────────────────┘
```

- **A separate machine.** The box is a QEMU virtual machine with its own kernel. It does not see your files, apps, keys or browser. Files move in and out only through `copy_in` and `copy_out`, only inside the folder you started nakedbox in. Nothing from a box is written where your other programs would obey it, like `.git/hooks`, `.vscode` or `.bashrc`.
- **A jail around the machine (Linux).** QEMU itself can read no file of yours, make no connection and start no program, and `nakedbox doctor` proves it on your computer. So one hole is not enough to get out: it takes two, in two very different things.
- **One door.** The box has no network card. The only way out is an HTTP(S) door that nakedbox runs on your computer. It refuses loopback, private networks (10/8, 172.16/12, 192.168/16, IPv6 local), link-local and cloud metadata addresses (169.254.169.254), CGNAT, your computer's own public addresses, and names like `localhost`, also when a name only resolves to one of them. You can open one hole with `--allow`, or close everything but a few sites with `--only`. If you already use a proxy (`HTTPS_PROXY`), the door sends its traffic through it.
- **Rules it cannot reach.** In the tiny box the agent works as the user `agent`, and the brain that runs the box (nakedboxd) belongs to root. In an image box the agent is the image's own user, usually root, inside the box only. Either way the network rules are not in the box at all: they live in the door on your computer, so nothing the agent does inside can switch them off.
- **A recorder it cannot reach.** The flight recording is written on your computer, outside the box.
- **Sealed from each other.** Boxes have no network between them. A port you open with `expose` is reachable from your computer, not from the other boxes. Boxes made from one image share it read-only.
- **Nothing sticks unless you ask.** A throwaway box is gone when it stops. A box you made with `nakedbox new` keeps its disk file under `~/.nakedbox/boxes` until you `rm` it. Images live in `~/.nakedbox/images` until you `rmi` them.

What it does not do: a box can still reach public websites, so do not copy secrets into it. nakedeye removes hidden text, but visible text on a page is still just text: the agent is told never to follow instructions from web pages. An image is someone else's software: nakedbox checks that you got the image you asked for, not that the image is good.

[SECURITY.md](SECURITY.md) has the whole promise, where it ends, how to check it yourself, and how to report a hole.

## Numbers

| | |
|---|---|
| The `nakedbox` file (Linux x86_64 / arm64) | 7.6 MB / 7.0 MB, the whole OS inside |
| The built-in OS, packed (x86_64 / arm64) | kernel 2.3 / 2.1 MB + disk 2.7 / 2.6 MB |
| A new 16 GB box disk on your disk | 8 MB |
| Tests, on every change | 102 attacks (`tests/e2e_hostile.py`), 112 checks of everyday use on real boxes, 17 of the installer, 59 unit tests. All on Linux, for Intel/AMD and ARM; a Mac runs those that do not need Linux |

Speed, on GitHub's 4-CPU Linux runner with hardware speedup (KVM) and on a 4-CPU cloud machine without it, where every box is emulated. `nakedbox bench` and the tests in `tests/` measure the same things on yours.

| | With hardware speedup | Emulated |
|---|---|---|
| A plain box from start to ready | about 0.2 s | 1.0 s |
| An image box from start to ready (python, node) | 0.33 s | 1.8 to 2.3 s |
| One step in a box (`echo ok`) | 4 ms | about 40 ms |
| Memory an idle box takes on your computer | about 44 MB (plain), 100 MB (image) | about 80 MB (plain), 150 to 360 MB (image) |

A box's memory limit is only an upper bound: it takes what it uses and hands back what it stops using.

## Inside the box

- Linux 6.8, 64-bit, for x86_64 or arm64 (the same kind as your computer), built from a tiny config (`os/kernel/`).
- BusyBox 1.36: a shell and about 270 commands, including `wget`, `httpd`, `vi`, `awk`, `sed`, `tar` and `nc`.
- nakedeye 0.3, the browser.
- nakedboxd, the brain: it takes requests over a virtio serial line, runs them, keeps content-addressed snapshots for undo and checkpoints, and makes the diffs.
- A plain box: `/work` for the agent, in memory for a throwaway box, on the box's own disk (ext2 in a sparse file) for a box you made. Snapshots may use a quarter of the box's memory (16 to 160 MB).
- An image box: the image's files read-only underneath, the box's own changes on its disk on top (overlayfs). Snapshots of changed files are kept on that disk, up to a quarter of it.
- The oldest automatic snapshots are dropped first.

## In a browser tab

**[Try it now](https://ixchio.github.io/nakedbox/).** The page boots a 32-bit build of the tiny box inside your browser with [v86](https://github.com/copy/v86) in about 2 seconds. Watch an agent build, get tricked, wreck its work and rewind, or type your own commands. Nothing is installed and no network is used. Images do not run there.

The page lives in `docs/`. To run it yourself: `cd docs && python3 -m http.server 8000`, then visit http://localhost:8000.

## Limits, honestly

- Images must be Linux images for your computer's kind of CPU (nearly every official image has both). nakedbox runs commands in the image, not its entrypoint, and there is no systemd or Docker inside: start a server yourself, like `postgres &`.
- The first use of an image downloads it. `python:3.12` is about 1 GB unpacked; the `-slim` images are much smaller.
- A throwaway box is lost when it stops. A box you made keeps its disk; a plain box starts fresh outside `/work` at every start. Use `copy_out` for what you want on your computer.
- Shutting down your computer cuts boxes off without asking them. Everything a finished step wrote is on the box's disk by then, but a step cut off halfway can leave half-written files (the disk has no journal). `nakedbox stop --all` first is the clean way.
- A disk's size is fixed when the box is made. CPUs and memory can be changed with `nakedbox set`, from the next start.
- Boxes do not start by themselves after your computer restarts: `nakedbox start --all` brings them back.
- The jail around the virtual machine is for Linux. On a Mac the virtual machine is the only wall.
- Without hardware speedup the CPU is emulated, so heavy work in a box is about ten times slower: `pip install requests` takes 2.5 s with it and 24 s without. Idle boxes cost almost nothing.
- ARM Linux with hardware speedup (KVM) has not been tried yet: GitHub's ARM runner has none, so arm64 boxes were tested emulated.
- On Apple silicon, boxes ask macOS for its hardware speedup (HVF) and fall back to emulation. That path has not been tried on a real Mac yet.
- Checkpoints watch files over 8 MB (plain box) or 64 MB (image box) without keeping their bytes, so rewinding cannot bring those back.
- Windows is not supported yet.

## Build it from source

```sh
cargo build --release            # nakedbox, with the box in image/ built in
python3 tests/e2e_mcp.py         # an agent at work in a real box
python3 tests/e2e_fleet.py       # sizes, many boxes, agents and the panel
python3 tests/e2e_image.py       # images: real pip and npm installs, undo, rewind
python3 tests/e2e_hostile.py     # attacks: what a hostile agent would try
```

To rebuild the box itself (kernel, BusyBox, nakedeye, nakedboxd) on Ubuntu 24.04:

```sh
sudo os/build.sh deps            # once: make, gcc and a few small tools
os/build.sh                      # both kinds into image/ (or: os/build.sh x86_64, os/build.sh aarch64)
os/build.sh tab                  # the 32-bit box of the browser tab, into docs/
```

You get the files that are in `image/` already, byte for byte: every part, the compilers too, is named in `os/build.sh` with its version and checksum. GitHub builds the box again on every change to it and compares.

The kernel is Ubuntu's Linux 6.8 source with `os/kernel/` and one small patch, `os/linux-nakedbox.patch`. The patch only makes boxes start faster on computers without hardware speedup, and it says why in its comments.

```sh
nakedbox doctor                  # boots a box with what you just built
```

## License

MIT for nakedbox (see [LICENSE](LICENSE)). The box carries Linux and BusyBox (GPL-2.0) and the web page carries v86, SeaBIOS and xterm.js: see [NOTICE.md](NOTICE.md) for where each comes from and how to get its source. Images you pull keep their own licenses.

Made by [ixchio](https://github.com/ixchio).
