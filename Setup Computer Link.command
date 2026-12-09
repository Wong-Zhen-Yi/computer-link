#!/bin/bash
# Double-click on macOS to build (if needed) and set up Computer Link.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
cd "$SCRIPT_DIR"

# Ensure Homebrew (Apple Silicon and Intel) and Cargo are on PATH.
for dir in /opt/homebrew/bin /usr/local/bin "$HOME/.cargo/bin" "$HOME/.local/bin"; do
    if [ -d "$dir" ] && [[ ":$PATH:" != *":$dir:"* ]]; then
        export PATH="$dir:$PATH"
    fi
done

echo "=== Computer Link Setup for macOS ==="
echo

# 1. Check Homebrew
if ! command -v brew >/dev/null 2>&1; then
    echo "Homebrew is required to install GStreamer and pkg-config."
    read -r -p "Install Homebrew now? [Y/n] " ans
    if [[ -z "$ans" || "$ans" =~ ^[Yy] ]]; then
        /bin/bash -c "$(curl -fsSL https://raw.githubusercontent.com/Homebrew/install/HEAD/install.sh)"
        for dir in /opt/homebrew/bin /usr/local/bin; do
            [ -d "$dir" ] && export PATH="$dir:$PATH"
        done
    else
        echo "Install Homebrew from https://brew.sh and run this script again."
        exit 1
    fi
fi

# 2. Check GStreamer and pkg-config
MISSING_BREW=()
brew list gstreamer >/dev/null 2>&1 || MISSING_BREW+=(gstreamer)
command -v pkg-config >/dev/null 2>&1 || MISSING_BREW+=(pkg-config)
if [ "${#MISSING_BREW[@]}" -gt 0 ]; then
    echo "Installing ${MISSING_BREW[*]} with Homebrew..."
    brew install "${MISSING_BREW[@]}"
fi

BREW_PREFIX="$(brew --prefix)"
export PKG_CONFIG_PATH="$BREW_PREFIX/lib/pkgconfig${PKG_CONFIG_PATH:+:$PKG_CONFIG_PATH}"

# 3. Check Tailscale
if [ ! -d "/Applications/Tailscale.app" ] && ! command -v tailscale >/dev/null 2>&1; then
    echo "Tailscale is not installed."
    read -r -p "Install Tailscale with Homebrew now? [Y/n] " ans
    if [[ -z "$ans" || "$ans" =~ ^[Yy] ]]; then
        brew install --cask tailscale
        open -a Tailscale || true
    fi
fi

# 4. Use prebuilt binary beside this script, or build from source.
BIN="$SCRIPT_DIR/computer-link"
if [ ! -x "$BIN" ]; then
    if ! command -v cargo >/dev/null 2>&1; then
        echo "Rust (cargo) is required to build Computer Link."
        read -r -p "Install Rust via rustup now? [Y/n] " ans
        if [[ -z "$ans" || "$ans" =~ ^[Yy] ]]; then
            curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y
            export PATH="$HOME/.cargo/bin:$PATH"
        else
            echo "Install Rust from https://rustup.rs and run this script again."
            exit 1
        fi
    fi
    echo "Building Computer Link (release)..."
    cargo build --release
    BIN="$SCRIPT_DIR/target/release/computer-link"
fi

echo
echo "Running Computer Link setup..."
"$BIN" config

echo
echo "Setup complete. Open a new Terminal and run \`cl\` to open Computer Link."
read -r -p "Open Computer Link now? [Y/n] " open_now
if [[ -z "$open_now" || "$open_now" =~ ^[Yy] ]]; then
    "$BIN" gui
fi
