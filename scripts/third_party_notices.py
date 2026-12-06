"""Write the notices for the Rust crates used to build the release executables.

Usage: third_party_notices.py [--target TRIPLE] SOURCE_DIR OUTPUT_FILE
"""

import argparse
import hashlib
import json
import os
import re
import subprocess

WINDOWS = "x86_64-pc-windows-msvc"
MACOS = "aarch64-apple-darwin"
WINDOWS_HEADER = """\
mcpmount third-party notices

mcpmount.exe and mcpfs.exe are built from the Rust crates below, including
procedural macros that run only at build time. Each entry gives the crate's
declared license and the license files shipped in its package.
mcpmount.exe also links winfsp and winfsp-sys (GPL-3.0), so it is distributed
under GPL-3.0; see LICENSE-GPL-3.0.txt. mcpmount's own code is under the Apache
License 2.0 in LICENSE, with the attribution in NOTICE.

The complete source of each release, with every Rust dependency, is
mcpmount-VERSION-source.zip on https://github.com/Xopoko/mcpmount/releases
next to the Windows zip. mcpmount.exe and that source taken as a whole are
distributed under GPL-3.0.
"""
MACOS_HEADER = """\
mcpmount third-party notices

mcpmount and mcpfs are built from the Rust crates below, including procedural
macros that run only at build time. Each entry gives the crate's declared
license and the license files shipped in its package. Neither executable links
GPL code. mcpmount's own code is under the Apache License 2.0 in LICENSE, with
the attribution in NOTICE.

The complete source of each release, with every Rust dependency, is
mcpmount-VERSION-source.zip on https://github.com/Xopoko/mcpmount/releases.
"""
WINFSP = "WinFsp - Windows File System Proxy, Copyright (C) Bill Zissimopoulos, https://github.com/winfsp/winfsp"
LICENSE_FILE = re.compile(r"^(licen[cs]e|copying|notice|unlicense|copyright)", re.I)


def linked_crates(src, target):
    meta = json.loads(subprocess.run(
        ["cargo", "metadata", "--locked", "--format-version", "1", "--filter-platform", target],
        cwd=src, capture_output=True, check=True).stdout)
    packages = {p["id"]: p for p in meta["packages"]}
    nodes = {n["id"]: n for n in meta["resolve"]["nodes"]}
    members = set(meta["workspace_members"])
    roots = [i for i in members if packages[i]["name"] in ("mcpmount", "mcpfs")]
    assert len(roots) == 2, roots
    seen, stack = set(), roots
    while stack:
        for dep in nodes[stack.pop()]["deps"]:
            normal = any(kind["kind"] is None for kind in dep["dep_kinds"])
            if normal and dep["pkg"] not in seen:
                seen.add(dep["pkg"])
                stack.append(dep["pkg"])
    return sorted((packages[i] for i in seen - members), key=lambda p: (p["name"], p["version"]))


def main(src, out, target):
    crates = linked_crates(src, target)
    texts = {}
    lines = [WINDOWS_HEADER if target == WINDOWS else MACOS_HEADER]
    for p in crates:
        root = os.path.dirname(p["manifest_path"])
        files = sorted(f for f in os.listdir(root)
                       if LICENSE_FILE.match(f) and os.path.isfile(os.path.join(root, f)))
        lines += ["=" * 78, f"{p['name']} {p['version']}",
                  f"License: {p.get('license') or p.get('license_file') or 'not declared'}"]
        if p.get("repository"):
            lines.append(f"Repository: {p['repository']}")
        if p["name"] == "nfs3_server" and p["source"] is None:
            lines.append("Modified copy in third_party/nfs3_server; see its MODIFICATIONS.md for changes.")
        if not files and (p.get("license") or "").startswith("GPL-3.0"):
            lines.append("The crate package ships no license file. Full license text: LICENSE-GPL-3.0.txt.")
            if p["name"] in ("winfsp", "winfsp-sys"):
                lines.append(f"Attribution: {WINFSP}")
            bundled = re.search(r"\+winfsp-([0-9.]+)$", p["version"])
            if p["name"] == "winfsp-sys" and bundled:
                tag = f"v{bundled[1]}"
                lines.append(f"The package, vendored in the source zip, includes WinFsp {bundled[1]} DLLs, import "
                             f"libraries and headers. Their source is WinFsp {tag}: "
                             f"https://github.com/winfsp/winfsp/tree/{tag}, under GPL-3.0 with the WinFsp "
                             "FLOSS exception in its License.txt.")
        elif not files:
            lines.append("The crate package ships no license file.")
        for f in files:
            with open(os.path.join(root, f), encoding="utf-8", errors="replace") as handle:
                text = handle.read().strip("\n")
            digest = hashlib.sha256(text.encode()).hexdigest()
            if digest in texts:
                lines.append(f"{f}: same text as {texts[digest]}")
            else:
                texts[digest] = f"{f} of {p['name']} {p['version']}"
                lines += ["", f"--- {f} ---", text]
        lines.append("")
    with open(out, "w", encoding="utf-8", newline="\n") as handle:
        handle.write("\n".join(lines) + "\n")
    print(len(crates), "crates,", len(texts), "distinct license texts")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--target", choices=(WINDOWS, MACOS), default=WINDOWS, metavar="TRIPLE",
                        help="release target (default: %(default)s)")
    parser.add_argument("source_dir", metavar="SOURCE_DIR")
    parser.add_argument("output_file", metavar="OUTPUT_FILE")
    args = parser.parse_args()
    main(args.source_dir, args.output_file, args.target)
