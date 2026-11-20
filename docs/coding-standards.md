# Coding standards for the File Minnow fork (fuzzy search + TUI)

Last updated: 2026-11-03. Sources: File Minnow's `CONTRIBUTING.md`, and a survey of the current default
branches of fzf (Go), FSearch (C/GTK3) and television (Rust). Tags: **[S]** read in source or config,
**[D]** docs, **[M]** unverified.

**Order of precedence:** the standards fzf, FSearch and tv share come first, for code style,
verbosity, comments and runtime design (sections 2 and 4). File Minnow is mostly AI-authored, so its
style is not the model. Its own rules (section 1) still apply to project mechanics: build and test
commands, path handling, watcher behaviour, search semantics. Disagreements are resolved in section 3.

## 1. File Minnow's project rules (from its CONTRIBUTING.md) [D]

- Before every change: `cargo fmt --all -- --check`, `cargo clippy --locked --all-targets -- -D warnings`,
  `cargo test --locked --all-targets`, and the headless build
  `cargo build --locked --no-default-features --target-dir target/headless`.
- UI and desktop changes also run the isolated UI tests (`scripts/test_ui.py`, Xvfb, own D-Bus session).
- **Speed and resource use come first.** The GUI is event-driven: no timers, polling or animations.
  Check idle CPU after touching background loops.
- Never subscribe to open or access events in the watcher (`src/watch.rs`).
- **Paths are bytes:** raw Linux path bytes end to end, never converted lossily. Directory symlinks are
  not followed.
- **Search semantics:** OR binds tighter than the implicit AND; parser and bitset evaluator must agree
  (`query::tests`).
- Work on any distribution; no tie to Debian, systemd or one desktop.
- Tests use temporary folders and data directories, never a real home folder.
- Installation, autostart and global settings stay explicit user choices.

## 2. Shared standards to follow (2 or more of fzf, FSearch, tv)

### Code structure
1. **Matching lives in a UI-free module.** No GTK or ratatui imports in matcher code (fzf `src/algo/`,
   FSearch `libfsearch_core`, tv `television/matcher/`) [S].
2. **Document the algorithm and every tuning constant at the top of the module** (fzf `algo.go`,
   `constants.go`; tv's doc comments with `PERF:` / `NOTE:` markers) [S].
3. **Few, justified dependencies.** fzf has 7 direct and lists them with licences in `BUILD.md`; FSearch
   uses GLib/GTK/pcre2/ICU only [S]. Ask before adding any, and record why.

### Runtime
4. **Chunked parallel scan that scales with the machine, minus a small reserve.** Workers take whole
   chunks (fzf 1024-item chunks; FSearch chunked arrays; tv passes of 512K doubling to 8M) [S].
   - What the references do: fzf uses every logical CPU, no cap, `--threads N` override
     (`matcher.go:61-64`); FSearch uses every logical CPU for search (`index_store.c:756`); tv uses
     cores − 3 clamped to 1..32 (`matcher/mod.rs:529-533`) [S]. File Minnow searches on one thread.
   - Measured (16-core/32-thread Ryzen AI Max+ 395, 4.01M paths, static slices): speed-up at
     1/2/4/8/16/32 threads was 1/2.3/4.0/7.0/10.6/12.0× on file names and 1/1.7/3.2/6.0/10.2/13.3× on
     full paths. No plateau: the SMT step (16 → 32) still gave 11–31% [S: `fuzzy-proto --sweep`].
   - Rule: default to `available_parallelism` − 1 (keep one thread for the UI), never more threads than
     rows / ~50k, no fixed upper cap; allow a `--threads N` and config override (fzf). Use a persistent
     pool and work-stealing chunk pulls (fzf's atomic `nextChunk`), not one static slice per thread, so
     slow or efficiency cores don't hold up the query.
5. **Cancel stale searches cooperatively.** Check a flag per chunk or batch, never kill a thread (fzf
   `reqReset`, FSearch `GCancellable`, tv interrupt-on-new-message) [S]. Tag each search with a
   **generation id** and drop late results [S: tv].
6. **Never block the UI on a search.** Publish snapshots as chunks finish; the UI fetches only the rows
   it shows (tv `results(num_entries, offset)`; FSearch `g_idle_add` to the main thread) [S].
7. **Coalesce keystrokes instead of a debounce timer.** Drain queued queries and run one pass (tv), or a
   short coordinator delay (fzf 10–100 ms) [S]. This also fits File Minnow's "no timers" rule.
8. **Avoid per-item allocation** in hot loops: preallocated per-worker buffers (fzf `Slab`), contiguous
   storage (tv `Vec<Box<str>>`, File Minnow's shared name buffer) [S].

### Interfaces
9. **stdout carries results only.** Logs, errors and the TUI stay off it (tv logs to a file; fzf and tv
   draw the UI on the tty/stderr) [S].
10. **Exit codes for the CLI follow fzf:** 0 ok, 1 no match, 2 error, 130 interrupted [S: fzf
    constants.go]. tv only uses 0/1, which is less useful for scripts.
11. **XDG paths and a human-editable config file** (FSearch `g_get_user_config_dir()`, tv
    `$XDG_CONFIG_HOME`) [S].

### Testing
12. **Equivalence tests for every fast path:** the optimised search must equal the plain one (fzf fuzzes
    fast paths against the general algorithm; tv asserts "incremental = full" and "chunked = single")
    [S]. Compare result sets, not hand-picked expected rankings.
13. **Table-driven query tests** for syntax (FSearch `QueryTest{needle, haystack, ..., result}`) [S].
14. **End-to-end TUI tests in a real pseudo-terminal** (tv `tests/pty/` with `phantom-test`; fzf drives
    tmux) [S].
15. **Benchmarks kept in the repo** (fzf `make bench`, tv criterion `benches/`) [S].

### Process
16. **Formatter and linter enforced in CI**, warnings as errors (fzf `gofmt -s`; tv `cargo fmt --check`
    and `clippy -D warnings`) [S].
17. **Short, imperative, area-scoped commit subjects**: `matcher: add prefilter` (FSearch style) or
    `feat(matcher): add prefilter` (tv, Conventional Commits) [S]. One logical change per commit.
18. **A changelog entry for user-visible changes** (fzf CHANGELOG, FSearch NEWS, tv git-cliff) [S].

## 3. Conflicts and the choice made here

| Topic | fzf | FSearch | tv | Choice for the fork |
|---|---|---|---|---|
| Dependencies | 7 | minimal | 34 (tokio, rayon, …) | minimal: `nucleo-matcher`, plus `ratatui` + `crossterm` for the TUI; no tokio unless the daemon already uses it |
| Line width | gofmt (no limit) | 120 | 79 | rustfmt default 100: between FSearch and tv, and what both Rust codebases' tools accept |
| Lint level | gofmt only | clang-tidy, not enforced | clippy pedantic + `-D warnings` | tv's: `[lints.clippy] pedantic = "warn"` with tv's allow list, and `-D warnings` in CI |
| Error messages | lowercase, terse | `[module] message: detail` in logs | capitalized phrases | fzf style for user-facing errors; FSearch-style `[module]` tags in logs |
| Exit codes | 0/1/2/130 | n/a (GUI) | 0/1 | fzf's scheme |
| Matcher | own V2 algorithm | substring/regex | frizbee | nucleo-matcher; port tv's equivalence tests, not its rankings |
| Unsafe code | assembly for SIMD | C | some `unsafe` | avoid; none needed so far |
| AI contributions | PR template rejects AI-generated PRs | no policy | no policy | only matters if sending PRs to fzf itself |

## 4. Verbosity and comments

### Measured (2026-11-03, `scratch/code-metrics/metrics.py`, line-based and approximate; tests excluded)

| Project | Code lines | Comment lines per code line | Median file (code lines) | 90th-pct file | Median function | 90th-pct function | Functions > 80 lines | Largest file |
|---|---|---|---|---|---|---|---|---|
| fzf | 23,183 | 0.08 | 71 | 1,021 | 8 | 49 | 6% | `terminal.go` 7,705 |
| tv | 14,049 | 0.20 | 143 | 453 | 9 | 43 | 4% | `television.rs` 1,077 |
| FSearch | 24,572 | 0.06 | 67 | 645 | 10 | 37 | 2% | `fsearch_list_view.c` 1,942 |
| File Minnow | 15,937 | 0.06 | **332** | **1,419** | 11 | 53 | 5% | **`ui.rs` 3,674** |

Reading: File Minnow is **not** over-commented (same density as FSearch) and its functions are normal
length. Its outlier is **file size**: a median file 2–5× larger than the references, with code packed
into a few huge modules [S: metrics; code read of `ui.rs`, `query.rs`, `runtime.rs`, `watch.rs`].

### Targets for new or rewritten code

- **Files:** aim for a median under ~150 code lines; split a module before it passes ~1,000 unless it
  is one cohesive thing (fzf's `terminal.go` is the exception, not the model). Split File Minnow's
  `ui.rs` only when a change already rewrites the part being moved (no unrequested refactors).
- **Functions:** median around 10 lines, 90th percentile under ~50, fewer than 5% over 80 lines.
  Guard clauses and early returns at the top (FSearch's `g_return_if_fail` style; Rust `let ... else`);
  keep nesting to about 3–4 levels (File Minnow's `Watcher::new` closure reaches ~8 [S: `watch.rs:91-150`]).
- **Comment density:** 0.06–0.20 comment lines per code line is the reference range. It is a
  consequence of the rules below, not a quota; never add comments to reach it.

### Comment rules (common to fzf, tv and FSearch unless noted)

1. **Explain why, not what:** rationale, invariants, gotchas, cross-file constraints. Delete a comment
   that restates the next line (e.g. tv `matcher/mod.rs:310` "Limit to available entries" is a
   counter-example) [S].
2. **Doc comments are one line by default** on public items; more only when behaviour is subtle (fzf
   `chunklist.go:5`; two lines at `:102-103`) [S]. Skip them on obvious getters, constructors and trait
   impls (fzf, FSearch; tv documents nearly everything, so it is the outlier).
3. **No paragraph module headers or file banners.** One design essay is allowed at the top of the single
   file whose algorithm needs it (fzf `algo.go:3-78`) [S]. File Minnow's `//!` paragraphs
   (`watch.rs:1-12`) and 7-line docs on private helpers (`table.rs:125-131`) are what to avoid [S].
4. **Tuning constants get their rationale on the constant** (fzf `constants.go`, `algo.go:117-122`) [S].
5. **Markers with a reason:** `TODO:` / `FIXME:` for deferred work, `NOTE:` for a non-obvious
   constraint, `PERF:` for a deliberate optimisation (tv, fzf) [S]. `// SAFETY:` before every `unsafe`
   block (File Minnow's practice, worth keeping).
6. **Trailing comments only for units and magic numbers** (tv `screen/result_item.rs:88`) [S].
7. **Comment lines under ~100 columns, plain prose**, no decoration or ASCII boxes (except diagrams in a
   design essay).
8. **No commented-out code** (FSearch leaves some, `fsearch_list_view.c:157-164`; the fork doesn't) [S].

### Code verbosity rules

9. **Short names for locals and loop variables** (`i`, `idx`, `n`), **descriptive names for fields,
   parameters and public items** (fzf, FSearch). Avoid one-letter closure parameters outside one-line
   closures (File Minnow `ui.rs:1506` uses `w`, `a`, `t` across long closures) [S].
10. **No thin wrapper layers** that only forward arguments; FSearch's near-identical
    `fsearch_query_node_new_*` constructors are a counter-example [S].
11. **A blank line between items** (fzf, tv, FSearch); File Minnow squashes `}` and the next `fn`
    together (`runtime.rs:43-57`) [S].
12. **User-facing errors: lowercase, terse, no trailing period, say what was expected**, e.g. fzf
    `"invalid algorithm (expected: v1 or v2)"` (`options.go:960`). **Logs: tagged by module**, e.g.
    FSearch `g_debug("[index_store] search ...")` (`fsearch_database_index_store.c:1455`) [S].
13. **Long text out of line:** help text and large string literals go in their own constant or file,
    not inline in UI code (File Minnow `ui.rs:1528`) [S].

### Checking it

```bash
python -I scratch/code-metrics/metrics.py fork=<path-to-fork>/src:rs
```
Compare against the table above. A new module far outside the reference range needs a reason.

## 5. Not verified

fzf's stdout vs tty handling and signal handling in source; FSearch's compiler warning flags and any
search-input debounce; tv's `signal-hook` usage and the context of its `unsafe` blocks.
