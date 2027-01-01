#!/usr/bin/env bash
# Recreates the benchmark corpus: every repository in corpus.tsv, shallow, at its
# pinned commit. Safe to re-run; finished repositories are skipped.
# usage: bench/fetch-corpus.sh [DESTINATION]   (default: ~/cfind-bench/corpus)
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
export CORPUS=${1:-$HOME/cfind-bench/corpus}
mkdir -p "$CORPUS"
fetch() {
  IFS=$'\t' read -r group name branch sha <<<"$1"
  dir=$CORPUS/$group/${name//\//__}
  if [ -e "$dir/.git/cfind-bench-done" ]; then return 0; fi
  rm -rf "$dir"
  # Chained, because `set -e` does not apply to a function called with `||`.
  mkdir -p "$dir" && cd "$dir" &&
    git init -q -b "$branch" &&
    git config gc.auto 0 &&
    git remote add origin "https://github.com/$name.git" &&
    git -c protocol.version=2 fetch -q --depth 1 --no-tags origin "$sha" &&
    git update-ref "refs/remotes/origin/$branch" "$sha" &&
    git symbolic-ref refs/remotes/origin/HEAD "refs/remotes/origin/$branch" &&
    # Never run repository-supplied filters such as LFS smudging.
    GIT_LFS_SKIP_SMUDGE=1 git reset -q --hard "$sha" &&
    touch .git/cfind-bench-done
}
export -f fetch
tr '\n' '\0' <"$here/corpus.tsv" | xargs -0 -P 12 -I{} bash -c 'fetch "$1" || echo "failed: $1" >&2' _ {}
echo "repositories: $(find "$CORPUS" -maxdepth 4 -name cfind-bench-done | wc -l) of $(wc -l <"$here/corpus.tsv")"
