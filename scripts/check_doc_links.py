#!/usr/bin/env python3
"""Check every relative markdown link in reference/, docs/ and the root
docs: the target file must exist and a `#anchor` must name a heading in
it (GitHub slug rules). Prints each broken link; exit 1 if any.
"""

import pathlib
import re
import sys

ROOT = pathlib.Path(__file__).resolve().parent.parent
LINK = re.compile(r"\]\(([^)\s]+?\.md)(#[^)\s]*)?\)")
HEADING = re.compile(r"^#{1,6}\s+(.*?)\s*#*\s*$")


def slug(title: str) -> str:
    s = title.strip().lower()
    s = re.sub(r"[^\w\- ]", "", s)
    return s.replace(" ", "-")


def anchors(path: pathlib.Path) -> set[str]:
    seen: dict[str, int] = {}
    out = set()
    in_fence = False
    for line in path.read_text(encoding="utf-8").splitlines():
        if line.lstrip().startswith("```"):
            in_fence = not in_fence
            continue
        m = None if in_fence else HEADING.match(line)
        if m:
            base = slug(m.group(1))
            n = seen.get(base, 0)
            out.add(base if n == 0 else f"{base}-{n}")
            seen[base] = n + 1
    return out


def main() -> int:
    files = list((ROOT / "reference").rglob("*.md")) + list((ROOT / "docs").rglob("*.md"))
    files += [ROOT / f for f in ("AGENTS.md", "README.md") if (ROOT / f).exists()]
    bad = 0
    for f in sorted(files):
        for n, line in enumerate(f.read_text(encoding="utf-8").splitlines(), 1):
            for m in LINK.finditer(line):
                target, frag = m.group(1), m.group(2)
                if "://" in target:
                    continue
                dest = (f.parent / target).resolve()
                where = f"{f.relative_to(ROOT)}:{n}"
                if not dest.exists():
                    print(f"{where}: missing file {target}")
                    bad += 1
                elif frag and frag[1:] not in anchors(dest):
                    print(f"{where}: missing anchor {target}{frag}")
                    bad += 1
    print(f"{bad} broken links", file=sys.stderr)
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main())
