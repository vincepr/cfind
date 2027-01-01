# Agent Guidelines for cfind

These rules apply to all contributors and coding agents working in this repository.

## Project Goals

- Keep `cfind` a fast, local, agent-oriented symbol search CLI.
- Prefer small, explicit, maintainable implementations over speculative abstractions.
- Keep runtime dependencies and compile times low. Use the standard library when it is sufficient;
  add a crate only when it provides substantial value that would be risky or costly to reproduce.
- Preserve predictable, compact output. Treat CLI text, ordering, exit behavior, and stderr/stdout
  placement as public interfaces consumed by coding agents.
- Support Linux, macOS, and Windows. Do not introduce platform-specific path, shell, or Git
  assumptions without an appropriate platform implementation.
- Prefer safe automatic recovery for disposable index state. A missing or incompatible index should
  rebuild cleanly rather than leave the user to repair files manually.

## Repository Architecture

- `src/main.rs` owns the flat CLI and user-facing output.
- `src/config.rs` owns environment configuration and platform-specific index locations.
- `src/git.rs` and `src/git/` own local Git metadata. `native.rs` and `index_file.rs` read `.git`
  directly; anything they do not fully understand must go to `subprocess.rs`, which is also the
  reference that tests compare them with. Normal indexing and searching must not make network calls
  or require remote authentication.
- `src/directories.rs` owns the parallel search for repositories.
- `src/waiting.rs` owns work that waits for the disk on more threads than there are cores.
- `src/scan.rs` owns listing and identifying source files, `src/stamp.rs` the rules for trusting
  file metadata, and `src/sha1.rs` hashing a file like Git does.
- `src/index.rs` owns building, updating, and replacing the index and decides when it is stale.
  `src/index/` owns cfind's own file format: `format.rs` its encoding, `reader.rs` reading, and the
  other modules writing. Everything read from an index file is untrusted: damage must give an error.
- `src/search.rs` owns options, collapsing, and results; `src/search/engine.rs` finds and ranks
  matches, `files.rs` ranks files, and `score.rs` scores names. `oracle.rs` keeps the plain original
  ranking for tests.
- `src/language/mod.rs` owns shared Tree-sitter parsing and traversal.
- `src/language/outline.rs` owns what parsing a file returns, and `minified.rs` which files are not
  worth it. Index and search see nothing of how a language is parsed.
- `src/language/csharp/` owns the C# scanner, which replaces Tree-sitter for this language:
  `literals.rs` skips comments and strings, `lexer.rs` produces tokens and handles `#if`, and
  `scanner.rs` finds declarations. Its tests compare it with Tree-sitter in `parity.rs`.
- Each supported language owns its grammar metadata and symbol rules in
  `src/language/<language>.rs` by implementing `LanguageAdapter`, and `TreeAdapter` if it is parsed
  with Tree-sitter.

Do not add a heuristic fallback for arbitrary Tree-sitter grammars. A language is supported only
when it has an explicit adapter and tests demonstrating useful symbol extraction.

## Rust Style

- Follow idiomatic Rust and `rustfmt`; use four-space indentation and no tabs.
- Use descriptive snake_case names for functions, variables, and modules; PascalCase for types and
  traits; and SCREAMING_SNAKE_CASE for constants.
- Keep functions and types focused. Prefer borrowing over ownership and early returns over deeply
  nested control flow.
- Prefer iterators when they are clearer, but do not force combinators when a loop is easier to read.
- Avoid unnecessary allocation in indexing and search hot paths. Use parallelism only for work large
  enough to benefit from it.
- Do not use `unsafe` unless it is essential and its invariants are documented.
- Do not use `unwrap()` in production code. `expect()` is acceptable only for a documented invariant;
  tests may use either.
- Propagate fallible operations with `Result` and `?`. Add actionable context at filesystem, Git,
  index, and parsing boundaries.
- Add comments for non-obvious invariants and cross-platform behavior, not for code that explains
  itself. Keep existing comments accurate.
- Document public APIs when the contract is not already obvious from the name and types. Avoid large
  boilerplate documentation on narrow internal helpers.
- Do not use emoji or decorative Unicode in source, documentation, diagnostics, or CLI output.

## CLI and Configuration

- `CFIND_ROOT` is required. `CFIND_INDEX`, `CFIND_LANGUAGES`, and
  `CFIND_STALE_AFTER_HOURS` are optional.
- Keep `--help` concise but sufficient for an agent to discover every option and environment value.
- Preserve the flat query-first interface. Do not introduce nested subcommands without an explicit
  product decision.
- Search results go to stdout. Progress, warnings, and errors go to stderr when mixing them into
  stdout would make results harder to consume.
- Keep every result visually separated and avoid conditional formatting that makes fields ambiguous.
- Use repository-relative paths for filtering and absolute local paths for returned locations.
- Treat `--quiet`, `--verbose`, `--commit-url`, `--filter`, `--type`, and `--limit` as composable.
- Do not silently retain compatibility aliases for renamed flags or environment variables unless the
  user asks for a migration period.

## Index and Git Invariants

- Generated index filenames end in `.sqlite` and remain isolated by canonical `CFIND_ROOT`.
- Update the index format version whenever the format, the stored meaning, or the result of parsing
  changes: unchanged files are carried over and would keep their old symbols.
- Replace incompatible indexes safely and record completion only after a successful indexing run.
- Build replacement indexes beside the active one and install them only after indexing
  succeeds. Failed indexing must leave the previous complete index available.
- Index only tracked, supported source files. Do not traverse ignored dependencies or untracked files
  as a fallback.
- Keep normal Git inspection local. Any future network freshness feature must be explicit and must not
  run once per repository during ordinary searches.
- Remote URLs should remain compact by default; commit-pinned URLs are opt-in.

## Language Adapters

- Put aliases, extensions, grammar selection, symbol-kind mapping, and language-specific syntax rules
  in the relevant adapter module.
- Keep shared traversal in `src/language/mod.rs` and off the thread's stack: sources nest deeply.
- Normalize Tree-sitter node kinds into concise, stable symbol kinds used by `--type`.
- Add adapter tests for representative declarations and for special cases that exclude false
  positives.
- New C# syntax needs a fixture in `tests/fixtures/csharp/`, where the scanner and Tree-sitter must
  agree on every field, or a `difference_` test that states both answers and why ours is right. Do
  not relax the comparison. After a change, also compare a directory of real code:
  `CFIND_PARITY_DIR=<directory> cargo test --release parity_of_directory -- --ignored --nocapture`.
- The C# scanner must not recurse or read input more than once; `robustness.rs` checks this.
- Preserve one-based source lines in indexed and displayed results.

## Testing

- Every behavior change and bug fix must update or add a regression test.
- Keep private-helper tests beside their module. Put public CLI and workspace behavior in `tests/`.
- Use temporary repositories and databases for integration tests. Do not depend on the developer's
  repositories, global Git configuration, network access, or existing index cache.
- Test both successful behavior and actionable failures for new user-facing inputs.
- Do not weaken tests to make an implementation pass.

Before handing off Rust changes, run:

```bash
cargo fmt --check
cargo test
cargo clippy --all-targets -- -D warnings
git diff --check
```

## Version Control and Security

- Preserve unrelated user changes in a dirty worktree.
- Never commit generated build output, temporary databases, credentials, tokens, or `.env` files.
- Do not leave debug output, commented-out code, or temporary compatibility paths.
- Use clear Conventional Commit messages such as `feat:`, `fix:`, `refactor:`, `test:`, and `docs:`.
- Commit, push, tag, publish, or open a pull request only when the user explicitly requests it.
- When creating a pull request, include Summary, Changes, Verification, and Risks/Notes.
