# Scaling benchmark

Linux only: needs cgroup v2, systemd user scopes, and passwordless sudo for `--cold`.

```bash
bench/fetch-corpus.sh                                   # 400 C# repositories at pinned commits, 17 GB
cargo build --release
python3 bench/bench.py build   target/release/cfind --label mine --cold
python3 bench/bench.py build   target/release/cfind --label mine --mem 2G --cpus 2
python3 bench/bench.py update  target/release/cfind --label mine
python3 bench/bench.py search  target/release/cfind --label mine
python3 bench/bench.py quality target/release/cfind --label mine
```

Results are appended to `~/cfind-bench/results.jsonl`. Take timings one at a time on an
idle machine. Set `CFIND_BENCH` to keep the corpus and indexes somewhere else.

The original cfind 0.3.1 overflows its stack on this corpus. Baseline runs therefore set
`RUST_MIN_STACK=268435456`, which changes nothing else.

`quality` compares stdout and the exit code of every query in `queries.json` with what
cfind 0.3.1 printed (`reference.json.gz`): `identical` is byte-for-byte equal output,
`hits` of `expected` is how many of the reference results were returned at all.

To compare parsers symbol by symbol, run `examples/dump_symbols` from both versions over the
same file list and compare the dumps with `bench/compare-dumps.py`. `examples/parse_speed`
reads the same kind of list and prints single-threaded throughput per extension.

To compare the native Git reading with the `git` command for every repository:

```bash
CFIND_COMPARE=~/cfind-bench/corpus cargo test --release compare_directory -- --ignored --nocapture
```
