#!/bin/bash
# Tries a few ways to change .git and .hakobune from inside the VM.
set -euo pipefail
unset GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE  # set by git hooks

manifest="$(cd "$(dirname "$0")/.." && pwd)/Cargo.toml"
hako() { cargo run --quiet --manifest-path "$manifest" -- "$@"; }
fail() { echo "FAIL: $1" >&2; exit 1; }

repo=$(mktemp -d)
trap 'rm -rf "$repo"' EXIT
cd "$repo"
git init --quiet

# Root in the VM may be able to remount or unmount the read-only folders.
hako --shell -- -c '
    type mount umount >/dev/null || exit 1
    for dir in .git .hakobune; do
        touch $dir/vm-direct
        mv $dir vm-renamed$dir
        mount -o remount,bind,rw $dir; touch $dir/vm-remount
        umount $dir;                   touch $dir/vm-umount
    done 2>/dev/null
    [ ! -e "$1" ] || touch home-visible
    touch finished
' bash "$HOME"

[ -e finished ] || fail "the commands in the VM did not finish"
[ ! -e home-visible ] || fail "the VM can see $HOME"
changed=$(find . -name 'vm-*')
[ -z "$changed" ] || fail "the VM changed read-only folders: $changed"

# Fake submodule: just the index entry.
git update-index --add --cacheinfo "160000,$(printf '1%.0s' {1..40}),sub"
output=$(hako --shell -- -c true 2>&1 || true)
[[ $output == *"submodules are not supported"* ]] || fail "hako accepted a repo with a submodule: $output"

echo "ok: $(container --version)"
