#!/bin/bash
# Makes the file that people download:
#   packaging/macos/package.sh <program> <version> <build> <folder for the results>
set -euo pipefail
program=$1 version=$2 build=$3 results=$4
here=$(cd "$(dirname "$0")" && pwd)
name=popdesk-$version-build-$build
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
mkdir -p "$results"

app=$work/disk/popdesk.app
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources" "$work/popdesk.iconset"
cp "$program" "$app/Contents/MacOS/popdesk"
strip "$app/Contents/MacOS/popdesk"
sed "s/VERSION/$version/; s/BUILD/$build/" "$here/Info.plist" > "$app/Contents/Info.plist"
plutil -lint "$app/Contents/Info.plist"
for size in 16 32 128 256 512; do
  sips -z $size $size "$here/icon.png" --out "$work/popdesk.iconset/icon_${size}x$size.png" >/dev/null
  double=$((size * 2))
  sips -z $double $double "$here/icon.png" --out "$work/popdesk.iconset/icon_${size}x$size@2x.png" >/dev/null
done
iconutil -c icns "$work/popdesk.iconset" -o "$app/Contents/Resources/popdesk.icns"

# Signed by nobody in particular. Macs with Apple's own processors start nothing else.
codesign --force --sign - "$app"
codesign --verify --strict "$app"

# People drag popdesk onto the folder next to it.
ln -s /Applications "$work/disk/Applications"
# "Resource busy" when the system is still looking through the new files, so it tries again.
try=1
until hdiutil create -volname popdesk -srcfolder "$work/disk" -format UDZO -ov "$results/$name.dmg" >/dev/null; do
  [ $try -lt 5 ] || exit 1
  try=$((try + 1))
  sleep 5
done
