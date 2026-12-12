#!/bin/sh
# Install the pi-agents binary from GitHub Releases into ~/.pi/agent/pi-agents/bin.
# Usage: curl -fsSL https://raw.githubusercontent.com/CAMELNINJA/pi-agents/main/install.sh | sh
#   PI_AGENTS_VERSION=v0.1.0  pin a release (default: latest)
#   PI_AGENTS_DIR=...          install dir (default: ~/.pi/agent/pi-agents/bin)
set -eu

repo="CAMELNINJA/pi-agents"
version="${PI_AGENTS_VERSION:-latest}"
dest="${PI_AGENTS_DIR:-${PI_CODING_AGENT_DIR:-$HOME/.pi/agent}/pi-agents/bin}"

case "$(uname -s)-$(uname -m)" in
  Darwin-arm64) target=aarch64-apple-darwin ;;
  Darwin-x86_64) target=x86_64-apple-darwin ;;
  Linux-x86_64) target=x86_64-unknown-linux-gnu ;;
  Linux-aarch64 | Linux-arm64) target=aarch64-unknown-linux-gnu ;;
  *) echo "pi-agents: unsupported platform $(uname -s)-$(uname -m); build with: cargo install --git https://github.com/$repo" >&2; exit 1 ;;
esac

if [ "$version" = latest ]; then
  base="https://github.com/$repo/releases/latest/download"
else
  base="https://github.com/$repo/releases/download/$version"
fi
asset="pi-agents-$target.tar.gz"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT

curl -fsSL "$base/$asset" -o "$tmp/$asset"
curl -fsSL "$base/$asset.sha256" -o "$tmp/$asset.sha256"
expected="$(cut -d' ' -f1 "$tmp/$asset.sha256")"
if command -v shasum >/dev/null 2>&1; then actual="$(shasum -a 256 "$tmp/$asset" | cut -d' ' -f1)"; else actual="$(sha256sum "$tmp/$asset" | cut -d' ' -f1)"; fi
[ "$expected" = "$actual" ] || { echo "pi-agents: checksum mismatch for $asset" >&2; exit 1; }

tar xzf "$tmp/$asset" -C "$tmp"
mkdir -p "$dest"
install -m 0755 "$tmp/pi-agents-$target/pi-agents" "$dest/pi-agents"
echo "installed $("$dest/pi-agents" --version) to $dest/pi-agents"
