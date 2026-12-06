#!/usr/bin/env bash
# Modified in mcpmount, a project based on openai/mcpfs.

repo_root=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)
server="$repo_root/tests/mcp_server.py"

# Cargo reports the executable's full path, including custom target directories.
build_demo_binary() {
    cargo build --manifest-path "$repo_root/Cargo.toml" --locked -p "$1" --bin "$1" \
        --message-format=json-render-diagnostics | python3 -c '
import json, sys

name = sys.argv[1]
executables = set()
for line in sys.stdin:
    artifact = json.loads(line)
    if (artifact.get("reason") == "compiler-artifact"
            and artifact.get("executable")
            and artifact["target"]["name"] == name):
        executables.add(artifact["executable"])
if len(executables) != 1:
    sys.exit(f"Expected Cargo to report one executable for {name}, got {len(executables)}")
print(executables.pop())
' "$1"
}
