#!/usr/bin/env python3
"""Print only the public API of Rust files: //! and /// docs, public type
definitions (public fields only), and public fn signatures. No bodies, no
private items, no test modules."""
import re, sys


def strip(line):
    line = re.sub(r'"(\\.|[^"\\])*"', '""', line)
    line = re.sub(r"'(\\.|[^'\\])'", "' '", line)
    line = re.sub(r'//.*', '', line)
    return line


def run(path):
    print(f"\n======== {path} ========")
    lines = open(path).read().split('\n')
    i = 0
    n = len(lines)
    depth = 0
    ctx = []
    docs = []

    def cur():
        return ctx[-1][0] if ctx else 'top'

    while i < n:
        raw = lines[i]
        s = raw.strip()
        code = strip(raw)
        c = cur()
        opens = code.count('{')
        closes = code.count('}')
        if c == 'skip':
            depth += opens - closes
            if depth <= ctx[-1][1]:
                ctx.pop()
            i += 1
            continue
        if s.startswith('//!'):
            print(raw)
            i += 1
            continue
        if s.startswith('///'):
            docs.append(raw)
            i += 1
            continue
        if s.startswith('#['):
            bal = 0
            while True:
                cc = strip(lines[i])
                bal += cc.count('[') - cc.count(']')
                docs.append(lines[i] if bal == 0 or len(docs) == 0 or True else '')
                i += 1
                if bal <= 0:
                    break
            continue
        if s == '' or s.startswith('//'):
            if s == '':
                docs = []
            i += 1
            continue
        if c == 'type':
            kind = ctx[-1][2]
            if closes > opens and depth + opens - closes <= ctx[-1][1]:
                depth += opens - closes
                ctx.pop()
                print(raw)
                docs = []
                i += 1
                continue
            if kind == 'enum' or s.startswith('pub '):
                for d in docs:
                    print(d)
                print(raw)
            else:
                print(raw[:len(raw) - len(raw.lstrip())] + '/* private field elided */')
            depth += opens - closes
            docs = []
            i += 1
            continue
        is_test = any('cfg(test)' in d for d in docs)
        m = re.match(r'\s*(pub(\([a-z]+\))?\s+)?((?:const\s+|unsafe\s+|async\s+)*)(fn|struct|enum|impl|trait|mod|const|static|type|use)\b', raw)
        if not m:
            depth += opens - closes
            while ctx and depth <= ctx[-1][1]:
                ctx.pop()
                print(raw)
            docs = []
            i += 1
            continue
        vis = m.group(1)
        kw = m.group(4)
        public = (vis is not None and vis.strip() == 'pub') or c in ('trait', 'impl_trait')
        hdr = []
        j = i
        while True:
            cj = strip(lines[j])
            hdr.append(lines[j])
            if '{' in cj or ';' in cj:
                break
            j += 1
        last = strip(lines[j])
        has_body = '{' in last and (';' not in last or last.find('{') < last.find(';'))
        o = last.count('{')
        cl = last.count('}')
        if kw in ('impl', 'trait'):
            if is_test:
                if o > cl:
                    ctx.append(('skip', depth))
                    depth += o - cl
            else:
                for d in docs:
                    print(d)
                for h in hdr:
                    print(h)
                t = 'trait' if kw == 'trait' else ('impl_trait' if re.search(r'\bfor\b', ' '.join(hdr)) else 'impl')
                if o > cl:
                    ctx.append((t, depth))
                    depth += o - cl
            docs = []
            i = j + 1
            continue
        if kw == 'mod':
            if has_body:
                if is_test or not public:
                    ctx.append(('skip', depth))
                else:
                    for d in docs:
                        print(d)
                    print(hdr[0])
                    ctx.append(('mod', depth))
                depth += o - cl
            elif public:
                for d in docs:
                    print(d)
                print(hdr[0])
            docs = []
            i = j + 1
            continue
        if kw in ('struct', 'enum'):
            if public and not is_test:
                for d in docs:
                    print(d)
                for h in hdr:
                    print(h)
                if o > cl:
                    ctx.append(('type', depth, kw))
                    depth += o - cl
            elif o > cl:
                ctx.append(('skip', depth))
                depth += o - cl
            docs = []
            i = j + 1
            continue
        if kw == 'fn':
            if public and not is_test:
                for d in docs:
                    print(d)
                for h in hdr[:-1]:
                    print(h)
                l = hdr[-1]
                if has_body:
                    # everything from the first '{' of the code part is body
                    idx = last.find('{')
                    # map index in stripped line back: only safe if no strings before
                    print(l[:idx].rstrip() + ' { .. }' if l[:idx] == last[:idx] else '    /* signature line elided: unparsable */')
                else:
                    print(l)
            if has_body and o > cl:
                ctx.append(('skip', depth))
                depth += o - cl
            docs = []
            i = j + 1
            continue
        # const/static/type/use: find the terminating ';'
        k = i
        d0 = 0
        while True:
            ck = strip(lines[k])
            d0 += ck.count('{') + ck.count('(') + ck.count('[') - ck.count('}') - ck.count(')') - ck.count(']')
            if ';' in ck and d0 <= 0:
                break
            k += 1
        if public and not is_test:
            for d in docs:
                print(d)
            for q in range(i, k + 1):
                print(lines[q])
        docs = []
        i = k + 1


for p in sys.argv[1:]:
    run(p)
