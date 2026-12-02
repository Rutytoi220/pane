#!/bin/sh
# pane one-line installer.
#
#   curl -fsSL https://raw.githubusercontent.com/Rutytoi220/pane/main/install.sh | sh
#
# Downloads the latest GitHub release archive for the host architecture
# (x86_64 or aarch64) and installs `pane` to ~/.local/bin plus the desktop entry
# to ~/.local/share/applications.
#
# Pass --from-source to build from a local clone instead of downloading a release.
set -eu

REPO="Rutytoi220/pane"
BIN_DIR="${HOME}/.local/bin"
APP_DIR="${HOME}/.local/share/applications"
FROM_SOURCE=0

usage() {
    cat <<EOF
pane installer

Usage: install.sh [--from-source] [--help]

  --from-source   Build pane from source (requires git + a Rust toolchain)
  --help          Show this help

Installs:
  ${BIN_DIR}/pane
  ${APP_DIR}/pane.desktop
EOF
}

for arg in "$@"; do
    case "$arg" in
        --from-source) FROM_SOURCE=1 ;;
        --help|-h) usage; exit 0 ;;
        *) echo "install.sh: unknown argument: $arg" >&2; usage >&2; exit 2 ;;
    esac
done

need() {
    command -v "$1" >/dev/null 2>&1 || {
        echo "install.sh: required command '$1' not found" >&2
        exit 1
    }
}

# Map the host CPU architecture to a release target triple.
detect_target() {
    arch="$(uname -m)"
    case "$arch" in
        x86_64|amd64)   echo "x86_64-unknown-linux-gnu" ;;
        aarch64|arm64)  echo "aarch64-unknown-linux-gnu" ;;
        *)
            echo "install.sh: unsupported architecture: ${arch} (supported: x86_64, aarch64)" >&2
            exit 1
            ;;
    esac
}

install_desktop_entry() {
    mkdir -p "$APP_DIR"
    cat > "$APP_DIR/pane.desktop" <<'DESKTOP'
[Desktop Entry]
Type=Application
Name=pane
GenericName=Remote Workspace
Comment=Zero-daemon remote desktop workspace over SSH
Exec=pane
Icon=utilities-terminal
Terminal=false
Categories=Network;RemoteAccess;
Keywords=ssh;remote;desktop;terminal;workspace;
StartupNotify=true
DESKTOP
    chmod 0644 "$APP_DIR/pane.desktop"
}

install_binary() {
    src="$1"
    mkdir -p "$BIN_DIR"
    install -m 0755 "$src" "$BIN_DIR/pane"
}

build_from_source() {
    need git
    need cargo
    tmp="$(mktemp -d)"
    trap 'rm -rf "$tmp"' EXIT INT TERM
    echo "==> Cloning ${REPO}..."
    git clone --depth 1 "https://github.com/${REPO}.git" "$tmp/pane"
    cd "$tmp/pane"
    echo "==> Building static pane-host (musl)..."
    rustup target add x86_64-unknown-linux-musl >/dev/null 2>&1 || true
    cargo build --release -p pane-host --target x86_64-unknown-linux-musl
    echo "==> Building pane-client..."
    cargo build --release -p pane-client
    install_binary "target/release/pane"
}

download_release() {
    need curl
    need tar
    TARGET="$(detect_target)"
    echo "==> Detected target: ${TARGET}"
    echo "==> Resolving latest release..."
    tag="$(curl -fsSLI -o /dev/null -w '%{url_effective}' \
        "https://github.com/${REPO}/releases/latest" | sed -E 's#.*/tag/##')"
    if [ -z "$tag" ] || [ "$tag" = "releases/latest" ]; then
        echo "install.sh: could not resolve latest release tag" >&2
        exit 1
    fi
    echo "==> Latest release: ${tag}"

    asset="pane-${TARGET}.tar.gz"
    base="https://github.com/${REPO}/releases/download/${tag}/${asset}"
    tmp="$(mktemp -d)"
    trap 'rm -rf "$tmp"' EXIT INT TERM

    echo "==> Downloading ${asset}..."
    curl -fsSL "$base" -o "$tmp/$asset"

    if curl -fsSL "${base}.sha256" -o "$tmp/${asset}.sha256" 2>/dev/null; then
        echo "==> Verifying SHA256..."
        ( cd "$tmp" && sha256sum -c "${asset}.sha256" )
    else
        echo "==> (checksum unavailable, skipping verification)"
    fi

    tar -xzf "$tmp/$asset" -C "$tmp"
    install_binary "$tmp/pane"
}

if [ "$FROM_SOURCE" -eq 1 ]; then
    build_from_source
else
    download_release
fi

install_desktop_entry

echo ""
echo "==> pane installed to ${BIN_DIR}/pane"
echo "==> Desktop entry installed to ${APP_DIR}/pane.desktop"
case ":${PATH}:" in
    *":${BIN_DIR}:"*) ;;
    *) echo "==> Add ${BIN_DIR} to your PATH, e.g.: export PATH=\"${BIN_DIR}:\$PATH\"" ;;
esac
