#!/usr/bin/env python3
"""Benchmark and search-quality harness for cfind. Linux with cgroup v2 and systemd.

  bench.py build  BIN [--mem 2G] [--cpus 2] [--cold] [--label L]   full index from nothing
  bench.py update BIN [--mem ..] [--cpus ..]                       re-index after small changes
  bench.py search BIN [--runs 5]                                   latency, warm and cold
  bench.py quality-record BIN                                      store reference answers
  bench.py quality BIN [--jobs 1] [--show 5]                       compare with the reference

Every measurement prints one JSON line and appends it to $CFIND_BENCH/results.jsonl.
Run timings one at a time on an idle machine. `quality` does not time anything, so it
can run searches concurrently with --jobs. Indexes live in $CFIND_BENCH/index/LABEL/.
"""
import argparse, concurrent.futures, gzip, json, os, pathlib, shutil, subprocess, sys, time

HERE = pathlib.Path(__file__).resolve().parent
BENCH = pathlib.Path(os.environ.get("CFIND_BENCH", pathlib.Path.home() / "cfind-bench"))
CORPUS = BENCH / "corpus"
REFERENCE = HERE / "reference.json.gz"


def index_dir(label):
    return BENCH / "index" / label


def environment(label):
    env = {k: v for k, v in os.environ.items() if not k.startswith("CFIND_")}
    env.update(
        CFIND_ROOT=str(CORPUS),
        CFIND_INDEX=str(index_dir(label) / "index.sqlite"),
        CFIND_LANGUAGES=os.environ.get("BENCH_LANGUAGES", "rust,javascript,typescript,csharp"),
        CFIND_STALE_AFTER_HOURS="0",
    )
    return env


def disk_usage(path):
    return sum(f.stat().st_size for f in path.rglob("*") if f.is_file()) if path.exists() else 0


def drop_caches():
    subprocess.run(["sync"], check=True)
    subprocess.run(["sudo", "-n", "sh", "-c", "echo 3 > /proc/sys/vm/drop_caches"], check=True)


# Runs inside the scope: forks the command, samples anonymous memory, reports rusage.
RUNNER = r"""
import json, os, sys, threading, time
out, argv = sys.argv[1], sys.argv[2:]
group = "/sys/fs/cgroup" + open("/proc/self/cgroup").read().strip().split("::")[1]
peak = 0; done = threading.Event()
def sample():
    global peak
    while not done.is_set():
        for line in open(group + "/memory.stat"):
            if line.startswith("anon "): peak = max(peak, int(line.split()[1])); break
        done.wait(0.02)
threading.Thread(target=sample, daemon=True).start()
started = time.monotonic()
pid = os.spawnvp(os.P_NOWAIT, argv[0], argv)
_, status, usage = os.wait4(pid, 0)
wall = time.monotonic() - started
done.set()
events = dict(l.split() for l in open(group + "/memory.events"))
json.dump(dict(wall_s=round(wall, 2), cpu_s=round(usage.ru_utime + usage.ru_stime, 2),
    sys_s=round(usage.ru_stime, 2), rss_mb=usage.ru_maxrss // 1024, anon_mb=peak >> 20,
    exit=os.waitstatus_to_exitcode(status), oom_kills=int(events["oom_kill"])), open(out, "w"))
"""


def measured(argv, env, mem=None, cpus=None):
    """wall, CPU including git children, peak RSS, and peak anonymous memory of the cgroup."""
    out = BENCH / f"run-{os.getpid()}.json"
    scope = ["systemd-run", "--user", "--scope", "-q", "-p", "OOMPolicy=continue"]
    if mem:
        scope += ["-p", f"MemoryMax={mem}", "-p", "MemorySwapMax=0"]
    if cpus:
        scope += ["-p", f"CPUQuota={int(float(cpus) * 100)}%"]
    process = subprocess.run(scope + [sys.executable, "-c", RUNNER, str(out)] + argv,
                             env=env, capture_output=True, text=True, cwd=CORPUS)
    if not out.exists():
        raise SystemExit(f"runner died: {process.stderr[-2000:]}")
    result = json.loads(out.read_text())
    out.unlink()
    lines = [l for l in (process.stdout + process.stderr).splitlines() if l.startswith("Indexed ")]
    if lines:
        result["summary"] = lines[-1]
    if result["exit"]:
        result["stderr"] = process.stderr[-300:]
    return result


def report(kind, arguments, **values):
    row = dict(kind=kind, label=arguments.label, mem=arguments.mem, cpus=arguments.cpus, **values)
    line = json.dumps(row)
    print(line, flush=True)
    with open(BENCH / "results.jsonl", "a") as log:
        log.write(line + "\n")


def build(a):
    # A limited run gets its own directory, so an out-of-memory kill cannot cost the full index.
    label = a.label + ("-limited" if a.mem or a.cpus else "")
    target = index_dir(label)
    shutil.rmtree(target, ignore_errors=True)
    target.mkdir(parents=True)
    if a.cold:
        drop_caches()
    result = measured([a.bin, "--index"], environment(label), a.mem, a.cpus)
    report("build", a, cold=a.cold, index_mb=round(disk_usage(target) / 2**20, 1), **result)
    if label != a.label:
        shutil.rmtree(target)


def tracked_sources(repository, count):
    listed = subprocess.run(["git", "-C", repository, "ls-files", "*.cs"], capture_output=True, text=True)
    return [repository / p for p in listed.stdout.splitlines() if (repository / p).is_file()][:count]


def update(a):
    env = environment(a.label)
    repositories = sorted(CORPUS.glob("*/*"))
    scenarios = [("noop", []), ("one file", tracked_sources(repositories[0], 1)),
                 ("40 repos x 5 files", [f for r in repositories[::10] for f in tracked_sources(r, 5)])]
    for name, files in scenarios:
        originals = {f: f.read_bytes() for f in files}
        try:
            for f, content in originals.items():
                f.write_bytes(content + b"\nclass CfindBenchProbe {}\n")
            result = measured([a.bin, "--index"], env, a.mem, a.cpus)
            probe = subprocess.run([a.bin, "CfindBenchProbe", "--collapse", "none", "--limit", "9999", "-q"],
                                   env=env, capture_output=True, text=True, cwd=CORPUS).stdout
            found = probe.count("exact  class  CfindBenchProbe")
        finally:
            for f, content in originals.items():
                f.write_bytes(content)
        report("update", a, scenario=name, changed=len(files), found=found, **result)
    # Leave the index describing the pristine corpus again.
    subprocess.run([a.bin, "--index"], env=env, capture_output=True, check=True)


LATENCY = [["DatabaseContext"], ["Serialize"], ["DbCtx"], ["Artikel"], ["Microsoft", "Extensions", "Logger"],
           ["Order", "-f", r"(?i)service", "-t", "class"], ["NoSuchSymbolQzx"]]


def search(a):
    env = environment(a.label)
    for cold in (False, True):
        for query in LATENCY:
            samples, memory = [], 0
            for _ in range(2 if cold else a.runs + 1):
                if cold:
                    drop_caches()
                r = measured([a.bin, *query], env, a.mem, a.cpus)
                samples.append(r["wall_s"]); memory = max(memory, r["anon_mb"])
            if not cold:
                samples = samples[1:]
            samples.sort()
            report("search", a, query=" ".join(query), cold=cold, median_s=samples[len(samples) // 2],
                   max_s=samples[-1], anon_mb=memory)


def answer(binary, env, query):
    process = subprocess.run([binary, *query["args"]], env=env, capture_output=True, text=True, cwd=CORPUS)
    text = process.stdout.replace(str(CORPUS), "$CORPUS")
    return dict(exit=process.returncode, results=[b for b in text.split("\n\n") if b.strip()])


def answers(a):
    env = environment(a.label)
    queries = json.loads((HERE / "queries.json").read_text())
    with concurrent.futures.ThreadPoolExecutor(a.jobs) as pool:
        return queries, list(pool.map(lambda q: answer(a.bin, env, q), queries))


def quality_record(a):
    """One search at a time, as cfind 0.3.1 needs up to 4 GB for one; resumes after an interruption."""
    env, partial = environment(a.label), BENCH / "reference.partial.jsonl"
    queries = json.loads((HERE / "queries.json").read_text())
    got = {}
    if partial.exists():
        got = {json.dumps(r["args"]): r for r in map(json.loads, partial.read_text().splitlines())}
    with open(partial, "a") as log:
        for query in queries:
            key = json.dumps(query["args"])
            if key in got:
                continue
            while available_memory() < 5 << 30:
                time.sleep(5)
            result = answer(a.bin, env, query)
            if result["exit"] not in (0, 1):
                raise SystemExit(f"{query['args']} ended with {result['exit']}; run again to resume")
            got[key] = dict(query, **result)
            log.write(json.dumps(got[key]) + "\n")
            log.flush()
    with gzip.GzipFile(REFERENCE, "wb", mtime=0) as f:
        f.write(json.dumps([got[json.dumps(q["args"])] for q in queries], indent=0).encode())
    shutil.copy(REFERENCE, BENCH)
    partial.unlink()
    print(f"recorded {len(queries)} queries")


def available_memory():
    return next(int(l.split()[1]) << 10 for l in open("/proc/meminfo") if l.startswith("MemAvailable"))


def quality(a):
    reference = json.loads(gzip.open(REFERENCE).read())
    queries, got = answers(a)
    assert [q["args"] for q in queries] == [r["args"] for r in reference], "queries changed; record again"
    totals, shown = {}, 0
    for want, have in zip(reference, got):
        t = totals.setdefault(want["category"], dict(queries=0, identical=0, top1=0, hits=0, expected=0))
        same = want["results"] == have["results"] and want["exit"] == have["exit"]
        t["queries"] += 1
        t["identical"] += same
        t["top1"] += want["results"][:1] == have["results"][:1]
        t["hits"] += len(set(want["results"]) & set(have["results"]))
        t["expected"] += len(set(want["results"]))
        if not same and shown < a.show:
            shown += 1
            print(f"DIFF {want['args']}\n  missing: {[r for r in want['results'] if r not in have['results']][:3]}"
                  f"\n  extra:   {[r for r in have['results'] if r not in want['results']][:3]}")
    for name, t in totals.items():
        report("quality", a, category=name, **t)
    everything = {k: sum(t[k] for t in totals.values()) for k in next(iter(totals.values()))}
    report("quality", a, category="ALL", **everything)


parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
parser.add_argument("command", choices=["build", "update", "search", "quality-record", "quality"])
parser.add_argument("bin", type=lambda p: str(pathlib.Path(p).resolve()))
parser.add_argument("--label", default="default", help="index directory and name in the results")
parser.add_argument("--mem", help="cgroup memory limit, such as 2G; swap is disabled with it")
parser.add_argument("--cpus", help="cgroup CPU quota in cores")
parser.add_argument("--cold", action="store_true", help="drop the page cache first (needs sudo)")
parser.add_argument("--runs", type=int, default=5)
parser.add_argument("--jobs", type=int, default=1, help="concurrent searches; 0.3.1 can use 4 GB for each")
parser.add_argument("--show", type=int, default=5)
if __name__ == "__main__":
    arguments = parser.parse_args()
    dict(build=build, update=update, search=search, quality=quality,
         **{"quality-record": quality_record})[arguments.command](arguments)
