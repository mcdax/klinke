#!/bin/sh
# Builds what a release consists of for one architecture:
#
#   packaging/build-release.sh x86_64-unknown-linux-musl dist
#
#   dist/klinke-x86_64-linux.tar.gz (+ .sha256)   the static program
#   dist/klinke_0.1.0-1_amd64.deb                 for Debian, Ubuntu…
#   dist/klinke-0.1.0-1.x86_64.rpm                for Fedora, openSUSE…
#
# The release workflow runs this; it works the same on any machine with
# rustup and, for the window, the headers of GTK 4, libadwaita and WebKitGTK
# (Debian: libgtk-4-dev libadwaita-1-dev libwebkitgtk-6.0-dev).
#
# The program is linked statically against musl, so it runs on any
# distribution, whatever its C library. The window is only in the packages. It
# needs the libraries of the distribution, at least as new as those it was
# built with: build on the oldest distribution that has them, Ubuntu 24.04.

set -eu
target="${1:?give a target, e.g. x86_64-unknown-linux-musl}"
dist="${2:-dist}"
arch="${target%%-*}"
cd "$(dirname "$0")/.."

cargo build --release --locked --target "$target"
bin="target/$target/release/klinke"
# Static, or it would not start where the C library differs.
if command -v ldd >/dev/null 2>&1 && ldd "$bin" 2>&1 | grep -q '=>'; then
    echo "$bin is not statically linked" >&2
    exit 1
fi

# GTK can not be cross-compiled just like that.
if [ "$arch" != "$(uname -m)" ]; then
    echo "the window for $arch has to be built on $arch" >&2
    exit 1
fi
(cd window && CARGO_TARGET_DIR=target cargo build --release --locked)

mkdir -p "$dist"
stage="$(mktemp -d)"
trap 'rm -rf "$stage"' EXIT
cp "$bin" README.md LICENSE "$stage/"
tar -C "$stage" -czf "$dist/klinke-$arch-linux.tar.gz" klinke README.md LICENSE
(cd "$dist" && sha256sum "klinke-$arch-linux.tar.gz" > "klinke-$arch-linux.tar.gz.sha256")

command -v cargo-deb >/dev/null 2>&1 || cargo install --locked cargo-deb
command -v cargo-generate-rpm >/dev/null 2>&1 || cargo install --locked cargo-generate-rpm
cargo deb --no-build --no-strip --target "$target" --output "$dist"
cargo generate-rpm --target "$target" --output "$dist"

ls -l "$dist"
