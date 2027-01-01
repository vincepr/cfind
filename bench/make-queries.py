#!/usr/bin/env python3
"""Generates bench/queries.json from a baseline SQLite index. usage: make-queries.py INDEX.sqlite

The sample is seeded, so the same index gives the same queries. The result is committed;
rerun it only when the corpus changes, and record the reference again afterwards.
"""
import json, pathlib, random, re, sqlite3, sys

rng = random.Random(7)
db = sqlite3.connect(sys.argv[1])


def sample(number, where="1", minimum=6):
    """Distinct symbols as (name, qualified name, kind, path), drawn uniformly over matching rows."""
    source = "FROM symbols s JOIN files f ON f.id = s.file_id WHERE"
    ids = [row[0] for row in db.execute(
        f"SELECT s.id {source} LENGTH(s.name) >= {minimum} AND {where} ORDER BY s.id")]
    found = {}
    for id in rng.sample(ids, min(len(ids), number * 20)):
        row = db.execute(f"SELECT s.name, s.qualified_name, s.kind, f.path {source} s.id = ?", (id,)).fetchone()
        found.setdefault(row[0], row)
        if len(found) == number:
            break
    return list(found.values())


def words(name):
    return re.findall(r"[A-Z]+(?![a-z])|[A-Z]?[a-z]+|\d+", name)


def abbreviate(name):
    return "".join(w[0] + re.sub(r"[aeiou]", "", w[1:])[:2] for w in words(name))


def typo(name):
    i = rng.randrange(1, len(name) - 2)
    return rng.choice([name[:i] + name[i + 1:], name[:i] + name[i + 1] + name[i] + name[i + 2:],
                       name[:i] + "x" + name[i + 1:]])


types = "s.kind IN ('class','interface','enum')"
queries = []


def add(category, *terms, flags=()):
    queries.append(dict(category=category, args=[*terms, "--collapse", "none", "--limit", "50", *flags]))


for name, *_ in sample(10, types) + sample(10, "s.kind = 'method'") + sample(5, "s.kind = 'property'"):
    add("exact", name)
for name, *_ in sample(15, types, 12):
    add("prefix", name[: len(name) * 2 // 3])
for name, *_ in sample(15, types, 14):
    add("substring", "".join(words(name)[1:]) or name[2:])
for name, *_ in sample(15, types, 14):
    add("abbreviation", abbreviate(name))
for name, *_ in sample(20, types, 8):
    add("typo", typo(name))
for name, qualified, *_ in sample(15, "s.parent IS NOT NULL AND s.namespace IS NOT NULL"):
    add("qualified", qualified, flags=["--qualified"])
for name, qualified, *_ in sample(15, "s.kind = 'class' AND s.namespace LIKE '%.%'"):
    add("multi-term", qualified.split(".")[0], words(name)[0], words(name)[-1])
for name, _, kind, _ in sample(15, "1", 8):
    add("kind filter", words(name)[0], flags=["--type", kind])
for name, _, _, path in sample(15, "f.path LIKE '%/%/%'", 8):
    add("path filter", words(name)[0], flags=["--filter", "^" + re.escape(path.split("/")[0]) + "/"])
for kind in ("namespace", "delegate", "trait", "function", "struct"):
    for name, *_ in sample(2, f"s.kind = '{kind}'"):
        add("other kinds", name, flags=["--type", kind])
for terms in (["DatabaseContext"], ["Gzip"], ["id"], ["v2"], ["OrderService"], ["IRepository"], ["get", "user"],
              ["Startup"], ["ConfigureServices"], ["Acme.Data.DatabaseContext"], ["JsonSerializer"], ["Artikel"],
              ["NoSuchSymbolQzxw"], ["T"], ["EventBus", "Publish"], ["Überprüfung"]):
    add("hand-written", *terms)
# The default, collapsed presentation that agents see, with URLs.
for name, *_ in sample(12, types) + sample(6, "s.kind = 'method'"):
    queries.append(dict(category="default output", args=[name]))
    queries.append(dict(category="default output", args=[name, "--collapse", "type", "--commit-url", "--qualified"]))
pathlib.Path(__file__).with_name("queries.json").write_text(json.dumps(queries, indent=0) + "\n")
print(len(queries), "queries")
