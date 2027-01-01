#!/usr/bin/env bash
# Unpack the arm64 GTK/WebKit pkg-config files into a private directory, so that
# `soldr lint` on Linux x86 can run Clippy for aarch64-unknown-linux-gnu.
#
# Installing the arm64 -dev packages beside the amd64 ones is not possible (apt
# has to remove packages), and a check build only needs pkg-config to answer.
# The host's apt configuration and installed packages are left alone.
#
# Usage: arm64_pkgconfig_sysroot.sh DIR   (DIR must be an absolute path)
set -euo pipefail

root=$1
work=$root/apt
mkdir -p "$work/state/lists/partial" "$work/cache/archives/partial" "$work/debs" "$root/sysroot"

# shellcheck source=/dev/null
. /etc/os-release
printf 'deb [arch=arm64 signed-by=/usr/share/keyrings/ubuntu-archive-keyring.gpg] http://ports.ubuntu.com/ubuntu-ports/ %s main universe\n' \
  "$VERSION_CODENAME" "$VERSION_CODENAME-updates" "$VERSION_CODENAME-security" >"$work/sources.list"

opts=(
  -o "Dir::Etc::sourcelist=$work/sources.list"
  -o "Dir::Etc::sourceparts=-"
  -o "Dir::State=$work/state"
  -o "Dir::State::status=/dev/null"
  -o "Dir::Cache=$work/cache"
  -o "APT::Architecture=arm64"
  -o "APT::Architectures::=arm64"
)

apt-get "${opts[@]}" update -qq
apt-cache "${opts[@]}" depends --recurse --no-recommends --no-suggests --no-conflicts \
  --no-breaks --no-replaces --no-enhances \
  libgtk-3-dev libwebkit2gtk-4.1-dev libayatana-appindicator3-dev librsvg2-dev |
  grep -E '^[a-z0-9][^ ]*-(multi)?dev(:[a-z0-9]+)?$' | sort -u >"$work/packages"
# gdk-pixbuf's .pc file requires shared-mime-info's, which is not a -dev package.
echo shared-mime-info >>"$work/packages"
(cd "$work/debs" && xargs apt-get "${opts[@]}" download -qq <"$work/packages")
for deb in "$work"/debs/*.deb; do
  dpkg-deb -x "$deb" "$root/sysroot"
done

# Fail here, with pkg-config's own message, and not later inside a build script.
libdir=$root/sysroot/usr
PKG_CONFIG_LIBDIR="$libdir/lib/aarch64-linux-gnu/pkgconfig:$libdir/lib/pkgconfig:$libdir/share/pkgconfig" \
  pkg-config --print-errors --cflags --libs gtk+-3.0 webkit2gtk-4.1 javascriptcoregtk-4.1 \
  libsoup-3.0 ayatana-appindicator3-0.1 librsvg-2.0 >/dev/null
