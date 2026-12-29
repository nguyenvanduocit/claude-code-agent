"""Audit one exact CLI release using npm packages and the in-repo Bun extractor."""
import argparse
import json
import os
import platform
import re
import runpy
import shutil
import subprocess
import sys
import tarfile
import tempfile
from pathlib import Path

SCRIPTS = Path(__file__).resolve().parents[1]
EXTRACT = runpy.run_path(str(SCRIPTS / "decompile-claude.py"))["extract"]


def unpack_member(package, member, dest):
    result = subprocess.check_output(
        ["npm", "pack", package, "--ignore-scripts", "--json"], cwd=dest.parent, text=True
    )
    archive = dest.parent / json.loads(result)[0]["filename"]
    with tarfile.open(archive) as tar, tar.extractfile(member) as src, dest.open("wb") as out:
        shutil.copyfileobj(src, out)
    archive.unlink()


def embedded_types(output):
    assets = list((output / "__assets").glob("claude-code.d.ts*.zst"))
    if len(assets) != 1:
        raise ValueError("Cannot identify embedded Claude Code type declarations")
    return subprocess.check_output(["zstd", "-dc", assets[0]], text=True)


def common_hook_fields(types, report):
    base = re.search(r"^( *)type BaseHookInput = \{\n(.*?)^\1\}", types, re.M | re.S)
    if not base:
        raise ValueError("Cannot read embedded BaseHookInput")
    fields = re.findall(rf"^{base[1]}    (\w+)\??:", base[2], re.M)
    if "session_id" not in fields:
        raise ValueError("Unexpected BaseHookInput layout")
    protocol = (SCRIPTS.parent / "src/protocol.rs").read_text()
    payload = re.search(r"pub struct HookEventPayload \{(.*?)^\}", protocol, re.M | re.S)
    methods = re.search(r"impl HookEventPayload \{(.*?)^\}", protocol, re.M | re.S)
    missing = [field for field in fields if not re.search(rf"\bpub {field}:", payload[1])
               and f'.get("{field}")' not in methods[1]]
    report.append(f"Checked {len(fields)} common hook fields in the extracted CLI declaration.")
    if missing:
        report.append("Consider typed Rust accessors for common fields currently available "
                      "through HookEventPayload.extra: " + ", ".join(f"`{f}`" for f in missing))
    return missing


def compare_sdk(sdk, current, work, evidence, report):
    """Keep an agent-readable declaration diff against the preceding published patch."""
    import difflib

    releases = json.loads(subprocess.check_output(
        ["npm", "view", "@anthropic-ai/claude-agent-sdk", "versions", "--json"], text=True))
    patches = [int(v.split(".")[-1]) for v in releases if re.fullmatch(r"0\.3\.\d+", v)]
    prior = max((n for n in patches if n < int(sdk.split(".")[-1])), default=None)
    if prior is None:
        report.append("No earlier companion SDK patch available for comparison.")
        return
    previous = work / "previous.d.ts"
    unpack_member(f"@anthropic-ai/claude-agent-sdk@0.3.{prior}", "package/sdk.d.ts", previous)
    diff = difflib.unified_diff(previous.read_text().splitlines(), current.read_text().splitlines(),
                                f"0.3.{prior}", sdk, lineterm="")
    (evidence / "sdk.diff").write_text("\n".join(diff) + "\n")
    report.append(f"Compared Agent SDK 0.3.{prior} to {sdk} in sdk.diff.")


def audit(version, work, report, evidence, compare):
    system = {"Darwin": "darwin", "Linux": "linux"}[platform.system()]
    arch = {"aarch64": "arm64", "arm64": "arm64", "x86_64": "x64"}[platform.machine()]
    binary = work / "claude"
    unpack_member(f"@anthropic-ai/claude-code-{system}-{arch}@{version}", "package/claude", binary)
    binary.chmod(0o755)
    observed = subprocess.check_output([binary, "--version"], text=True).split()[0]
    if observed != version:
        raise ValueError(f"Expected CLI {version}, received {observed}")
    output = EXTRACT(binary, work / "sources", version_hint=version, allow_sourceless=True)
    manifest = json.loads((output / "_manifest.json").read_text())
    report.append(f"Recovered {manifest['js_modules']} JS modules and {manifest['assets']} assets. "
                  f"Embedded entry source: {manifest['entry_source_bytes']} bytes.")
    embedded = embedded_types(output)
    hook_fields = common_hook_fields(embedded, report)
    sdk = "0.3." + version.split(".")[2]
    if not version.startswith("2.1."):
        raise ValueError("Review CLI to Agent SDK version mapping")
    types = evidence / "sdk.d.ts"
    unpack_member(f"@anthropic-ai/claude-agent-sdk@{sdk}", "package/sdk.d.ts", types)
    if compare:
        compare_sdk(sdk, types, work, evidence, report)
    cli_types = work / "embedded.d.ts"
    cli_types.write_text(embedded)
    compiler = work / "typescript"
    subprocess.run(["npm", "install", "--prefix", compiler, "--ignore-scripts", "--no-audit",
                    "--no-fund", "typescript@5.9.3"], check=True)
    summary = subprocess.check_output([
        "node", SCRIPTS / "upstream/hook-contracts.cjs", compiler / "node_modules/typescript",
        cli_types, types.resolve(), (evidence / "hook-contracts.json").resolve()
    ], text=True)
    report.append(summary.strip())
    differences = json.loads((evidence / "hook-contracts.json").read_text())["differences"]
    env = dict(os.environ, PATH=str(work) + os.pathsep + os.environ["PATH"])
    parity = subprocess.run([sys.executable, "-I", SCRIPTS / "cli-parity.py", "--sdk-types", types],
                            env=env, capture_output=True, text=True)
    report.extend([f"Compared CLI help and Agent SDK {sdk} declarations with Rust source.",
                   "```text\n" + (parity.stdout + parity.stderr).strip() + "\n```"])
    if parity.returncode and (parity.stderr or parity.returncode != 1):
        raise ValueError("Parity scan incomplete")
    probes = ["recent_sdk_hook_callbacks", "native_session_controls", "native_queue_controls"]
    if "settings_applied?:" in types.read_text():
        probes.append("initialize_settings_delivery")
    for test in probes:
        probe = subprocess.run(["cargo", "test", "--locked", "--test", "integration_test",
                                test, "--", "--ignored", "--exact"],
                               cwd=SCRIPTS.parent, env=env, capture_output=True, text=True)
        if probe.returncode or "1 passed" not in probe.stdout:
            print(probe.stdout, probe.stderr, file=sys.stderr)
            report.append(f"Real CLI failed {test}. Inspect the run log for the failing assertion.")
            return "review"
        report.append(f"Real CLI passed {test}.")
    return "review" if parity.returncode or hook_fields or differences else "clean"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("version")
    parser.add_argument("output", type=Path)
    parser.add_argument("--compare", action="store_true", help="Include previous SDK declaration diff")
    args = parser.parse_args()
    if not re.fullmatch(r"\d+\.\d+\.\d+", args.version):
        parser.error("Expected a numeric CLI release")
    args.output.mkdir(parents=True, exist_ok=True)
    report = []
    with tempfile.TemporaryDirectory() as temp:
        try:
            status = audit(args.version, Path(temp), report, args.output, args.compare)
        except (Exception, SystemExit) as exc:
            report.append(f"Analysis incomplete: {exc}")
            status = "incomplete"
    (args.output / "report.md").write_text("\n\n".join(report) + "\n")
    (args.output / "status").write_text(status + "\n")
    print("\n\n".join(report))


if __name__ == "__main__":
    main()
