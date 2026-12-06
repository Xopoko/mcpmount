#!/usr/bin/env bash
# Modified in mcpmount, a project based on openai/mcpfs.

# shellcheck source=examples/build.sh
source "$(dirname -- "${BASH_SOURCE[0]}")/build.sh"

# The caller supplies mount_demo and show_demo for its server configuration.
run_fuse_demo() (
    set -euo pipefail
    local dependency work mount pid='' attempt driver
    if [[ $(uname -s) != Linux ]]; then
        printf 'This demo needs Linux with FUSE support.\n' >&2
        return 1
    fi
    for dependency in cargo python3 mountpoint fusermount3; do
        if ! command -v "$dependency" >/dev/null; then
            printf 'Missing host command %s\n' "$dependency" >&2
            return 1
        fi
    done
    if [[ ! -c /dev/fuse || ! -r /dev/fuse || ! -w /dev/fuse ]]; then
        printf 'This demo needs read and write access to /dev/fuse.\n' >&2
        return 1
    fi
    driver=$(build_demo_binary mcpfs-fusefs)
    work=$(mktemp -d)
    mount=$work/mcp
    mkdir "$mount"
    # shellcheck disable=SC2317
    cleanup() {
        if mountpoint -q "$mount"; then
            fusermount3 -uz -- "$mount" || true
        fi
        if [[ -n "$pid" ]]; then
            kill "$pid" 2>/dev/null || true
            wait "$pid" 2>/dev/null || true
        fi
        rmdir "$mount" "$work"
    }
    trap cleanup EXIT
    trap 'exit 130' INT
    trap 'exit 143' TERM

    mount_demo "$mount" &
    pid=$!
    for ((attempt = 0; attempt < 100; attempt++)); do
        if mountpoint -q "$mount"; then
            show_demo "$mount"
            return
        fi
        if ! kill -0 "$pid" 2>/dev/null; then
            wait "$pid"
            break
        fi
        sleep 0.1
    done
    printf 'FUSE mount did not become ready\n' >&2
    return 1
)
