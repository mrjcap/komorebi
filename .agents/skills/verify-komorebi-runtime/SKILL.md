---
name: verify-komorebi-runtime
description: >-
  Project-local operational and formal verification skill for Komorebi. Drives
  real compiled binaries, live Unix Domain Socket IPC, JSON schema contract
  parity, pinned TLA+ TLC2 v1.7.4 checks, /pstack:statechart views, real-code
  conformance guards, and deterministic counterexample replays.
---

# Verify Komorebi Runtime & Formal Specifications

## Scope

- **Target repository:** Rust `komorebi` workspace (`komorebi`, `komorebi-client`,
  `komorebic`, `komorebi-bar`, `komorebi-layouts`, `komorebi-scrolling`,
  `komorebi-themes`).
- **Formal models:** `spec/*.tla`, `spec/*.cfg`, `spec/*.buggy.cfg`, `spec/*.view.mjs`.
- **Harness:** `spec/verify.py` + `komorebi/tests/e2e_ipc_contract.rs`.

## Launch & Drive Commands

Run from repository root:

```powershell
# Full verification pipeline (TLC2 v1.7.4 + statechart + code guards + replays + trace validation + E2E + drift)
python spec/verify.py --all

# Individual layers
python spec/verify.py --tlc
python spec/verify.py --statechart
python spec/verify.py --verify-code
python spec/verify.py --replay-bug
python spec/verify.py --trace-validate
python spec/verify.py --e2e
python spec/verify.py --drift
```

## Operational Feature Map (Zero Internal Mocking)

1. **UDS Command/Query Wire Protocol (`komorebi` <-> `komorebi-client` <-> `komorebic`):**
   Driven via real `uds_windows::UnixListener` bound in an isolated temp `LOCALAPPDATA`
   directory, real `read_commands_uds` server loop, real `komorebi_client` sockets,
   and real compiled `target/debug/komorebic.exe` child processes.
2. **Subscriber Registry, Options & Broken-Pipe Eviction (`lib.rs`, `process_command.rs`):**
   Live UDS subscriber sockets verifying write-error isolation, path-traversal
   rejection, stale-option cleanup, live-socket preservation, and `State::has_been_modified`
   parity across all 14 `State` fields.
3. **JSON Schema & CLI Contract Parity (`schema.json`, `schema.asc.json`, `schema.bar.json`):**
   Drives real `komorebic static-config-schema` and `komorebic check` (including
   line-1 malformed JSON fail-stop without panic), comparing live CLI output byte-for-byte
   against committed schemas.
4. **Formal TLA+ Subsystems (`spec/`):**
   - `MonitorHotplugReconciliation.tla` (7,143 states): focus identity, display-identity
     verification, separate lock/suspend pause causes, rule reindexing.
   - `SubscriberCommandProtocol.tla` (4,003 states): UDS batch pause progress, fail-stop
     query replies, option coherence, live-socket TOCTOU, write isolation, pipe eviction.
   - `ManagerWakeupGates.tla` (99 states): disabled-manager wakeup TOCTOU, error-path hint
     sync, non-blocking worker restart.
   - `LockOrderAndReaperCache.tla` (158 states): canonical lock order (deadlock freedom),
     pre-`should_manage` Destroy cache eviction, fault-safe reaper batches.
   - `AnimationAndWorkspaceLifecycle.tla` (427 states): cancel cleanup & underflow guard,
     slot ownership through landing, PRESELECT append guard, monocle-maximize sibling
     visibility, duplicate workspace rule deduplication.
   - `StatePersistenceAndHotplug.tla` (15 states + 8/8 TLC behavioral Rust trace validation):
     4-store composition across `StaticConfig`, live `WindowManager`, stripped `komorebi.state.json`,
     and `monitor_cache`.
   - `Win32BorderLifecycle.tla` (24 states): non-FIFO Win32 `SWP_ASYNCWINDOWPOS` vs.
     `WM_INVALIDATE` paint ordering and `Arc<Border>` vs. stack `Box::from_raw` teardown.

## Teardown & Residue Invariants

- Every live E2E test binds only under `std::env::temp_dir()` with PID-scoped unique
  directories and drops/removes all temporary sockets and config files before returning.
- No tests touch the user's live desktop `komorebi.exe` or `%LOCALAPPDATA%\komorebi\komorebi.sock`.
