"""Package a small, tested SDK patch. Run from the checked-out public SDK."""
import re
import subprocess
import sys
from pathlib import Path


def git(*args):
    return subprocess.check_output(["git", *args])


# Where the bot may change code: the SDK and the process crate under it.
SOURCE = r"(?:crates/agent-process/)?"


def bump_version():
    manifest = Path("Cargo.toml")
    old = re.search(r'^version = "(\d+\.\d+\.\d+)"$', manifest.read_text(), re.M)[1]
    major, minor, patch = old.split(".")
    new = f"{major}.{minor}.{int(patch) + 1}"
    macros = Path("claude-code-agent-macros/Cargo.toml")
    # The macros crate follows the main one only while their versions agree.
    together = f'version = "{old}"' in macros.read_text()
    for path in (manifest, macros) if together else (manifest,):
        text = path.read_text()
        text = text.replace(f'version = "{old}"', f'version = "{new}"', 1)
        if together:
            text = text.replace(f'version = "={old}"', f'version = "={new}"')
        path.write_text(text)
    lock = Path("Cargo.lock")
    text, count = re.subn(r'(\[\[package\]\]\nname = "claude-code-agent(?:-macros)?"\nversion = ")'
                          + re.escape(old) + '"', rf'\g<1>{new}"', lock.read_text())
    if count != (2 if together else 1):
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
    if not all((f == "README.md" or re.fullmatch(SOURCE + r"(src|tests)/(?:[A-Za-z0-9_]+/)*[A-Za-z0-9_]+\.rs", f))
               and Path(f).is_file() and not Path(f).is_symlink() for f in files):
        raise ValueError("Candidate contains changes outside SDK source, tests and README.md")
    if not all(any(re.match(SOURCE + d, f) for f in files) for d in ("src/", "tests/")):
        raise ValueError("Expected both implementation and regression tests")
    git("diff", "--cached", "--check")
    version = bump_version()
    git("add", "Cargo.toml", "Cargo.lock", "claude-code-agent-macros/Cargo.toml")
    (output / "candidate.patch").write_bytes(git("diff", "--cached", "--full-index", "--no-ext-diff"))
    (output / "version").write_text(version)


if __name__ == "__main__":
    main()
