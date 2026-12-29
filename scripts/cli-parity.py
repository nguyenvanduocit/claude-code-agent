#!/usr/bin/env python3
"""Report Claude Code CLI surface the SDK does not cover.

Compares the installed `claude` binary against `src/`:
  - every flag `claude --help` lists must appear in src/ as a "--flag" literal
  - every public (non-@internal) control-request subtype in the binary's
    schemas must appear in src/ as a "subtype" string literal
  - every public field of those requests, and of the user-message schema,
    must appear in src/ as a "wire_name" literal or a snake_case identifier
    (`subtype.field` / `user.field` in the report)
  - every capability the CLI lists, in its answer to initialize or in the
    `system` init frame, must appear in src/ as a "name" literal or a `name`
    mention in a doc comment
    (`capability:name` in the report and the ignore file)
Entries listed in scripts/cli-parity-ignore.txt (with a reason) are skipped.
A name found in src/ only proves the SDK mentions it, not that it is wired
correctly; live runs verify behaviour.

Usage: python3 -I scripts/cli-parity.py   (exit 1 when gaps remain)
Run it after each Claude Code update.
"""
import argparse
import json
import os
import pathlib
import re
import shutil
import subprocess
import sys
import tempfile

ROOT = pathlib.Path(__file__).resolve().parent.parent


def ignored():
    names = set()
    for line in (ROOT / "scripts" / "cli-parity-ignore.txt").read_text().splitlines():
        line = line.split("#", 1)[0].strip()
        if line:
            names.add(line.split()[0])
    return names


def binary_text():
    claude = shutil.which("claude")
    if not claude:
        sys.exit("claude not found on PATH")
    path = pathlib.Path(claude).resolve()
    return path.read_bytes().decode("latin-1")


def object_end(text, start):
    """Index of the `}` closing the object literal whose `{` is at/after start."""
    i = text.find("{", start) + 1
    depth, quote = 0, None
    while i < len(text):
        ch = text[i]
        if quote:
            if ch == "\\":
                i += 2
                continue
            if ch == quote:
                quote = None
        elif ch in "\"'`":
            quote = ch
        elif ch in "({[":
            depth += 1
        elif ch in ")}]":
            if depth == 0:
                return i
            depth -= 1
        i += 1
    return i


def top_level_fields(text, start):
    """(name, segment) of each top-level key of the object literal at start."""
    i = text.find("{", start) + 1
    depth, quote, token, out, current, seg_start = 0, None, "", [], None, i
    while i < len(text):
        ch = text[i]
        if quote:
            if ch == "\\":
                i += 2
                continue
            if ch == quote:
                quote = None
        elif ch in "\"'`":
            quote = ch
        elif ch in "({[":
            depth += 1
        elif ch in ")}]":
            if depth == 0:
                break
            depth -= 1
        elif depth == 0:
            if ch == ":" and re.fullmatch(r"\s*[A-Za-z_$][\w$]*", token):
                if current:
                    out.append((current, text[seg_start:i]))
                current, token, seg_start = token.strip(), "", i
            elif ch == ",":
                token = ""
            else:
                token += ch
            i += 1
            continue
        i += 1
    if current:
        out.append((current, text[seg_start:i]))
    return out


def public_fields(text, start):
    fields = []
    for name, segment in top_level_fields(text, start):
        describes = re.findall(r'\.describe\(["\'`](.{0,9})', segment)
        if name in ("subtype", "type") or (describes and describes[-1].startswith("@internal")):
            continue
        fields.append(name)
    return fields


def snake(name):
    return re.sub(r"(?<=[a-z0-9])([A-Z])", r"_\1", name).lower()


def covered(src, name):
    """A quoted wire name (json! keys, serde renames) or a `pub` field."""
    return f'"{name}"' in src or re.search(rf"\bpub {re.escape(snake(name))}\b", src) is not None


def rust_blocks(src, header):
    blocks = re.findall(rf"^{header}[^\n]*\{{(.*?)^\}}", src, re.M | re.S)
    return "\n".join(blocks)


def session_method(src, name):
    # Session has multiple impls, and Simulator also defines connect.
    method = re.compile(rf"^    (?:pub(?:\(crate\))? )?(?:async )?fn {name}\(.*?^    \}}", re.M | re.S)
    match = method.search(rust_blocks(src, "impl Session "))
    return match[0] if match else ""


def request_covered(src, owner, field):
    if owner == "initialize":
        if field == "settings":
            handshake = session_method(src, "connect")
            return ('"--initialize-fields=settings"' in session_method(src, "spawn_with_settings_delivery")
                    and re.search(r'body\["settings"\]\s*=', handshake) is not None)
        return covered(rust_blocks(src, "pub struct Initialize "), field)
    if owner == "update_settings":
        return covered(session_method(src, "update_settings_for") or session_method(src, "update_settings"), field)
    return covered(src, field)


def contract_gaps(declarations, src):
    """Compare string alternatives with their owning Rust types, including response-only fields."""
    def field_type(owner, field):
        block = re.search(rf"^(?:export )?declare type {owner} = \{{(.*?)^\}};", declarations, re.M | re.S)
        if not block:
            sys.exit(f"Cannot read {owner}")
        match = re.search(rf"^    {field}\??: (.*?);", block[1], re.M)
        return match[1] if match else ""

    def literals(expression):
        return re.findall(r"'([^']+)'", expression)

    sources = literals(field_type("SDKControlUpdateSettingsRequest", "source"))
    if not sources:
        sys.exit("Cannot read update_settings.source alternatives")
    variants = re.findall(r"^    (\w+),", rust_blocks(src, "pub enum SettingsSource "), re.M)
    supported = {v[0].lower() + v[1:] for v in variants}
    writer = session_method(src, "update_settings_for") or session_method(src, "update_settings")
    if "source: SettingsSource" not in writer:
        supported.clear()
    for source in sources:
        if source not in supported and f'"{source}"' not in writer:
            yield f"update_settings.source={source}"

    if field_type("SDKControlInitializeResponse", "settings_applied"):
        if ('get("settings_applied")' not in session_method(src, "settings_applied")
                or "session.settings_applied()" not in session_method(src, "connect")):
            yield "initialize.response.settings_applied"
    if field_type("SDKControlPermissionRequest", "non_blocking"):
        if 'get("non_blocking")' not in rust_blocks(src, "impl CanUseToolRequest "):
            yield "can_use_tool.non_blocking"
    reasons = field_type("SDKPermissionDenial", "auto_mode_unchecked")
    for reason in literals(reasons):
        if f'"{reason}"' not in rust_blocks(src, r"impl<'a> UncheckedReason<'a> "):
            yield f"permission_denials.auto_mode_unchecked={reason}"
    terminal = re.search(r"^export declare type TerminalReason = (.*);", declarations, re.M)
    if terminal and "five_hour_line_reached" in literals(terminal[1]):
        for owner in ("ResultMessage", "TurnResult"):
            if '"five_hour_line_reached"' not in rust_blocks(src, f"impl {owner} "):
                yield f"{owner}.terminal_reason=five_hour_line_reached"


def public_subtypes(text):
    subtypes = {}
    for m in re.finditer(r'c\(\{subtype:[\w$]+\("([a-z_]+)"\)', text):
        end = object_end(text, m.start() + 2)
        tail = text[end:end + 40]
        internal = re.match(r'\}\)\.describe\(["\'`]@internal', tail) is not None
        subtypes[m.group(1)] = subtypes.get(m.group(1), False) or not internal
    return sorted(name for name, public in subtypes.items() if public)


def declaration_schemas(text):
    """Read top-level fields from the published SDK control union and user frame."""
    union = re.search(r"^declare type SDKControlRequestInner = ([^;]+);", text, re.M)
    if not union:
        sys.exit("Missing SDKControlRequestInner union in --sdk-types")
    schemas = {}
    for name in [*union[1].split(" | "), "SDKUserMessage"]:
        match = re.search(
            rf"^(?:export )?declare type {re.escape(name)} = \{{(.*?)^\}}", text, re.M | re.S)
        if not match:
            sys.exit(f"Missing declaration for {name}")
        body = re.sub(r"/\*.*?\*/", "", match[1], flags=re.S)
        subtype = re.search(r"^    subtype: '([^']+)';", body, re.M)
        if name != "SDKUserMessage" and not subtype:
            sys.exit(f"Missing subtype in {name}")
        fields = re.findall(r"^    (\w+)\??:", body, re.M)
        schemas[subtype[1] if subtype else "user"] = [f for f in fields if f not in ("subtype", "type")]
    return schemas


def capabilities_in(lines):
    """Capability names from the CLI's stdout, up to the `system` init frame.
    Returns None without that frame: the list would be incomplete."""
    names = set()
    for line in lines:
        try:
            frame = json.loads(line)
        except ValueError:
            continue
        if frame.get("type") == "control_response":
            names.update((frame["response"].get("response") or {}).get("capabilities", []))
        elif frame.get("type") == "system" and frame.get("subtype") == "init":
            names.update(frame.get("capabilities", []))
            return sorted(names)
    return None


def cli_capabilities():
    """Ask the installed CLI in a throwaway HOME. The model address is closed:
    the init frame comes before the first request."""
    frames = [
        {"type": "control_request", "request_id": "parity", "request": {"subtype": "initialize"}},
        {"type": "user", "uuid": "00000000-0000-4000-8000-000000000001", "parent_tool_use_id": None,
         "message": {"role": "user", "content": "parity"}},
    ]
    with tempfile.TemporaryDirectory() as home:
        env = {"PATH": os.environ["PATH"], "HOME": home, "CLAUDE_CONFIG_DIR": home,
               "ANTHROPIC_API_KEY": "parity", "ANTHROPIC_BASE_URL": "http://127.0.0.1:9",
               "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC": "1", "CLAUDE_CODE_MAX_RETRIES": "0"}
        cli = subprocess.Popen(
            ["claude", "-p", "--input-format", "stream-json", "--output-format", "stream-json", "--verbose",
             "--setting-sources", "", "--strict-mcp-config", "--no-session-persistence"],
            cwd=home, env=env, text=True, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL)
        try:
            out, _ = cli.communicate("".join(json.dumps(f) + "\n" for f in frames), timeout=60)
        except subprocess.TimeoutExpired:
            cli.kill()
            out, _ = cli.communicate()
    return capabilities_in(out.splitlines())


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--sdk-types", type=pathlib.Path, help="sdk.d.ts from the matching official Agent SDK release")
    args = parser.parse_args()
    src = "\n".join(p.read_text() for p in sorted((ROOT / "src").rglob("*.rs")))
    skip = ignored()
    help_text = subprocess.run(["claude", "--help"], capture_output=True, text=True).stdout
    flags = sorted(set(re.findall(r"^  (?:-\w, )?(--[a-zA-Z][a-zA-Z0-9-]*)", help_text, re.M)))
    version = subprocess.run(["claude", "--version"], capture_output=True, text=True).stdout.strip()

    missing_flags = [f for f in flags if f'"{f}"' not in src and f not in skip]
    missing_hooks = []
    gaps = []
    if args.sdk_types:
        declarations = args.sdk_types.read_text()
        schemas = declaration_schemas(declarations)
        gaps = list(contract_gaps(declarations, src))
        events = re.search(r"^export declare type HookEvent = ([^;]+);", declarations, re.M)
        rust_events = re.search(r"pub enum HookEventKind \{([^}]+)\}", src)
        if not events or not rust_events:
            sys.exit("Cannot compare HookEvent declarations")
        hooks = re.findall(r"'(\w+)'", events[1])
        if not hooks:
            sys.exit("Empty HookEvent declaration")
        missing_hooks = sorted(set(hooks) - set(re.findall(r"^    (\w+),", rust_events[1], re.M)))
        print(f"hooks: {len(hooks)} declared, {len(missing_hooks)} not covered")
        for hook in missing_hooks:
            print(f"  {hook}")
    else:
        text = binary_text()
        subtypes = public_subtypes(text)
        starts = {s: text.find(f'c({{subtype:v("{s}")') for s in subtypes if s not in skip}
        starts["user"] = text.find('c({type:v("user"),message:')
        schemas = {s: public_fields(text, pos) for s, pos in starts.items() if pos >= 0}
        if not subtypes or len(schemas) != len(starts):
            schemas = {}
    missing_subtypes = [s for s in schemas if s != "user" and s not in skip and f'"{s}"' not in src]
    missing_fields = [
        f"{owner}.{field}" for owner, fields in schemas.items() if owner not in skip
        for field in fields if not request_covered(src, owner, field) and f"{owner}.{field}" not in skip
    ]

    print(f"claude {version}")
    print(f"flags: {len(flags)} listed, {len(missing_flags)} not covered")
    for f in missing_flags:
        print(f"  {f}")
    if not schemas or not flags:
        sys.exit("Incomplete CLI scan. Supply --sdk-types with matching sdk.d.ts for an AOT binary.")
    print(f"control requests: {len(schemas) - 1} scanned, {len(missing_subtypes)} public subtypes not covered")
    for s in missing_subtypes:
        print(f"  {s}")
    print(f"fields: {len(missing_fields)} public fields not covered")
    for f in missing_fields:
        print(f"  {f}")
    for gap in gaps:
        print(f"  missing contract: {gap}")
    capabilities = cli_capabilities()
    if capabilities is None:
        sys.exit("Incomplete CLI scan. The CLI sent no system init frame.")
    missing_capabilities = [c for c in capabilities if f'"{c}"' not in src and f"`{c}`" not in src
                            and f"capability:{c}" not in skip]
    print(f"capabilities: {len(capabilities)} listed, {len(missing_capabilities)} not covered")
    for c in missing_capabilities:
        print(f"  {c}")
    sys.exit(1 if (gaps or missing_hooks or missing_flags or missing_subtypes or missing_fields
                   or missing_capabilities) else 0)


if __name__ == "__main__":
    main()
