"""Copies the run-time files of GTK and the other libraries from a conda prefix.

usage: collect.py PREFIX STAGE   (STAGE/bin already holds salamander-rs.exe)
"""

import json
import shutil
import subprocess
import sys
from pathlib import Path

prefix, stage = Path(sys.argv[1]).resolve(), Path(sys.argv[2])
library = prefix / "Library"
binaries = stage / "bin"
LOADERS = "lib/gdk-pixbuf-2.0/2.10.0"

# Lower-case names of all DLLs in the prefix (some packages use its root).
available = {path.name.lower(): path for path in prefix.glob("*.dll")}
available.update({path.name.lower(): path for path in (library / "bin").glob("*.dll")})
copied = set()


def part_of_windows(name):
    """The universal C runtime belongs to Windows 10 and newer."""
    return name.startswith(("api-ms-win-", "ext-ms-win-")) or name == "ucrtbase.dll"


def imports(binary):
    listing = subprocess.run(
        ["x86_64-w64-mingw32-objdump", "-p", binary], check=True, capture_output=True, text=True
    ).stdout
    return [line.split()[-1].lower() for line in listing.splitlines() if "DLL Name:" in line]


def copy(relative):
    target = stage / relative
    target.parent.mkdir(parents=True, exist_ok=True)
    shutil.copyfile(library / relative, target)
    copied.add((library / relative).relative_to(prefix).as_posix().lower())


pending = [binaries / "salamander-rs.exe"]
for loader in sorted((library / LOADERS / "loaders").glob("*.dll")):
    copy(loader.relative_to(library))
    pending.append(loader)
copy(Path(LOADERS) / "loaders.cache")

system = set()
seen = set()
while pending:
    for name in imports(pending.pop()):
        if name in seen or part_of_windows(name):
            continue
        seen.add(name)
        source = available.get(name)
        if source is None:
            system.add(name)
            continue
        shutil.copyfile(source, binaries / source.name)
        copied.add(source.relative_to(prefix).as_posix().lower())
        pending.append(source)
print("system DLLs:", ", ".join(sorted(system)))

# GLib starts programs through these helpers.
for helper in ("gspawn-win64-helper.exe", "gspawn-win64-helper-console.exe"):
    copy(Path("bin") / helper)

(stage / "share/glib-2.0/schemas").mkdir(parents=True)
for icon in (library / "share/icons").rglob("*"):
    relative = icon.relative_to(library)
    if icon.is_file() and "cursors" not in relative.parts:
        copy(relative)
for catalog in ("gtk40.mo", "glib20.mo"):
    source = Path("share/locale/cs/LC_MESSAGES") / catalog
    if (library / source).is_file():
        copy(source)

# Licences of every package something was taken from.
notices = []
for record in sorted((prefix / "conda-meta").glob("*.json")):
    package = json.loads(record.read_text(encoding="utf-8"))
    if not any(name.lower() in copied for name in package["files"]):
        continue
    notices.append(f"{package['name']} {package['version']} - {package.get('license', '?')}")
    source = Path(package.get("extracted_package_dir", "")) / "info/licenses"
    if source.is_dir():
        shutil.copytree(source, stage / "licenses" / package["name"], dirs_exist_ok=True)
    else:
        print("no licence text:", package["name"])
text = "Knihovny z conda-forge (https://conda-forge.org), zdrojové kódy viz tamní recepty:\r\n\r\n"
(stage / "licenses").mkdir(exist_ok=True)
(stage / "licenses/PACKAGES.txt").write_text(
    text + "\r\n".join(notices) + "\r\n", encoding="utf-8-sig", newline=""
)
print(len(list(binaries.iterdir())), "files in bin,", len(notices), "packages")
