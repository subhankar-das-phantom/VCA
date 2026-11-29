# VCA — Voice Controlled Actions

Native Rust, local-first, low-latency desktop automation agent targeting Windows 11 x64 CPU-only hardware.

## Current Status: Phase 1 — Native Windows Action Engine

- **Phase 0 (Completed):** Environment verification, open-source/license research (`Handy`, `Pengu`, `Iris`, `Ari-VoiceCommand`, `GriffinX`, `Greninja`, plus newer Rust crates), architecture, performance budget, security policy, and roadmap. See [docs/RESEARCH.md](docs/RESEARCH.md), [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md), [docs/PERFORMANCE.md](docs/PERFORMANCE.md), [docs/SECURITY.md](docs/SECURITY.md), and [docs/ROADMAP.md](docs/ROADMAP.md).
- **Phase 1 (Active):** Deterministic fast-path command router, bounded conversation context & state machine, generation-stamped cancellation, authoritative safety policy, dynamic Windows application discovery (`App Paths`, Start Menu `.lnk`, `WindowsApps` aliases, `PATH`), native Win32 execution (`ShellExecuteExW`, `EnumWindows`, `SetForegroundWindow`, `SendInput`, clipboard restore, elevation guard), global PTT hotkey listener, latency metrics (`p50`/`p95`/`max`), and automated tests.

## Quick Start

See [docs/DEVELOPMENT.md](docs/DEVELOPMENT.md) for full build, test, and benchmark commands.

```powershell
cargo test
cargo run -- list-apps
cargo run -- run "Open Chrome"
cargo run --release -- bench --iterations 25
```
