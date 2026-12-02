//! The plugin bridge: a program herdr-native started on a remote machine (a
//! plugin pane there, such as herdr-sidebar) calls this presenter's API.
//!
//! Remote programs cannot reach this machine, so a relay runs on the remote
//! machine in a hidden hc terminal (`herdr-native.hidden=1`). It listens on a
//! unix socket there; each connection is one request line, written to the
//! terminal's output as `HNB Q <id> <base64>`. The presenter attached to that
//! terminal runs the request against its own API (only the methods a plugin
//! pane needs) and answers through the terminal's input as
//! `HNB R <id> <base64>`. The relay draws on the alternate screen, so the
//! terminal keeps no history of the traffic.

use base64::Engine as _;

/// API methods a remote plugin pane may call through the bridge: what reads
/// and arranges panes and tabs. Nothing that runs programs on this machine,
/// changes its configuration, or stops servers.
const ALLOWED_METHODS: &[&str] = &[
    "pane.list",
    "pane.get",
    "pane.layout",
    "pane.focus",
    "pane.rename",
    "pane.close",
    "pane.resize",
    "pane.move",
    "pane.split",
    "pane.read",
    "pane.send_input",
    "pane.send_text",
    "pane.send_keys",
    "pane.report_metadata",
    // An agent there reports its session, so it can be resumed after a loss.
    "pane.report_agent_session",
    "tab.list",
    "tab.get",
    "tab.focus",
    "tab.close",
    "tab.create",
    "tab.rename",
    "workspace.list",
    "workspace.get",
    // A navigator there (herdr-goto on M-s) reads the whole tree and goes to
    // a workspace in it, as it does to a tab or pane.
    "session.snapshot",
    "workspace.focus",
    // The files dock there follows what this viewer looks at.
    "session.viewed",
    "pane.swap",
];

/// A request line larger than this is refused.
const MAX_REQUEST_BYTES: usize = 1 << 20;

fn encode(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

fn decode(text: &str) -> Option<Vec<u8>> {
    base64::engine::general_purpose::STANDARD
        .decode(text.trim())
        .ok()
}

/// One `HNB <kind> <id> <base64>` frame found in terminal output or input.
#[derive(Debug, PartialEq, Eq)]
struct Frame {
    kind: char,
    id: u64,
    body: Vec<u8>,
}

/// Frames in `buffer` up to its last complete line; the rest stays.
fn take_frames(buffer: &mut Vec<u8>) -> Vec<Frame> {
    let Some(end) = buffer.iter().rposition(|byte| *byte == b'\n') else {
        return Vec::new();
    };
    let lines: Vec<u8> = buffer.drain(..=end).collect();
    lines
        .split(|byte| *byte == b'\n')
        .filter_map(|line| {
            let text = std::str::from_utf8(line).ok()?;
            let start = text.find("HNB ")?;
            let mut parts = text[start + 4..].trim_end_matches('\r').split(' ');
            let kind = parts.next()?.chars().next()?;
            let id = parts.next()?.parse().ok()?;
            let body = decode(parts.next()?)?;
            Some(Frame { kind, id, body })
        })
        .collect()
}

fn frame_line(kind: char, id: u64, body: &[u8], end: &str) -> Vec<u8> {
    format!("HNB {kind} {id} {}{end}", encode(body)).into_bytes()
}

/// The response the presenter sends for a request it does not run.
/// The socket a running relay listens on, from its argv
/// (`herdr-native bridge-relay --socket <path>`).
fn relay_socket(argv: &serde_json::Value) -> Option<String> {
    let argv = argv.as_array()?;
    let at = argv.iter().position(|arg| arg == "--socket")?;
    argv.get(at + 1)?
        .as_str()
        .filter(|path| path.starts_with('/'))
        .map(str::to_owned)
}

fn refusal(code: &str, message: &str) -> Vec<u8> {
    serde_json::json!({"id": null, "error": {"code": code, "message": message}})
        .to_string()
        .into_bytes()
}

/// Whether the bridge runs a request line, and its method.
fn allowed(request: &[u8]) -> Result<(), Vec<u8>> {
    let value: serde_json::Value = serde_json::from_slice(request)
        .map_err(|_| refusal("invalid_request", "the bridge takes one JSON request"))?;
    let method = value
        .get("method")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    if ALLOWED_METHODS.contains(&method) {
        Ok(())
    } else {
        Err(refusal(
            "forbidden",
            &format!("{method} is not available to a remote plugin pane"),
        ))
    }
}

#[cfg(all(unix, not(test)))]
pub(crate) use host::serve;
/// What a plugin's manifest asks for on a remote machine (`[remote]`), read
/// from the manifest file itself.
#[derive(Debug, Default, serde::Deserialize)]
struct RemoteSpec {
    /// Release archive URL; `{version}` is the plugin's version, `{target}`
    /// the machine's (`x86_64-unknown-linux-musl`, ...).
    archive: Option<String>,
    /// The release's `SHA256SUMS` URL (same placeholders).
    sha256sums: Option<String>,
    /// The executable's path inside the unpacked archive.
    binary: Option<String>,
    /// Where it goes in the plugin's copy there (default: `binary`).
    install_as: Option<String>,
    /// Files of the plugin copied there (besides its manifest).
    #[serde(default)]
    files: Vec<String>,
}

#[derive(serde::Deserialize)]
struct ManifestRemote {
    remote: Option<RemoteSpec>,
}

/// A plugin path: relative, inside the plugin, plain characters.
fn plain_path(path: &str) -> bool {
    !path.is_empty()
        && !path.starts_with('/')
        && path
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..")
        && path
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '/'))
}

fn plain_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

/// A URL a remote shell may take inside single quotes.
fn plain_url(url: &str) -> bool {
    url.starts_with("https://")
        && !url.contains('\'')
        && !url.chars().any(|c| c.is_whitespace() || c.is_control())
}

/// One plugin to set up on a remote machine: its id, version, files
/// (relative path and bytes) and what its manifest asks for.
struct RemotePlugin {
    id: String,
    version: String,
    files: Vec<(String, Vec<u8>)>,
    spec: RemoteSpec,
}

// Used by the Unix presenter (`host`); Windows presenters do not bridge yet.
#[cfg_attr(not(unix), allow(dead_code))]
/// Reads a plugin's `[remote]` and the files to copy. `None`: not a plugin
/// for remote machines (no `[remote]`), or one that cannot be copied.
fn remote_plugin(
    id: &str,
    version: &str,
    root: &std::path::Path,
    manifest: &std::path::Path,
) -> Option<RemotePlugin> {
    if !plain_id(id) {
        return None;
    }
    let text = std::fs::read_to_string(manifest).ok()?;
    let spec = toml::from_str::<ManifestRemote>(&text).ok()?.remote?;
    let mut names = vec!["herdr-plugin.toml".to_owned()];
    names.extend(spec.files.iter().cloned());
    let mut files = Vec::new();
    for name in names {
        if !plain_path(&name) || files.iter().any(|(seen, _)| seen == &name) {
            continue;
        }
        files.push((name.clone(), std::fs::read(root.join(&name)).ok()?));
    }
    Some(RemotePlugin {
        id: id.to_owned(),
        version: version.to_owned(),
        files,
        spec,
    })
}

/// The sh script that sets a remote machine up: herdr-native's own build
/// for its architecture from `release` (`(repository, tag)`), then each
/// plugin's copy and its release binary. Everything is verified against the
/// release's SHA256SUMS and written under ~/.local/share/herdr-native.
/// A published build of herdr-native: where it is, its tag, and when its
/// commit was made (seconds), which orders releases (a tag has a date only).
#[derive(Clone, Copy, Debug)]
#[cfg_attr(not(unix), allow(dead_code))]
struct Release<'a> {
    repo: &'a str,
    tag: &'a str,
    time: u64,
}

/// The install script's exit code when the machine has a newer release than
/// the one offered: it is kept.
#[cfg_attr(not(unix), allow(dead_code))]
const NEWER_THERE: i64 = 10;

fn install_script(release: Option<Release>, plugins: &[RemotePlugin]) -> String {
    let mut script = String::from(
        r#"set -u
base="$HOME/.local/share/herdr-native"
fail() { printf 'herdr-native install: %s\n' "$1" >&2; exit 1; }
fetch() {
    if command -v curl >/dev/null 2>&1; then curl -fsSL -o "$2" "$1"
    elif command -v wget >/dev/null 2>&1; then wget -q -O "$2" "$1"
    else fail "needs curl or wget"; fi
}
sha() {
    if command -v sha256sum >/dev/null 2>&1; then sha256sum "$1" | awk '{print tolower($1)}'
    elif command -v shasum >/dev/null 2>&1; then shasum -a 256 "$1" | awk '{print tolower($1)}'
    else fail "needs sha256sum or shasum"; fi
}
verified() {
    expected=$(grep -E "^[0-9a-fA-F]{64} [ *]$2\$" "$1" | awk '{print tolower($1)}' | head -n 1)
    [ -n "$expected" ] && [ "$(sha "$3")" = "$expected" ]
}
case "$(uname -m)" in
    x86_64|amd64) arch=x86_64 ;;
    aarch64|arm64) arch=aarch64 ;;
    *) fail "no build for $(uname -m)" ;;
esac
target="$arch-unknown-linux-musl"
tmp=$(mktemp -d) || fail "no temporary directory"
trap 'rm -rf "$tmp"' EXIT
mkdir -p "$base/bin" "$base/plugins"
"#,
    );
    if let Some(Release { repo, tag, time }) = release {
        // A release made later than this one stays: viewers of two releases
        // must not replace each other's in turn.
        script.push_str(&format!(
            r#"have=$(cat "$base/bin/.release" 2>/dev/null)
have_time=$(cat "$base/bin/.release-time" 2>/dev/null)
case "$have_time" in ''|*[!0-9]*) have_time=0 ;; esac
if [ "$have" = '{tag}' ]; then
    printf '%s' '{time}' > "$base/bin/.release-time"
elif [ "$have_time" -gt {time} ]; then
    printf 'herdr-native install: %s there is newer than {tag}; kept\n' "$have" >&2
    newer=1
else
    url='https://github.com/{repo}/releases/download/{tag}'
    fetch "$url/SHA256SUMS" "$tmp/sums" || fail "SHA256SUMS of {tag} unavailable"
    fetch "$url/herdr-native-linux-$arch" "$tmp/herdr-native" || fail "herdr-native-linux-$arch of {tag} unavailable"
    verified "$tmp/sums" "herdr-native-linux-$arch" "$tmp/herdr-native" || fail "herdr-native-linux-$arch does not match SHA256SUMS"
    chmod 0755 "$tmp/herdr-native" && mv -f "$tmp/herdr-native" "$base/bin/herdr-native" || fail "could not install herdr-native"
    printf '%s' '{tag}' > "$base/bin/.release"
    printf '%s' '{time}' > "$base/bin/.release-time"
fi
"#
        ));
    }
    for plugin in plugins {
        let root = format!("\"$base/plugins/{}\"", plugin.id);
        script.push_str(&format!("mkdir -p {root}\n"));
        for (name, bytes) in &plugin.files {
            if let Some(dir) = std::path::Path::new(name)
                .parent()
                .filter(|d| !d.as_os_str().is_empty())
            {
                script.push_str(&format!("mkdir -p {root}/'{}'\n", dir.display()));
            }
            script.push_str(&format!(
                "printf '%s' '{}' | base64 -d > {root}/'{name}.new' && mv -f {root}/'{name}.new' {root}/'{name}' || fail 'could not write {name}'\n",
                encode(bytes)
            ));
        }
        let spec = &plugin.spec;
        let resolve = |url: &str| {
            url.replace("{version}", &plugin.version)
                .replace("{target}", "$target")
        };
        if let (Some(archive), Some(sums), Some(binary)) =
            (&spec.archive, &spec.sha256sums, &spec.binary)
        {
            let install_as = spec.install_as.clone().unwrap_or_else(|| binary.clone());
            if !(plain_url(archive)
                && plain_url(sums)
                && plain_path(binary)
                && plain_path(&install_as))
            {
                continue;
            }
            let (archive, sums) = (resolve(archive), resolve(sums));
            script.push_str(&format!(
                r#"archive="{archive}"
if [ "$(cat {root}/.herdr-native-archive 2>/dev/null)" != "$archive" ]; then
    name=$(basename "$archive")
    fetch "{sums}" "$tmp/plugin-sums" || fail "SHA256SUMS of {id} unavailable"
    fetch "$archive" "$tmp/$name" || fail "$name unavailable"
    verified "$tmp/plugin-sums" "$name" "$tmp/$name" || fail "$name does not match SHA256SUMS"
    rm -rf "$tmp/unpack" && mkdir -p "$tmp/unpack" && tar -xzf "$tmp/$name" -C "$tmp/unpack" || fail "could not unpack $name"
    [ -f "$tmp/unpack/{binary}" ] || fail "{binary} is not in $name"
    mkdir -p "$(dirname {root}/'{install_as}')"
    chmod 0755 "$tmp/unpack/{binary}" && mv -f "$tmp/unpack/{binary}" {root}/'{install_as}' || fail "could not install {id}"
    printf '%s' "$archive" > {root}/.herdr-native-archive
fi
"#,
                id = plugin.id,
            ));
        }
    }
    script.push_str("printf 'herdr-native install: done\\n'\n");
    script.push_str(&format!(
        "[ \"${{newer:-0}}\" = 1 ] && exit {NEWER_THERE}\nexit 0\n"
    ));
    script
}

#[cfg(unix)]
pub(crate) use relay::run_relay;

#[cfg(unix)]
mod relay {
    use super::*;
    use std::{
        collections::HashMap,
        io::{BufRead, BufReader, Read, Write},
        os::unix::{
            fs::{DirBuilderExt, PermissionsExt},
            net::{UnixListener, UnixStream},
        },
        path::{Path, PathBuf},
        sync::{
            atomic::{AtomicU64, Ordering},
            mpsc, Arc, Mutex,
        },
        time::Duration,
    };

    type Waiters = Arc<Mutex<HashMap<u64, mpsc::Sender<Vec<u8>>>>>;

    fn usage() -> std::io::Result<()> {
        Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "usage: herdr-native bridge-relay --socket <path>",
        ))
    }

    fn listen(path: &Path) -> std::io::Result<Option<UnixListener>> {
        if let Some(dir) = path.parent() {
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(dir)?;
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
        }
        if path.exists() {
            // Another relay already answers there: it stays the one.
            if UnixStream::connect(path).is_ok() {
                return Ok(None);
            }
            std::fs::remove_file(path)?;
        }
        let listener = UnixListener::bind(path)?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
        Ok(Some(listener))
    }

    /// `herdr-native bridge-relay --socket <path>`, run in a hidden terminal
    /// on a remote machine.
    pub(crate) fn run_relay(args: &[String]) -> std::io::Result<()> {
        let [flag, socket] = args else {
            return usage();
        };
        if flag != "--socket" {
            return usage();
        }
        let socket = PathBuf::from(socket);
        let Some(listener) = listen(&socket)? else {
            return Ok(());
        };
        // Raw input: response frames arrive as typed, unechoed, unbuffered.
        let _ = crossterm::terminal::enable_raw_mode();
        let out = Arc::new(Mutex::new(std::io::stdout()));
        if let Ok(mut out) = out.lock() {
            out.write_all(b"\x1b[?1049hHNB READY 1\r\n")?;
            out.flush()?;
        }
        let waiters: Waiters = Arc::default();
        {
            let waiters = waiters.clone();
            std::thread::spawn(move || read_responses(&waiters));
        }
        let next = Arc::new(AtomicU64::new(1));
        for connection in listener.incoming() {
            let Ok(connection) = connection else {
                continue;
            };
            let (out, waiters, next) = (out.clone(), waiters.clone(), next.clone());
            std::thread::spawn(move || {
                let id = next.fetch_add(1, Ordering::Relaxed);
                let _ = answer(connection, id, &out, &waiters);
            });
        }
        Ok(())
    }

    fn read_responses(waiters: &Waiters) {
        let mut stdin = std::io::stdin();
        let mut buffer = Vec::new();
        let mut chunk = [0u8; 1 << 16];
        loop {
            let read = match stdin.read(&mut chunk) {
                Ok(0) | Err(_) => return,
                Ok(read) => read,
            };
            buffer.extend_from_slice(&chunk[..read]);
            if buffer.len() > 4 * MAX_REQUEST_BYTES && !buffer.contains(&b'\n') {
                buffer.clear();
            }
            for frame in take_frames(&mut buffer) {
                if frame.kind != 'R' {
                    continue;
                }
                if let Ok(mut waiters) = waiters.lock() {
                    if let Some(waiter) = waiters.remove(&frame.id) {
                        let _ = waiter.send(frame.body);
                    }
                }
            }
        }
    }

    fn answer(
        connection: UnixStream,
        id: u64,
        out: &Arc<Mutex<std::io::Stdout>>,
        waiters: &Waiters,
    ) -> std::io::Result<()> {
        connection.set_read_timeout(Some(Duration::from_secs(30)))?;
        let mut request = Vec::new();
        BufReader::new(connection.try_clone()?)
            .take(MAX_REQUEST_BYTES as u64 + 1)
            .read_until(b'\n', &mut request)?;
        let mut writer = connection;
        if request.len() > MAX_REQUEST_BYTES {
            writer.write_all(&refusal("too_large", "request is too large"))?;
            return writer.write_all(b"\n");
        }
        let request = request.trim_ascii_end().to_vec();
        let (sender, receiver) = mpsc::channel();
        if let Ok(mut waiters) = waiters.lock() {
            waiters.insert(id, sender);
        }
        let line = frame_line('Q', id, &request, "\r\n");
        // Sent again while unanswered: the presenter may have been away.
        let mut response = None;
        for _ in 0..5 {
            if let Ok(mut out) = out.lock() {
                out.write_all(&line)?;
                out.flush()?;
            }
            if let Ok(body) = receiver.recv_timeout(Duration::from_secs(3)) {
                response = Some(body);
                break;
            }
        }
        if let Ok(mut waiters) = waiters.lock() {
            waiters.remove(&id);
        }
        let body = response.unwrap_or_else(|| {
            refusal(
                "unavailable",
                "herdr-native did not answer through the bridge",
            )
        });
        writer.write_all(&body)?;
        writer.write_all(b"\n")
    }
}

/// The release a bridge relay was started from, and when it was made.
#[cfg_attr(not(unix), allow(dead_code))]
const RELAY_RELEASE_LABEL: &str = "herdr-native.release";
#[cfg_attr(not(unix), allow(dead_code))]
const RELAY_RELEASE_TIME_LABEL: &str = "herdr-native.release-time";

/// Whether a relay with these labels may stay for a viewer of `release`
/// (`(tag, time)`; none when the viewer put no release of its own there): it
/// runs that release, or one made later. Only an older one is replaced, so
/// viewers of two releases do not replace each other's in turn.
#[cfg_attr(not(unix), allow(dead_code))]
fn relay_is_current(labels: &serde_json::Value, release: Option<(&str, u64)>) -> bool {
    release.is_none_or(|(tag, time)| {
        labels[RELAY_RELEASE_LABEL].as_str() == Some(tag)
            || labels[RELAY_RELEASE_TIME_LABEL]
                .as_str()
                .and_then(|made| made.parse::<u64>().ok())
                .is_some_and(|made| made > time)
    })
}

#[cfg(all(unix, not(test)))]
mod host {
    use super::*;
    use crate::hc::Client;
    use serde_json::json;
    use std::{
        collections::{HashMap, VecDeque},
        io,
        path::Path,
    };
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

    /// Labels of the relay terminal: hidden from every layout, and found again
    /// by a presenter that restarts.
    const ROLE_LABEL: &str = "herdr-native.role";
    const ROLE_BRIDGE: &str = "bridge";
    /// This viewer's release, which `install` puts on the machine.
    fn release() -> Option<Release<'static>> {
        let tag = option_env!("HERDR_RELEASE_TAG").filter(|tag| !tag.is_empty())?;
        Some(Release {
            repo: option_env!("HERDR_RELEASE_REPO").unwrap_or("king0980692/herdr-native"),
            tag,
            time: option_env!("HERDR_RELEASE_TIME")
                .and_then(|time| time.trim().parse().ok())
                .unwrap_or(0),
        })
    }

    /// Starts the relay on this core, or finds the one running, and answers
    /// its requests until the transport ends.
    pub(crate) async fn serve(
        client: &Client,
        api_socket: &Path,
        socket: &std::sync::Mutex<Option<String>>,
    ) -> io::Result<()> {
        let core = client.hello.core.id.clone();
        // Only a machine that has this viewer's release now runs a relay
        // from it.
        let installed = install(client).await;
        let current = release()
            .filter(|_| installed)
            .map(|release| (release.tag, release.time));
        let address = match find_relay(client, current).await? {
            Some(address) => address,
            None => start_relay(client, &core).await?,
        };
        // Where the relay listens on that machine (its path is the remote
        // home's): programs started there from now on are pointed at it.
        for _ in 0..20 {
            let record = client
                .call("terminal.get", json!({ "terminal": address }))
                .await?;
            if let Some(path) = relay_socket(&record["foreground"]["argv"]) {
                if let Ok(mut socket) = socket.lock() {
                    *socket = Some(path);
                }
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        }
        let (_, mut stream) = client
            .open(
                "terminal.attach",
                json!({"terminal": address, "cols": 200, "rows": 24, "history": 0}),
            )
            .await?;
        let mut buffer = Vec::new();
        let mut answered: HashMap<u64, Vec<u8>> = HashMap::new();
        let mut order: VecDeque<u64> = VecDeque::new();
        loop {
            let frame = stream.recv().await?;
            match frame.kind {
                crate::hc::wire::DATA => {
                    stream.consumed(frame.payload.len()).await?;
                    buffer.extend_from_slice(&frame.payload);
                    if buffer.len() > 4 * MAX_REQUEST_BYTES && !buffer.contains(&b'\n') {
                        buffer.clear();
                    }
                }
                crate::hc::wire::CLOSE => {
                    return Err(io::Error::other("the bridge relay ended"));
                }
                _ => continue,
            }
            for request in take_frames(&mut buffer) {
                if request.kind != 'Q' {
                    continue;
                }
                let response = match answered.get(&request.id) {
                    Some(response) => response.clone(),
                    None => {
                        let response = match allowed(&request.body) {
                            Ok(()) => call_api(api_socket, &request.body)
                                .await
                                .unwrap_or_else(|error| refusal("unavailable", &error.to_string())),
                            Err(refusal) => refusal,
                        };
                        answered.insert(request.id, response.clone());
                        order.push_back(request.id);
                        if order.len() > 256 {
                            if let Some(old) = order.pop_front() {
                                answered.remove(&old);
                            }
                        }
                        response
                    }
                };
                stream
                    .input(frame_line('R', request.id, &response, "\n").into(), false)
                    .await?;
            }
        }
    }

    /// The relay running on this core. One from a release older than
    /// `release` (which `install` just put there) is ended: it still runs the
    /// build that was replaced. Its socket path stays, so programs there
    /// reconnect to the new one. One from a newer release stays.
    async fn find_relay(
        client: &Client,
        release: Option<(&str, u64)>,
    ) -> io::Result<Option<String>> {
        let list = client.call("terminal.list", json!({"all": false})).await?;
        let relays = list["terminals"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|terminal| terminal["state"] == "live")
            .filter(|terminal| {
                terminal["labels"][ROLE_LABEL] == ROLE_BRIDGE
                    && terminal["labels"][crate::hc_entry::HIDDEN_LABEL] == "1"
            });
        let mut found = None;
        for relay in relays {
            let Some(address) = relay["address"].as_str() else {
                continue;
            };
            if super::relay_is_current(&relay["labels"], release) && found.is_none() {
                found = Some(address.to_owned());
                continue;
            }
            if !super::relay_is_current(&relay["labels"], release) {
                if let Err(error) = client
                    .call("terminal.kill", json!({ "terminal": address }))
                    .await
                {
                    tracing::warn!(%error, address, "an outdated bridge relay could not be ended");
                }
            }
        }
        Ok(found)
    }

    /// The relay is herdr-native's own build on that machine (installed under
    /// ~/.local/share/herdr-native/bin); its socket is the one plugin panes
    /// there are given.
    const RELAY_LAUNCH: &str = r#"bin="$HOME/.local/share/herdr-native/bin/herdr-native"
if [ ! -x "$bin" ]; then
    printf 'herdr-native: the bridge needs %s on this machine\n' "$bin" >&2
    exit 127
fi
exec "$bin" bridge-relay --socket "$HOME/.local/state/herdr-native/run/$1.sock""#;

    async fn start_relay(client: &Client, core: &str) -> io::Result<String> {
        let mut labels = serde_json::Map::new();
        labels.insert(crate::hc_entry::HIDDEN_LABEL.into(), "1".into());
        labels.insert(ROLE_LABEL.into(), ROLE_BRIDGE.into());
        if let Some(release) = release() {
            labels.insert(super::RELAY_RELEASE_LABEL.into(), release.tag.into());
            labels.insert(
                super::RELAY_RELEASE_TIME_LABEL.into(),
                release.time.to_string().into(),
            );
        }
        let reply = client
            .call(
                "terminal.run",
                json!({
                    "argv": ["sh", "-c", RELAY_LAUNCH, "herdr-native-bridge", core],
                    "size": {"rows": 24, "cols": 200},
                    "no_parent": true, "no_notify": true, "keep": false,
                    "labels": labels,
                }),
            )
            .await?;
        reply["address"]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| io::Error::other("hc did not start the bridge relay"))
    }

    /// Sets this machine up (herdr-native's build, plugin copies and their
    /// binaries) in a hidden terminal, and waits for it. Failures are logged:
    /// what was already there keeps working.
    async fn install(client: &Client) -> bool {
        let plugins: Vec<RemotePlugin> = crate::persist::plugin_registry::load()
            .into_iter()
            .filter(|plugin| plugin.enabled)
            .filter_map(|plugin| {
                remote_plugin(
                    &plugin.plugin_id,
                    &plugin.version,
                    Path::new(&plugin.plugin_root),
                    Path::new(&plugin.manifest_path),
                )
            })
            .collect();
        let release = release();
        if release.is_none() && plugins.is_empty() {
            return false;
        }
        let script = install_script(release, &plugins);
        let mut labels = serde_json::Map::new();
        labels.insert(crate::hc_entry::HIDDEN_LABEL.into(), "1".into());
        labels.insert(ROLE_LABEL.into(), "install".into());
        let started = client
            .call(
                "terminal.run",
                json!({
                    "argv": ["sh", "-c", script],
                    "size": {"rows": 24, "cols": 200},
                    "no_parent": true, "no_notify": true, "keep": false,
                    "labels": labels,
                }),
            )
            .await;
        let Some(address) = started
            .ok()
            .and_then(|reply| reply["address"].as_str().map(str::to_owned))
        else {
            tracing::warn!("remote plugin install could not start");
            return false;
        };
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(300);
        let mut record = serde_json::Value::Null;
        while tokio::time::Instant::now() < deadline {
            record = client
                .call("terminal.get", json!({"terminal": address}))
                .await
                .unwrap_or_default();
            if record["state"] == "finished" {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        }
        // A newer release is there (another viewer's): it stays, and so does
        // its relay.
        if record["exit_code"] == NEWER_THERE {
            tracing::info!("the machine has a newer herdr-native release; kept");
        } else if record["exit_code"] != 0 {
            let output = client
                .call("terminal.read", json!({"terminal": address}))
                .await
                .unwrap_or_default();
            tracing::warn!(output = %output, record = %record, "remote plugin install failed");
        }
        let _ = client
            .call("terminal.rm", json!({"terminal": address}))
            .await;
        record["exit_code"] == 0
    }

    /// One request line to this presenter's own API.
    async fn call_api(api_socket: &Path, request: &[u8]) -> io::Result<Vec<u8>> {
        let exchange = async {
            let mut stream = tokio::net::UnixStream::connect(api_socket).await?;
            stream.write_all(request).await?;
            stream.write_all(b"\n").await?;
            let mut reader = tokio::io::BufReader::new(stream);
            let mut line = Vec::new();
            reader.read_until(b'\n', &mut line).await?;
            Ok::<_, io::Error>(line.trim_ascii_end().to_vec())
        };
        tokio::time::timeout(std::time::Duration::from_secs(10), exchange)
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "herdr API timed out"))?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_relay_from_an_older_release_is_replaced() {
        let labels = |release: Option<(&str, Option<&str>)>| {
            let mut labels =
                serde_json::json!({"herdr-native.role": "bridge", "herdr-native.hidden": "1"});
            if let Some((tag, time)) = release {
                labels[RELAY_RELEASE_LABEL] = serde_json::json!(tag);
                if let Some(time) = time {
                    labels[RELAY_RELEASE_TIME_LABEL] = serde_json::json!(time);
                }
            }
            labels
        };
        let r2 = Some(("r2", 200));
        assert!(relay_is_current(&labels(Some(("r2", Some("200")))), r2));
        // Older: the build that was replaced, or from before relays said.
        assert!(!relay_is_current(&labels(Some(("r1", Some("100")))), r2));
        assert!(!relay_is_current(&labels(Some(("r1", None))), r2));
        assert!(!relay_is_current(&labels(None), r2));
        // Newer (another viewer's): it stays, so the two do not take turns.
        assert!(relay_is_current(&labels(Some(("r3", Some("300")))), r2));
        assert!(!relay_is_current(&labels(Some(("r3", Some("x")))), r2));
        // No release put there (a local build, a failed or newer install):
        // whatever runs stays.
        assert!(relay_is_current(&labels(Some(("r1", Some("100")))), None));
        assert!(relay_is_current(&labels(None), None));
    }

    #[cfg(unix)]
    #[test]
    fn a_newer_release_there_is_kept_and_the_same_one_is_not_fetched_again() {
        let home = std::env::temp_dir().join(format!(
            "herdr-bridge-install-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let bin = home.join(".local/share/herdr-native/bin");
        std::fs::create_dir_all(&bin).unwrap();
        // Downloading is never reached in these cases: a fetch fails loudly.
        let run = |tag: &str, time: u64| {
            let script = install_script(
                Some(Release {
                    repo: "owner/repo",
                    tag,
                    time,
                }),
                &[],
            )
            .replace(
                "fetch() {",
                "fetch() { echo FETCHED >&2; return 1; }\nunused() {",
            );
            std::process::Command::new("sh")
                .arg("-c")
                .arg(script)
                .env("HOME", &home)
                .output()
                .unwrap()
        };
        let read = |name: &str| std::fs::read_to_string(bin.join(name)).unwrap_or_default();

        // A newer release is there: kept, and it says so.
        std::fs::write(bin.join(".release"), "r3").unwrap();
        std::fs::write(bin.join(".release-time"), "300").unwrap();
        let out = run("r2", 200);
        assert_eq!(out.status.code(), Some(NEWER_THERE as i32));
        assert!(!String::from_utf8_lossy(&out.stderr).contains("FETCHED"));
        assert_eq!(
            (read(".release"), read(".release-time")),
            ("r3".into(), "300".into())
        );

        // The same release (put there by a viewer that kept no time): not
        // fetched again; its time is noted.
        std::fs::write(bin.join(".release"), "r2").unwrap();
        std::fs::remove_file(bin.join(".release-time")).unwrap();
        let out = run("r2", 200);
        assert_eq!(out.status.code(), Some(0));
        assert_eq!(read(".release-time"), "200");

        // An older one: replaced (here the download is what fails).
        std::fs::write(bin.join(".release"), "r1").unwrap();
        std::fs::write(bin.join(".release-time"), "100").unwrap();
        let out = run("r2", 200);
        assert_eq!(out.status.code(), Some(1));
        assert!(String::from_utf8_lossy(&out.stderr).contains("FETCHED"));
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn the_relay_socket_is_read_from_its_command() {
        let argv = serde_json::json!([
            "/home/u/.local/share/herdr-native/bin/herdr-native",
            "bridge-relay",
            "--socket",
            "/home/u/.local/state/herdr-native/run/core.sock"
        ]);
        assert_eq!(
            relay_socket(&argv).as_deref(),
            Some("/home/u/.local/state/herdr-native/run/core.sock")
        );
        // Not started yet (the launching shell in front), or not a path.
        assert_eq!(relay_socket(&serde_json::json!(["sh", "-c", "x"])), None);
        assert_eq!(
            relay_socket(&serde_json::json!(["r", "--socket", "relative.sock"])),
            None
        );
        assert_eq!(relay_socket(&serde_json::Value::Null), None);
    }

    #[test]
    fn an_agent_on_that_machine_may_report_its_session() {
        assert!(allowed(br#"{"id":"1","method":"pane.report_agent_session","params":{}}"#).is_ok());
        // The files dock there follows this viewer.
        assert!(allowed(br#"{"id":"1","method":"session.viewed","params":{}}"#).is_ok());
        assert!(allowed(br#"{"id":"1","method":"component_settings.set","params":{}}"#).is_err());
        assert!(allowed(br#"{"id":"1","method":"pane.report_agent","params":{}}"#).is_err());
    }

    #[test]
    fn frames_survive_terminal_noise_and_partial_lines() {
        let mut buffer = b"\x1b[?1049hHNB READY 1\r\n".to_vec();
        buffer.extend(frame_line('Q', 7, b"{\"method\":\"pane.list\"}", "\r\n"));
        buffer.extend(b"HNB R 8 ");
        let frames = take_frames(&mut buffer);
        assert_eq!(
            frames,
            vec![Frame {
                kind: 'Q',
                id: 7,
                body: b"{\"method\":\"pane.list\"}".to_vec()
            }]
        );
        assert_eq!(buffer, b"HNB R 8 ");
    }

    #[test]
    fn only_methods_a_plugin_pane_needs_go_through() {
        assert!(allowed(br#"{"id":"1","method":"pane.list","params":{}}"#).is_ok());
        // A navigator there reads the tree and goes to a workspace.
        for method in ["session.snapshot", "workspace.focus"] {
            assert!(
                allowed(format!(r#"{{"method":"{method}"}}"#).as_bytes()).is_ok(),
                "{method}"
            );
        }
        for method in [
            "server.stop",
            "plugin.action.invoke",
            "config.set",
            "worktree.remove",
            // It makes a worktree (and runs git) on this machine.
            "worktree.open",
        ] {
            let refused = allowed(format!(r#"{{"method":"{method}"}}"#).as_bytes()).unwrap_err();
            assert!(
                String::from_utf8_lossy(&refused).contains("forbidden"),
                "{method}"
            );
        }
        assert!(allowed(b"not json").is_err());
    }

    #[test]
    fn a_remote_install_writes_the_plugin_and_verified_binaries() {
        let plugin = RemotePlugin {
            id: "side".into(),
            version: "1.2.3".into(),
            files: vec![
                ("herdr-plugin.toml".into(), b"id = \"side\"\n".to_vec()),
                ("run.sh".into(), b"exec bin/side\n".to_vec()),
            ],
            spec: RemoteSpec {
                archive: Some("https://example.test/v{version}/side-{target}.tar.gz".into()),
                sha256sums: Some("https://example.test/v{version}/SHA256SUMS".into()),
                binary: Some("bin/side".into()),
                install_as: None,
                files: vec!["run.sh".into()],
            },
        };
        let script = install_script(
            Some(Release {
                repo: "owner/repo",
                tag: "tag-1",
                time: 1,
            }),
            &[plugin],
        );
        assert!(script.contains("https://github.com/owner/repo/releases/download/tag-1"));
        assert!(script.contains("herdr-native-linux-$arch"));
        assert!(script.contains(r#"archive="https://example.test/v1.2.3/side-$target.tar.gz""#));
        assert!(script.contains(&format!("'{}'", encode(b"exec bin/side\n"))));
        assert!(script.contains(r#"mv -f "$tmp/unpack/bin/side" "$base/plugins/side"/'bin/side'"#));
        // No release: the plugin alone.
        assert!(!install_script(None, &[]).contains("releases/download"));
        // sh accepts it.
        let checked = std::process::Command::new("sh")
            .arg("-n")
            .arg("-c")
            .arg(&script)
            .status()
            .unwrap();
        assert!(checked.success());
    }

    #[test]
    fn remote_paths_and_urls_stay_plain() {
        assert!(plain_path("bin/side") && plain_path("scripts/run.sh"));
        for bad in ["", "/etc/passwd", "../x", "a/../b", "a b", "a'b", "./x"] {
            assert!(!plain_path(bad), "{bad}");
        }
        assert!(plain_url(
            "https://github.com/a/b/releases/download/v1/x.tar.gz"
        ));
        assert!(!plain_url("http://x") && !plain_url("https://x/'y") && !plain_url("https://x y"));
        assert!(plain_id("herdr-sidebar") && !plain_id("a/b") && !plain_id("a'b"));
    }

    #[test]
    fn a_plugin_is_set_up_remotely_only_as_its_manifest_asks() {
        let root = std::env::temp_dir().join(format!("hn-remote-spec-{}", std::process::id()));
        std::fs::create_dir_all(root.join("scripts")).unwrap();
        let manifest = root.join("herdr-plugin.toml");
        std::fs::write(&manifest, "id = \"side\"\n[remote]\nfiles = [\"scripts/run.sh\", \"../secret\"]\nbinary = \"bin/side\"\n").unwrap();
        std::fs::write(root.join("scripts/run.sh"), "exec bin/side\n").unwrap();
        let plugin = remote_plugin("side", "1.0.0", &root, &manifest).unwrap();
        let names: Vec<&str> = plugin.files.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(names, ["herdr-plugin.toml", "scripts/run.sh"]);
        assert_eq!(plugin.spec.binary.as_deref(), Some("bin/side"));
        // No [remote]: nothing to set up there.
        std::fs::write(&manifest, "id = \"side\"\n").unwrap();
        assert!(remote_plugin("side", "1.0.0", &root, &manifest).is_none());
        let _ = std::fs::remove_dir_all(&root);
    }
}
