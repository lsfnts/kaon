#!/usr/bin/env bash
set -euo pipefail

# Build and install Kaon as a native Arch Linux / pacman package.
# Usage:
#   ./packaging/arch/install-pacman.sh              # build & install via pacman
#   ./packaging/arch/install-pacman.sh --build-only # build .pkg.tar.zst only

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
cd "$SCRIPT_DIR"

if ! command -v makepkg >/dev/null 2>&1; then
  echo "error: makepkg not found (run on Arch Linux or an Arch-based distro with base-devel installed)" >&2
  exit 1
fi

if [[ "${1:-}" == "--build-only" ]]; then
  shift
  exec makepkg -sfc "$@"
else
  exec makepkg -sfci "$@"
fi
