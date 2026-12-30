"""Move the Scoop, Homebrew and winget files in this folder to a released version.

Intent: one command updates all package files after a release, so none is forgotten
    (1.0.4 never got its packaging commit).
Constraints: only reads and writes files under the given folders; no network, no git, no
    tokens (the workflow does those). Python standard library only.
Boundary conditions: running it again for the same version changes nothing; a version that is
    not X.Y.Z, a missing checksum or an unexpected file layout stops it before anything is written.

Usage: python packaging/bump.py 1.0.6 path/to/sha256-files 2027-01-15
"""

import json
import re
import sys
from datetime import date
from pathlib import Path

VERSION = re.compile(r"\d+\.\d+\.\d+")
WINGET = Path("winget/manifests/b/BTL00/hc-tui")


def read_hashes(folder: Path) -> dict[str, str]:
    """Read every `*.sha256` file ("<hash>  <file name>") into {file name: hash}.

    Intent: get the checksums the release build published.
    Constraints: hashes are 64 hex digits, returned in lower case.
    Boundary conditions: an empty folder or a malformed file raises ValueError.
    """
    hashes = {}
    for path in sorted(folder.glob("*.sha256")):
        match = re.fullmatch(r"([0-9a-fA-F]{64}) [ *](\S+)", path.read_text("ascii").strip())
        if not match:
            raise ValueError(f"{path.name} is not a checksum file")
        hashes[match[2]] = match[1].lower()
    if not hashes:
        raise ValueError(f"no .sha256 files in {folder}")
    return hashes


def retarget(text: str, old: str, new: str, hashes: dict[str, str]) -> str:
    """Return a package file's text moved from version `old` to `new`.

    Intent: one rule for all three formats, because each puts a checksum right after its URL.
    Constraints: pure; keeps the layout and the letter case of the checksums; every download URL
        gets the checksum of its own file.
    Boundary conditions: old == new only refreshes checksums; a URL without a known checksum, or
        without a checksum after it, raises ValueError; text without URLs only changes version.
    """
    text = re.sub(rf"(?<![\d.]){re.escape(old)}(?![\d.]*\d)", new, text)
    asset = rf"hc-tui-v{re.escape(new)}-[\w-]+\.(?:zip|tar\.gz)"

    def swap(match: re.Match) -> str:
        """Intent: put in the checksum of the matched file.
        Constraints: keeps upper case where the old checksum was upper case.
        Boundary conditions: an unknown file raises ValueError.
        """
        name, between, previous = match.groups()
        if name not in hashes:
            raise ValueError(f"no checksum for {name}")
        value = hashes[name]
        return name + between + (value.upper() if previous.isupper() else value)

    text, swapped = re.subn(rf'({asset})("?,?\s+\S+\s+"?)([0-9a-fA-F]{{64}})', swap, text)
    if swapped != len(re.findall(rf"/{asset}", text)):
        raise ValueError("a download URL has no checksum after it")
    return text


def plan(root: Path, new: str, hashes: dict[str, str], released: date) -> dict[Path, str]:
    """Work out the new content of every package file: {path: text}.

    Intent: separate deciding from writing, so an error leaves all files untouched.
    Constraints: reads only; the current version is the one in the Scoop file; winget keeps one
        folder per version, so its files are new paths copied from the current version's folder.
    Boundary conditions: a bad version or missing winget folder raises ValueError.
    """
    if not VERSION.fullmatch(new):
        raise ValueError(f"version must look like 1.2.3, not {new!r}")
    scoop, brew = root / "scoop/hc-tui.json", root / "homebrew/hc-tui.rb"
    old = json.loads(read(scoop))["version"]
    files = {path: retarget(read(path), old, new, hashes) for path in (scoop, brew)}
    manifests = sorted((root / WINGET / old).glob("*.yaml"))
    if len(manifests) != 3:
        raise ValueError(f"expected 3 winget manifests for {old}, found {len(manifests)}")
    for path in manifests:
        text = retarget(read(path), old, new, hashes)
        text = re.sub(r"(?m)^(ReleaseDate: )[\d-]+", rf"\g<1>{released.isoformat()}", text)
        files[root / WINGET / new / path.name] = text
    return files


def read(path: Path) -> str:
    """Intent: read a file without changing its line endings.
    Constraints: UTF-8.
    Boundary conditions: a missing file raises FileNotFoundError.
    """
    with path.open(encoding="utf-8", newline="") as file:
        return file.read()


def main(args: list[str]) -> None:
    """Intent: command line entry: version, folder with checksums, release date.
    Constraints: writes only after the whole plan succeeded.
    Boundary conditions: wrong number of arguments prints the usage and exits with 2.
    """
    if len(args) != 3:
        print(__doc__.splitlines()[-1], file=sys.stderr)
        sys.exit(2)
    version, folder, released = args
    root = Path(__file__).parent
    files = plan(root, version, read_hashes(Path(folder)), date.fromisoformat(released))
    for path, text in files.items():
        path.parent.mkdir(parents=True, exist_ok=True)
        with path.open("w", encoding="utf-8", newline="") as file:
            file.write(text)
        print(path.relative_to(root).as_posix())


if __name__ == "__main__":
    main(sys.argv[1:])
