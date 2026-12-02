<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/assets/banner-dark.svg" />
    <source media="(prefers-color-scheme: light)" srcset="docs/assets/banner-light.svg" />
    <img alt="bash2rust banner" src="docs/assets/banner-light.svg" width="760" />
  </picture>
</p>

<h1 align="center">bash2rust</h1>

<h3 align="center">Turn Real-World Bash Scripts into Fast, Standalone Rust Binaries</h3>

<p align="center">
  <a href="https://github.com/kerembsd/bash2rust/actions/workflows/ci.yml"><img src="https://github.com/kerembsd/bash2rust/actions/workflows/ci.yml/badge.svg" alt="CI" /></a>
  <a href="https://github.com/kerembsd/bash2rust/actions/workflows/release.yml"><img src="https://github.com/kerembsd/bash2rust/actions/workflows/release.yml/badge.svg" alt="Release" /></a>
  <a href="https://github.com/kerembsd/bash2rust/releases/latest"><img src="https://img.shields.io/github/v/release/kerembsd/bash2rust?label=release&amp;color=blue" alt="GitHub Release" /></a>
  <a href="#license"><img src="https://img.shields.io/badge/license-MIT%20%2F%20Apache--2.0-blue.svg" alt="License" /></a>
  <a href="https://www.rust-lang.org/"><img src="https://img.shields.io/badge/rust-stable-orange.svg" alt="Rust" /></a>
  <br />
  <a href="docs/COMPATIBILITY_REPORT.md"><img src="https://img.shields.io/badge/bash%205.3%20corpus-59%2F59%20(100%25)-brightgreen.svg" alt="Bash 5.3 Corpus" /></a>
  <a href="#verified-real-world-ports--benchmarks"><img src="https://img.shields.io/badge/pure--bash--bible-76%2F76%20compiled-brightgreen.svg" alt="pure-bash-bible" /></a>
  <a href="#5-under-the-hood-workspace-architecture"><img src="https://img.shields.io/badge/runtime-sync%20(zero%20tokio)-informational.svg" alt="Synchronous Runtime" /></a>
  <a href="#supported-modes"><img src="https://img.shields.io/badge/standalone%20deps-libc%20%7C%20regex%20%7C%20thiserror-lightgrey.svg" alt="Standalone Dependencies" /></a>
</p>

<p align="center">
  <a href="#quick-start">Quick Start</a> •
  <a href="#why-bash2rust">Why bash2rust?</a> •
  <a href="#before--after">Before / After</a> •
  <a href="#verified-real-world-ports--benchmarks">Verified Ports</a> •
  <a href="#usage-guide">Usage Guide</a> •
  <a href="#supported-constructs--compatibility">Compatibility</a> •
  <a href="#5-under-the-hood-workspace-architecture">Architecture</a> •
  <a href="#contributing">Contributing</a>
</p>

---

**Turn real-world Bash scripts into fast, standalone Rust binaries.**
Validated end-to-end on [`testssl.sh`](https://github.com/kerembsd/testssl-rs) (`26,886` LOC — **11/11** TLS 1.2/1.3 E2E parity, up to **2.21×** faster), [`acme.sh`](https://github.com/kerembsd/acme-rs) (`10,099` LOC — full RFC 8555 ACME v2 parity, **1.5×–4.6×** faster), [`neofetch`](https://github.com/kerembsd/neofetch-rs) (`11,592` LOC — **1.4×–4.1×** faster), and [`archinstall_tui`](https://github.com/kerembsd/archinstall-tui-rs) (`3,815` LOC). Generated crates use a synchronous POSIX runtime (`libc`, `regex`, `thiserror`) with **zero `tokio`**.

## Quick Start

```bash
# Install via Cargo (or download a prebuilt binary from Releases):
cargo install --git https://github.com/kerembsd/bash2rust
bash2rust --file script.sh --migrate ./out
cd ./out && cargo build --release
```

Prebuilt `x86_64-unknown-linux-gnu` and `aarch64-apple-darwin` archives are available on the [Releases page](https://github.com/kerembsd/bash2rust/releases) (building from source requires Rust `1.88.0` or newer).

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/assets/benchmark-dark.svg" />
    <source media="(prefers-color-scheme: light)" srcset="docs/assets/benchmark-light.svg" />
    <img alt="bash2rust speedup benchmarks and acme.sh summary" src="docs/assets/benchmark-light.svg" width="760" />
  </picture>
</p>

<sub>*`mock --issue` and `neofetch --stdout` include OS child-process latency (`openssl`, `curl`, `sysctl`, `system_profiler`), while CLI dispatch, quoting, arithmetic, and string processing run natively in Rust.</sub>

---

## Why bash2rust?

- **Distribute a single native binary**: Compile bootstrap, CI, and operational Bash scripts into a standalone executable instead of shipping fragile shell files.
- **Eliminate shell-version drift**: Stop debugging `bash 3.2` vs. `5.x`, `dash`, or `ash` discrepancies across macOS, Linux distros, and minimal containers (external CLI tools called by a script, such as `openssl` or `curl`, are still invoked as expected).
- **Faster startup & execution**: Skip interpreter parsing and dynamic script startup overhead (`3.8×–4.6×` faster startup on `neofetch` and `acme.sh`; `1.3×–1.5×` faster even on external-command-heavy flows).
- **Incremental legacy migration**: `--migrate` emits clean, formatted Rust plus an embedded `src/runtime.rs` with zero dependency on `bash2rust`, so you can compile immediately and refactor modules into idiomatic Rust over time.
- **Deterministic & testable**: Reports `miette` source-span errors on unsupported syntax and ships a `bash` vs. `rustc` differential verification harness (`bash2rust-verify`).

---

## Before / After

Given [`tests/fixtures/07_for_wordlist.sh`](tests/fixtures/07_for_wordlist.sh):

```bash
#!/usr/bin/env bash
set -euo pipefail

for target in linux macos windows; do
    echo "Building for ${target}"
done
```

`bash2rust --file tests/fixtures/07_for_wordlist.sh --emit rust` lowers the strict-mode setup and loop to formatted Rust:

```rust
fn main() -> Result<(), Box<dyn std::error::Error>> {
    // ... ShellState & strict-mode (`set -euo pipefail`) setup ...
    for target in ["linux", "macos", "windows"] {
        {
            let __arg_0 = format!("Building for {}", target);
            let __arg_refs = [__arg_0.as_str()];
            let _ = __shell.run_command("echo", &__arg_refs)?;
            __shell.check_errexit()?;
        }
    }
    __shell.run_exit_trap();
    if __shell.last_status != 0 {
        std::process::exit(__shell.last_status);
    }
    Ok(())
}
```

---

## Verified Real-World Ports & Benchmarks

| Target | Scale / Scope | Verification & Benchmark Summary | Status |
| :--- | :--- | :--- | :--- |
| [kerembsd/testssl-rs](https://github.com/kerembsd/testssl-rs) | `26,886` lines of Bash (`testssl/testssl.sh` `3.3dev`) | `11/11` TLS 1.2/1.3 + `10/10` TLS 1.2 E2E parity (`0` `UNSUPPORTED`); `2.21×` faster on `-V` / `1.04×–1.08×` on live scans | [![CI](https://github.com/kerembsd/testssl-rs/actions/workflows/ci.yml/badge.svg)](https://github.com/kerembsd/testssl-rs/actions/workflows/ci.yml) |
| [kerembsd/acme-rs](https://github.com/kerembsd/acme-rs) | `10,099` lines of POSIX shell (`acmesh-official/acme.sh`) | `28/28` Tier A + `15/15` RFC 8555 ACME v2 E2E parity; `4.59x` faster on `--version` / `1.49x` on mock `--issue` | [![CI](https://github.com/kerembsd/acme-rs/actions/workflows/ci.yml/badge.svg)](https://github.com/kerembsd/acme-rs/actions/workflows/ci.yml) |
| [kerembsd/neofetch-rs](https://github.com/kerembsd/neofetch-rs) | `11,592` lines of Bash | `3.8x–4.1x` faster on `--version` / `--help`; `1.28x–1.40x` faster on `--stdout --config none`; `--off --stdout` parity verified | [![CI](https://github.com/kerembsd/neofetch-rs/actions/workflows/ci.yml/badge.svg)](https://github.com/kerembsd/neofetch-rs/actions/workflows/ci.yml) |
| [kerembsd/archinstall-tui-rs](https://github.com/kerembsd/archinstall-tui-rs) | `3,815` lines of Bash (`kerembsd/archinstall_tui`) | Full interactive TUI transpiled and verified end-to-end on an Arch Linux live-ISO VM | [![CI](https://github.com/kerembsd/archinstall-tui-rs/actions/workflows/ci.yml/badge.svg)](https://github.com/kerembsd/archinstall-tui-rs/actions/workflows/ci.yml) |
| [dylanaraps/pure-bash-bible](https://github.com/dylanaraps/pure-bash-bible) | `76` Bash snippets | `76/76` compiled; `73/76` exact output match on macOS Bash 5.3 (3 documented macOS `/dev/fd` & `compat44` edge diffs) | `76/76 compiled` |
| Workspace Corpus (`tests/compatibility/`) | `59` differential scripts | **59/59 (100.0%)** parity with GNU Bash 5.3 (`0` compile failures, `0` semantic mismatches); see [COMPATIBILITY_REPORT.md](docs/COMPATIBILITY_REPORT.md) | [![Bash 5.3 Corpus](https://img.shields.io/badge/bash%205.3%20corpus-59%2F59%20(100%25)-brightgreen.svg)](docs/COMPATIBILITY_REPORT.md) |

---

## Tested Platforms & Shells

| # | Platform | Target / Shell | Coverage | Status |
| :---: | :--- | :--- | :--- | :--- |
| 1 | Ubuntu Linux (`x86_64`) | `x86_64-unknown-linux-gnu` / GNU Bash | Workspace build, `rustfmt`, `clippy -D warnings`, unit & differential tests, release binary | [![CI](https://github.com/kerembsd/bash2rust/actions/workflows/ci.yml/badge.svg)](https://github.com/kerembsd/bash2rust/actions/workflows/ci.yml) [![Release](https://github.com/kerembsd/bash2rust/actions/workflows/release.yml/badge.svg)](https://github.com/kerembsd/bash2rust/actions/workflows/release.yml) |
| 2 | macOS (`aarch64`) | `aarch64-apple-darwin` / GNU Bash 5.3 & Bash 3.2 | Full `59/59` Bash 5.3 corpus parity, `testssl-rs`, `acme-rs`, `neofetch-rs`, `pure-bash-bible`, release binary | [![Release](https://github.com/kerembsd/bash2rust/actions/workflows/release.yml/badge.svg)](https://github.com/kerembsd/bash2rust/actions/workflows/release.yml) |
| 3 | Arch Linux VM (`x86_64`) | Arch Linux live-ISO / GNU Bash 5.x | End-to-end interactive TUI verification for `kerembsd/archinstall-tui-rs` | Verified |

---

## Supported Modes

| Mode | CLI Flag(s) | Output | Runtime Dependencies |
| :--- | :--- | :--- | :--- |
| **Standalone Migration** (default) | `--migrate <dir> [--standalone]` | Complete Cargo crate with embedded `src/runtime.rs` | `libc`, `regex`, `thiserror` |
| **Workspace Runtime** | `--migrate <dir> --runtime-path <path>` | Cargo crate linked to local `bash2rust-runtime` | Local `bash2rust-runtime` path |
| **Stdout Rust** | `--emit rust` | Formatted Rust source written to `stdout` | `bash2rust-runtime` |
| **Typed IR** | `--emit ir [--json]` | Lowered `IrProgram` in Debug or JSON format | None |
| **Hybrid AI Fallback** | `--ai ollama\|anthropic\|openai` | Translates `Stmt::Unsupported` nodes via LLM provider | Configured LLM endpoint |

---

## Usage Guide

### 1. Local Build & Custom Crate Migration

Build from a local checkout, customize the generated package name, or link against a local `bash2rust-runtime` checkout instead of embedding `src/runtime.rs`:

```bash
cargo install --path crates/bash2rust-cli
bash2rust --file path/to/script.sh --migrate ./output-crate --name my_tool
bash2rust --file path/to/script.sh --migrate ./output-crate --runtime-path ./crates/bash2rust-runtime
```

### 2. Emit Rust or Typed IR to Stdout

Inspect the generated Rust or lowered IR without creating a project directory:

```bash
# Emit formatted Rust to stdout
cargo run -p bash2rust-cli -- --file tests/fixtures/01_variables_basic.sh --emit rust

# Emit typed IR (Debug or JSON)
cargo run -p bash2rust-cli -- --file tests/fixtures/01_variables_basic.sh --emit ir
cargo run -p bash2rust-cli -- --file tests/fixtures/01_variables_basic.sh --emit ir --json
```

### 3. Hybrid AI Fallback

Any construct outside deterministic lowering emits `Stmt::Unsupported` and can optionally be translated using `--ai`:

```bash
# Local Ollama instance
bash2rust --file script.sh --migrate ./out --ai ollama --ai-model qwen2.5-coder

# OpenAI-compatible local server (e.g. LM Studio)
bash2rust --file script.sh --migrate ./out --ai openai --openai-url http://localhost:1234/v1

# Anthropic API (reads ANTHROPIC_API_KEY)
bash2rust --file script.sh --migrate ./out --ai anthropic
```

### 4. Run the Differential Test Suite

Run all workspace unit, parser, codegen, and differential `bash` vs. `rustc` compatibility tests:

```bash
cargo test --workspace
# Run only the 59-script differential compatibility suite:
cargo test --test bash_semantics_test
```

### 5. Under the Hood (Workspace Architecture)

The workspace is organized into eight crates:

| Crate | Responsibility |
| :--- | :--- |
| `bash2rust-parser` | `brush-parser` frontend and AST-to-IR lowering |
| `bash2rust-ir` | Typed, `serde`-serializable Bash IR (`IrProgram`, `Stmt`, `Word`, `TestExpr`) |
| `bash2rust-codegen` | IR-to-Rust AST/token emitter (`quote` + `prettyplease`) |
| `bash2rust-runtime` | Synchronous POSIX/Bash runtime (`std::process::Command`, zero `tokio`/async dependencies) |
| `bash2rust-core` | Compiler pipeline orchestration and `--ai` fallback integration |
| `bash2rust-verify` | Differential `bash` vs. `rustc` semantic test harness and report generator |
| `bash2rust-ai` | Optional LLM fallback providers (Ollama, Anthropic, OpenAI-compatible) for unsupported nodes |
| `bash2rust-cli` | `bash2rust` CLI binary (`--emit`, `--migrate`, `--ai`) |

**Repository Layout:**

- `crates/` — Compiler, runtime, verification, AI fallback, and CLI workspace crates
- `tests/fixtures/` — Unit-level Bash fixtures for parser and codegen tests
- `tests/compatibility/` — 59 differential compatibility scripts (`bash` vs. `bash2rust`)
- `docs/` — Compatibility report (`docs/COMPATIBILITY_REPORT.md`) and README assets

---

## Supported Constructs & Compatibility

| Category | Supported Features |
| :--- | :--- |
| Variables & Arrays | Scalar/array assignments, `local`/`export`/`readonly`, `declare -a`/`-A` associative arrays, `declare -n`/`local -n` namerefs, `${!var}` indirect expansion, `${!arr[@]}`, `mapfile`/`readarray`, `+=`, `${#arr[@]}` |
| Quoting & Expansion | Single/double quotes, `$'...'` ANSI-C escapes, brace expansion (`{a,b}`, `{1..10..2}`, `{a..z}`), word splitting (`IFS`), globbing (`*`, `?`, `[...]`) |
| Strict Mode | `set -euo pipefail`, `set -f`/`+f`, `shopt` (`checkwinsize`, `extdebug`), `nounset` diagnostics, dynamic `errexit` suppression in unguarded conditions |
| Arithmetic & Loops | `$((...))`, `((...))`, `base#num` (`16#ff`), `?:` ternary, `ARRAY[i]` indexing, C-style `for ((...))`, `for`/`while`/`until` |
| Parameter Expansion | `${var:-def}`, `${var:=def}`, `${var:+alt}`, `${#var}`, `${var#pat}`, `${var%pat}`, `${var/pat/rep}`, `${var^/^^/,/,,/~/~~}` case modification, slicing, `$_` |
| Control Flow & Functions | `if`/`elif`/`else`, `case ... esac`, functions, `declare -F`, `FUNCNAME`, `local` hoisting, `shift`, `return`, `eval`, `source`/`.` (static inlining + dynamic fallback), dynamic `"$@"` dispatch |
| I/O, Pipelines & Subshells | Multi-stage pipelines, `>`, `>>`, `<`, `2>&1`, bare `>file`, `$(<file)`, heredocs (`<<`, `<<-`), `<<<`, `<(...)`, `<> <(...)`, `printf` (`-v`, `%(fmt)T`), `read` (`-t`, `-d`), subshell `( ... )` cwd isolation |
| Signals, Tests & Diagnostics | `trap` (`EXIT`, `INT`, `TERM`, `ERR`, `trap - ...`), `[ ... ]`, `[[ ... ]]` with `=~` regex matching (`BASH_REMATCH`), `miette` source-span diagnostics |

On the 59-script differential corpus (`tests/compatibility/`), deterministic mode achieves **59/59 (100.0%)** parity with GNU Bash 5.3 (**0** compile failures, **0** semantic mismatches, and **0** unsupported constructs; scripts with `# requires-bash: 4.0`/`4.2`/`4.3` are automatically gated when running on older host shells such as macOS Bash 3.2). See [docs/COMPATIBILITY_REPORT.md](docs/COMPATIBILITY_REPORT.md) for the full per-script breakdown.

---

## Contributing

Contributions are welcome. Please read [CONTRIBUTING.md](CONTRIBUTING.md) for development setup, testing against GNU Bash 5.3 and Bash 3.2, and pull request guidelines.

## License

Dual-licensed under `MIT OR Apache-2.0`. See [LICENSE-MIT](LICENSE-MIT) and [LICENSE-APACHE](LICENSE-APACHE).
