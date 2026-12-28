#!/bin/bash
# Makes the files that people download:
#   packaging/linux/package.sh <program> <version> <build> <folder for the results>
# Debian, Ubuntu and Mint open the .deb with a double click. The .tar.gz is for all others.
set -euo pipefail
program=$1 version=$2 build=$3 results=$4
here=$(cd "$(dirname "$0")" && pwd)
name=popdesk-$version-build-$build
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
mkdir -p "$results"
results=$(cd "$results" && pwd)

root=$work/root
install -Dm755 "$program" "$root/usr/bin/popdesk"
strip "$root/usr/bin/popdesk"
install -Dm644 "$here/popdesk.desktop" "$root/usr/share/applications/popdesk.desktop"
install -Dm644 "$here/../../assets/popdesk.svg" "$root/usr/share/icons/hicolor/scalable/apps/popdesk.svg"

# The libraries it's linked to, in the versions that this system has or newer.
mkdir "$work/debian"
echo 'Source: popdesk' > "$work/debian/control"
linked=$(cd "$work" && dpkg-shlibdeps -O "root/usr/bin/popdesk" | sed -n 's/^shlibs:Depends=//p')
# These are only looked for while it runs. Without the certificates it trusts no server.
loaded='ca-certificates, libvulkan1, mesa-vulkan-drivers | vulkan-icd, libegl1, libwayland-client0, libwayland-egl1'
mkdir "$root/DEBIAN"
cat > "$root/DEBIAN/control" <<CONTROL
Package: popdesk
Version: $version.$build
Architecture: $(dpkg --print-architecture)
Maintainer: popdesk <popdesk@users.noreply.github.com>
Section: net
Priority: optional
Installed-Size: $(du -sk "$root/usr" | cut -f1)
Depends: $linked, $loaded
Description: See and use another computer
 Connects two computers directly and encrypted, with a code that's only valid once.
CONTROL
dpkg-deb --root-owner-group -Zxz --build "$root" "$results/$name.deb"

mkdir "$work/$name"
cp "$root/usr/bin/popdesk" "$here/popdesk.desktop" "$here/../../assets/popdesk.svg" "$work/$name/"
tar -C "$work" --owner=0 --group=0 -czf "$results/$name.tar.gz" "$name"
