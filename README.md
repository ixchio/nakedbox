<div align="center">

# nakedbox

**A tiny computer for AI agents.**

A whole Linux machine in one 5 MB file. It boots in a quarter of a second, has a shell, 270 tools and a browser that strips hidden prompt-injection text.
Every step your agent takes is recorded and can be undone, and the box can reach the internet but never your computer.

[Install](#install) · [Give it to your agent](#give-it-to-your-agent) · [How it keeps you safe](#how-it-keeps-your-computer-safe)

![An agent builds an app in nakedbox, gets tricked by a hidden instruction that nakedeye removes, deletes its work by mistake and rewinds](assets/demo.gif)

</div>

```
$ claude mcp add nakedbox -- nakedbox mcp
```

That is the whole setup. Your agent now has its own computer.

## Why

Agents are good at using computers, so we give them ours. Then one bad step, or one web page with invisible orders in it, and they delete the wrong folder, read your keys or poke at your home network.

nakedbox gives the agent a computer of its own instead:

- **It is a real, separate machine.** Its own Linux kernel in a virtual machine, not a folder on your disk and not a container sharing your kernel.
- **It is tiny and fast.** 3.7 MB to download, 5.8 MB unpacked, about 11 MB of memory at rest. It boots in 0.25 s, and in about a second even on a computer without hardware speedup.
- **Every step can be undone.** Each command and file write is a numbered step with the files it changed. `undo` takes steps back, `checkpoint` and `rewind` restore the whole box, and rewind also stops the programs started after the checkpoint.
- **Its browser cannot be talked into things by invisible text.** The box comes with [nakedeye](https://github.com/ixchio/nakedeye): pages come back as the text a person would see, and hidden instructions aimed at AI are removed and flagged.
- **It can reach the internet, never your computer.** Its only way out is one door run by nakedbox, which refuses your laptop, your home network and cloud metadata addresses, and writes down every request.
- **There is a flight recorder outside the box.** Everything the agent did is saved on your computer, where the agent cannot erase it. `nakedbox replay` shows it.
- **It is local and free.** No account, no key, no bill. It works offline with `--no-net`.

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
nakedbox 0.1.0
  QEMU: /usr/bin/qemu-system-i386 (QEMU emulator version 8.2.2)
  test boot: ok in 1000 ms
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

The box starts the first time the agent uses it, and the agent gets 22 tools:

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
nakedbox                       # open a box and get its shell (exit leaves, nothing is kept)
nakedbox run 'uname -a; ls /'  # start a box, run one command, print the result
nakedbox replay                # what did my agent do? (latest recording)
nakedbox flights               # all recordings
```

Options: `--no-net` (no network at all), `--allow HOST[:PORT]` (let the box reach one blocked host, like `localhost:3000`), `--mem MB`, `--root` (let the agent be root inside the box), `--share DIR` (the folder for `copy_in` and `copy_out`).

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
- **Nothing sticks.** The box lives in memory. When it stops, it is gone.

What it does not do: the box can still reach public websites, so do not copy secrets into it. QEMU is the wall, so keep QEMU up to date. nakedeye removes hidden text, but visible text on a page is still just text: the agent is told never to follow instructions from web pages.

## Numbers

Measured on GitHub's standard Linux machines by the tests in `.github/workflows/ci.yml`, and on a 4-core cloud machine without hardware speedup.

| | |
|---|---|
| The `nakedbox` file (Linux x86_64, static) | 5.5 MB, the whole OS inside |
| The OS | kernel 1.4 MB + disk 2.3 MB compressed, 5.8 MB unpacked |
| Boot to a ready box | 0.25 s with hardware speedup (KVM), about 1 s without |
| `nakedbox run 'echo hi'` from start to finish | about 1 s |
| Memory used inside the box at rest | 11 MB |
| Checkpoint / rewind of the work folder | 10 to 30 ms / about 100 ms |
| The same box in a browser tab (v86, WebAssembly) | ready in about 3 s |
| The full agent test (`tests/e2e_mcp.py`, 21 checks) | under 5 s |

## Inside the box

- Linux 6.8 for 32-bit x86, built from a tiny config (`os/kernel.config`).
- BusyBox 1.36: a shell and about 270 commands, including `wget`, `httpd`, `vi`, `awk`, `sed`, `tar` and `nc`.
- nakedeye 0.2, the browser.
- nakedboxd, the brain: it takes requests over a serial line, runs them as `agent`, keeps content-addressed snapshots for undo and checkpoints, and makes the diffs.
- A RAM disk with `/work` for the agent and a 160 MB budget for snapshots.

## In a browser tab

`docs/` is a web page that boots the very same kernel and disk inside your browser with [v86](https://github.com/copy/v86), and lets you watch an agent build, get tricked, wreck its work and rewind. Nothing is installed and no network is used. To open it: `cd docs && python3 -m http.server 8000`, then visit http://localhost:8000.

## Limits, honestly

- The box is 32-bit x86 with BusyBox. There is no package manager, Python or Node inside (yet).
- Everything lives in memory and is lost when the box stops. Use `copy_out` for what you want to keep.
- nakedeye reads pages without running their JavaScript, so apps that only render with JavaScript come back empty.
- Checkpoints skip single files over 8 MB.
- On Apple Silicon the box is emulated (there is no hardware speedup for x86 there). It still boots in about a second.
- Windows is not supported yet.

## Build it from source

```sh
cargo build --release            # nakedbox, with the box in image/ built in
python3 tests/e2e_mcp.py         # 21 agent checks against a real box
```

To rebuild the box itself (kernel, BusyBox, nakedeye, nakedboxd) on Ubuntu 24.04:

```sh
sudo os/build.sh deps            # once: compilers, Linux source, BusyBox
os/build.sh                      # writes image/ and docs/
```

## License

MIT for nakedbox (see [LICENSE](LICENSE)). The box carries Linux and BusyBox (GPL-2.0) and the web page carries v86, SeaBIOS and xterm.js: see [NOTICE.md](NOTICE.md) for where each comes from and how to get its source.

Made by [ixchio](https://github.com/ixchio).
