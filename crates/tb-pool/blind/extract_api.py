#!/usr/bin/env python3
"""Print only the doc comments, type definitions and fn signature lines of Rust/Verus files.

Used for the blind phase of the contract experiment (see `contracts.rs` beside it): the
existing Verus specs must not be seen. Dropped: bodies; everything from a signature's
`requires`/`ensures`/`decreases`/`recommends` on; `spec fn` and `proof fn` items with their
doc comments; macro invocations; tests (`#[cfg(test)]` items, `mod tests`).
"""
import re
import sys


def strip(line):
    """Remove string and char literals and // comments, for brace counting."""
    s = re.sub(r'"(\\.|[^"\\])*"', '""', line)
    s = re.sub(r"'(\\.|[^'\\])'", "''", s)
    s = re.sub(r"//.*", "", s)
    return s


CLAUSE = re.compile(
    r"^\s*(requires|ensures|decreases|recommends|opens_invariants|no_unwind|via|when|returns)\b"
)
FN = re.compile(
    r"^\s*(pub(\([^)]*\))?\s+)?((const|unsafe|async|open|closed|broadcast|uninterp|tracked|exec|spec|proof|axiom|spec\(checked\))\s+)*fn\b"
)
SPECFN = re.compile(r"\b(spec|proof|axiom|broadcast)\b|spec\(checked\)")
TYPE = re.compile(r"^\s*(pub(\([^)]*\))?\s+)?(ghost\s+|tracked\s+)?(struct|enum|union|type)\b")
CONST = re.compile(r"^\s*(pub(\([^)]*\))?\s+)?(exec\s+)?(const|static)\s+[A-Z_]")
CONTAINER = re.compile(
    r"^\s*(pub(\([^)]*\))?\s+)?(unsafe\s+)?(impl\b|trait\b|mod\s+\w+\s*\{|verus!\s*\{)"
)
TESTATTR = re.compile(r"^\s*#\[(cfg\(test\)|test|cfg\(all\(test|cfg\(any\(test)")
TESTMOD = re.compile(r"^\s*(pub\s+)?mod\s+\w*(test|proof|spec)\w*\s*\{")


def process(path):
    lines = open(path).read().split("\n")
    n = len(lines)
    out = []
    docs = []
    skip_next_item = False

    def skip_item(i):
        """From line i to the end of the item: brace balanced, or a ';' before any brace."""
        depth = 0
        seen = False
        while i < n:
            for ch in strip(lines[i]):
                if ch == "{":
                    depth += 1
                    seen = True
                elif ch == "}":
                    depth -= 1
                elif ch == ";" and depth == 0 and not seen:
                    return i + 1
            i += 1
            if seen and depth <= 0:
                return i
        return i

    i = 0
    while i < n:
        line = lines[i]
        st = line.strip()
        if st.startswith("//!"):
            out.append(line)
            i += 1
            continue
        if st.startswith("///"):
            docs.append(line)
            i += 1
            continue
        if st.startswith("//") or st == "":
            if st == "":
                docs = []
            i += 1
            continue
        if TESTATTR.match(line):
            skip_next_item = True
            docs = []
            i += 1
            continue
        if st.startswith("#[") or st.startswith("#!["):
            i += 1
            continue
        if skip_next_item:
            i = skip_item(i)
            skip_next_item = False
            docs = []
            continue
        if TESTMOD.match(line):
            i = skip_item(i)
            docs = []
            continue
        if FN.match(line):
            head = line.split("fn", 1)[0]
            if SPECFN.search(head):
                i = skip_item(i)
                docs = []
                continue
            out.extend(docs)
            docs = []
            j = i
            while j < n:
                l = lines[j]
                if CLAUSE.match(l):
                    break
                s = strip(l)
                depth = 0
                cut = None
                for k, ch in enumerate(s):
                    if ch in "([":
                        depth += 1
                    elif ch in ")]":
                        depth -= 1
                    elif ch == "{":
                        cut = k
                        break
                    elif ch == ";" and depth <= 0:
                        cut = k
                        break
                if cut is not None:
                    out.append(s[:cut].rstrip())
                    break
                out.append(s.rstrip())
                j += 1
            i = skip_item(i)
            continue
        if TYPE.match(line):
            out.extend(docs)
            docs = []
            e = skip_item(i)
            for l in lines[i:e]:
                t = l.strip()
                if t.startswith("///") or not t.startswith("//"):
                    out.append(l)
            i = e
            continue
        if CONST.match(line):
            out.extend(docs)
            docs = []
            out.append(strip(line).split("=")[0].rstrip() + ";")
            i = skip_item(i)
            continue
        if CONTAINER.match(line):
            out.extend(docs)
            docs = []
            out.append(strip(line).rstrip())
            i += 1
            continue
        if st.startswith("}"):
            out.append(line[: len(line) - len(line.lstrip())] + "}")
            i += 1
            docs = []
            continue
        if re.match(r"(pub(\([^)]*\))?\s+)?(use|mod)\s", st) and st.endswith(";"):
            out.append(line)
            i += 1
            docs = []
            continue
        out.append("    // [dropped item]")
        i = skip_item(i)
        docs = []
    return out


if __name__ == "__main__":
    for p in sys.argv[1:]:
        print("=" * 20, p)
        print("\n".join(process(p)))
