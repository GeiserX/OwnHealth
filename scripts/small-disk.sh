#!/usr/bin/env bash
# Run a command with a small disk of its own, for the tests of a full disk (Linux):
#
#   cd server && ../scripts/small-disk.sh cargo test -p ownhealth-ingest-structured --test storage \
#     --locked -- --ignored
#
# The disk is a tmpfs in a private mount namespace: no other process sees it, no real volume is
# touched, and the kernel frees it when the command ends, however it ends. OWNHEALTH_SMALL_DISK names
# its folder. The tests also need the test Postgres (scripts/test-db.sh).
set -euo pipefail

SIZE=${OWNHEALTH_SMALL_DISK_SIZE:-48m}

if [[ $# -eq 0 ]]; then
  echo "usage: $0 <command> [argument ...]" >&2
  exit 2
fi
if ! command -v unshare >/dev/null; then
  echo "$0 needs unshare (util-linux), so it runs on Linux only" >&2
  exit 2
fi

dir=$(mktemp -d "${TMPDIR:-/tmp}/ownhealth-small-disk.XXXXXX")
trap 'rmdir "$dir"' EXIT
export OWNHEALTH_SMALL_DISK=$dir

# shellcheck disable=SC2016 # the inner shell expands these
inside='mount -t tmpfs -o "size=$1,mode=0777" tmpfs "$OWNHEALTH_SMALL_DISK" && shift && exec "$@"'

# A user namespace needs no root. Ubuntu 24.04 and later can refuse it: then sudo makes the mount,
# where it asks for no password (a CI runner), and the command still runs as this user.
if unshare --user --map-root-user --mount true 2>/dev/null &&
  unshare --user --map-root-user --mount bash -c 'mount -t tmpfs tmpfs "$1"' _ "$dir" 2>/dev/null; then
  unshare --user --map-root-user --mount bash -c "$inside" _ "$SIZE" "$@"
elif sudo -n true 2>/dev/null; then
  # sudo drops the environment: keep what the tests and cargo read
  keep=OWNHEALTH_SMALL_DISK,OWNHEALTH_TEST_ADMIN_URL,OWNHEALTH_PDFIUM_LIB,CARGO_HOME,CARGO_TARGET_DIR,RUSTUP_HOME,RUSTUP_TOOLCHAIN,TMPDIR
  sudo -n --preserve-env="$keep" unshare --mount \
    bash -c "$inside" _ "$SIZE" \
    setpriv --reuid="$(id -u)" --regid="$(id -g)" --init-groups \
    env HOME="$HOME" PATH="$PATH" "$@"
else
  echo "$0 may make neither a user namespace nor a mount with sudo" >&2
  exit 1
fi
