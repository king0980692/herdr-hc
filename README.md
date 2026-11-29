# herdr


<p align="center">
  <img src="assets/logo.png" alt="herdr" width="100" />
</p>

<p align="center">
  <a href="https://herdr.dev">herdr.dev</a> · <a href="#install">install</a> · <a href="https://herdr.dev/docs/quick-start/">quick start</a> · <a href="https://herdr.dev/docs/">docs</a>
</p>

<p align="center">
  English · <a href="README.zh-CN.md">简体中文</a>
</p>

<p align="center">
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-Apache--2.0-666666?labelColor=333333" alt="Apache 2.0 license" /></a>
  <a href="https://github.com/herdrdev/herdr/releases"><img src="https://img.shields.io/github/downloads/herdrdev/herdr/total?labelColor=333333&color=666666" alt="total GitHub release downloads" /></a>
  <a href="https://github.com/herdrdev/herdr/stargazers"><img src="https://img.shields.io/github/stars/herdrdev/herdr?labelColor=333333&color=666666&logo=github" alt="GitHub stars" /></a>
  <a href="https://github.com/herdrdev/herdr/releases/latest"><img src="https://img.shields.io/github/v/release/herdrdev/herdr?label=release&labelColor=333333&color=666666" alt="latest stable release" /></a>
  <a href="https://formulae.brew.sh/formula/herdr"><img src="https://img.shields.io/homebrew/v/herdr?label=homebrew&labelColor=333333&color=666666" alt="Homebrew version" /></a>
  <a href="https://x.com/herdrdev"><img src="https://img.shields.io/badge/follow-%40herdrdev-000000?logo=x&logoColor=white" alt="follow @herdrdev on X" /></a>
</p>

---

https://github.com/user-attachments/assets/043ec09f-4bdd-41d5-aee0-8fda6b83e267

**the runtime your coding agents live on.**

- **detach without stopping work** — herdr keeps terminals running in a background server when you close the client or lose your SSH connection. after a server or machine restart, herdr restores the saved layout and can resume supported agent sessions; the original processes do not survive. [session state →](https://herdr.dev/docs/session-state/)
- **several machines, one window** — keep local work and saved ssh machines together, with a combined agent list and independent reconnects. [remote machines →](https://herdr.dev/docs/connecting-machines/)
- **never hunt for the stuck one** — every pane is marked working, blocked, or idle. when an agent stops and needs an answer, herdr says so.
- **agent-native** — agents drive herdr through the cli and socket api: they can spawn panes, prompt each other, and wait until another agent is genuinely blocked. [agent skill →](https://herdr.dev/docs/agent-skill/)
- **runs what you already run** — claude code, codex, cursor, opencode, grok and the rest. herdr doesn't wrap or replace them; it owns their terminals. building an agent? [add herdr support →](https://herdr.dev/docs/add-herdr-support/)
- **keyboard and mouse, both first-class** — tmux-style prefix keys *and* click, drag, split. pick per moment, not per tool.
- **plugins** — extend panes and workflows. [browse the marketplace →](https://herdr.dev/plugins/)
- **one rust binary, no electron** — runs in whatever terminal you already use.

---

## herdr-hc: how this fork fits together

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

```bash
curl -fsSL https://herdr.dev/install.sh | sh
```

or `brew install herdr` · `mise use -g herdr` · windows: `powershell -ExecutionPolicy Bypass -c "irm https://herdr.dev/install.ps1 | iex"` · [endpoint-protected Windows](https://herdr.dev/docs/windows-beta/) · [binaries](https://github.com/herdrdev/herdr/releases)

then start it where the work lives:

```bash
herdr
```

run your agents, split panes, walk away. `ctrl+b q` detaches, `herdr` reattaches. [quick start →](https://herdr.dev/docs/quick-start/)

## docs

everything lives at [herdr.dev/docs](https://herdr.dev/docs/): [quick start](https://herdr.dev/docs/quick-start/) · [concepts](https://herdr.dev/docs/concepts/) · [supported agents](https://herdr.dev/docs/agents/) · [keyboard](https://herdr.dev/docs/keyboard/) · [configuration](https://herdr.dev/docs/configuration/) · [session state](https://herdr.dev/docs/session-state/) · [connecting machines](https://herdr.dev/docs/connecting-machines/) · [remote](https://herdr.dev/docs/persistence-remote/) · [integrations](https://herdr.dev/docs/integrations/) · [add herdr support to your agent](https://herdr.dev/docs/add-herdr-support/) · [plugins](https://herdr.dev/docs/plugins/) · [socket api](https://herdr.dev/docs/socket-api/)

## thanks

every past sponsor and backer is listed in [SPONSORS.md](./SPONSORS.md) — thank you 🐑

enterprise / partnership: hey@herdr.dev

## agent instructions

if you are an ai agent helping with this repository, read [`AGENTS.md`](./AGENTS.md) before making changes and read [`CONTRIBUTING.md`](./CONTRIBUTING.md) before opening issues or PRs.

## development

```bash
git clone https://github.com/herdrdev/herdr
cd herdr
cargo build --release

just test        # unit tests
just check       # formatting, tests, and maintenance checks
```

## license

Herdr is licensed under the [Apache License 2.0](LICENSE).
