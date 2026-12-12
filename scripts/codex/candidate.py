"""Package a small, tested SDK patch. Run from the checked-out public SDK."""
import re
import subprocess
import sys
from pathlib import Path


def git(*args):
    return subprocess.check_output(["git", *args])


def bump_version():
    manifest = Path("Cargo.toml")
    old = re.search(r'^version = "(\d+\.\d+\.\d+)"$', manifest.read_text(), re.M)[1]
    major, minor, patch = old.split(".")
    new = f"{major}.{minor}.{int(patch) + 1}"
    for path in (manifest, Path("claude-code-agent-macros/Cargo.toml")):
        text = path.read_text()
        text = text.replace(f'version = "{old}"', f'version = "{new}"', 1)
        path.write_text(text.replace(f'version = "={old}"', f'version = "={new}"'))
    lock = Path("Cargo.lock")
    text, count = re.subn(r'(\[\[package\]\]\nname = "claude-code-agent(?:-macros)?"\nversion = ")'
                          + re.escape(old) + '"', rf'\g<1>{new}"', lock.read_text())
    if count != 2:
        raise ValueError("Unexpected workspace version in Cargo.lock")
    lock.write_text(text)
    return new


def main():
    output = Path(sys.argv[1])
    output.mkdir(exist_ok=True)
    git("add", "-A")
    files = git("diff", "--cached", "--name-only", "-z").decode().split("\0")[:-1]
    if not files:
        print("No release candidate")
        return
    if not all((f == "README.md" or re.fullmatch(r"(src|tests)/(?:[A-Za-z0-9_]+/)*[A-Za-z0-9_]+\.rs", f))
               and Path(f).is_file() and not Path(f).is_symlink() for f in files):
        raise ValueError("Candidate contains changes outside SDK source, tests and README.md")
    if not all(any(f.startswith(d) for f in files) for d in ("src/", "tests/")):
        raise ValueError("Expected both implementation and regression tests")
    git("diff", "--cached", "--check")
    version = bump_version()
    git("add", "Cargo.toml", "Cargo.lock", "claude-code-agent-macros/Cargo.toml")
    (output / "candidate.patch").write_bytes(git("diff", "--cached", "--full-index", "--no-ext-diff"))
    (output / "version").write_text(version)


if __name__ == "__main__":
    main()
