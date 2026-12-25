"""Builds the release wheel the measurements run on, in an environment of its
own under target/bench-python, and writes down which commit it came from.

    python bench/python/make_wheel.py

The tools have the versions `cargo xtask python` installs.
"""

import hashlib
import shutil
import subprocess
import sys
import venv
import zipfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
WORK = ROOT / "target" / "bench-python"
TOOLS = ["maturin==1.16.0", "pytest==9.2.0", "hypothesis==6.177.1", "pytest-xdist==3.9.0"]
LIBRARY = ["forklite", "python", "Cargo.toml", "Cargo.lock"]


def digest_of(files):
    """One digest of the files of a package, from their names and bytes."""
    lines = [f"{name} {hashlib.sha256(files[name]).hexdigest()}" for name in sorted(files)]
    return hashlib.sha256("\n".join(lines).encode()).hexdigest()


def git(*words):
    return subprocess.run(
        ["git", *words], cwd=ROOT, check=True, capture_output=True, text=True
    ).stdout.strip()


def main():
    if git("status", "--porcelain", "--", *LIBRARY):
        sys.exit("the library has changes that are not committed: no commit would name this wheel")
    commit = git("log", "-1", "--format=%H", "--", *LIBRARY)
    shutil.rmtree(WORK, ignore_errors=True)
    venv.create(WORK / "venv", with_pip=True)
    python = WORK / "venv" / ("Scripts/python.exe" if sys.platform == "win32" else "bin/python")

    def run(*words):
        subprocess.run([python, "-m", *words], cwd=ROOT, check=True)

    pip = ["pip", "install", "--quiet", "--disable-pip-version-check"]
    run(*pip, *TOOLS)
    build = ["maturin", "build", "--release", "--locked"]
    run(*build, "--manifest-path", "python/Cargo.toml", "--out", str(WORK / "wheels"))
    [wheel] = (WORK / "wheels").glob("*.whl")
    run(*pip, "--no-index", str(wheel))
    # The digest of the package as it was built, which machine.py compares
    # with the one that is installed when a run begins.
    with zipfile.ZipFile(wheel) as inside:
        names = [n for n in inside.namelist() if n.startswith("forklite/") and n[-1] != "/"]
        digest = digest_of({name: inside.read(name) for name in names})
    (WORK / "wheel.txt").write_text(f"{wheel.name}\n{commit}\n{digest}\n")
    print(f"{wheel.name}, library at {commit}")
    print(f"run the measurements with {python.relative_to(ROOT)}")


if __name__ == "__main__":
    main()
