"""Checks and updates index.toml, the list the Wisp plugin store reads.

    python tools/index.py check [--download] [--only ID ...]
    python tools/index.py set --package DIR --version V --tag TAG
        [--author NAME] [--homepage URL]

`check` applies the same rules Wisp applies when it reads the index, and
fails on any listing Wisp would skip. With --download it also fetches every
file and compares its SHA-256. `set` adds or replaces the listing for an
official package built into DIR and released under TAG. A package with an
icon.png uses it as the store icon; otherwise the listing keeps its icon.
"""

import argparse
import hashlib
import re
import sys
import tomllib
import urllib.request
from pathlib import Path

INDEX = Path(__file__).resolve().parent.parent / "index.toml"
REPO = "SumirSeth/wisp-plugins"
OFFICIAL_URL = f"https://github.com/{REPO}/releases/download/"
MAX_INDEX = 1 << 20
MAX_LISTINGS = 500
MAX_FILE = 32 << 20
MAX_ICON = 64 << 10
ID = re.compile(r"^[a-z]([a-z0-9-]*[a-z0-9])?@[a-z]([a-z0-9-]*[a-z0-9])?$")
HEX = re.compile(r"^[0-9a-fA-F]{64}$")
RESERVED = {"con", "prn", "aux", "nul"} | {f"com{i}" for i in range(1, 10)} | {f"lpt{i}" for i in range(1, 10)}
FIELDS = ["id", "name", "description", "author", "version", "api", "homepage"]


def single_line(value, limit):
    return (
        isinstance(value, str)
        and len(value.encode()) <= limit
        and not any(not c.isprintable() or c in "\u2028\u2029" for c in value)
    )


def file_name_ok(name):
    if not isinstance(name, str) or not name or len(name) > 64:
        return False
    if any(c in name for c in '<>:"/\\|?*') or any(ord(c) < 32 for c in name):
        return False
    if name in (".", "..") or name.endswith((" ", ".")):
        return False
    return name.split(".")[0].lower() not in RESERVED


def problems(listing):
    """Why Wisp would skip this listing; empty if it would show it."""
    out = []
    unknown = set(listing) - set(FIELDS) - {"file", "icon"}
    if unknown:
        out.append(f"unknown fields {sorted(unknown)}")
    pid = listing.get("id")
    if not isinstance(pid, str) or len(pid) > 48 or not ID.match(pid):
        out.append("id must be like name@author, lowercase, at most 48 bytes")
    for field, limit in [("name", 40), ("description", 120), ("author", 40), ("version", 32), ("api", 16)]:
        if not single_line(listing.get(field), limit) or not listing.get(field, "").strip():
            out.append(f"{field} must be single-line text of at most {limit} bytes")
    homepage = listing.get("homepage")
    if homepage is not None and not (isinstance(homepage, str) and homepage.startswith("https://") and len(homepage) <= 300):
        out.append("homepage must be an https:// URL")
    icon = listing.get("icon")
    if icon is not None and not (
        isinstance(icon, dict)
        and set(icon) == {"url", "sha256"}
        and isinstance(icon["url"], str)
        and icon["url"].startswith("https://")
        and len(icon["url"]) <= 500
        and isinstance(icon["sha256"], str)
        and HEX.match(icon["sha256"])
    ):
        out.append("icon needs exactly an https:// url and a 64-hex-digit sha256")
    files = listing.get("file")
    if not isinstance(files, list) or not 1 <= len(files) <= 16:
        return out + ["a listing has 1 to 16 files"]
    seen = set()
    for f in files:
        name = f.get("name") if isinstance(f, dict) else None
        if not file_name_ok(name):
            out.append(f"bad file name {name!r}")
            continue
        if name.lower() in seen:
            out.append(f"file {name} is listed twice")
        seen.add(name.lower())
        if set(f) != {"name", "url", "sha256"}:
            out.append(f"file {name} needs exactly name, url and sha256")
        if not (isinstance(f.get("url"), str) and f["url"].startswith("https://") and len(f["url"]) <= 500):
            out.append(f"file {name} url must be https://")
        if not (isinstance(f.get("sha256"), str) and HEX.match(f["sha256"])):
            out.append(f"file {name} sha256 must be 64 hex digits")
    if "plugin.toml" not in seen:
        out.append("files must include plugin.toml")
    return out


def icon_problem(data):
    """Why Wisp would not show this store icon; None if it would."""
    if len(data) > MAX_ICON:
        return "icon is over 64 KiB"
    if not data.startswith(b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0dIHDR"):
        return "icon must be a PNG"
    width, height = int.from_bytes(data[16:20], "big"), int.from_bytes(data[20:24], "big")
    if width != height or not 16 <= width <= 256:
        return "icon must be square, 16 to 256 pixels"
    return None


def official(listing):
    return listing["id"].endswith("@wisp") and all(f["url"].startswith(OFFICIAL_URL) for f in listing["file"])


def download(url):
    request = urllib.request.Request(url, headers={"User-Agent": "wisp-plugins-index-check"})
    with urllib.request.urlopen(request, timeout=60) as response:
        data = response.read(MAX_FILE + 1)
    if len(data) > MAX_FILE:
        raise ValueError("file is over 32 MiB")
    return data


def load():
    raw = INDEX.read_bytes()
    if len(raw) > MAX_INDEX:
        sys.exit(f"index.toml is over {MAX_INDEX} bytes")
    index = tomllib.loads(raw.decode())
    if index.get("schema") != 1 or set(index) - {"schema", "plugin"}:
        sys.exit("index.toml must have schema = 1 and only [[plugin]] tables")
    return index


def check(args):
    index = load()
    listings = index.get("plugin", [])
    failed = len(listings) > MAX_LISTINGS
    if failed:
        print(f"index lists more than {MAX_LISTINGS} plugins")
    ids = set()
    for listing in listings:
        pid = listing.get("id", "?")
        found = problems(listing)
        if pid in ids:
            found.append("id is listed twice")
        ids.add(pid)
        if not found and pid.endswith("@wisp") and not official(listing):
            found.append("@wisp IDs are reserved for files released from " + REPO)
        if not found and args.download and (not args.only or pid in args.only):
            if "icon" in listing:
                try:
                    data = download(listing["icon"]["url"])
                    if hashlib.sha256(data).hexdigest() != listing["icon"]["sha256"].lower():
                        found.append("icon: SHA-256 does not match")
                    elif problem := icon_problem(data):
                        found.append(problem)
                except Exception as error:  # noqa: BLE001 - report every failure
                    found.append(f"icon: {error}")
            for f in listing["file"]:
                try:
                    data = download(f["url"])
                except Exception as error:  # noqa: BLE001 - report every failure
                    found.append(f"{f['name']}: {error}")
                    continue
                if hashlib.sha256(data).hexdigest() != f["sha256"].lower():
                    found.append(f"{f['name']}: SHA-256 does not match")
                elif f["name"] == "plugin.toml":
                    manifest = tomllib.loads(data.decode())
                    if manifest.get("id") != pid:
                        found.append("plugin.toml id does not match the listing")
                    # One name and description everywhere: the store shows the
                    # listing's, the Installed list shows the manifest's.
                    for field in ("api", "name", "description"):
                        if manifest.get(field) != listing.get(field):
                            found.append(f"plugin.toml {field} does not match the listing")
        for problem in found:
            print(f"{pid}: {problem}")
        failed |= bool(found)
    if failed:
        sys.exit(1)
    print(f"{len(listings)} listings OK")


def quote(value):
    return '"' + value.replace("\\", "\\\\").replace('"', '\\"') + '"'


def write(index):
    listings = sorted(index.get("plugin", []), key=lambda l: (not l["id"].endswith("@wisp"), l["name"].lower(), l["id"]))
    lines = ["# The plugins the Wisp store lists. See CONTRIBUTING.md to add one.", "", "schema = 1"]
    for listing in listings:
        lines += ["", "[[plugin]]"]
        lines += [f"{field} = {quote(listing[field])}" for field in FIELDS if field in listing]
        if "icon" in listing:
            lines += ["", "[plugin.icon]"] + [f"{key} = {quote(listing['icon'][key])}" for key in ("url", "sha256")]
        for f in listing["file"]:
            lines += ["", "[[plugin.file]]"] + [f"{key} = {quote(f[key])}" for key in ("name", "url", "sha256")]
    INDEX.write_text("\n".join(lines) + "\n", encoding="utf-8", newline="\n")


def set_listing(args):
    package = Path(args.package)
    manifest = tomllib.loads((package / "plugin.toml").read_text(encoding="utf-8"))
    files = sorted(p for p in package.iterdir() if p.is_file())
    listing = {
        "id": manifest["id"],
        "name": manifest["name"],
        "description": manifest["description"],
        "author": args.author,
        "version": args.version,
        "api": manifest["api"],
        "homepage": args.homepage,
        "file": [
            {
                "name": p.name,
                "url": f"{OFFICIAL_URL}{args.tag}/{p.name}",
                "sha256": hashlib.sha256(p.read_bytes()).hexdigest(),
            }
            for p in files
        ],
    }
    if listing["homepage"] is None:
        del listing["homepage"]
    index = load() if INDEX.exists() else {"schema": 1}
    icon = package / "icon.png"
    if icon.is_file():
        if problem := icon_problem(icon.read_bytes()):
            sys.exit(problem)
        listing["icon"] = {
            "url": f"{OFFICIAL_URL}{args.tag}/icon.png",
            "sha256": hashlib.sha256(icon.read_bytes()).hexdigest(),
        }
    else:
        # A release without an icon keeps the one already listed.
        old = next((l for l in index.get("plugin", []) if l.get("id") == listing["id"]), {})
        if "icon" in old:
            listing["icon"] = old["icon"]
    found = problems(listing)
    if found:
        sys.exit("\n".join(found))
    index["plugin"] = [l for l in index.get("plugin", []) if l.get("id") != listing["id"]] + [listing]
    write(index)
    print(f"{listing['id']} {args.version}: {len(files)} files")


def main():
    parser = argparse.ArgumentParser()
    commands = parser.add_subparsers(dest="command", required=True)
    c = commands.add_parser("check")
    c.add_argument("--download", action="store_true")
    c.add_argument("--only", nargs="*", default=[])
    s = commands.add_parser("set")
    s.add_argument("--package", required=True)
    s.add_argument("--version", required=True)
    s.add_argument("--tag", required=True)
    s.add_argument("--author", default="Wisp")
    s.add_argument("--homepage")
    args = parser.parse_args()
    check(args) if args.command == "check" else set_listing(args)


if __name__ == "__main__":
    main()
