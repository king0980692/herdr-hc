#!/bin/sh
# herdr-update: install this fork's newest herdr-native release, then restart
# the servers this machine runs.
#
#   herdr-update                 # newest herdr-hc-* prerelease
#   herdr-update --tag TAG       # a specific release
#   herdr-update --dry-run       # download and verify, change nothing
#   herdr-update --no-restart    # install only
#   herdr-update --install-self  # copy this script to ~/.local/bin/herdr-update
#
# The viewer binary (what you launch) and the helper
# (~/.local/share/herdr-native/bin, used when another machine views this one)
# are both replaced. Programs keep running in hc; only herdr-native restarts.
set -eu

# The server started below inherits this PATH. A non-interactive shell may not
# include ~/.local/bin, where hc and the viewer usually live; without it the
# restarted server cannot spawn hc and every workspace create fails.
PATH="$HOME/.local/bin:$PATH"
export PATH

REPO=${HERDR_UPDATE_REPO:-king0980692/herdr-native}
INSTALL_SELF_DIR=${HERDR_UPDATE_SELF_DIR:-$HOME/.local/bin}

TAG=""
RESTART=1
DRY=0
INSTALL_SELF=0

usage() {
    sed -n '2,15p' "$0" | sed 's/^# \{0,1\}//'
    exit "${1:-0}"
}

while [ $# -gt 0 ]; do
    case "$1" in
        --tag) [ $# -ge 2 ] || usage 2; TAG=$2; shift 2 ;;
        --tag=*) TAG=${1#*=}; shift ;;
        --no-restart) RESTART=0; shift ;;
        --dry-run) DRY=1; shift ;;
        --install-self) INSTALL_SELF=1; shift ;;
        -h|--help) usage 0 ;;
        *) printf 'herdr-update: unknown option %s\n' "$1" >&2; usage 2 ;;
    esac
done

say() { printf 'herdr-update: %s\n' "$*"; }
die() { printf 'herdr-update: %s\n' "$*" >&2; exit 1; }

# Run the app without the pane variables a nested shell inherits, which would
# otherwise make it answer as a remote plugin pane.
app() {
    env -u HERDR_SOCKET_PATH -u HERDR_CLIENT_SOCKET_PATH -u HERDR_PANE_ID \
        -u HERDR_WORKSPACE_ID -u HERDR_TAB_ID -u HERDR_ENV \
        -u HC_TERMINAL_SOCKET -u HC_TERMINAL_ID -u HC_SCOPE "$@"
}

os=$(uname -s 2>/dev/null || true)
arch=$(uname -m 2>/dev/null || true)
case "$os" in
    Linux) platform=linux ;;
    Darwin) platform=macos ;;
    *) die "unsupported OS: $os (Linux and macOS only)" ;;
esac
case "$arch" in
    x86_64|amd64) machine=x86_64 ;;
    aarch64|arm64) machine=aarch64 ;;
    *) die "unsupported architecture: $arch" ;;
esac
asset="herdr-native-$platform-$machine"

sha() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$1" | awk '{print tolower($1)}'
    elif command -v shasum >/dev/null 2>&1; then
        shasum -a 256 "$1" | awk '{print $1}'
    else
        die "needs sha256sum or shasum"
    fi
}

iso_epoch() {
    if date -u -d "$1" +%s >/dev/null 2>&1; then
        date -u -d "$1" +%s
    elif date -u -j -f "%Y-%m-%dT%H:%M:%SZ" "$1" +%s >/dev/null 2>&1; then
        date -u -j -f "%Y-%m-%dT%H:%M:%SZ" "$1" +%s
    else
        printf '0'
    fi
}

real_path() {
    path=$1
    while [ -L "$path" ]; do
        link=$(readlink "$path")
        case "$link" in
            /*) path=$link ;;
            *) path=$(dirname "$path")/$link ;;
        esac
    done
    printf '%s\n' "$path"
}

find_viewer() {
    for candidate in \
        "$(command -v herdr-native 2>/dev/null || true)" \
        "$(command -v herdr 2>/dev/null || true)" \
        "$HOME/.local/bin/herdr-native"
    do
        if [ -n "$candidate" ] && [ -e "$candidate" ]; then
            printf '%s\n' "$candidate"
            return 0
        fi
    done
    return 1
}

release_json=""
if [ -z "$TAG" ]; then
    release_json=$(curl -fsSL "https://api.github.com/repos/$REPO/releases?per_page=30" 2>/dev/null || true)
    TAG=$(printf '%s' "$release_json" \
        | grep -o '"tag_name": *"herdr-hc-[^"]*"' \
        | head -n 1 \
        | sed 's/.*"\(herdr-hc-[^"]*\)"/\1/' || true)
    [ -n "$TAG" ] || die "could not find a herdr-hc-* release for $REPO"
else
    release_json=$(curl -fsSL "https://api.github.com/repos/$REPO/releases/tags/$TAG" 2>/dev/null || true)
fi

published=$(printf '%s' "$release_json" \
    | grep -o '"published_at": *"[^"]*"' \
    | head -n 1 \
    | sed 's/.*"\([^"]*\)"/\1/' || true)
release_time=0
[ -n "$published" ] && release_time=$(iso_epoch "$published")

url="https://github.com/$REPO/releases/download/$TAG"
say "release $TAG ($platform-$machine)"

tmp=$(mktemp -d) || die "no temporary directory"
trap 'rm -rf "$tmp"' EXIT INT TERM
curl -fsSL -o "$tmp/SHA256SUMS" "$url/SHA256SUMS" || die "SHA256SUMS of $TAG unavailable"
curl -fsSL -o "$tmp/herdr-native" "$url/$asset" || die "$asset of $TAG unavailable"

expected=$(grep -E "^[0-9a-fA-F]{64} [ *]$asset\$" "$tmp/SHA256SUMS" \
    | awk '{print tolower($1)}' | head -n 1)
[ -n "$expected" ] || die "no checksum for $asset in $TAG"
actual=$(sha "$tmp/herdr-native")
[ "$expected" = "$actual" ] || die "$asset does not match SHA256SUMS"
say "verified $actual"

install_binary() {
    source=$1
    target=$2
    if [ "$DRY" = 1 ]; then
        say "would install $target"
        return 0
    fi
    mkdir -p "$(dirname "$target")"
    if [ -f "$target" ]; then
        cp -p "$target" "$target.before-$TAG" 2>/dev/null || true
    fi
    install -m 0755 "$source" "$target"
    say "installed $target"
}

# The helper another machine's viewer installs and runs here.
base="$HOME/.local/share/herdr-native/bin"
install_binary "$tmp/herdr-native" "$base/herdr-native"
if [ "$DRY" != 1 ]; then
    printf '%s' "$TAG" > "$base/.release"
    printf '%s' "$release_time" > "$base/.release-time"
fi

# The viewer this machine launches, through whatever symlink it hides behind.
viewer=""
if found=$(find_viewer); then
    viewer=$(real_path "$found")
fi
if [ -n "$viewer" ] && [ "$viewer" != "$base/herdr-native" ]; then
    install_binary "$tmp/herdr-native" "$viewer"
else
    say "no viewer on PATH; helper only"
fi

if [ "$DRY" = 1 ]; then
    say "dry run; nothing changed"
    exit 0
fi

if [ "${HERDR_UPDATE_INSTALL:-0}" = 1 ]; then
    INSTALL_SELF=1
fi
if [ "$INSTALL_SELF" = 1 ]; then
    mkdir -p "$INSTALL_SELF_DIR"
    target="$INSTALL_SELF_DIR/herdr-update"
    if [ -f "$0" ] && [ -r "$0" ] && [ "$0" != "sh" ]; then
        install -m 0755 "$0" "$target"
    else
        # Piped through sh: fetch the same script from the repository.
        curl -fsSL -o "$target" "https://raw.githubusercontent.com/$REPO/fix/linux-hc-process-facts/scripts/update.sh" \
            || die "could not fetch the update script"
        chmod 0755 "$target"
    fi
    say "installed $target"
fi

if [ "$RESTART" = 1 ] && [ -n "$viewer" ]; then
    bin=$viewer
    names=$(app "$bin" session list --json 2>/dev/null \
        | grep -o '"name": *"[^"]*"' \
        | sed 's/.*"\([^"]*\)"/\1/' || true)
    for name in $names; do
        app "$bin" session stop "$name" >/dev/null 2>&1 || true
    done
    if command -v setsid >/dev/null 2>&1 && setsid --fork true >/dev/null 2>&1; then
        app setsid --fork "$bin" server </dev/null >/dev/null 2>&1 &
    else
        ( app nohup "$bin" server </dev/null >/dev/null 2>&1 & )
    fi
    say "restarted the servers here; relaunch herdr"
else
    say "helper updated; no viewer here to restart"
fi
