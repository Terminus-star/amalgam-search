"""Rough verbosity and comment metrics for C-family codebases (Go, C, Rust).

Usage: python -I metrics.py LABEL=DIR:EXT [LABEL=DIR:EXT ...]
  e.g. fzf=../ref/fzf/src:go fsearch=../ref/fsearch/src:c

Line-based, so approximate: a line is a comment if it starts with //, /* or is
inside a /* */ block; "//" after code counts as a trailing comment. Test code
is skipped (Go *_test.go, Rust tests/ and benches/ and everything after
#[cfg(test)], C tests/ folders). The same rules apply to every project, so the
numbers compare fairly even where they are not exact.
"""

import re
import sys
from pathlib import Path

FUNC_START = {
    "go": re.compile(r"^func\s"),
    "c": re.compile(r"^[a-z_][a-z0-9_]*\s*\("),  # FSearch: name at column 0
    "rs": re.compile(r"^(\s*)(pub(\([^)]*\))?\s+)?(const\s+)?(async\s+)?(unsafe\s+)?fn\s"),
}


def source_files(root, ext):
    for path in sorted(Path(root).rglob(f"*.{ext}")):
        parts = set(path.parts)
        if "tests" in parts or "benches" in parts or path.name.endswith("_test.go"):
            continue
        yield path
    if ext == "c":  # headers count too
        for path in sorted(Path(root).rglob("*.h")):
            if "tests" not in path.parts:
                yield path


def lines_of(path, ext):
    lines = path.read_text(errors="replace").splitlines()
    if ext == "rs":
        for n, line in enumerate(lines):
            if line.strip().startswith("#[cfg(test)]"):
                return lines[:n]
    return lines


def function_lengths(lines, ext):
    """Lengths in lines, from the signature to its closing brace."""
    start_re = FUNC_START["go" if ext == "go" else "c" if ext in ("c", "h") else "rs"]
    lengths = []
    for n, line in enumerate(lines):
        m = start_re.match(line)
        if not m or line.rstrip().endswith(";"):
            continue
        indent = m.group(1) if ext == "rs" and m.group(1) else ""
        closing = indent + "}"
        for k in range(n + 1, min(n + 2000, len(lines))):
            if lines[k].rstrip() == closing:
                lengths.append(k - n + 1)
                break
    return lengths


def measure(root, ext):
    stats = dict(files=0, code=0, comment=0, doc=0, blank=0, trailing=0, long=0)
    file_sizes, funcs, comment_lens = [], [], []
    for path in source_files(root, ext):
        lines = lines_of(path, ext)
        stats["files"] += 1
        code_here = 0
        in_block = False
        for raw in lines:
            s = raw.strip()
            if in_block:
                stats["comment"] += 1
                comment_lens.append(len(s))
                in_block = "*/" not in s
            elif not s:
                stats["blank"] += 1
            elif s.startswith("//") or s.startswith("/*"):
                stats["comment"] += 1
                comment_lens.append(len(s))
                if s.startswith(("///", "//!")):
                    stats["doc"] += 1
                in_block = s.startswith("/*") and "*/" not in s
            else:
                stats["code"] += 1
                code_here += 1
                if "//" in s and "://" not in s and '"' not in s.split("//")[0][-1:]:
                    stats["trailing"] += 1
                if len(raw.expandtabs(4)) > 100:
                    stats["long"] += 1
        file_sizes.append((code_here, path.name))
        funcs += function_lengths(lines, path.suffix.lstrip("."))
    return stats, file_sizes, funcs, comment_lens


def pct(values, q):
    if not values:
        return 0
    values = sorted(values)
    return values[min(len(values) - 1, int(q * len(values)))]


def main():
    header = (
        f"{'project':<12}{'files':>6}{'code':>8}{'cmt/code':>9}{'doc %':>7}"
        f"{'trail/kloc':>11}{'file p50':>9}{'file p90':>9}{'fn p50':>7}"
        f"{'fn p90':>7}{'fn>80':>7}{'>100col %':>10}  largest file"
    )
    print(header)
    for arg in sys.argv[1:]:
        label, rest = arg.split("=", 1)
        root, ext = rest.rsplit(":", 1)
        stats, sizes, funcs, _ = measure(root, ext)
        code = max(stats["code"], 1)
        largest = max(sizes) if sizes else (0, "-")
        print(
            f"{label:<12}{stats['files']:>6}{stats['code']:>8}"
            f"{stats['comment'] / code:>9.2f}"
            f"{100 * stats['doc'] / max(stats['comment'], 1):>7.0f}"
            f"{1000 * stats['trailing'] / code:>11.1f}"
            f"{pct([s for s, _ in sizes], 0.5):>9}{pct([s for s, _ in sizes], 0.9):>9}"
            f"{pct(funcs, 0.5):>7}{pct(funcs, 0.9):>7}"
            f"{100 * sum(f > 80 for f in funcs) / max(len(funcs), 1):>6.0f}%"
            f"{100 * stats['long'] / code:>9.1f}%"
            f"  {largest[1]} ({largest[0]})"
        )


if __name__ == "__main__":
    main()
