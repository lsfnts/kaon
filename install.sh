#!/usr/bin/env bash
set -euo pipefail

# Install Kaon on Linux:
#   - On Arch Linux (makepkg present): builds and installs the `kaon-git` pacman package.
#   - On other Linux distros: builds in release mode and installs to ~/.local/bin/kaon.
#
# Usage:
#   ./install.sh              # build and install
#   ./install.sh --build-only # Arch: build .pkg.tar.zst without installing

ROOT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"

if command -v makepkg >/dev/null 2>&1; then
  cd "$ROOT_DIR/packaging/arch"
  if [[ "${1:-}" == "--build-only" ]]; then
    shift
    exec makepkg -sfc "$@"
  fi
  exec makepkg -sfci "$@"
fi

if [[ "${1:-}" == "--build-only" ]]; then
  echo "error: --build-only requires makepkg (Arch Linux)" >&2
  exit 1
fi

cd "$ROOT_DIR"
cargo build --release --locked --bin kaon
install -Dm755 target/release/kaon "${PREFIX:-$HOME/.local}/bin/kaon"
echo "Installed kaon to ${PREFIX:-$HOME/.local}/bin/kaon"
