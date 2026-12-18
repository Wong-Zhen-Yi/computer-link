#!/bin/bash
# Build in user space. Only the explicit install/remove steps need elevation.
set -euo pipefail
cd "$(dirname "$0")"
[[ $(uname -s) == Darwin ]] || { echo "Run this on a Mac." >&2; exit 1; }
name=ComputerLinkMic.driver
dest=/Library/Audio/Plug-Ins/HAL/$name
case ${1:-build} in
    remove)
        sudo rm -rf "$dest"
        echo "Restart the Mac to unload Computer Link Microphone."
        exit 0 ;;
    build|install) ;;
    *) echo "Usage: $0 [build|install|remove]" >&2; exit 2 ;;
esac
out="$(cd ../../.. && pwd)/target/microphone"
mkdir -p "$out"
work=$(mktemp -d "$out/build.XXXXXXXX")
trap 'rm -rf "$work"' EXIT
lib="$PWD/libASPL"

bundle="$work/$name"
mkdir -p "$bundle/Contents/"{MacOS,Resources}
cp Info.plist "$bundle/Contents/"
cp "$lib"/LICENSE* "$bundle/Contents/Resources/"
xcrun clang++ -std=c++17 -O2 -bundle -arch arm64 -arch x86_64 \
    -I"$lib/include" Driver.cpp "$lib"/src/*.cpp \
    -framework CoreFoundation -framework CoreAudio \
    -o "$bundle/Contents/MacOS/ComputerLinkMic"
codesign --force --sign "${CODESIGN_ID:--}" "$bundle"
codesign --verify --strict "$bundle"
rm -rf "$out/$name"
mv "$bundle" "$out/$name"
echo "Built $out/$name"
if [[ ${1:-build} == install ]]; then
    sudo mkdir -p /Library/Audio/Plug-Ins/HAL
    sudo ditto "$out/$name" "$dest"
    sudo chown -R root:wheel "$dest"
    echo "Restart the Mac, then select Computer Link Microphone in the recording app."
fi
