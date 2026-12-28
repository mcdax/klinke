#!/bin/sh
# Tries what packaging/build-release.sh built, in clean containers of the
# distributions people use: does the static program start, do the packages
# install with what they depend on, does the installer do its job?
#
#   packaging/build-release.sh x86_64-unknown-linux-musl dist
#   cp install.sh dist/
#   mkdir dist/bad && cp dist/*.sha256 dist/bad/ && head -c 1000000 dist/klinke-x86_64-linux.tar.gz > dist/bad/klinke-x86_64-linux.tar.gz
#   python3 -m http.server 8123 --bind 127.0.0.1 -d dist &
#   packaging/try-in-containers.sh "$PWD/dist" alpine deb-ubuntu deb-debian rpm-fedora rpm-opensuse oneliner-arch oneliner-ubuntu
#
# Needs Docker. The installer tests fetch from 127.0.0.1:8123 on the host,
# so the containers use the host's network. `dist/bad` holds a download that
# does not match its checksum, which the installer has to refuse.

# The scripts below are meant to be expanded inside the containers.
# shellcheck disable=SC2016
set -u
DIST="${1:?give the directory with the artifacts}"
shift

run() {
    # run IMAGE SCRIPT
    image="$1"
    shift
    docker run --rm --network host -v "$DIST":/dist:ro "$image" sh -c "$*" 2>&1
}

for test in "$@"; do
    echo
    echo "=================== $test"
    case "$test" in
    alpine)
        # musl, nothing installed: the static program has to start anyway.
        run alpine:latest '
            tar -xzf /dist/klinke-x86_64-linux.tar.gz -C /tmp &&
            /tmp/klinke --version &&
            /tmp/klinke doctor | head -6'
        ;;
    deb-ubuntu)
        run ubuntu:26.10 '
            export DEBIAN_FRONTEND=noninteractive
            apt-get update -qq >/dev/null &&
            apt-get install -y -qq /dist/klinke_*_amd64.deb >/dev/null 2>&1 || { echo "INSTALL FAILED"; apt-get install -y /dist/klinke_*_amd64.deb | tail -15; exit 1; }
            klinke --version
            echo "-- libraries the window misses: $(ldd /usr/bin/klinke-window | grep -c "not found")"
            echo "-- depends:"; dpkg -s klinke | grep -E "^(Depends|Recommends|Maintainer|Section|Installed-Size):"
            echo "-- files:"; dpkg -L klinke | grep -v "/$" | grep -vE "^/usr(/share(/doc)?)?$"
            echo "-- brought along: $(command -v ffmpeg) $(command -v pactl)"
            echo "-- doctor:"; klinke doctor | sed -n "3,6p"
            apt-get remove -y -qq klinke >/dev/null 2>&1 && echo "-- removed; unit left behind: $(ls /usr/lib/systemd/user/klinke.service 2>/dev/null | wc -l)"'
        ;;
    deb-debian)
        run debian:stable-slim '
            export DEBIAN_FRONTEND=noninteractive
            apt-get update -qq >/dev/null &&
            apt-get install -y -qq /dist/klinke_*_amd64.deb >/dev/null 2>&1 || { echo "INSTALL FAILED"; apt-get install -y /dist/klinke_*_amd64.deb | tail -15; exit 1; }
            klinke --version
            echo "-- libraries the window misses: $(ldd /usr/bin/klinke-window | grep -c "not found")"
            echo "-- brought along: $(command -v ffmpeg) $(command -v pactl) $(pactl --version | head -1)"
            echo "-- doctor:"; klinke doctor | sed -n "3,6p"'
        ;;
    rpm-fedora)
        run fedora:latest '
            dnf install -y -q /dist/klinke-*.x86_64.rpm >/dev/null 2>&1 || { echo "INSTALL FAILED"; dnf install -y /dist/klinke-*.x86_64.rpm | tail -15; exit 1; }
            klinke --version
            echo "-- libraries the window misses: $(ldd /usr/bin/klinke-window | grep -c "not found")"
            echo "-- requires:"; rpm -qR klinke | grep -v rpmlib
            echo "-- files:"; rpm -ql klinke
            echo "-- ffmpeg from: $(rpm -qf /usr/bin/ffmpeg), pactl from: $(rpm -qf /usr/bin/pactl)"
            echo "-- doctor:"; klinke doctor | sed -n "3,6p"'
        ;;
    rpm-opensuse)
        run opensuse/tumbleweed:latest '
            zypper --non-interactive --quiet install --recommends --allow-unsigned-rpm /dist/klinke-*.x86_64.rpm >/dev/null 2>&1 || { echo "INSTALL FAILED"; zypper --non-interactive install --recommends --allow-unsigned-rpm /dist/klinke-*.x86_64.rpm | tail -15; exit 1; }
            klinke --version
            echo "-- libraries the window misses: $(ldd /usr/bin/klinke-window | grep -c "not found")"
            echo "-- ffmpeg from: $(rpm -qf /usr/bin/ffmpeg), pactl from: $(rpm -qf /usr/bin/pactl)"
            echo "-- doctor:"; klinke doctor | sed -n "3,6p"'
        ;;
    oneliner-arch)
        # As a new user would: nothing but curl, piped into sh.
        run archlinux:latest '
            curl -fsSL http://127.0.0.1:8123/install.sh | KLINKE_DOWNLOAD_BASE=http://127.0.0.1:8123 sh -s -- --no-setup
            echo "-- installed: $(ls -l ~/.local/bin/klinke | cut -d" " -f1,5)"
            ~/.local/bin/klinke doctor | sed -n "3,5p"'
        ;;
    oneliner-ubuntu)
        # wget instead of curl, a wrong checksum, and the setup offering to install what is missing.
        run ubuntu:26.10 '
            export DEBIAN_FRONTEND=noninteractive
            apt-get update -qq >/dev/null && apt-get install -y -qq wget ca-certificates bsdutils >/dev/null 2>&1
            wget -q -O /tmp/install.sh http://127.0.0.1:8123/install.sh
            echo "-- a tampered download:"
            KLINKE_DOWNLOAD_BASE=http://127.0.0.1:8123/bad sh /tmp/install.sh --no-setup; echo "   exit $?; installed: $(ls ~/.local/bin/klinke 2>/dev/null | wc -l)"
            echo "-- no such release:"
            KLINKE_DOWNLOAD_BASE=http://127.0.0.1:8123/nothing sh /tmp/install.sh --no-setup 2>&1 | head -3
            echo "-- the real one:"
            KLINKE_DOWNLOAD_BASE=http://127.0.0.1:8123 sh /tmp/install.sh --no-setup
            echo "-- setup in a terminal, answering yes to installing what is missing:"
            printf "y\n\n\n\n" | script -qec "$HOME/.local/bin/klinke setup" /dev/null > /tmp/setup.log 2>&1
            tr -d "\r" < /tmp/setup.log | grep -E "^(Klinke setup|\[|  [✓✗!]|  What is missing|  Run that|  Checking|error:)|It (talks|records)"
            echo "-- afterwards: $(command -v ffmpeg) $(command -v pactl)"'
        ;;
    *) echo "unknown test $test" ;;
    esac
done
