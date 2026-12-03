# herdr-native

<p align="center">
  <img src="assets/logo.png" alt="herdr-native" width="100" />
</p>

<p align="center">
  <strong>herdr-native: one terminal UI for coding agents running on several machines.</strong>
</p>

<p align="center">
  <a href="https://github.com/king0980692/herdr-native/releases">releases</a> · <a href="#install">install</a> · <a href="#how-this-fork-fits-together">how it fits together</a> · <a href="https://github.com/herdrdev/herdr">upstream herdr</a>
</p>

<p align="center">
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-Apache--2.0-666666?labelColor=333333" alt="Apache 2.0 license" /></a>
  <a href="https://github.com/king0980692/herdr-native/releases"><img src="https://img.shields.io/github/v/release/king0980692/herdr-native?include_prereleases&label=release&labelColor=333333&color=666666" alt="latest release" /></a>
</p>

---

## What is this?

This repository is a fork of [herdr](https://github.com/herdrdev/herdr), the terminal workspace for coding agents (Claude Code, Codex, pi and the rest). It builds **herdr-native**: herdr's interface running on top of **hc** ([herdr-core](https://github.com/herdrdev/herdr-core)), a small runtime on every machine that owns the terminals your programs run in.

Upstream herdr runs your programs inside its own server. herdr-native hands that job to hc on each machine and becomes a pure front end. That one change is what everything below builds on:

- **Agents outlive the UI.** Closing, restarting or updating herdr-native only detaches. hc keeps every agent and shell running, and the next herdr-native attaches to them again.
- **Several machines, one window.** Your laptop and every machine added with `hc machine add` appear side by side in the sidebar, with one combined agent list. Each machine's programs run on that machine; selecting it only decides where your keys go.
- **The same layout everywhere.** Workspaces, tabs and pane arrangement live on each machine's hc core, so every viewer of that machine (herdr-native on another computer, Herdr.app) shows the same thing. Pins and done/seen state travel with the programs.
- **A built-in files dock.** A file tree, source control and agent usage panel on the right of every tab (built from [herdr-sidebar](https://github.com/king0980692/herdr-sidebar)). It follows the workspace you look at and the folder your pane `cd`s into. In a view of another machine it runs on that machine, so it shows that machine's files.
- **Drop local files onto remote panes.** Drag files from Finder onto a pane of another machine: they are copied there (up to 256 MB each) and their remote paths are pasted, so a remote agent can open them. Nothing appears until a file has arrived whole.
- **Remote programs can still talk to herdr.** A bridge on each machine carries herdr API calls from programs there (the files dock, plugins, the `herdr-goto` navigator, agents reporting their sessions) back to your viewer.
- **The remote side updates itself.** When you connect, herdr-native installs its own release on the other machine (checked against `SHA256SUMS`) and restarts its helpers there.
- **Status at a glance.** Agents are grouped by status (pinned, done, working, idle), and a pane whose machine stops answering says so instead of freezing silently.

### Where each part comes from

| Part | Source | How this fork uses it |
| --- | --- | --- |
| hc / `herdr-core` | [herdrdev/herdr-core](https://github.com/herdrdev/herdr-core) | Used as published; install it on every machine. |
| herdr-native (this repo) | [herdrdev/herdr](https://github.com/herdrdev/herdr) plus this fork's commits | Upstream is merged in regularly; the hc backend, multi-machine views, bridge, files dock and file drops are this fork's. |
| files dock | [king0980692/herdr-sidebar](https://github.com/king0980692/herdr-sidebar) (`files-dock` branch), a fork of [alexarthurs/herdr-sidebar](https://github.com/alexarthurs/herdr-sidebar) | Compiled into herdr-native. |

**Status:** a personal fork, released as prereleases and used daily on macOS and Linux. Windows builds are published but see little testing. It is not affiliated with the herdr project; please report problems here, not upstream.

## how this fork fits together

This fork builds **herdr-native**: the herdr UI running on top of **hc** (`herdr-core`), which owns every program's terminal on each machine. Programs live in hc, not in herdr-native, so closing, restarting or updating herdr-native never stops them. One window shows this machine and any number of other machines side by side.

| Name | What it is |
| --- | --- |
| `hc` / `herdr-core` | One core per machine, installed on its own (not built here). Runs the programs and their terminals, keeps their records (labels, pins, seen/done) and the shared layout document `herdr-app`. `hc` is a symlink to `herdr-core`. |
| `herdr-native` | The UI. One binary: the client you type into, and the servers behind it. Keeps its state in `~/.config/herdr-native`, apart from upstream herdr. Where it is installed as `herdr`, that is a symlink to the same binary. |
| main server | The herdr-native server for this machine (the **Local** view), attached to this machine's core. |
| session server `hcs-…` | One herdr-native server per connected machine, running on **this** machine. It reaches that machine's core over ssh (`herdr-core connect`) and presents its programs. |
| bridge relay | A hidden terminal on the other machine running herdr-native there. Programs on that machine (the files dock, plugins, an agent reporting its session) call it as if it were the herdr API; it carries each call back to the session server on this machine. |
| files dock | One file tree per view, on the right of every tab. For another machine it runs **there** (`herdr-native sidebar --dock`), so it lists that machine's files. |

### Machines and processes

```mermaid
flowchart LR
    subgraph mac["this machine (e.g. a Mac)"]
        term["terminal (Ghostty)"] --> client["herdr-native client"]
        client --> main["main server<br/>(Local view)"]
        client --> hcsA["session server hcs-leon"]
        client --> hcsB["session server hcs-gx10"]
        main --> core0[("hc core<br/>+ machine list")]
    end

    subgraph leon["machine: leon"]
        coreA[("hc core")]
        progA["programs<br/>(claude, codex, shells…)"]
        relayA["bridge relay<br/>(hidden terminal)"]
        dockA["files dock<br/>(hidden terminal)"]
        docA[/"herdr-app layout doc"/]
        coreA --- progA
        coreA --- relayA
        coreA --- dockA
        coreA --- docA
    end

    subgraph gx10["machine: gx10"]
        coreB[("hc core")]
        progB["programs"]
        relayB["bridge relay"]
        coreB --- progB
        coreB --- relayB
    end

    hcsA -- "ssh · herdr-core connect" --> coreA
    hcsB -- "ssh · herdr-core connect" --> coreB
    core0 -. "hc machine lines<br/>(hc machine ls)" .-> coreA
    core0 -.-> coreB
```

- The client talks to every server at once: the sidebar shows all machines, and selecting one only switches which server receives your input.
- Every viewer of a machine (herdr-native on any computer, Herdr.app) reads and writes the same `herdr-app` document on that machine's core, so workspaces, tabs and their layout stay in step between them.
- Ending herdr-native (or its update) only detaches: hc keeps every program running, and the next server attaches to them again.

### The bridge: a program on another machine calling the herdr API

Programs on leon cannot reach the session server on the Mac. The relay turns the terminal hc already streams to the Mac into the channel:

```mermaid
sequenceDiagram
    participant P as program on leon<br/>(files dock, plugin, agent)
    participant R as bridge relay on leon<br/>(hidden hc terminal)
    participant C as hc core on leon
    participant S as session server hcs-leon<br/>(on the Mac)

    P->>R: API request on a local unix socket<br/>(~/.local/state/herdr-native/run/CORE.sock)
    R->>C: writes "HNB Q id base64" to its screen
    C->>S: terminal output, over the ssh connection
    S->>S: runs it against its own API<br/>(only an allowlist: panes, tabs, session.viewed…)
    S->>C: "HNB R id base64" as terminal input
    C->>R: input
    R->>P: the answer
```

### Updates reach the other machines by themselves

```mermaid
flowchart TB
    tag["git tag herdr-hc-…"] --> ci["release CI<br/>(herdr-hc-release.yml)"]
    ci --> rel["GitHub release<br/>herdr-native and herdr-hc builds<br/>for macOS / Linux / Windows + SHA256SUMS"]
    rel -->|"you install it on this machine"| viewer["herdr-native here"]
    viewer -->|"connects to leon / gx10"| install["install step on that machine<br/>(hidden terminal)"]
    install -->|"downloads its own build,<br/>checks SHA256SUMS"| bin["~/.local/share/herdr-native/bin/herdr-native<br/>+ .release"]
    bin --> relay["bridge relay and files dock<br/>run this build"]
    viewer -->|"relay from another release?"| restart["ends it, starts it again<br/>from the new build"]
```

### Dropping a local file on another machine's pane

```mermaid
sequenceDiagram
    participant U as you (Finder → Ghostty)
    participant Cl as herdr-native client
    participant S as session server hcs-leon
    participant C as hc core on leon

    U->>Cl: drop report.pdf on a leon pane
    Cl->>S: the local paths (same machine: it reads them itself)
    S->>C: terminal.put: first part as a hidden file
    loop each further part (up to 256 MB)
        S->>C: machine.exec: append the part
    end
    S->>C: check its size, move it into herdr-drop-…/report.pdf
    C-->>S: its path on leon
    S->>C: paste the leon path into the pane
    S->>Cl: progress while sending, then "File sent"
```

---

## install

You need **hc** on every machine you want to use (see [herdr-core](https://github.com/herdrdev/herdr-core)) and ordinary SSH access to the other machines.

1. Download herdr-native for your platform from the [releases page](https://github.com/king0980692/herdr-native/releases) and check it against the release's `SHA256SUMS`:

   ```bash
   TAG=herdr-hc-20261129-1103fc58     # the newest tag on the releases page
   ASSET=herdr-native-macos-aarch64   # or -macos-x86_64, -linux-x86_64, -linux-aarch64
   curl -fLO https://github.com/king0980692/herdr-native/releases/download/$TAG/$ASSET
   curl -fLO https://github.com/king0980692/herdr-native/releases/download/$TAG/SHA256SUMS
   grep " $ASSET\$" SHA256SUMS | shasum -a 256 -c -    # Linux: sha256sum -c -
   install -m 755 $ASSET ~/.local/bin/herdr-native
   ```

   Windows: `herdr-native-windows-x86_64.zip` holds `herdr-native.exe` and its ConPTY runtime.

2. Add the other machines to hc (an SSH host or alias):

   ```bash
   hc machine add workbox
   ```

3. Start it:

   ```bash
   herdr-native
   ```

   The other machines appear in the sidebar and connect on their own. The first connection installs the same release there.

**Updating:** replace the binary and restart herdr-native. Your programs keep running in hc throughout; the other machines pick up the new release the next time you connect.

On Linux and macOS, `scripts/update.sh` does that in one step: it finds the newest `herdr-hc-*` release, verifies it against `SHA256SUMS`, replaces both the viewer and the helper, and restarts the servers. Install it once as `herdr-update`:

```bash
mkdir -p ~/.local/bin
curl -fsSL -o ~/.local/bin/herdr-update \
  https://raw.githubusercontent.com/king0980692/herdr-native/fix/linux-hc-process-facts/scripts/update.sh
chmod +x ~/.local/bin/herdr-update
```

Then `herdr-update` (add `--tag TAG` for a specific release, `--dry-run` to only check, `--no-restart` to install without restarting).

herdr-native keeps its state apart from an installed upstream herdr (`~/.config/herdr-native/` instead of `~/.config/herdr/`), so the two can live side by side.

## using it

Everything from upstream herdr works the same: split panes, `ctrl+b` as the prefix, mouse everywhere, `ctrl+b q` to detach. Additions in this fork:

- `prefix+f` shows or hides the files dock; `prefix+shift+f` moves the keys into it and back.
- The settings page (`?`) has a **Files** section for the dock's options.
- Drop files from Finder onto a pane of another machine to send them there.

Configuration lives in `~/.config/herdr-native/config.toml` and follows [herdr's configuration reference](https://herdr.dev/docs/configuration/). Docs for this fork's features, not yet published elsewhere, are in [`docs/next`](docs/next/website/src/content/docs/connecting-machines.mdx).

## development

```bash
git clone https://github.com/king0980692/herdr-native
cd herdr-native
cargo build --release --features native-entry   # builds herdr-native

just test        # unit tests
just check       # formatting, tests, and maintenance checks
```

- **Releases:** push a tag named `herdr-hc-<yyyymmdd>-<short sha>`; [`herdr-hc-release.yml`](.github/workflows/herdr-hc-release.yml) builds every platform and publishes a prerelease with `SHA256SUMS`.
- **Following upstream:** `git remote add herdrdev https://github.com/herdrdev/herdr.git`, then `git fetch herdrdev && git merge herdrdev/master` before a release.
- **AI agents** working on this repository: read [`AGENTS.md`](./AGENTS.md) first.

## credits and license

Built on [herdr](https://github.com/herdrdev/herdr) by the herdr authors and on [herdr-core](https://github.com/herdrdev/herdr-core). The files dock comes from [herdr-sidebar](https://github.com/alexarthurs/herdr-sidebar) by Alex Arthurs (MIT).

This fork is licensed under the [Apache License 2.0](LICENSE), like upstream herdr.
