#!/bin/bash
# popdesk runs with the PipeWire of Ubuntu 22.04, but the Rust library for it can't read
# that old version's headers. This gets newer ones and links to the old version anyway:
#   packaging/linux/pipewire-headers.sh <folder>
#   PKG_CONFIG_PATH=<folder> cargo build
set -euo pipefail
version=1.0.5
mkdir -p "$1"
folder=$(cd "$1" && pwd)
git clone --quiet --depth 1 --branch "$version" \
  https://gitlab.freedesktop.org/pipewire/pipewire.git "$folder/source"
IFS=. read -r major minor micro <<< "$version"
sed "s/@PIPEWIRE_VERSION_MAJOR@/$major/; s/@PIPEWIRE_VERSION_MINOR@/$minor/
  s/@PIPEWIRE_VERSION_MICRO@/$micro/; s/@PIPEWIRE_API_VERSION@/0.3/" \
  "$folder/source/src/pipewire/version.h.in" > "$folder/source/src/pipewire/version.h"
system=$(pkg-config --variable pcfiledir libpipewire-0.3)
sed "s|^Cflags:.*|Cflags: -I$folder/source/src -D_REENTRANT|" \
  "$system/libpipewire-0.3.pc" > "$folder/libpipewire-0.3.pc"
sed "s|^Cflags:.*|Cflags: -I$folder/source/spa/include -D_REENTRANT|" \
  "$system/libspa-0.2.pc" > "$folder/libspa-0.2.pc"
