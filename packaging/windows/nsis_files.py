"""Writes files.nsh: the lists of files to install and to remove.

usage: nsis_files.py STAGE BUILD

The uninstaller deletes exactly what was installed, never a whole directory tree, so
nothing else is lost when somebody installs into a directory with other files.
"""

import sys
from pathlib import Path

stage, build = Path(sys.argv[1]), Path(sys.argv[2])


def windows(path):
    text = str(path.relative_to(stage)).replace("/", "\\")
    assert '"' not in text
    return "" if text == "." else "\\" + text.replace("$", "$$")


directories = [stage] + sorted(path for path in stage.rglob("*") if path.is_dir())
install, remove = [], []
for directory in directories:
    files = sorted(path for path in directory.iterdir() if path.is_file())
    if files:
        install.append(f'SetOutPath "$INSTDIR{windows(directory)}"')
    for file in files:
        install.append(f'File "{file}"')
        remove.append(f'Delete "$INSTDIR{windows(file)}"')
for directory in reversed(directories[1:]):
    remove.append(f'RMDir "$INSTDIR{windows(directory)}"')

lines = ["!macro InstallFiles", *install, "!macroend", "!macro RemoveFiles", *remove, "!macroend"]
(build / "files.nsh").write_text("\n".join(lines) + "\n", encoding="utf-8")
