"""Writes the file that tells installed copies of Corolla about a release.

Usage:
    python tools/update_manifest.py <windows-x86_64 | darwin-aarch64> <signed file> <name on the release> <notes file> <output folder>

Reads <signed file>.sig, made by `tauri build` with the update key, and writes
update-<system>.json. Each system has its own file, so the Windows and Mac builds can be
added to a release separately and in any order. "Check for updates" reads them from the
latest release (the endpoint in src-tauri/tauri.conf.json).
"""

import json
import pathlib
import sys

ROOT = pathlib.Path(__file__).resolve().parent.parent
RELEASES = "https://github.com/mttfntn/corolla-tool/releases/download"
SYSTEMS = ("windows-x86_64", "darwin-aarch64")


def main() -> int:
    if len(sys.argv) != 6 or sys.argv[1] not in SYSTEMS:
        print(__doc__)
        return 2
    system, signed, name, notes, folder = sys.argv[1:]
    version = json.loads((ROOT / "package.json").read_text(encoding="utf-8"))["version"]
    signature = pathlib.Path(f"{signed}.sig").read_text(encoding="utf-8").strip()
    if not signature:
        print(f"{signed}.sig is empty")
        return 1
    manifest = {
        "version": version,
        "notes": pathlib.Path(notes).read_text(encoding="utf-8").strip(),
        "url": f"{RELEASES}/v{version}/{name}",
        "signature": signature,
    }
    output = pathlib.Path(folder) / f"update-{system}.json"
    output.write_text(json.dumps(manifest, indent=2) + "\n", encoding="utf-8")
    print(f"{output}: {version}, {name}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
