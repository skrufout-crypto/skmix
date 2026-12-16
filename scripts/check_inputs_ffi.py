#!/usr/bin/env python3
"""Audit handwritten Rust sources before building the native adapters.

This lexical inventory includes inactive cfg branches. Rustc and Clippy remain
responsible for expanded macros, lint enforcement and type checking.
"""

from pathlib import Path
import re
import sys
from textwrap import shorten


ROOT = Path(__file__).resolve().parents[1]
GUARDS = {
    f"crates/{name}/src/lib.rs": "forbid"
    for name in ("core", "config", "audio", "mixer", "ui")
}
GUARDS["crates/app/src/main.rs"] = "forbid"
GUARDS["crates/app/src/lib.rs"] = "forbid"
GUARDS["crates/outputs/src/hdmi_out/mod.rs"] = "forbid"
for adapter in ("inputs", "encode", "outputs", "platform"):
    GUARDS[f"crates/{adapter}/src/lib.rs"] = "deny"
GATES = {
    "crates/platform/src/lib.rs": ("os",),
    "crates/inputs/src/ffi/mod.rs": ("ffmpeg", "ndi", "srt", "decklink", "aja"),
    "crates/inputs/src/capture/mod.rs": ("media_foundation", "v4l2"),
    "crates/encode/src/ffi/mod.rs": ("ffmpeg",),
    "crates/outputs/src/ffi/mod.rs": ("ffmpeg", "srt", "ndi", "decklink", "aja"),
}
NATIVE = {
    f"{gate.split('/')[1]}/{name}": f"{gate.rsplit('/', 1)[0]}/{name}/"
    for gate, names in GATES.items() for name in names
}

# Preserve positions while masking literals and comments. A lifetime such as
# 'a is not a character literal. Rust block comments may nest.
NON_CODE = re.compile(
    r'(?P<line>//[^\n]*)|(?P<block>/\*)|'
    r'\b(?:br|cr|r)(?P<hashes>#{0,255})"|'
    r'\br#unsafe\b|(?:b|c)?"(?:\\.|[^"\\])*"|'
    r"'(?:\\(?:u\{[\da-fA-F_]+\}|x[\da-fA-F]{2}|.)|[^'\\\n])'",
    re.DOTALL,
)
BLOCK_EDGE = re.compile(r"/\*|\*/")
RELAX = re.compile(r"\b(?:allow|warn|expect)\s*\([^)]*\bunsafe_code\b")
GATE_ATTR = re.compile(
    r"#\s*\[\s*(allow\s*\(\s*unsafe_code\s*,?\s*\))\s*\]\s*"
    r"(?:pub(?:\s*\(\s*crate\s*\))?\s+)?mod\s+(\w+)\s*;"
)
UNSAFE = re.compile(r"\bunsafe\b\s*(?:(?P<block>\{)|(?:extern\s+)?(?P<fn>fn)\b)?")


def rust_source(text):
    """Return code and a map of standalone // comments by one-based line."""
    masked = list(text)
    comments = {}
    pos = 0
    while match := NON_CODE.search(text, pos):
        start, pos = match.span()
        if match["line"]:
            if not text[text.rfind("\n", 0, start) + 1:start].strip():
                comments[text.count("\n", 0, start) + 1] = match[0][2:].strip()
        elif match["block"]:
            depth = 1
            for edge in BLOCK_EDGE.finditer(text, pos):
                depth += 1 if edge[0] == "/*" else -1
                if not depth:
                    pos = edge.end()
                    break
            else:
                raise ValueError("unclosed block comment")
        elif match["hashes"] is not None:
            end = '"' + match["hashes"]
            pos = text.index(end, pos) + len(end)
        masked[start:pos] = re.sub(r"[^\n]", " ", text[start:pos])
    return "".join(masked), comments


def rationale(comments, line):
    """Require a contiguous SAFETY note directly above the statement."""
    parts = []
    while line - 1 in comments:
        line -= 1
        note = comments[line]
        if note.startswith("SAFETY:"):
            parts.append(note[len("SAFETY:"):])
            return shorten(" ".join(reversed(parts)), width=180, placeholder="...")
        parts.append(note)
    return ""


def audit(root):
    errors = []
    counts = dict.fromkeys(NATIVE, 0)
    functions = function_types = 0
    files = {
        path.relative_to(root).as_posix(): path
        for path in sorted((root / "crates").rglob("*.rs"))
    }
    required = set(GUARDS) | set(GATES) | {p + "mod.rs" for p in NATIVE.values()}
    for path in sorted(required - files.keys()):
        errors.append(f"{path}:1 missing required Rust file")

    for path, file in files.items():
        try:
            code, comments = rust_source(file.read_text(encoding="utf-8-sig"))
        except (ValueError, OSError) as exc:
            errors.append(f"{path}:1 cannot scan source: {exc}")
            continue
        if path in GUARDS:
            level = GUARDS[path]
            header = re.match(r"(?:\s*#!\s*\[[^]]*\])*", code)[0]
            if f"#![{level}(unsafe_code)]" not in re.sub(r"\s+", "", header):
                errors.append(f"{path}:1 missing crate-level #![{level}(unsafe_code)]")
            else:
                print(f"{path}  {level}(unsafe_code)")

        gates = {m.start(1): m[2] for m in GATE_ATTR.finditer(code)} if path in GATES else {}
        if path in GATES and sorted(gates.values()) != sorted(GATES[path]):
            errors.append(f"{path}:1 expected one #[allow(unsafe_code)] per adapter")
        for attr in RELAX.finditer(code):
            line = code.count("\n", 0, attr.start()) + 1
            if attr.start() not in gates:
                errors.append(f"{path}:{line} unauthorized relaxation of unsafe_code")
            else:
                print(f"{path}:{line}  allow(unsafe_code) on mod {gates[attr.start()]}")

        previous_line = None
        for item in UNSAFE.finditer(code):
            line = code.count("\n", 0, item.start()) + 1
            site = f"{path}:{line}"
            module = next((name for name, prefix in NATIVE.items() if path.startswith(prefix)), None)
            if module is None:
                errors.append(f"{site} unsafe outside native adapters")
                continue
            if item["block"]:
                kind = "unsafe block"
                counts[module] += 1
            elif item["fn"]:
                # Unnamed fn(...) declarations are ABI types, not executable
                # code. Their actual loads and calls require SAFETY comments.
                if code[item.end():].lstrip().startswith("("):
                    function_types += 1
                    continue
                kind = "unsafe fn"
                functions += 1
            else:
                errors.append(f"{site} unsupported unsafe declaration")
                continue
            # One explanation cannot cover two separate unsafe expressions.
            note = rationale(comments, line) if line != previous_line else ""
            previous_line = line
            if not note:
                errors.append(f"{site} {kind} requires a preceding // SAFETY: explanation")
            print(f"{site}  {kind}  {note}")

    for error in errors:
        print(f"ERROR {error}", file=sys.stderr)
    print(" ".join(f"{name}={blocks}" for name, blocks in counts.items()))
    print(f"Rust files={len(files)} blocks={sum(counts.values())} functions={functions} "
          f"function_types={function_types} errors={len(errors)}")
    return int(bool(errors))


if __name__ == "__main__":
    sys.exit(audit(ROOT))
