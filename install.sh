#!/bin/sh
# Installs Klinke for the current user and starts the setup.
#
# The quick way, on any distribution (x86-64 or ARM64), no toolchain needed:
#
#   curl -fsSL https://github.com/mcdax/klinke/releases/latest/download/install.sh | sh
#
# That downloads the latest release, checks it against its checksum and puts
# `klinke` into ~/.local/bin. Run from a checkout of the sources, the
# script builds from them instead, with cargo or with Nix.
#
#   --no-setup      install only; do not start `klinke setup`
#   --download      download the release even inside a checkout
#   --source        build from the sources this script lies in
#   --version TAG   a particular release, e.g. v0.1.0 (default: the latest)
#
# Nothing here needs root. To remove Klinke again: `klinke uninstall`,
# then delete the program (the script says where it put it).

set -eu

REPO="${KLINKE_REPO:-mcdax/klinke}"
BIN_DIR="${KLINKE_BIN_DIR:-$HOME/.local/bin}"

say() { printf '%s\n' "$*"; }
fail() { printf 'install.sh: %s\n' "$*" >&2; exit 1; }
have() { command -v "$1" >/dev/null 2>&1; }

# Where this script lies, if it is a file and not a pipe from curl.
here=""
case "$0" in
    */*) [ -f "$0" ] && here="$(cd "$(dirname "$0")" && pwd)" ;;
esac

run_setup=yes
mode=""
version=""
while [ $# -gt 0 ]; do
    case "$1" in
        --no-setup) run_setup=no ;;
        --download) mode=download ;;
        --source) mode=source ;;
        --version) [ $# -ge 2 ] || fail "--version needs a release, e.g. v0.1.0"; version="$2"; shift ;;
        -h|--help) sed -n '2,18p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
        *) fail "unknown option $1 (see --help)" ;;
    esac
    shift
done
if [ -z "$mode" ]; then
    if [ -n "$here" ] && [ -f "$here/Cargo.toml" ]; then mode=source; else mode=download; fi
fi

# fetch URL FILE
fetch() {
    if have curl; then
        curl -fsSL -o "$2" "$1"
    elif have wget; then
        wget -q -O "$2" "$1"
    else
        fail "curl or wget is needed to download Klinke"
    fi
}

from_source_hint="  git clone https://github.com/$REPO && cd $(basename "$REPO") && ./install.sh"

install_download() {
    case "$(uname -s)" in
        Linux) ;;
        *) fail "Klinke runs on Linux; this is $(uname -s)" ;;
    esac
    case "$(uname -m)" in
        x86_64|amd64) arch=x86_64 ;;
        aarch64|arm64) arch=aarch64 ;;
        *) fail "there is no ready-made Klinke for $(uname -m). Build it from the sources:
$from_source_hint" ;;
    esac
    have tar || fail "tar is needed to unpack Klinke"
    have sha256sum || fail "sha256sum is needed to check the download"

    if [ -n "${KLINKE_DOWNLOAD_BASE:-}" ]; then
        base="$KLINKE_DOWNLOAD_BASE"
    elif [ -n "$version" ]; then
        base="https://github.com/$REPO/releases/download/$version"
    else
        base="https://github.com/$REPO/releases/latest/download"
    fi
    name="klinke-$arch-linux.tar.gz"
    work="$(mktemp -d)"
    trap 'rm -rf "$work"' EXIT

    say "Downloading Klinke for $arch…"
    fetch "$base/$name" "$work/$name" || fail "could not download $base/$name
If no release has been published yet, build from the sources instead:
$from_source_hint"
    fetch "$base/$name.sha256" "$work/$name.sha256" || fail "could not download the checksum $base/$name.sha256"
    (cd "$work" && sha256sum -c "$name.sha256" >/dev/null 2>&1) || fail "the download does not match its checksum; not installing it"
    tar -xzf "$work/$name" -C "$work"
    [ -f "$work/klinke" ] || fail "the download does not contain the program"

    mkdir -p "$BIN_DIR"
    # Over a running Klinke too: replace the file, do not write into it.
    cp "$work/klinke" "$BIN_DIR/.klinke.new"
    chmod 755 "$BIN_DIR/.klinke.new"
    mv -f "$BIN_DIR/.klinke.new" "$BIN_DIR/klinke"
    bin="$BIN_DIR/klinke"
    removal="rm $bin"
}

install_source() {
    [ -n "$here" ] && [ -f "$here/Cargo.toml" ] || fail "--source needs the sources: run it as ./install.sh inside a checkout"
    cd "$here"
    if have cargo && have rustc && have cc; then
        [ "$(basename "$BIN_DIR")" = bin ] || fail "KLINKE_BIN_DIR has to end in /bin to build with cargo"
        say "Building Klinke with cargo. The first build takes a minute or two…"
        cargo install --path . --locked --root "$(dirname "$BIN_DIR")"
        bin="$BIN_DIR/klinke"
        removal="rm $bin"
    elif have nix; then
        # No C linker here, but Nix can build it. A clean copy of the sources
        # goes in, so that neither build output nor untracked files matter.
        # Without the window, as with cargo: its libraries are a big download.
        say "Building Klinke with Nix. The first build takes a few minutes…"
        copy="$(mktemp -d)"
        trap 'rm -rf "$copy"' EXIT
        tar --exclude=./target --exclude=./.git --exclude=./result -cf - . | tar -xf - -C "$copy"
        nixx() { nix --extra-experimental-features 'nix-command flakes' "$@"; }
        out="$(nixx build --no-link --print-out-paths "path:$copy#without-window")"
        # Replace an earlier version in the profile, if there is one.
        nixx profile remove klinke >/dev/null 2>&1 || true
        # Newer Nix calls it "add"; older ones only know "install".
        nixx profile add "$out" 2>/dev/null || nixx profile install "$out"
        bin="$HOME/.nix-profile/bin/klinke"
        removal="nix profile remove klinke"
    else
        say "Building Klinke needs Rust and a C linker:"
        say "  Debian/Ubuntu:  sudo apt install cargo build-essential"
        say "  Fedora:         sudo dnf install cargo gcc"
        say "  Arch:           sudo pacman -S rust base-devel"
        say "Or skip building and take the ready-made program: ./install.sh --download"
        exit 1
    fi
}

case "$mode" in
    download) install_download ;;
    source) install_source ;;
esac

[ -x "$bin" ] || fail "$bin is not there; something went wrong above"
say ""
say "Installed: $bin ($("$bin" --version 2>/dev/null || echo 'version unknown'))"
case ":$PATH:" in
    *":$(dirname "$bin"):"*) ;;
    *) say "Note: $(dirname "$bin") is not on your PATH yet. Most shells add it at the next login;"
       say "      until then, call Klinke by its full path." ;;
esac
say "To remove it later: $bin uninstall && $removal"
say ""

if [ "$run_setup" = no ]; then
    say "Next: $bin setup"
    exit 0
fi
# Piped from curl, the script itself is on stdin; the questions need the terminal.
if [ -t 0 ]; then
    exec "$bin" setup
elif (exec </dev/tty) 2>/dev/null; then
    exec "$bin" setup </dev/tty
else
    say "Next: $bin setup"
fi
