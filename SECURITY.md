# Security

nakedbox is for letting an AI agent, or code the agent downloaded and ran, go completely wrong without it costing you anything. This page says what that promise is, what holds it up, where it ends, and how to check it yourself.

## You found a hole

Please do not put it in a public issue. Write it here, where only the maintainer can read it: **[report a vulnerability](https://github.com/ixchio/nakedbox/security/advisories/new)**. If GitHub shows you no form there, open an issue that says "I found a security problem" and nothing more, and you will get a private place to write.

What helps: the version (`nakedbox --version`), your system, and the smallest thing that shows it. Fixes go into a new release and into [CHANGELOG.md](CHANGELOG.md), with your name if you want it there. Only the newest release gets fixes.

## The promise

Everything in a box is treated as hostile: the agent, what it downloads, the image it works in, and also the box's own kernel and helper programs, because an attacker may have taken those over too. Whatever happens in there:

| It cannot | because |
|---|---|
| read or change your files | a box is another computer with its own disk. Files move only when the agent uses `copy_in` and `copy_out`, only inside the one folder you started nakedbox in, never through a link that leaves it, and never into places your own programs obey (`.git`, `.vscode`, `.claude`, `.bashrc` and the like) |
| reach your computer, your home or office network, your cloud's metadata address, or another box | it has no network card. The one way out is the door, a part of nakedbox on your side, and the door looks at the address a name really leads to before it connects |
| reach a site you did not name, with `--only` | the door refuses everything that is not on the list |
| send mail to mail servers | the door keeps port 25 shut, so no spam comes from your address |
| use your logins | nakedbox gives a box none of your keys or passwords. An agent can switch its box to another image, and nakedbox then downloads it by the rules of that box: public addresses only, never with your Docker login, and not at all with `--no-net` or `--only` |
| use up your computer | CPUs, memory and disk are capped from outside the box. So is everything it can make nakedbox write or remember: output, logs, recordings, open connections |
| hide what it did | the recording and the list of requests are written on your side |

## What holds it up

```
  ┌─ your computer ───────────────────────────────────────────┐
  │                                                           │
  │   your files, keys, browser, network                      │
  │        ▲                                                  │
  │        │ copy_in, copy_out: one folder                    │
  │   ┌────┴────────────── nakedbox ──────────────────────┐   │
  │   │   recorder            limits            the door ─┼───┼──► internet
  │   └───────▲──────────────────────────────────────▲────┘   │
  │           │ line 1: steps            line 2: web │        │
  │   ┌─ wall 2: the jail ───────────────────────────┼────┐   │
  │   │   ┌─ wall 1: the virtual machine (QEMU) ─────┼┐   │   │
  │   │   │   Linux, the agent, its programs, your image  │   │
  │   │   └───────────────────────────────────────────┘   │   │
  │   └───────────────────────────────────────────────────┘   │
  └───────────────────────────────────────────────────────────┘
```

**Wall 1, the virtual machine.** The box has its own kernel and sees only a handful of simple devices: three serial lines (its steps, its connections, its console), its disks, a source of random numbers, and a way to hand memory back. No network card, no shared folder, no screen, no USB.

**Wall 2, the jail (Linux).** QEMU is a big program, and once in a while somebody finds a way out of it. So QEMU itself is locked up before it starts:

- It can read the system's own programs and libraries and the box's kernel and image, and write the box's own disk. No other file, whoever owns it (Landlock).
- It cannot make a socket of any kind, connect or listen. The few lines it has are handed to it already open (seccomp).
- It cannot start a program, or signal, trace, limit, slow down or read the memory of another one, type into your terminal, watch your folders, change who may read a file, or use your kernel keyring (seccomp, Landlock, and QEMU's own `-sandbox`).
- It cannot fill your disk: no file it writes grows past the size of the box's disk (or of its memory, if that is bigger). And it has none of root's powers, also when you run nakedbox as root.

`nakedbox doctor` tries all of that from inside the jail and tells you what was stopped.

**The door.** It speaks HTTP and HTTPS proxy and nothing else. It refuses loopback, private, link-local, carrier and reserved addresses, cloud metadata addresses, this computer's own public addresses and their IPv6 neighbours, and names like `localhost` or `printer.local`, however they are written. The site is always told the name that was checked. The door runs in nakedbox, so taking over QEMU gets nobody past it.

**Nothing from a box is believed.** Its answers have size limits and are taken apart carefully, terminal codes are taken out of what `ls`, `replay` and the panel show, and a box that floods its lines is switched off. Image layers are checked against their checksum, and a builder box writes their files onto the image's disk, so no path or link in an image can lead to a file of yours.

## Where it ends

- **The jail is for Linux.** On a Mac, QEMU runs with your own rights, and the virtual machine is the only wall.
- **Holes in the kernel or the processor.** The jail and KVM are both made by your Linux kernel. A hole in the kernel itself, or in the processor (Spectre and its relatives), can go through both walls. Keep your system and QEMU up to date.
- **For system calls, the jail has a list of what is forbidden,** not of what is allowed, because each QEMU version needs different ones. (System calls that are newer than the list are refused.) Files work the other way round: closed unless allowed. What the jail does not hide is whether a file exists, how big it is and when it changed. And a QEMU that was taken over can still waste your processor and memory until you stop it.
- **What goes in can get out.** A box with internet can send what is in it to any website. Do not put secrets in one, or use `--only` or `--no-net`.
- **`--only` goes by name.** A listed site that lets anyone upload is a way out, and on a big shared network (a CDN) a box may get another site of the same network to answer.
- **Your own proxy.** If this computer uses one (`HTTPS_PROXY`), the door goes through it, and the proxy looks names up itself. A name that only the proxy knows is not checked here. Use `--only` with it.
- **Your router's public address** looks like any other website from here. If the router answers there, or forwards a port to something at home, a box can reach that too. `--only` closes it.
- **What comes out is not clean.** A file from `copy_out` is as trustworthy as the box it came from, so look at a script before you run it.
- **A page from `expose` is the box's page.** Browsers share cookies between all ports of 127.0.0.1, so open it in a private window if you are signed in to other things there.
- **`nakedbox run` and `nakedbox sh` show a box's output as it is,** terminal codes included, like `ssh` and `docker run` do.
- **A good image is your choice.** nakedbox makes sure you get exactly the image the registry promised, not that the image is a good one. It runs in the box, so the same walls hold.
- **Nobody outside this project has audited nakedbox yet.** The tests below are ours.

## Check it yourself

**The walls, on your computer.** Every break-out try, and whether it was stopped:

```sh
nakedbox doctor --verbose
```

**The attacks.** What a hostile agent would do, against real boxes: QEMU replaced by a program that tries to get out, 82 ways to ask the door for this computer, fork bombs, helpers that answer nonsense, images made to escape while they are unpacked. They run on every change, and you can run them too:

```sh
cargo build --release && python3 tests/e2e_hostile.py target/release/nakedbox
```

**The download.** The installer compares it with the release's `SHA256SUMS`. That a file was built by GitHub from the code in this repository, and not on somebody's laptop, is signed by GitHub (from 0.4.0 on):

```sh
gh attestation verify ~/.local/bin/nakedbox --repo ixchio/nakedbox
```

**The Linux inside.** The kernel and the box's files are ready-made in `image/`. `os/build.sh` makes them again from Ubuntu's Linux source and this repository, and you get the same bytes. GitHub does that whenever something in the box changes ([box.yml](.github/workflows/box.yml)).

**The libraries.** Every change, and every week, is checked against the public list of known holes in Rust libraries ([RustSec](https://rustsec.org)).

## Settings

| | |
|---|---|
| `NAKEDBOX_JAIL=must` | no box starts unless both locks of the jail are on (files and system calls) |
| `NAKEDBOX_JAIL=off` | start boxes without the jail, on a system where it gets in the way. Please tell us which one |
| `--only pypi.org,*.pythonhosted.org` | the box reaches these sites and nothing else |
| `--no-net` | no network at all |
| `--allow localhost:3000` | open one address that is normally refused |
