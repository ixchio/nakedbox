# Changelog

What changed in nakedbox, newest first. To update, run the install line from the [README](README.md#install) again.

## 0.4.0 (December 2026)

The trust release: a second wall around every box, attacks that run on every change, and downloads you can check. If you use 0.3.0 or older, please update: the first list below says what a hostile box could do there.

**Boxes you already have keep working.** One that is running stays on the version it was started with, so restart it to put it behind the new walls: `nakedbox restart --all`.

### Holes closed

- A box could reach this computer, and other devices at home, at their public IPv6 addresses (and a server at its public IPv4 address). The door only knew private ones.
- An agent could name an image on your own computer or network, and nakedbox went there to look for it, with your Docker login, even for a box without internet. Now a download that an agent asks for follows the rules of its box: public addresses only, never with your login, and none at all with `--no-net` or `--only`.
- `copy_out` could write outside your project folder through a link in it that pointed at a file that did not exist yet.
- An image could fill your disk with a download that never ends, and 36 KB of one could make nakedbox take 2 GB of memory ([RUSTSEC-2026-0344](https://rustsec.org/advisories/RUSTSEC-2026-0344)).
- A box whose helper programs were taken over could make nakedbox take gigabytes of memory, keep you waiting for a step that had long died, and put terminal codes into `nakedbox ls`, `replay` and error messages. (So could a registry.)
- A box could have the door ask one site for another site's page, by writing a different name into its request.
- Recordings and boxes' folders could be read by other users of the same computer.
- Box names that are really paths were not refused everywhere on the command line.

### New

- **A second wall (Linux).** QEMU, the program that plays the box's computer, is itself locked up: it can read no file of yours, make no network connection, and start or touch no other program. So a hole in QEMU is no longer a hole in your computer. `nakedbox doctor` tries 26 ways out and says how many were stopped.
- **No network card.** Boxes have no network of any kind now. Connections to the outside run over a line to nakedbox, which looks at each one.
- **`--only pypi.org,*.pythonhosted.org`**: a box that reaches these sites and nothing else.
- `copy_out` stays away from what your other programs obey: `.git`, `.vscode`, `.claude`, `.bashrc` and the like.
- The door keeps port 25 shut, so a box cannot send spam from your address.
- `expose` works for a server in the box that listens on 127.0.0.1, not only on 0.0.0.0.
- [SECURITY.md](SECURITY.md): the promise, what holds it up, and where it ends.

### Downloads

- The installer checks its download against the release's checksums before it installs anything, and replaces the old file in one move.
- Releases are signed by GitHub as built from this repository's code: `gh attestation verify`.
- `os/build.sh` makes the box's kernel and files again, byte for byte the ones in `image/`, and GitHub does it on every change to them. The kernel comes from Ubuntu's newest Linux 6.8 source (6.8.0-163).

### Fixed

- Image layers packed by Podman or Buildah as many small zstd frames were cut off after the first one.
- A damaged image layer that ends too early was taken for a complete one.
- A box cannot fill your disk with its log of requests, its recording or its console any more.
- A script that starts itself over and over (a fork bomb) no longer blocks every step after it: the box stops what was left running and says so.

## 0.3.0 (16 December 2026)

- **Python, Node, pip and any Docker image.** `--image python:3.12` runs a box from an image, without Docker. `pip`, `npm`, `uv`, `apt-get` and `git` work, and undo covers what they install.
- Boxes are 64-bit now, for Intel, AMD and ARM, with up to 32 CPUs and 64 GB of memory.
- `pull`, `images` and `rmi`.

## 0.2.0 (7 December 2026)

- **Many boxes.** `nakedbox new` makes boxes you keep, each with its own CPUs, memory and disk, and the panel shows them all on one page.
- `nakedbox bench` tells how many boxes your computer really runs at once.

## 0.1.0 (7 December 2026)

- The first release: a tiny Linux computer for an AI agent, with a browser that strips hidden text, undo for every step, one door to the internet, and a flight recorder on your side.
