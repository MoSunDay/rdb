#!/usr/bin/env python3
"""Pure-functional Rust lexer scanner enforcing 0 non-test prod unwrap/expect (34-4)."""

from __future__ import annotations

import re
from pathlib import Path
from typing import Any, Dict, List, Tuple

UNWRAP_RE = re.compile(r"\.\s*(unwrap|expect)\s*\(")
CFG_TEST_RE = re.compile(r"\btest\b")
CFG_NOT_TEST_RE = re.compile(r"\bnot\s*\(\s*test\s*\)")
TEST_SEGMENTS = ("/tests/", "/benches/", "/examples/")
TEST_EXACT_NAMES = {"tests.rs", "test_support.rs", "test_util.rs"}
TEST_SUFFIXES = ("_tests.rs", "_test.rs", "_tests_extra.rs")


def is_prod_rust_file(root: Path, path: Path) -> bool:
    if path.suffix != ".rs":
        return False
    rel = "/" + str(path.relative_to(root))
    if not (rel.startswith("/src/") or rel.startswith("/crates/")):
        return False
    if any(seg in rel for seg in TEST_SEGMENTS):
        return False
    name = path.name
    if name in TEST_EXACT_NAMES or name.startswith("tests_") or name.endswith(TEST_SUFFIXES):
        return False
    return True


def _is_ident_char(ch: str) -> bool:
    return ch.isalnum() or ch == "_"


def _try_raw_string(src: str, i: int) -> int:
    """Return index of opening quote if a raw string starts at i, else -1."""
    n = len(src)
    if i > 0 and _is_ident_char(src[i - 1]):
        return -1
    j = i
    if src[j] in ("b", "c") and j + 1 < n and src[j + 1] == "r":
        j += 2
    elif src[j] == "r":
        j += 1
    else:
        return -1
    while j < n and src[j] == "#":
        j += 1
    return j if j < n and src[j] == '"' else -1


def strip_rust_literals_and_comments(src: str) -> str:
    """Replace comments, strings, raw strings, and char literals with spaces, keeping newlines."""
    out: List[str] = []
    i, n = 0, len(src)
    while i < n:
        ch = src[i]
        nxt = src[i + 1] if i + 1 < n else ""
        if ch == "/" and nxt == "/":
            while i < n and src[i] != "\n":
                out.append(" ")
                i += 1
            continue
        if ch == "/" and nxt == "*":
            depth, i = 1, i + 2
            out.extend((" ", " "))
            while i < n and depth > 0:
                if src[i] == "/" and i + 1 < n and src[i + 1] == "*":
                    depth += 1
                    out.extend((" ", " "))
                    i += 2
                elif src[i] == "*" and i + 1 < n and src[i + 1] == "/":
                    depth -= 1
                    out.extend((" ", " "))
                    i += 2
                else:
                    out.append("\n" if src[i] == "\n" else " ")
                    i += 1
            continue
        qpos = _try_raw_string(src, i)
        if qpos >= 0:
            hashes = qpos - i - (2 if src[i] in ("b", "c") else 1)
            closing = '"' + ("#" * hashes)
            out.extend(" " * (qpos - i + 1))
            i = qpos + 1
            while i < n:
                if src.startswith(closing, i):
                    out.extend(" " * len(closing))
                    i += len(closing)
                    break
                out.append("\n" if src[i] == "\n" else " ")
                i += 1
            continue
        if ch == '"':
            out.append(" ")
            i += 1
            while i < n:
                c = src[i]
                if c == "\\" and i + 1 < n:
                    out.append(" ")
                    out.append("\n" if src[i + 1] == "\n" else " ")
                    i += 2
                elif c == '"':
                    out.append(" ")
                    i += 1
                    break
                else:
                    out.append("\n" if c == "\n" else " ")
                    i += 1
            continue
        if ch == "'":
            if nxt == "\\":
                end = src.find("'", i + 2)
                if end != -1 and "\n" not in src[i:end]:
                    out.extend(" " * (end - i + 1))
                    i = end + 1
                    continue
            elif i + 2 < n and src[i + 2] == "'" and nxt != "\n":
                out.extend((" ", " ", " "))
                i += 3
                continue
        out.append(ch)
        i += 1
    return "".join(out)


def _skip_bracket(code: str, start: int, open_ch: str, close_ch: str) -> int:
    depth, i, n = 0, start, len(code)
    while i < n:
        if code[i] == open_ch:
            depth += 1
        elif code[i] == close_ch:
            depth -= 1
            if depth == 0:
                return i + 1
        i += 1
    return n


def _is_cfg_test_attr(attr_body: str) -> bool:
    stripped = attr_body.strip()
    if not stripped.startswith("cfg"):
        return False
    p = stripped.find("(")
    if p < 0 or stripped[:p].strip() != "cfg":
        return False
    inner = stripped[p + 1 : stripped.rfind(")")]
    return bool(CFG_TEST_RE.search(inner)) and not bool(CFG_NOT_TEST_RE.search(inner))


def strip_cfg_test_items(code: str) -> str:
    """Blank out items annotated with #[cfg(test)] (or any/all(test,...)) preserving newlines."""
    chars = list(code)
    i, n = 0, len(code)
    while i < n:
        if code[i] == "#" and i + 1 < n and code[i + 1] == "[":
            end_attr = _skip_bracket(code, i + 1, "[", "]")
            if _is_cfg_test_attr(code[i + 2 : end_attr - 1]):
                j = end_attr
                while j < n:
                    while j < n and code[j].isspace():
                        j += 1
                    if j + 1 < n and code[j] == "#" and code[j + 1] == "[":
                        j = _skip_bracket(code, j + 1, "[", "]")
                        continue
                    break
                while j < n and code[j] not in "{;":
                    j += 1
                item_end = _skip_bracket(code, j, "{", "}") if (j < n and code[j] == "{") else min(j + 1, n)
                for k in range(i, item_end):
                    if chars[k] != "\n":
                        chars[k] = " "
                i = item_end
                continue
            i = end_attr
            continue
        i += 1
    return "".join(chars)


def scan_file_prod_unwraps(root: Path, path: Path) -> List[Dict[str, Any]]:
    raw = path.read_text(encoding="utf-8", errors="ignore")
    lines = raw.splitlines()
    cleaned = strip_cfg_test_items(strip_rust_literals_and_comments(raw))
    rel = str(path.relative_to(root))
    hits: List[Dict[str, Any]] = []
    for m in UNWRAP_RE.finditer(cleaned):
        line_no = cleaned.count("\n", 0, m.start()) + 1
        text = lines[line_no - 1].strip() if 1 <= line_no <= len(lines) else ""
        hits.append({"path": rel, "line": line_no, "kind": m.group(1), "text": text})
    return hits


def audit_prod_unwraps(root: Path) -> Tuple[int, List[Dict[str, Any]]]:
    scanned = 0
    hits: List[Dict[str, Any]] = []
    for d in ("src", "crates"):
        base = root / d
        if not base.exists():
            continue
        for f in sorted(base.rglob("*.rs")):
            if not f.is_file() or not is_prod_rust_file(root, f):
                continue
            scanned += 1
            hits.extend(scan_file_prod_unwraps(root, f))
    return scanned, hits


if __name__ == "__main__":
    import json
    n_files, unwrap_hits = audit_prod_unwraps(Path(".").resolve())
    print(json.dumps({"prod_files_scanned": n_files, "prod_unwrap_count": len(unwrap_hits), "hits": unwrap_hits}, indent=2))
    raise SystemExit(0 if not unwrap_hits else 1)
