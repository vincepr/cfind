#!/usr/bin/env python3
"""Symbol-level recall and precision of one dump_symbols output against another.

usage: compare-dumps.py REFERENCE.tsv CANDIDATE.tsv [EXAMPLES]
"""
import collections, sys


def load(path):
    dumps = collections.defaultdict(collections.Counter)
    for line in open(path, encoding="utf-8", errors="replace", newline="\n"):
        fields = line.rstrip("\n").split("\t")
        if len(fields) == 8:
            dumps[fields[0].rsplit(".", 1)[-1].lower()][tuple(fields)] += 1
    return dumps


reference, candidate = load(sys.argv[1]), load(sys.argv[2])
examples = int(sys.argv[3]) if len(sys.argv) > 3 else 5
# (path, start, end, kind, name, qualified, namespace, parent)
views = [("identical", lambda f: f), ("ignoring end line", lambda f: f[:2] + f[3:]),
         ("path+line+kind+name", lambda f: (f[0], f[1], f[3], f[4]))]
for extension in sorted(set(reference) | set(candidate)):
    for label, view in views:
        want, have = collections.Counter(), collections.Counter()
        for source, target in ((reference, want), (candidate, have)):
            for fields, count in source[extension].items():
                target[view(fields)] += count
        common = sum((want & have).values())
        print(f"{extension:5} {label:20} recall {common / max(1, want.total()):.5%} ({common} of {want.total()})"
              f"  precision {common / max(1, have.total()):.5%} (of {have.total()})")
    for title, difference in (("missing", want - have), ("extra", have - want)):
        for fields in list(difference)[:examples]:
            print(f"    {title}: {fields}")
