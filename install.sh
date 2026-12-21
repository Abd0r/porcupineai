#!/usr/bin/env sh
# Install Porcupine (prebuilt release binary) for macOS or Linux.
# Usage:
#   curl -fsSL https://raw.githubusercontent.com/Abd0r/porcupineai/main/install.sh | sh
# Optional env vars:
#   PORCUPINE_VERSION=v0.2.0   Install a specific release tag (default: latest)
#   PORCUPINE_INSTALL_DIR=...  Destination directory (default: ~/.local/bin)

set -eu

REPO="Abd0r/porcupineai"
INSTALL_DIR="${PORCUPINE_INSTALL_DIR:-$HOME/.local/bin}"

detect_target() {
  OS="$(uname -s)"
  ARCH="$(uname -m)"

  case "$OS" in
    Darwin)
      case "$ARCH" in
        arm64|aarch64) echo "aarch64-apple-darwin" ;;
        x86_64)        echo "x86_64-apple-darwin" ;;
        *) echo "Unsupported macOS architecture: $ARCH" >&2; exit 1 ;;
      esac
      ;;
    Linux)
      case "$ARCH" in
        x86_64|amd64) echo "x86_64-unknown-linux-gnu" ;;
        *) echo "Unsupported Linux architecture: $ARCH (build from source with cargo)" >&2; exit 1 ;;
      esac
      ;;
    *)
      echo "Unsupported OS: $OS (build from source with cargo)" >&2
      exit 1
      ;;
  esac
}

resolve_tag() {
  if [ -n "${PORCUPINE_VERSION:-}" ]; then
    echo "$PORCUPINE_VERSION"
    return
  fi
  TAG="$(curl -fsSL "https://api.github.com/repos/${REPO}/releases/latest" \
    | sed -n 's/.*"tag_name": *"\([^"]*\)".*/\1/p' | head -n 1)"
  if [ -z "$TAG" ]; then
    echo "Failed to resolve latest release tag from GitHub." >&2
    exit 1
  fi
  echo "$TAG"
}

verify_checksum() {
  FILE="$1"
  SUMS="$2"
  EXPECTED="$(grep "  ${FILE}\$" "$SUMS" | awk '{print $1}')"
  if [ -z "$EXPECTED" ]; then
    echo "Warning: no checksum entry found for ${FILE}; skipping verification." >&2
    return 0
  fi
  if command -v sha256sum >/dev/null 2>&1; then
    ACTUAL="$(sha256sum "$FILE" | awk '{print $1}')"
  elif command -v shasum >/dev/null 2>&1; then
    ACTUAL="$(shasum -a 256 "$FILE" | awk '{print $1}')"
  else
    echo "Warning: sha256sum/shasum not found; skipping verification." >&2
    return 0
  fi
  if [ "$EXPECTED" != "$ACTUAL" ]; then
    echo "Checksum mismatch for ${FILE}!" >&2
    echo "  expected: $EXPECTED" >&2
    echo "  actual:   $ACTUAL" >&2
    exit 1
  fi
}

main() {
  TARGET="$(detect_target)"
  TAG="$(resolve_tag)"
  ARCHIVE="porcupine-${TAG}-${TARGET}.tar.gz"
  BASE_URL="https://github.com/${REPO}/releases/download/${TAG}"

  TMPDIR="$(mktemp -d)"
  trap 'rm -rf "$TMPDIR"' EXIT

  echo "Downloading Porcupine ${TAG} (${TARGET})..."
  curl -fsSL "${BASE_URL}/${ARCHIVE}" -o "${TMPDIR}/${ARCHIVE}"
  curl -fsSL "${BASE_URL}/SHA256SUMS.txt" -o "${TMPDIR}/SHA256SUMS.txt"

  (cd "$TMPDIR" && verify_checksum "$ARCHIVE" "SHA256SUMS.txt")

  tar -C "$TMPDIR" -xzf "${TMPDIR}/${ARCHIVE}"
  mkdir -p "$INSTALL_DIR"
  install -m 755 "${TMPDIR}/porcupine-${TAG}-${TARGET}/porcupine" "${INSTALL_DIR}/porcupine"

  echo "Installed porcupine to ${INSTALL_DIR}/porcupine"
  case ":$PATH:" in
    *":${INSTALL_DIR}:"*) ;;
    *)
      echo ""
      echo "Add ${INSTALL_DIR} to your PATH to run 'porcupine' directly:"
      echo "  export PATH=\"${INSTALL_DIR}:\$PATH\""
      ;;
  esac
}

main "$@"
