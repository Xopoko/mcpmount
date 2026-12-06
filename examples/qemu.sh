#!/usr/bin/env bash
# Modified in mcpmount, a project based on openai/mcpfs.

# shellcheck source=examples/build.sh
source "$(dirname -- "${BASH_SOURCE[0]}")/build.sh"

copy_guest_program() {
    local guest=$1 source=$2 destination=$3 dependencies library
    install -m 0755 -- "$source" "$guest/$destination"
    if ! dependencies=$(LC_ALL=C ldd "$source" 2>&1); then
        if [[ "$dependencies" == *"not a dynamic executable"* ]]; then
            return 0
        fi
        printf '%s\n' "$dependencies" >&2
        return 1
    fi
    if [[ "$dependencies" == *"not found"* ]]; then
        printf 'Missing libraries for %s\n%s\n' "$source" "$dependencies" >&2
        return 1
    fi
    while IFS= read -r library; do
        cp -L --parents -- "$library" "$guest"
    done < <(awk '$2 == "=>" && $3 ~ /^\// {print $3} $1 ~ /^\// {print $1}' <<< "$dependencies")
}

copy_guest_modules() {
    local guest=$1 release=$2 dependencies kind path file module
    local -A copied=()
    # Module dependencies need to load in order. Built-in drivers need no copy.
    dependencies=$(modprobe --show-depends -C /dev/null -S "$release" virtio_pci)
    dependencies+=$'\n'$(modprobe --show-depends -C /dev/null -S "$release" virtiofs)
    while read -r kind path _; do
        [[ "$kind" == insmod ]] || continue
        [[ -z "${copied[$path]:-}" ]] || continue
        copied[$path]=1
        file=${path##*/}
        module=${file%%.ko*}.ko
        case "$file" in
            *.ko.zst) zstd -qdc -- "$path" > "$guest/modules/$module" ;;
            *.ko.xz) xz -dc -- "$path" > "$guest/modules/$module" ;;
            *.ko.gz) gzip -dc -- "$path" > "$guest/modules/$module" ;;
            *.ko) cp -- "$path" "$guest/modules/$module" ;;
            *) printf 'Unknown kernel module format %s\n' "$path" >&2; return 1 ;;
        esac
        printf '/modules/%s\n' "$module"
    done <<< "$dependencies" > "$guest/modules.list"
}

# The caller supplies start_backend for its server configuration.
run_qemu_demo() (
    set -euo pipefail
    local demo=$1 helper backend
    local init=$repo_root/examples/qemu-init.sh
    local qemu=${MCPFS_DEMO_QEMU:-qemu-system-x86_64}
    local release=${MCPFS_DEMO_KERNEL_RELEASE:-$(uname -r)}
    local kernel=${MCPFS_DEMO_KERNEL:-/boot/vmlinuz-$release}
    local dependency work guest socket pid='' attempt memory=1G
    if [[ $(uname -sm) != 'Linux x86_64' ]]; then
        printf 'This demo uses an x86-64 Linux guest on an x86-64 Linux host\n' >&2
        return 1
    fi
    for dependency in "$qemu" busybox cpio gzip ldd modprobe timeout; do
        if ! command -v "$dependency" >/dev/null; then
            printf 'Missing host command %s\n' "$dependency" >&2
            return 1
        fi
    done
    if [[ ! -r "$kernel" ]]; then
        printf 'Set MCPFS_DEMO_KERNEL to a readable kernel image for %s\n' "$release" >&2
        return 1
    fi

    backend=$(build_demo_binary mcpfs-virtiofs)
    helper=$(build_demo_binary mcpfs)
    work=$(mktemp -d /tmp/mcpfs-demo.XXXXXXXX)
    guest=$work/guest
    socket=$work/mcp.sock
    # shellcheck disable=SC2317
    cleanup() {
        if [[ -n "$pid" ]]; then
            kill "$pid" 2>/dev/null || true
            wait "$pid" 2>/dev/null || true
        fi
        rm -rf -- "$work"
    }
    trap cleanup EXIT
    trap 'exit 130' INT
    trap 'exit 143' TERM
    mkdir -p "$guest"/{bin,dev,proc,sys,mcp,modules,usr/local/bin}
    install -m 0755 -- "$init" "$guest/init"
    install -m 0644 -- "$demo" "$guest/demo.sh"
    copy_guest_program "$guest" "$(command -v busybox)" bin/busybox
    copy_guest_program "$guest" /bin/bash bin/bash
    copy_guest_program "$guest" "$helper" usr/local/bin/mcpfs
    copy_guest_modules "$guest" "$release"
    (cd -- "$guest" && find . -print0 | cpio --quiet --null -o -H newc | gzip -1) > "$work/initramfs.gz"

    start_backend "$socket" &
    pid=$!
    for ((attempt = 0; attempt < 100; attempt++)); do
        [[ ! -S "$socket" ]] || break
        if ! kill -0 "$pid" 2>/dev/null; then
            wait "$pid"
            break
        fi
        sleep 0.1
    done
    if [[ ! -S "$socket" ]]; then
        printf 'virtio-fs socket did not become ready\n' >&2
        return 1
    fi

    timeout --foreground --kill-after=5s 120s "$qemu" \
        -nodefaults -display none -serial stdio -monitor none -nic none -no-reboot \
        -machine q35,accel=tcg -cpu max -m "$memory" \
        -object memory-backend-memfd,id=mem,size="$memory",share=on \
        -numa node,memdev=mem \
        -chardev socket,id=vfs,path="$socket" \
        -device vhost-user-fs-pci,chardev=vfs,tag=mcp \
        -kernel "$kernel" -initrd "$work/initramfs.gz" \
        -append 'console=ttyS0 rdinit=/init panic=1 loglevel=4' | tee "$work/guest.log"
    grep -q '^MCPFS_DEMO_PASSED' "$work/guest.log"
)
