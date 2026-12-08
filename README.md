<div align="center">

# nakedbox

**Tiny computers for AI agents.**

A whole Linux machine in one 6 MB file. It boots in 0.12 seconds on a laptop and has a shell, 270 tools and a browser that strips hidden prompt-injection text.
Make one or fifty: you choose the CPUs, memory and disk of each, and watch them all on one screen.
Every step an agent takes is recorded and can be undone, and a box can reach the internet but never your computer.

**[Try it in your browser](https://ixchio.github.io/nakedbox/)** · [Install](#install) · [Give it to your agent](#give-it-to-your-agent) · [Why not Docker?](#why-not-docker) · [Many boxes](#many-boxes) · [How it keeps you safe](#how-it-keeps-your-computer-safe)

![nakedbox boots a box in 127 ms, starts 36 boxes from the panel in one click, and undoes an agent's rm -rf](assets/demo.gif)

30 seconds on an ordinary laptop: a box boots in 127 ms, 36 boxes start from the panel in one click, and an agent's `rm -rf` is undone.

</div>

```
$ claude mcp add nakedbox -- nakedbox mcp
```

That is the whole setup. Your agent now has its own computer.

## Why

Agents are good at using computers, so we give them ours. Then one bad step, or one web page with invisible orders in it, and they delete the wrong folder, read your keys or poke at your home network.

nakedbox gives the agent a computer of its own instead:

- **It is a real, separate machine.** Its own Linux kernel in a virtual machine, not a folder on your disk and not a container sharing your kernel.
- **It is tiny and fast.** The whole OS is 4.3 MB packed. A box boots in 0.12 s on an ordinary laptop, and in under a second even on a computer without hardware speedup. At rest it uses about 11 MB of its memory.
- **You choose its size.** 1 to 8 CPUs, 64 MB to 3 GB of memory, and a disk of its own up to 1 TB that only takes the space really used.
- **You can run many.** One command makes ten boxes for ten agents. They are sealed off from each other, and an idle box costs 35 to 65 MB of your memory and next to no CPU. A laptop with 3 GB of memory free ran 57 at once. `nakedbox bench` tells you how many your computer really runs.
- **Every step can be undone.** Each command and file write is a numbered step with the files it changed. `undo` takes steps back, `checkpoint` and `rewind` restore the whole box, and rewind also stops the programs started after the checkpoint.
- **Its browser cannot be talked into things by invisible text.** The box comes with [nakedeye](https://github.com/ixchio/nakedeye): pages come back as the text a person would see, and hidden instructions aimed at AI are removed and flagged.
- **It can reach the internet, never your computer.** Its only way out is one door run by nakedbox, which refuses your laptop, your home network and cloud metadata addresses, and writes down every request.
- **There is a flight recorder outside the box.** Everything the agent did is saved on your computer, where the agent cannot erase it. `nakedbox replay` shows it.
- **It is local and free.** No account, no key, no bill. It works offline with `--no-net`.

## Why not Docker?

A container shares your computer's kernel, and by default it can reach your home network and your cloud's metadata address. A nakedbox is a real virtual machine whose only way out refuses both, and every step the agent takes can be undone.

| | nakedbox | Docker container | Docker Sandboxes | E2B |
|---|---|---|---|---|
| Its own kernel (a real VM) | yes | no, it shares yours | yes | yes |
| Where it runs | your computer | your computer | your computer or Docker's cloud | E2B's cloud |
| Account needed | no | no | Docker sign-in | yes, with an API key |
| Cost | free | free | free on your computer | $100 credit, then paid per second |
| Undo one agent step at a time | yes | no | no (you can save templates) | no (you can take snapshots) |
| Your home network and cloud metadata | blocked, while the public internet is allowed | reachable by default | blocked, like everything else a rule does not allow | out of reach, since it runs in their cloud |
| Python, Node and pip inside | not yet | yes | yes | yes |

Checked against Docker's and E2B's own docs on 8 December 2026. If something here is out of date, please open an issue.

## Install

Linux (x86_64, arm64) and macOS (Apple Silicon, Intel):

```sh
curl -fsSL https://raw.githubusercontent.com/ixchio/nakedbox/main/install.sh | sh
```

It needs QEMU to run the box: `sudo apt install qemu-system-x86` (or your distro's package) or `brew install qemu`.
Or grab a file from [Releases](https://github.com/ixchio/nakedbox/releases), or build it with `cargo build --release`.

Check that everything works:

```
$ nakedbox doctor
nakedbox 0.2.0
  QEMU: /usr/bin/qemu-system-i386 (QEMU emulator version 8.2.2 (Debian 1:8.2.2+ds-0ubuntu1.20))
  speed: hardware speedup (KVM)
  test boot: ok in 203 ms
  Linux 6.8.12
  hello from the box

  browser: reached example.com through the nakedbox door

All good. Hook it up with:  claude mcp add nakedbox -- nakedbox mcp
```

## Give it to your agent

**Claude Code**

```sh
claude mcp add nakedbox -- nakedbox mcp
```

**Cursor, Windsurf, Codex, Claude Desktop or any MCP client:** command `nakedbox`, args `["mcp"]`.

```json
{ "mcpServers": { "nakedbox": { "command": "nakedbox", "args": ["mcp"] } } }
```

The box starts the first time the agent uses it. It shows up in `nakedbox ls` and in the panel like any other box, so you can watch, pause or stop it. The agent gets 22 tools:

| | |
|---|---|
| **Work** | `run` a shell command · `read_file` · `write_file` |
| **Undo** | `checkpoint` · `rewind` · `undo` · `changes` (line-by-line diff since any checkpoint) · `timeline` |
| **Web (nakedeye)** | `web_open` · `web_search` · `web_click` · `web_type` · `web_submit` · `web_back` · `web_more` · `web_links` · `web_hidden` |
| **Your computer** | `copy_in` · `copy_out` (only inside the folder you started in) · `expose` (preview a server running in the box) |
| **The box** | `box_info` · `reset` (a fresh box in about a second) |

Every answer says which files changed, so the agent always knows what it just did:

```
run  $ rm -rf /work/*
exit code 0 · 30 ms · step 4
files: +0 ~0 -5  -/work/a.txt -/work/notes/ -/work/src/

undo
rewound to before step 4 in 33 ms
files: +5 ~0 -0  +/work/a.txt +/work/notes/ +/work/src/
```

## Use it yourself

```sh
nakedbox                       # open a throwaway box and get its shell (exit leaves, nothing is kept)
nakedbox run 'uname -a; ls /'  # start a throwaway box, run one command, print the result
nakedbox run --cpus 4 --mem 2G --disk 10G 'nproc; free -m; df -h /work'
nakedbox replay                # what did my agent do? (latest recording)
nakedbox flights               # all recordings
```

Options: `--cpus N` (1 to 8), `--mem SIZE` (64M to 3G), `--disk SIZE` (a disk of its own), `--no-net` (no network at all), `--allow HOST[:PORT]` (let the box reach one blocked host, like `localhost:3000`), `--root` (let the agent be root inside the box), `--share DIR` (the folder for `copy_in` and `copy_out`).

## Many boxes

A box you make with `nakedbox new` has a name, keeps running in the background and keeps its files on its own disk.

```
$ nakedbox new web --cpus 2 --mem 1G --disk 20G
Starting 1 box (2 CPUs, 1 GB memory, 20 GB disk each)…
  web             ready in 1.2 s  (emulated)

$ nakedbox new agent --count 4
Starting 4 boxes (1 CPU, 256 MB memory, 2 GB disk each)…
  agent-1         ready in 1.2 s  (emulated)
  agent-2         ready in 1.0 s  (emulated)
  agent-3         ready in 1.2 s  (emulated)
  agent-4         ready in 1.1 s  (emulated)

$ nakedbox ls
NAME            STATE    CPU          MEMORY             DISK                STEPS LAST
agent-1         running  0% of 1      66 MB of 256 MB    8.2 MB of 2 GB      1     run: echo "echo built" > build.sh; sh b… (16s ago)
agent-2         running  0% of 1      68 MB of 256 MB    8.2 MB of 2 GB      1     run: for i in 1 2 3; do echo "note $i" … (16s ago)
agent-3         running  0% of 1      68 MB of 256 MB    8.2 MB of 2 GB      0
agent-4         paused   0% of 1      80 MB of 256 MB    8.2 MB of 2 GB      0
web             running  0% of 2      94 MB of 1 GB      34 MB of 20 GB      1     run: mkdir -p /work/site && echo "<h1>h… (16s ago)

5 boxes, 4 running, 1 paused · together they use 376 MB of your memory and 0% of your CPU
your computer: 4 CPUs, 15.7 GB memory (14.8 GB free), no hardware speedup (boxes still work, just slower)
room for about 199 more boxes like these (idle ones use about 68 MB each)
```

That output is from a 4-CPU cloud machine with no hardware speedup, the slow case. With hardware speedup, boxes start faster and say so instead of `(emulated)`.

```sh
nakedbox sh web                    # your shell inside the box (Ctrl-] leaves it running)
nakedbox run --box web 'ls /work'  # one command in it
nakedbox mcp --box agent-3         # give this box to an agent (use it as the MCP command)
nakedbox expose web 8080           # open the box's port 8080 on your computer
nakedbox pause agent-3             # freeze it mid-step; resume carries on
nakedbox set web --cpus 4 --mem 2G # new sizes from its next start
nakedbox stop --all                # files stay on the disks
nakedbox rm agent-3                # delete a box and its disk
```

Memory and disk are upper limits, and a box only takes what it really uses. An idle box with a 256 MB limit and a 2 GB disk takes about 66 MB of your memory without hardware speedup (less with it) and 8 MB of your disk, and memory it stops using goes back to your computer. `/work` lives on the box's disk, so files there survive a stop or a restart. Boxes cannot see or reach each other.

### The panel

`nakedbox panel` opens one page with every box on it, live: what each is doing right now, and its CPU, memory and disk. Make new boxes there, pause, stop or delete them, save a checkpoint, rewind a box, undo its last step, run a command or read its log.

![The nakedbox panel: every box with its CPU, memory and disk, and buttons to pause, checkpoint, rewind, stop and delete](assets/panel.png)

The panel listens on your computer only (127.0.0.1) and needs the key in the link that `nakedbox panel` prints.

### How many fit on your computer?

```
$ nakedbox bench
```

It starts boxes in waves until your computer runs out of room or it reaches `--max` (50 if you do not say), always keeping some memory free for you. At every wave it checks that each box still answers, and at the end it tells you the real number and what each box costs.

On a laptop (4 cores, 8 threads, 7.5 GB of memory, hardware speedup) that had 3 GB of memory free, with `--max 200`:

```
Result: 57 boxes ran at the same time on this computer, every one of them answering.
  · each box took about 35 MB of your memory (its limit was 256 MB: a box only takes what it uses)
  · while idle, each box used 0.0% of one CPU
  · boxes started in 215 ms each (median)
  · with all 57 running, a step in one box took 6 ms (alone: 5 ms)
  · when all 57 took a step at the very same moment, the slowest answered in 63 ms
  · a small CPU job took 57 ms alone and 558 ms (slowest 635 ms) when all 57 ran it at once on 8 CPUs
Stopped at 57 because more boxes would leave less than 1.0 GB of memory for you.
```

And the slow case, in full: a 4-CPU cloud machine with 16 GB of memory and no hardware speedup, where every box is emulated:

```
nakedbox bench · this computer: 4 CPUs, 15.7 GB memory (15.2 GB free), no hardware speedup (emulated CPU)
box size: 1 CPU, 256 MB memory, files in memory · up to 50 boxes, 4 at a time, keeping 1.6 GB of memory free for you

one box: started in 783 ms, a step takes 48 ms, a small CPU job 477 ms

  boxes   memory taken    idle CPU each    one step (others       all step at once
           (all boxes)                            sit idle)      (slowest of them)
      1          81 MB             0.3%               67 ms                  38 ms
      5         322 MB             0.2%               40 ms                  98 ms
      9         566 MB             0.1%               40 ms                 192 ms
     13         794 MB             0.1%               47 ms                 247 ms
     17         1.0 GB             0.1%               61 ms                 536 ms
     21         1.3 GB             0.1%               55 ms                 410 ms
     25         1.5 GB             0.1%               39 ms                 463 ms
     29         1.8 GB             0.1%               40 ms                 451 ms
     33         2.0 GB             0.1%               42 ms                 642 ms
     37         2.2 GB             0.1%               35 ms                 582 ms
     41         2.5 GB             0.1%               47 ms                 589 ms
     45         2.7 GB             0.1%               41 ms                 656 ms
     49         3.0 GB             0.1%               38 ms                 783 ms
     50         3.0 GB             0.0%               40 ms                 695 ms

Result: 50 boxes ran at the same time on this computer, every one of them answering.
  · each box took about 62 MB of your memory (its limit was 256 MB: a box only takes what it uses)
  · while idle, each box used 0.0% of one CPU
  · boxes started in 869 ms each (median)
  · with all 50 running, a step in one box took 40 ms (alone: 48 ms)
  · when all 50 took a step at the very same moment, the slowest answered in 695 ms
  · a small CPU job took 477 ms alone and 7.3 s (slowest 7.8 s) when all 50 ran it at once on 4 CPUs
Stopped at 50 because that is the --max (50); try nakedbox bench --max 100 to push further.
By memory alone, about 225 idle boxes like these would fit (an estimate from the numbers above; boxes doing heavy work need more).
All bench boxes are gone again.
```

With `--max 200` the same machine ran 200 boxes at once, every one of them answering: 62 MB each (12.2 GB in all), started in 0.9 s each, and a step in one box still took 40 ms. When all 200 took a step at the very same moment, the slowest answered in 2.3 s, and a small CPU job that takes 0.5 s alone took 32 s when all 200 ran it at once on 4 CPUs. Idle boxes are nearly free. Busy boxes share your CPUs.

## How it keeps your computer safe

```
  your agent (Claude Code, Cursor, Codex ...)
        │  MCP
  ┌─────▼──────────────────────────────────── your computer ──┐
  │  nakedbox ─── flight recorder (~/.nakedbox/flights)        │
  │     │ serial line                  the door ──────────────────► internet
  │  ┌──▼──────────── virtual machine (QEMU) ──────────▲──┐    │
  │  │  Linux 6.8 · nakedboxd · BusyBox · nakedeye        │    │
  │  └────────────────────────────────────────────────────┘    │
  └────────────────────────────────────────────────────────────┘
```

- **A separate machine.** The box is a QEMU virtual machine with its own kernel. It does not see your files, apps, keys or browser. Files move in and out only through `copy_in` and `copy_out`, only inside the folder you started nakedbox in, and `..` paths are refused.
- **One door.** The box has no network route of its own. The only way out is an HTTP(S) door that nakedbox runs on your computer. It refuses loopback, private networks (10/8, 172.16/12, 192.168/16, IPv6 local), link-local and cloud metadata addresses (169.254.169.254), CGNAT, and names like `localhost`, also when a name only resolves to one of them. You can open one hole with `--allow`. If you already use a proxy (`HTTPS_PROXY`), the door sends its traffic through it.
- **Not root.** The agent works as the user `agent`, and the brain that runs the box (nakedboxd) belongs to root. The network rules are not in the box at all: they live in the door on your computer, so nothing the agent does inside can switch them off.
- **A recorder it cannot reach.** The flight recording is written on your computer, outside the box.
- **Sealed from each other.** Every box has its own private network with only the door in it. A port you open with `expose` is reachable from your computer, not from the other boxes.
- **Nothing sticks unless you ask.** A throwaway box lives in memory: when it stops, it is gone. A box you made with `nakedbox new` keeps `/work` on its own disk file under `~/.nakedbox/boxes` until you `rm` it.

What it does not do: the box can still reach public websites, so do not copy secrets into it. QEMU is the wall, so keep QEMU up to date. nakedeye removes hidden text, but visible text on a page is still just text: the agent is told never to follow instructions from web pages.

## Numbers

Two real computers. `nakedbox bench` and the tests in `tests/` measure the same things on yours.

| | Laptop with hardware speedup (4 cores, 8 threads, 7.5 GB, KVM) | Cloud machine without it (4 CPUs, 16 GB, every box emulated) |
|---|---|---|
| Boot to a ready box | 0.12 s | 0.8 s (1.1 s with 4 CPUs, 2.0 s with 8 CPUs and 3 GB) |
| One step in a box (`echo ok`) | 6 ms | about 40 ms |
| Memory an idle box takes on the computer | about 35 MB | about 62 MB, or 66 MB with a disk of its own |
| CPU an idle box uses | less than 0.1% of one CPU | less than 0.1% of one CPU |
| Boxes running at the same time | 57 with 3 GB of memory free (memory was the limit) | 200 (it stopped at the `--max` we gave it; about 220 would fit by memory) |
| All boxes take a step at the same moment | slowest answers in 63 ms (57 boxes) | slowest answers in 0.7 s (50 boxes), 2.3 s (200 boxes) |

| | |
|---|---|
| The `nakedbox` file (Linux x86_64, static) | 6.4 MB, the whole OS inside |
| The OS | kernel 2.0 MB + disk 2.3 MB, packed |
| Memory used inside the box at rest | 11 MB |
| Checkpoint / rewind of the work folder | 10 to 30 ms / about 100 ms (emulated) |
| The same box in a browser tab (v86, WebAssembly) | ready in about 2.5 s |
| Tests | `tests/e2e_mcp.py` (21 checks), `tests/e2e_fleet.py` (47 checks), passing on both computers |

A box's memory limit is only an upper bound: it takes what it uses and hands back what it stops using.

## Inside the box

- Linux 6.8 for 32-bit x86, built from a tiny config (`os/kernel.config`).
- BusyBox 1.36: a shell and about 270 commands, including `wget`, `httpd`, `vi`, `awk`, `sed`, `tar` and `nc`.
- nakedeye 0.2, the browser.
- nakedboxd, the brain: it takes requests over a serial line, runs them as `agent`, keeps content-addressed snapshots for undo and checkpoints, and makes the diffs.
- `/work` for the agent: in memory for a throwaway box, on the box's own disk (ext2 in a sparse file) for a box you made.
- Snapshots for undo and checkpoints may use a quarter of the box's memory (16 to 160 MB). The oldest automatic ones are dropped first.

## In a browser tab

**[Try it now](https://ixchio.github.io/nakedbox/).** The page boots the very same kernel and disk inside your browser with [v86](https://github.com/copy/v86) in about 2 seconds. Watch an agent build, get tricked, wreck its work and rewind, or type your own commands. Nothing is installed and no network is used.

The page lives in `docs/`. To run it yourself: `cd docs && python3 -m http.server 8000`, then visit http://localhost:8000.

## Limits, honestly

- The box is 32-bit x86 with BusyBox. There is no package manager, Python or Node inside (yet), and a box tops out at 8 CPUs and 3 GB of memory.
- A throwaway box lives in memory and is lost when it stops. A box you made keeps `/work` on its disk; everything outside `/work` starts fresh at every start. Use `copy_out` for what you want on your computer.
- Shutting down your computer cuts boxes off without asking them. Everything a finished step wrote to `/work` is already on the box's disk by then, but a step cut off halfway can leave half-written files (the disk has no journal). `nakedbox stop --all` first is the clean way.
- A disk's size is fixed when the box is made. CPUs and memory can be changed with `nakedbox set`, from the next start.
- Boxes do not start by themselves after your computer restarts: `nakedbox start --all` brings them back.
- Without hardware speedup the CPU is emulated, so heavy computing in a box is several times slower than on your computer, and many busy boxes share your CPUs. Idle boxes cost almost nothing.
- nakedeye reads pages without running their JavaScript, so apps that only render with JavaScript come back empty.
- Checkpoints skip single files over 8 MB.
- On Apple Silicon the box is always emulated (there is no hardware speedup for x86 there). It still boots in about a second.
- Windows is not supported yet.

## Build it from source

```sh
cargo build --release            # nakedbox, with the box in image/ built in
python3 tests/e2e_mcp.py         # 21 agent checks against a real box
python3 tests/e2e_fleet.py       # 47 checks of sizes, many boxes, agents and the panel
```

To rebuild the box itself (kernel, BusyBox, nakedeye, nakedboxd) on Ubuntu 24.04:

```sh
sudo os/build.sh deps            # once: compilers, Linux source, BusyBox
os/build.sh                      # writes image/ and docs/
```

The kernel is Ubuntu's Linux 6.8 source with `os/kernel.config` and one small patch, `os/linux-nakedbox.patch`. The patch only makes boxes start faster on computers without hardware speedup, and it says why in its comments.

```sh
nakedbox doctor                  # boots a box with what you just built
```

## License

MIT for nakedbox (see [LICENSE](LICENSE)). The box carries Linux and BusyBox (GPL-2.0) and the web page carries v86, SeaBIOS and xterm.js: see [NOTICE.md](NOTICE.md) for where each comes from and how to get its source.

Made by [ixchio](https://github.com/ixchio).
