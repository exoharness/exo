#!/usr/bin/env bash
set -euo pipefail

# Installs what the Firecracker backend needs on a Mac with Apple Silicon, for the
# current user: Firecracker for macOS, the guest kernel, and the initramfs built from
# this checkout. Docker builds the initramfs, because the guest agent is a Linux program.
#
# Usage: install-macos.sh [directory]
# FIRECRACKER_MACOS_BINARY installs a binary you built instead of the pinned release.

[[ "$(uname -sm)" == "Darwin arm64" ]] || { echo "This is for Macs with Apple Silicon." >&2; exit 1; }
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd -P)"
REPOSITORY_ROOT="$(cd "$SCRIPT_DIR/../.." && pwd -P)"
DESTINATION="${1:-$HOME/.exo/firecracker}"
source "$SCRIPT_DIR/bundle.env"

for command in cargo docker; do
  command -v "$command" >/dev/null || { echo "Required command not found: $command" >&2; exit 1; }
done
[[ -x /opt/homebrew/opt/e2fsprogs/sbin/mkfs.ext4 ]] || { echo "Run: brew install e2fsprogs" >&2; exit 1; }

mkdir -p "$DESTINATION"
DESTINATION="$(cd "$DESTINATION" && pwd -P)"
WORK_DIR="$(mktemp -d)"
trap 'rm -rf "$WORK_DIR"' EXIT

download() { # <url> <sha256> <file>
  curl --fail --silent --show-error --location --retry 3 "$1" --output "$3"
  echo "$2  $3" | shasum -a 256 --check --quiet
}

if [[ -n "${FIRECRACKER_MACOS_BINARY:-}" ]]; then
  cp "$FIRECRACKER_MACOS_BINARY" "$WORK_DIR/firecracker"
else
  name="firecracker-macos-v$FIRECRACKER_MACOS_RELEASE-aarch64"
  download "https://github.com/exoharness/firecracker-macos/releases/download/v$FIRECRACKER_MACOS_RELEASE/$name.tgz" \
    "$FIRECRACKER_MACOS_SHA256" "$WORK_DIR/firecracker.tgz"
  tar -xzf "$WORK_DIR/firecracker.tgz" -C "$WORK_DIR" --strip-components 1
fi
download "https://s3.amazonaws.com/spec.ccfc.min/firecracker-ci/$FIRECRACKER_KERNEL_BUILD/aarch64/vmlinux-$FIRECRACKER_KERNEL_VERSION" \
  "$FIRECRACKER_KERNEL_AARCH64_SHA256" "$WORK_DIR/vmlinux"

# A mount point for the volume, which Docker cannot create in the read-only checkout.
mkdir -p "$REPOSITORY_ROOT/target"
# The build output stays in Docker volumes, apart from the Mac's own target directory.
docker run --rm --platform linux/arm64 \
  --volume "$REPOSITORY_ROOT:/exo:ro" --volume "$WORK_DIR:/out" \
  --volume exo-firecracker-guest-target:/exo/target \
  --volume exo-firecracker-guest-cargo:/usr/local/cargo/registry \
  --workdir /exo rust:1.95-trixie bash -euc '
    command -v cpio >/dev/null || { apt-get update -qq && apt-get install -y -qq cpio >/dev/null; }
    guest="$(support/firecracker/build-guest.sh)"
    support/firecracker/build-initramfs.sh --guest-runtime "$guest" --output /out/exo-firecracker-initramfs.cpio'

# Rename into place: running sandboxes keep the files that they started with.
for file in firecracker vmlinux exo-firecracker-initramfs.cpio; do
  chmod 0644 "$WORK_DIR/$file"
  [[ $file != firecracker ]] || chmod 0755 "$WORK_DIR/$file"
  cp -p "$WORK_DIR/$file" "$DESTINATION/$file.new"
  mv "$DESTINATION/$file.new" "$DESTINATION/$file"
done
"$DESTINATION/firecracker" --version | head -1

echo "Installed in $DESTINATION."
if [[ "$DESTINATION" != "$HOME/.exo/firecracker" ]]; then
  cat <<EOF
Exo looks in ~/.exo/firecracker. To use this directory instead:
export EXO_FIRECRACKER_BINARY="$DESTINATION/firecracker"
export EXO_FIRECRACKER_JAILER="$DESTINATION/firecracker"
export EXO_FIRECRACKER_KERNEL="$DESTINATION/vmlinux"
export EXO_FIRECRACKER_INITRAMFS="$DESTINATION/exo-firecracker-initramfs.cpio"
export EXO_FIRECRACKER_STATE_ROOT="$DESTINATION/state"
EOF
fi
