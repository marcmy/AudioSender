#!/bin/bash
# Wraps a compiled program into AudioSender.app and puts that into a disk image.
#
#   packaging/macos/package.sh target/aarch64-apple-darwin/release/audio_sender arm64
#
# Signs with the identity in $CODESIGN_IDENTITY, or ad hoc without one. Ad hoc is enough to run
# on Apple silicon, but Gatekeeper then asks the user to confirm the first start.
set -euo pipefail

binary=$1
arch=$2
here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/../.." && pwd)
version=$(sed -n 's/^version = "\(.*\)"/\1/p' "$root/Cargo.toml" | head -1)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

app="$work/image/AudioSender.app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources" "$root/dist"
cp "$binary" "$app/Contents/MacOS/audio_sender"
chmod 755 "$app/Contents/MacOS/audio_sender"
sed "s/@VERSION@/$version/g" "$here/Info.plist" > "$app/Contents/Info.plist"
plutil -lint "$app/Contents/Info.plist"
# macOS ends a program that opens the microphone without saying why it needs it.
plutil -extract NSMicrophoneUsageDescription raw "$app/Contents/Info.plist" > /dev/null

iconset="$work/AudioSender.iconset"
mkdir "$iconset"
for size in 16 32 128 256 512; do
    sips -z $size $size "$root/src/logo.png" --out "$iconset/icon_${size}x${size}.png" > /dev/null
    double=$((size * 2))
    sips -z $double $double "$root/src/logo.png" \
        --out "$iconset/icon_${size}x${size}@2x.png" > /dev/null
done
iconutil -c icns "$iconset" -o "$app/Contents/Resources/AudioSender.icns"

identity=${CODESIGN_IDENTITY:--}
options=(--force --sign "$identity")
if [ "$identity" != "-" ]; then
    # Both are required for notarisation. The hardened runtime needs the microphone allowed.
    options+=(--options runtime --timestamp --entitlements "$here/AudioSender.entitlements")
fi
codesign "${options[@]}" "$app"
codesign --verify --strict --verbose=2 "$app"

ln -s /Applications "$work/image/Applications"
image="$root/dist/AudioSender-$version-macos-$arch.dmg"
rm -f "$image"
# Either step fails now and then with "Resource busy" or "temporarily unavailable", because the
# system is still looking at the new files.
for attempt in 1 2 3 4 5; do
    if hdiutil create -volname AudioSender -srcfolder "$work/image" -format UDZO -ov "$image" &&
        { sleep 1; hdiutil verify "$image"; }; then
        break
    fi
    [ "$attempt" -lt 5 ] || exit 1
    sleep 5
done
echo "$image"
