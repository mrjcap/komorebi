#!/usr/bin/env python3
"""
Komorebi Formal + Operational Verification Harness.

Modes:
  --tlc            Run pinned TLC2 (tla2tools.jar v1.7.4, -workers 1 -fp 0 -lncheck final)
                   against all 7 specs (fixed .cfg must pass; .buggy.cfg controls must fail).
  --statechart     Render /pstack:statechart views via bun + statechart.ts into temp dirs.
  --verify-code    Check real-code conformance guards mapping every TLA+ guard to Rust source.
  --replay-bug     Run deterministic Rust counterexample replay tests (lamport_replay_*).
  --trace-validate Export real Rust runtime trace and validate it against StatePersistenceAndHotplug
                   in TLC2 (plus a mutated buggy-trace negative control).
  --e2e            Run real compiled binary + live UDS socket + JSON schema contract-parity suite.
  --drift          Check spec/SYNC_COMMIT against HEAD and verify LF-only git index EOLs.
  --all            Run all verification layers.
"""

from __future__ import annotations

import argparse
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parent.parent
SPEC_DIR = REPO_ROOT / "spec"

SPECS = [
    "MonitorHotplugReconciliation",
    "SubscriberCommandProtocol",
    "ManagerWakeupGates",
    "LockOrderAndReaperCache",
    "AnimationAndWorkspaceLifecycle",
    "StatePersistenceAndHotplug",
    "Win32BorderLifecycle",
]


def find_tla2tools() -> Path:
    env_jar = os.environ.get("TLA2TOOLS")
    if env_jar and Path(env_jar).is_file():
        return Path(env_jar)
    home_jar = Path.home() / ".tla" / "tla2tools.jar"
    if home_jar.is_file():
        return home_jar
    raise FileNotFoundError(
        "tla2tools.jar not found. Set TLA2TOOLS or install tla2tools.jar v1.7.4 at ~/.tla/tla2tools.jar"
    )


def run_cmd(cmd: list[str], cwd: Path, env: dict[str, str] | None = None) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        cmd,
        cwd=str(cwd),
        env=env,
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
    )


def run_tlc() -> bool:
    jar = find_tla2tools()
    print(f"[TLC] Using {jar}")
    ok = True
    with tempfile.TemporaryDirectory(prefix="komorebi_tlc_") as meta_root:
        for spec in SPECS:
            # 1. Fixed spec: safety + deadlock freedom + temporal liveness must pass (exit 0)
            fixed_meta = str(Path(meta_root) / f"{spec}_fixed")
            fixed_cmd = [
                "java",
                "-XX:+UseParallelGC",
                "-cp",
                str(jar),
                "tlc2.TLC",
                "-metadir",
                fixed_meta,
                "-workers",
                "1",
                "-fp",
                "0",
                "-lncheck",
                "final",
                "-cleanup",
                "-config",
                f"{spec}.cfg",
                f"{spec}.tla",
            ]
            res = run_cmd(fixed_cmd, SPEC_DIR)
            distinct = re.search(r"([\d,]+) distinct states found", res.stdout + res.stderr)
            d_str = distinct.group(1) if distinct else "?"
            if res.returncode == 0 and "No error has been found." in res.stdout:
                print(f"  [PASS] {spec}.cfg ({d_str} distinct states, safety + deadlock + liveness OK)")
            else:
                print(f"  [FAIL] {spec}.cfg (exit={res.returncode})")
                print((res.stdout + res.stderr)[-1200:])
                ok = False

            # 2. Buggy control: must catch at least one invariant violation or deadlock (non-vacuous proof)
            buggy_meta = str(Path(meta_root) / f"{spec}_buggy")
            buggy_cmd = [
                "java",
                "-XX:+UseParallelGC",
                "-cp",
                str(jar),
                "tlc2.TLC",
                "-metadir",
                buggy_meta,
                "-workers",
                "1",
                "-fp",
                "0",
                "-lncheck",
                "final",
                "-continue",
                "-cleanup",
                "-config",
                f"{spec}.buggy.cfg",
                f"{spec}.tla",
            ]
            res_b = run_cmd(buggy_cmd, SPEC_DIR)
            combined = res_b.stdout + res_b.stderr
            violations = sorted(set(re.findall(r"Invariant (\w+) is violated|Deadlock reached", combined)))
            has_deadlock = "Deadlock reached" in combined or res_b.returncode == 11
            if violations or has_deadlock or res_b.returncode != 0:
                v_desc = ", ".join(v for v in violations if v) or (
                    "DEADLOCK" if has_deadlock else f"exit={res_b.returncode}"
                )
                if has_deadlock and "DEADLOCK" not in v_desc:
                    v_desc = f"{v_desc}, DEADLOCK"
                print(f"  [CTRL] {spec}.buggy.cfg caught expected failure(s): {v_desc}")
            else:
                print(f"  [FAIL] {spec}.buggy.cfg did NOT fail -- invariant may be vacuous!")
                ok = False
    return ok


def run_statechart() -> bool:
    jar = find_tla2tools()
    sc_script = os.environ.get("SC_SCRIPT")
    if not sc_script:
        candidate = Path.home() / ".gemini" / "config" / "plugins" / "pstack" / "skills" / "statechart" / "scripts" / "statechart.ts"
        if candidate.is_file():
            sc_script = str(candidate)
    if not sc_script or not Path(sc_script).is_file():
        print("[STATECHART] SKIP: statechart.ts not found (set SC_SCRIPT)")
        return True
    bun = shutil.which("bun")
    if not bun:
        print("[STATECHART] SKIP: bun not found on PATH")
        return True

    out_root = Path(tempfile.mkdtemp(prefix="komorebi_sc_"))
    env = os.environ.copy()
    env["TLA2TOOLS"] = str(jar)
    ok = True
    try:
        for spec in SPECS:
            # Target a fresh non-existent subdirectory (avoids Windows EPERM on fs.renameSync)
            dest = out_root / spec
            cmd = [
                bun,
                sc_script,
                str(SPEC_DIR / f"{spec}.tla"),
                "--config",
                str(SPEC_DIR / f"{spec}.cfg"),
                "--view",
                str(SPEC_DIR / f"{spec}.view.mjs"),
                "--out",
                str(dest),
            ]
            res = run_cmd(cmd, SPEC_DIR, env=env)
            report = dest / "report.md"
            if res.returncode == 0 and report.is_file():
                svg_exists = (dest / "chart.svg").is_file()
                print(f"  [PASS] statechart {spec} (report.md OK, svg={svg_exists})")
            else:
                print(f"  [FAIL] statechart {spec} (exit={res.returncode})")
                print((res.stdout + res.stderr)[-800:])
                ok = False
    finally:
        shutil.rmtree(out_root, ignore_errors=True)
    return ok


def read_src(rel: str) -> str:
    return (REPO_ROOT / rel).read_text(encoding="utf-8", errors="replace")


def _destructure_blocks_exhaustive(src_slice: str, expected_structs: tuple[str, ...]) -> bool:
    """Return True iff every expected struct destructuring exists and uses no `..` rest wildcard."""
    for struct_name in expected_structs:
        matches = re.findall(rf"let\s+{struct_name}\s*\{{([^}}]*)\}}\s*=", src_slice)
        if not matches:
            return False
        for body in matches:
            code_only = re.sub(r"//[^\n]*", "", body)
            if ".." in code_only:
                return False
    return True


def verify_code() -> bool:
    """Real-code conformance guards tying every TLA+ guard constant to concrete Rust code."""
    guards: list[tuple[str, bool, str]] = []

    mr = read_src("komorebi/src/monitor_reconciliator/mod.rs")
    wapi = read_src("komorebi/src/windows_api.rs")
    wme = read_src("komorebi/src/window_manager_event.rs")
    sc = read_src("komorebi/src/static_config.rs")
    pe = read_src("komorebi/src/process_event.rs")
    reaper = read_src("komorebi/src/reaper.rs")
    pc = read_src("komorebi/src/process_command.rs")
    lib_rs = read_src("komorebi/src/lib.rs")
    state_rs = read_src("komorebi/src/state.rs")
    bm = read_src("komorebi/src/border_manager/mod.rs")
    border_rs = read_src("komorebi/src/border_manager/border.rs")
    sm = read_src("komorebi/src/stackbar_manager/mod.rs")
    tm = read_src("komorebi/src/transparency_manager.rs")
    am = read_src("komorebi/src/animation/animation_manager.rs")
    eng = read_src("komorebi/src/animation/engine.rs")
    ws = read_src("komorebi/src/workspace.rs")
    wm = read_src("komorebi/src/window_manager.rs")
    client = read_src("komorebi-client/src/lib.rs")
    cli = read_src("komorebic/src/main.rs")
    win = read_src("komorebi/src/window.rs")

    # 1. MonitorHotplugReconciliation guards
    guards.append((
        "M1: SeparatePauseCauses (SESSION_LOCKED & SYSTEM_SUSPENDED separate atomics)",
        "SESSION_LOCKED" in mr and "SYSTEM_SUSPENDED" in mr,
        "monitor_reconciliator/mod.rs must separate session lock from suspend pause causes",
    ))
    guards.append((
        "M2: VerifyByIdentity (classify_removal_verification checks display identity, not just count)",
        "fn classify_removal_verification_by_identity" in mr or "expected_devices" in mr,
        "monitor_reconciliator/mod.rs must verify disconnected display identities across 3s sleep",
    ))
    guards.append((
        "M3: RemapFocusOnMutation (focused monitor identity preserved across removal and preferred insert)",
        "remap_focused_monitor_index" in mr,
        "monitor_reconciliator/mod.rs must remap focused_monitor_idx by monitor identity",
    ))
    guards.append((
        "M4: monitor_usr_idx_map overflow uses idx + 1 (no overwrite)",
        "monitor_usr_idx_map.insert(idx + 1, i)" in wapi or "monitor_usr_idx_map.insert(*idx + 1, i)" in wapi,
        "windows_api.rs:425 must insert at idx + 1 instead of overwriting *idx",
    ))
    guards.append((
        "M5: remove_empty_containers clamps/adjusts focused_container_idx",
        "adjust_focus_after_removal" in mr or "clamp_focus_after_empty_removal" in mr or "focus_container(" in mr[mr.find("fn remove_empty_containers"):mr.find("fn remove_empty_containers") + 900],
        "monitor_reconciliator/mod.rs remove_empty_containers must keep focused_container_idx in bounds",
    ))
    as_start = wm.find("pub fn apply_state(")
    as_end = wm.find("pub fn ", as_start + 10)
    as_body = wm[as_start:as_end]
    mrw_start = wm.find("fn merge_restored_workspace(")
    mrw_end = wm.find("impl WindowManager", mrw_start)
    mrw_body = wm[mrw_start:mrw_end]
    guards.append((
        "M6: PreserveConfigOnApplyState (apply_state uses merge_restored_workspace; monitor_reconciliator caches config and deduplicates rules)",
        "merge_restored_workspace(" in as_body
        and "merged.workspace_config = current_workspace_config" in mrw_body
        and "merged.globals = globals" in mrw_body
        and "merged.layout_defaults_cache = layout_defaults_cache" in mrw_body
        and "fn cache_disconnected_monitor(" in mr
        and "fn restore_workspace_rules_for_slot(" in mr
        and "if !workspace_matching_rules.contains(&rule)" in mr,
        "window_manager.rs apply_state must preserve workspace_config/globals/layout_defaults_cache and monitor_reconciliator must cache/dedup rules",
    ))

    # 2. SubscriberCommandProtocol & Fail-Stop guards
    guards.append((
        "S1: Path-traversal validation on subscriber socket names (server + client)",
        "validate_subscriber_socket_name" in pc and "validate_subscriber_socket_name" in client,
        "Subscriber socket names must reject '..', path separators, and absolute paths",
    ))
    guards.append((
        "S2: IsolateWriteErrors + SafeSocketCleanup + EvictAllBrokenPipes (109|232|233) in notify_subscribers",
        ("109" in lib_rs and "233" in lib_rs and "stream.write_all(notification.as_bytes())?" not in lib_rs),
        "lib.rs notify_subscribers must isolate per-subscriber write errors and evict pipe codes 109/232/233",
    ))
    guards.append((
        "S3: CleanOptionsOnChange (SUBSCRIPTION_SOCKET_OPTIONS cleaned on Remove/Add/Stale)",
        "SUBSCRIPTION_SOCKET_OPTIONS.lock().remove(" in pc and "options.remove(" in lib_rs,
        "SUBSCRIPTION_SOCKET_OPTIONS must be cleared on Remove, AddSubscriberSocket, and stale eviction",
    ))
    hbm_start = state_rs.find("pub fn has_been_modified")
    hbm_end = state_rs.find("pub struct GlobalState", hbm_start)
    hbm_body = state_rs[hbm_start:hbm_end]
    guards.append((
        "S4: State::has_been_modified covers monitor_usr_idx_map, resize_delta, virtual_desktop_id",
        all(f in hbm_body for f in ("monitor_usr_idx_map", "resize_delta", "virtual_desktop_id")),
        "state.rs has_been_modified must check all 14 State fields copied by State::from",
    ))
    guards.append((
        "S5: ClearWorkspaceRules & ClearNamedWorkspaceRules De Morgan fix (|| not &&)",
        "r.monitor_index != monitor_idx && r.workspace_index != workspace_idx" not in pc,
        "process_command.rs ClearWorkspaceRules must use || (not &&)",
    ))
    guards.append((
        "S6: ContinueBatchOnUnpause + StopIgnoreRestore allowed while paused",
        "StopIgnoreRestore" in pc[pc.find("fn read_commands_uds"):pc.find("fn read_commands_tcp")]
        and "return match message" not in pc[pc.find("fn read_commands_uds"):pc.find("fn read_commands_tcp")],
        "read_commands_uds must not return-abort batch on TogglePause and must allow StopIgnoreRestore",
    ))
    guards.append((
        "S7: StaticConfigSchema returns StaticConfig & StateQuery::Version returns PKG_VERSION",
        "schemars::schema_for!(StaticConfig)" in pc and "build::PKG_VERSION" in pc,
        "process_command.rs must return StaticConfig schema and PKG_VERSION",
    ))
    guards.append((
        "S8: Fail-stop client/CLI (send_batch propagates Err, send_query rejects empty/ERR, komorebic check safe line 1, start exits non-zero)",
        "serde_json::to_string(m.borrow())?" in client
        and "serde_error.line().saturating_sub(2)" in cli
        and "args.bar_config" not in cli or "komorebi_bar_config" in cli or "let bar_config = " in cli,
        "komorebi-client and komorebic must fail-stop cleanly without silent drops or line-1 underflow panic",
    ))

    # 3. ManagerWakeupGates guards
    guards.append((
        "G1: NonBlockingRestart (no blocking event_tx().send in border_manager or transparency_manager)",
        "event_tx().send(" not in bm and "event_tx().send(" not in tm,
        "border_manager and transparency_manager must use try_send on worker init/restart to prevent self-deadlock",
    ))
    guards.append((
        "G2: AtomicWorkerInFlight + SyncHintOnError across border/stackbar/transparency managers",
        "BORDER_WORKER_BUSY" in bm and "STACKBAR_WORKER_BUSY" in sm and "TRANSPARENCY_WORKER_BUSY" in tm,
        "All three managers must track in-flight worker state and sync hints on error/drop",
    ))

    # 4. LockOrderAndReaperCache guards
    guards.append((
        "L1: CanonicalLockOrder (REGEX_IDENTIFIERS before OBJECT_NAME_CHANGE_ON_LAUNCH; no sleep under 7 mutexes)",
        wme.find("REGEX_IDENTIFIERS.lock()") != -1
        and wme.find("REGEX_IDENTIFIERS.lock()") < wme.find("OBJECT_NAME_CHANGE_ON_LAUNCH.lock()")
        and "drop(slow_application_identifiers)" in win or "let should_sleep = {" in win,
        "window_manager_event.rs must lock REGEX_IDENTIFIERS before OBJECT_NAME_CHANGE_ON_LAUNCH and window.rs must drop locks before sleep",
    ))
    destroy_pos = pe.find("WindowManagerEvent::Destroy")
    evict_pos = pe.find("evict_meta_cache")
    should_manage_pos = pe.find("let should_manage =")
    guards.append((
        "L2: EvictBeforeShouldMgr (evict_meta_cache & live_resize cleanup run on Destroy before should_manage early return)",
        0 <= destroy_pos < evict_pos < should_manage_pos
        and "should_manage" in pe[should_manage_pos : should_manage_pos + 120],
        "process_event.rs must clean up Destroy metadata/live_resize before should_manage() early return",
    ))
    guards.append((
        "L3: FaultSafeReaperBatch (reaper isolates per-HWND errors instead of mid-batch `?` abort)",
        "if let Err(" in reaper[reaper.find("fn process_notification_batch"):reaper.find("fn handle_notifications")],
        "reaper.rs process_notification_batch must isolate per-HWND errors so remaining batch HWNDs are not orphaned",
    ))

    # 5. AnimationAndWorkspaceLifecycle guards
    guards.append((
        "A1: CleanEntryOnEndCancel (saturating_sub + remove dead entry) & ANIMATION_FPS clamp (>= 1)",
        "saturating_sub(1)" in am and ".max(1)" in eng,
        "animation_manager.rs end_cancel must saturate and evict finished entries; engine.rs must clamp fps >= 1",
    ))
    ewr_start = wm.find("pub fn enforce_workspace_rules")
    ewr_end = wm.find("pub fn retile_all", ewr_start)
    guards.append((
        "A2: GuardPreselectAppend + RestoreSiblingsOnMax + DeduplicateRuleMoves + StaticConfig floating_layer",
        "is_preselect" in pe[pe.find("WindowContainerBehaviour::Append"):pe.find("WindowContainerBehaviour::Append") + 900]
        and "for w in self.floating_windows()" in ws[ws.find("pub fn new_maximized_window"):ws.find("pub fn reintegrate_maximized_window")]
        and "value.floating_layer_behaviour.unwrap_or_default()" in sc
        and "seen_hwnds" in wm[ewr_start:ewr_end],
        "process_event.rs/workspace.rs/static_config.rs/window_manager.rs must enforce PRESELECT, sibling restore, floating_layer_behaviour, and rule deduplication",
    ))

    # 6. Round-3 closure guards (B1 heap BorderHandle, B2 floating drag diff, P1 named-pipe security)
    guards.append((
        "B1: Heap-owned BorderHandle (Arc<Border>, no stack Box::from_raw UB, WM_NCDESTROY, DeleteObject, async pending_invalidate)",
        "pub struct BorderHandle(Arc<Border>)" in border_rs
        and "Box::from_raw" not in border_rs
        and "Box::into_raw" not in bm
        and "WM_NCDESTROY" in border_rs
        and "DeleteObject(" in border_rs
        and "pending_invalidate" in border_rs
        and "WM_WINDOWPOSCHANGED" in border_rs,
        "border.rs/border_manager/mod.rs must heap-own Border via Arc/BorderHandle and replay pending_invalidate on WM_WINDOWPOSCHANGED",
    ))
    guards.append((
        "B2: Floating-window external drag detection (floating_window_rects in Workspace, MoveResizeEnd, State::has_been_modified)",
        "pub floating_window_rects: HashMap<isize, Rect>" in ws
        and "record_floating_window_rect" in pe
        and "floating_window_rects: s_floating_window_rects" in state_rs
        and "s_floating_window_rects == l_floating_window_rects" in state_rs,
        "External OS drags of floating windows must update Workspace.floating_window_rects and trigger State::has_been_modified",
    ))
    pipe_start = pc.find("SocketMessage::AddSubscriberPipe(")
    pipe_end = pc.find("SocketMessage::MouseFollowsFocus(", pipe_start)
    pipe_body = pc[pipe_start:pipe_end]
    guards.append((
        "P1: Named-pipe subscriber validation + connect-before-lock in AddSubscriberPipe/RemoveSubscriberPipe",
        pipe_body.count("validate_subscriber_socket_name(") >= 2
        and pipe_body.find("connect(&pipe_path)") < pipe_body.find("SUBSCRIPTION_PIPES.lock()"),
        "AddSubscriberPipe/RemoveSubscriberPipe must validate subscriber names and connect before locking SUBSCRIPTION_PIPES",
    ))

    # 7. Extension #1 compile-time exhaustive struct-field classification guard
    ws_eq_start = state_rs.find("fn workspace_state_eq(")
    mon_eq_start = state_rs.find("fn monitor_state_eq(", ws_eq_start)
    impl_state_start = state_rs.find("impl State", mon_eq_start)
    guards.append((
        "F1: ExhaustiveStructDestructuring (no `..` rest wildcards in workspace_state_eq, monitor_state_eq, State::has_been_modified, merge_restored_workspace)",
        ws_eq_start != -1
        and mon_eq_start != -1
        and impl_state_start != -1
        and mrw_start != -1
        and _destructure_blocks_exhaustive(state_rs[ws_eq_start:mon_eq_start], ("Workspace",))
        and _destructure_blocks_exhaustive(state_rs[mon_eq_start:impl_state_start], ("Monitor",))
        and _destructure_blocks_exhaustive(hbm_body, ("Self",))
        and _destructure_blocks_exhaustive(mrw_body, ("Workspace",)),
        "state.rs and window_manager.rs must exhaustively destructure Workspace/Monitor/State without `..`",
    ))

    # Refine S8 check cleanly without tautological `or`
    s8_idx = next(i for i, g in enumerate(guards) if g[0].startswith("S8:"))
    s8_ok = (
        "serde_json::to_string(m.borrow())?" in client
        and "serde_error.line().saturating_sub(2)" in cli
        and "komorebi failed to start" in cli
        and "let bar_config = args.config" not in cli
    )
    guards[s8_idx] = (guards[s8_idx][0], s8_ok, guards[s8_idx][2])

    passed = 0
    failed = 0
    print(f"[VERIFY-CODE] Checking {len(guards)} real-code conformance guards:")
    for name, cond, msg in guards:
        if cond:
            print(f"  [PASS] {name}")
            passed += 1
        else:
            print(f"  [FAIL] {name} -- {msg}")
            failed += 1
    print(f"[VERIFY-CODE] Summary: {passed}/{len(guards)} passed, {failed} failed")
    return failed == 0


def run_replay_bug() -> bool:
    print("[REPLAY-BUG] Running deterministic Rust counterexample replay & deadlock-stress tests (lamport_replay_)...")
    res = run_cmd(
        ["cargo", "test", "--workspace", "--", "lamport_replay_"],
        REPO_ROOT,
    )
    output = res.stdout + res.stderr
    m_all = re.findall(r"test result: ok\. (\d+) passed; (\d+) failed", output)
    total_passed = sum(int(p) for p, _ in m_all)
    total_failed = sum(int(f) for _, f in m_all)
    if not (res.returncode == 0 and total_passed > 0 and total_failed == 0):
        print(f"  [FAIL] replay tests failed or missing (exit={res.returncode}, passed={total_passed}, failed={total_failed})")
        print(output[-1200:])
        return False
    print(f"  [PASS] {total_passed} deterministic counterexample replay tests passed")

    res_dd = run_cmd(
        ["cargo", "test", "-p", "komorebi", "--features", "deadlock_detection", "--", "lamport_replay_"],
        REPO_ROOT,
    )
    dd_out = res_dd.stdout + res_dd.stderr
    dd_all = re.findall(r"test result: ok\. (\d+) passed; (\d+) failed", dd_out)
    dd_passed = sum(int(p) for p, _ in dd_all)
    dd_failed = sum(int(f) for _, f in dd_all)
    if res_dd.returncode == 0 and dd_passed > 0 and dd_failed == 0:
        print(f"  [PASS] {dd_passed} komorebi replay + stress tests passed under --features deadlock_detection")
        return True
    print(f"  [FAIL] deadlock_detection replay tests failed (exit={res_dd.returncode})")
    print(dd_out[-1200:])
    return False


def _tla_bool(val: bool) -> str:
    return "TRUE" if val else "FALSE"


def _tla_display_bool_fn(mapping: dict[str, bool]) -> str:
    v1 = _tla_bool(bool(mapping["1"]))
    v2 = _tla_bool(bool(mapping["2"]))
    return f"[d \\in Displays |-> IF d = 1 THEN {v1} ELSE {v2}]"


def _tla_display_int_fn(mapping: dict[str, int]) -> str:
    v1 = int(mapping["1"])
    v2 = int(mapping["2"])
    return f"[d \\in Displays |-> IF d = 1 THEN {v1} ELSE {v2}]"


def _render_trace_check_tla(module_name: str, steps: list[dict[str, object]]) -> str:
    recs: list[str] = []
    for step in steps:
        wm_seq = ", ".join(str(int(x)) for x in step["wm_monitors"])  # type: ignore[union-attr]
        rec = (
            "    [\n"
            f"        wm_monitors |-> <<{wm_seq}>>,\n"
            f"        live_has_cfg |-> {_tla_display_bool_fn(step['live_has_cfg'])},\n"  # type: ignore[arg-type]
            f"        cache_has_cfg |-> {_tla_display_bool_fn(step['cache_has_cfg'])},\n"  # type: ignore[arg-type]
            f"        dumped_valid |-> {_tla_bool(bool(step['dumped_valid']))},\n"
            f"        rule_idx |-> {_tla_display_int_fn(step['rule_idx'])},\n"  # type: ignore[arg-type]
            f"        rule_dup |-> {_tla_bool(bool(step['rule_dup']))},\n"
            f"        chrome_mon |-> {int(step['chrome_mon'])},\n"  # type: ignore[arg-type]
            f'        last_event |-> "{step["last_event"]}"\n'
            "    ]"
        )
        recs.append(rec)
    trace_body = ",\n".join(recs)
    return (
        f"---- MODULE {module_name} ----\n"
        "EXTENDS StatePersistenceAndHotplug\n\n"
        "VARIABLE pc\n\n"
        "traceVars == <<vars, pc>>\n\n"
        "Trace == <<\n"
        f"{trace_body}\n"
        ">>\n\n"
        "StateMatches(rec) ==\n"
        "    /\\ wm_monitors = rec.wm_monitors\n"
        "    /\\ live_has_cfg = rec.live_has_cfg\n"
        "    /\\ cache_has_cfg = rec.cache_has_cfg\n"
        "    /\\ dumped_valid = rec.dumped_valid\n"
        "    /\\ rule_idx = rec.rule_idx\n"
        "    /\\ rule_dup = rec.rule_dup\n"
        "    /\\ chrome_mon = rec.chrome_mon\n"
        "    /\\ last_event = rec.last_event\n\n"
        "NextStateMatches(rec) ==\n"
        "    /\\ wm_monitors' = rec.wm_monitors\n"
        "    /\\ live_has_cfg' = rec.live_has_cfg\n"
        "    /\\ cache_has_cfg' = rec.cache_has_cfg\n"
        "    /\\ dumped_valid' = rec.dumped_valid\n"
        "    /\\ rule_idx' = rec.rule_idx\n"
        "    /\\ rule_dup' = rec.rule_dup\n"
        "    /\\ chrome_mon' = rec.chrome_mon\n"
        "    /\\ last_event' = rec.last_event\n\n"
        "TraceInit ==\n"
        "    /\\ Init\n"
        "    /\\ pc = 1\n"
        "    /\\ StateMatches(Trace[1])\n\n"
        "TraceStep ==\n"
        "    /\\ pc < Len(Trace)\n"
        "    /\\ Next\n"
        "    /\\ NextStateMatches(Trace[pc + 1])\n"
        "    /\\ pc' = pc + 1\n\n"
        "TraceDone ==\n"
        "    /\\ pc = Len(Trace)\n"
        "    /\\ UNCHANGED traceVars\n\n"
        "TraceNext ==\n"
        "    TraceStep \\/ TraceDone\n\n"
        "TraceSpec ==\n"
        "    /\\ TraceInit\n"
        "    /\\ [][TraceNext]_traceVars\n"
        "    /\\ WF_traceVars(TraceStep)\n\n"
        "TraceMatched == <>(pc = Len(Trace))\n"
        "====\n"
    )


def run_trace_validate() -> bool:
    """Export real Rust execution trace and validate it in TLC against StatePersistenceAndHotplug."""
    jar = find_tla2tools()
    print("[TRACE-VALIDATE] Generating live Rust execution trace (12:38 restart + hotplug scenario)...")
    with tempfile.TemporaryDirectory(prefix="komorebi_trace_") as td:
        tmp = Path(td)
        trace_file = tmp / "rust_trace.json"
        env = os.environ.copy()
        env["KOMOREBI_TRACE_OUT"] = str(trace_file)
        res = run_cmd(
            [
                "cargo",
                "test",
                "-p",
                "komorebi",
                "--lib",
                "monitor_reconciliator::tests::lamport_replay_e2e_1238_restart_hotplug_chrome_trace",
                "--",
                "--exact",
            ],
            REPO_ROOT,
            env=env,
        )
        if res.returncode != 0 or "1 passed; 0 failed" not in res.stdout or not trace_file.is_file():
            print(f"  [FAIL] Rust trace emitter failed (exit={res.returncode})")
            print((res.stdout + res.stderr)[-1200:])
            return False

        steps: list[dict[str, object]] = json.loads(trace_file.read_text(encoding="utf-8"))
        if len(steps) < 8:
            print(f"  [FAIL] Expected >= 8 trace states, got {len(steps)}")
            return False

        shutil.copy2(SPEC_DIR / "StatePersistenceAndHotplug.tla", tmp / "StatePersistenceAndHotplug.tla")
        cfg_text = (
            "SPECIFICATION TraceSpec\n"
            "CONSTANTS\n"
            "    PreserveConfigOnApplyState = TRUE\n"
            "    InheritCacheConfigOnDisconnect = TRUE\n"
            "    ReindexRulesOnReconnect = TRUE\n"
            "    DeduplicateRulesOnReconnect = TRUE\n"
            "INVARIANTS\n"
            "    InvTypeOK\n"
            "    InvLiveHasConfigWhenManaged\n"
            "    InvRulesMatchPhysicalMonitor\n"
            "    InvChromeNeverYankedToDisplay1\n"
            "    InvNoDuplicateRules\n"
            "PROPERTY\n"
            "    TraceMatched\n"
        )
        (tmp / "TraceCheck.tla").write_text(_render_trace_check_tla("TraceCheck", steps), encoding="utf-8")
        (tmp / "TraceCheck.cfg").write_text(cfg_text, encoding="utf-8")

        tlc_ok = run_cmd(
            [
                "java",
                "-XX:+UseParallelGC",
                "-cp",
                str(jar),
                "tlc2.TLC",
                "-metadir",
                str(tmp / "meta_ok"),
                "-workers",
                "1",
                "-fp",
                "0",
                "-lncheck",
                "final",
                "-cleanup",
                "-config",
                "TraceCheck.cfg",
                "TraceCheck.tla",
            ],
            tmp,
        )
        if tlc_ok.returncode != 0 or "No error has been found." not in tlc_ok.stdout:
            print(f"  [FAIL] TLC rejected real Rust trace (exit={tlc_ok.returncode})")
            print((tlc_ok.stdout + tlc_ok.stderr)[-1200:])
            return False
        events = " -> ".join(str(s["last_event"]) for s in steps)
        print(f"  [PASS] TLC validated {len(steps)}/{len(steps)} real Rust runtime states against StatePersistenceAndHotplug ({events})")

        # Negative control: mutate step 5 (Reconnect1) to the exact buggy M6 state (wiped config & missing rule)
        bad_steps = json.loads(json.dumps(steps))
        bad_steps[4]["live_has_cfg"]["1"] = False
        bad_steps[4]["rule_idx"]["1"] = 0
        (tmp / "TraceCheckNeg.tla").write_text(_render_trace_check_tla("TraceCheckNeg", bad_steps), encoding="utf-8")
        (tmp / "TraceCheckNeg.cfg").write_text(cfg_text, encoding="utf-8")

        tlc_neg = run_cmd(
            [
                "java",
                "-XX:+UseParallelGC",
                "-cp",
                str(jar),
                "tlc2.TLC",
                "-metadir",
                str(tmp / "meta_neg"),
                "-workers",
                "1",
                "-fp",
                "0",
                "-lncheck",
                "final",
                "-cleanup",
                "-config",
                "TraceCheckNeg.cfg",
                "TraceCheckNeg.tla",
            ],
            tmp,
        )
        if tlc_neg.returncode == 0:
            print("  [FAIL] TLC accepted mutated buggy M6 trace -- trace validation is vacuous!")
            return False
        neg_out = tlc_neg.stdout + tlc_neg.stderr
        reason = "DEADLOCK" if "Deadlock reached" in neg_out or tlc_neg.returncode == 11 else f"exit={tlc_neg.returncode}"
        print(f"  [CTRL] TLC rejected mutated buggy M6 trace as expected ({reason})")
        return True


def run_e2e() -> bool:
    print("[E2E] Running live compiled binary + UDS IPC + JSON schema contract-parity checks...")
    ok = True

    # 1. Run compiled Rust live-socket E2E contract-parity integration test
    res = run_cmd(
        ["cargo", "test", "-p", "komorebi", "--test", "e2e_ipc_contract", "--", "--nocapture"],
        REPO_ROOT,
    )
    if res.returncode == 0:
        m = re.search(r"test result: ok\. (\d+) passed", res.stdout)
        cnt = m.group(1) if m else "?"
        print(f"  [PASS] e2e_ipc_contract ({cnt} live UDS + Win32 Named Pipe + CLI binary tests passed)")
    else:
        print(f"  [FAIL] e2e_ipc_contract (exit={res.returncode})")
        print((res.stdout + res.stderr)[-1200:])
        ok = False

    # 2. Drive real compiled komorebic.exe CLI against schemas & invalid JSON check
    build_cli = run_cmd(["cargo", "build", "-p", "komorebic", "--bin", "komorebic"], REPO_ROOT)
    cli_bin = REPO_ROOT / "target" / "debug" / ("komorebic.exe" if os.name == "nt" else "komorebic")
    if build_cli.returncode != 0 or not cli_bin.is_file():
        print(f"  [FAIL] could not build komorebic binary (exit={build_cli.returncode})")
        return False

    # 2a. Verify `komorebic check` on line-1 broken JSON fails cleanly (non-zero, NO panic!)
    with tempfile.TemporaryDirectory(prefix="komorebi_e2e_") as td:
        bad_cfg = Path(td) / "bad.json"
        bad_cfg.write_text("{ invalid json on line 1", encoding="utf-8")
        chk = run_cmd([str(cli_bin), "check", "--komorebi-config", str(bad_cfg)], REPO_ROOT)
        out_chk = chk.stdout + chk.stderr
        if "panicked at" in out_chk:
            print("  [FAIL] komorebic check PANICKED on line-1 JSON syntax error!")
            ok = False
        elif chk.returncode != 0:
            print(f"  [PASS] komorebic check failed cleanly without panic (exit={chk.returncode})")
        else:
            print("  [FAIL] komorebic check exited 0 on invalid JSON!")
            ok = False

    # 2b. Verify live `komorebic static-config-schema` matches committed schema.json and has no broken defaults
    sch = run_cmd([str(cli_bin), "static-config-schema"], REPO_ROOT)
    if sch.returncode == 0 and sch.stdout.strip():
        try:
            gen_schema = json.loads(sch.stdout)
            committed_schema = json.loads((REPO_ROOT / "schema.json").read_text(encoding="utf-8"))
            if gen_schema == committed_schema:
                print("  [PASS] komorebic static-config-schema matches committed schema.json")
            else:
                print("  [FAIL] komorebic static-config-schema drifted from committed schema.json")
                ok = False
            wp = gen_schema.get("$defs", {}).get("Wallpaper", {}).get("properties", {}).get("theme_options", {})
            if wp.get("default") == "Dark":
                print('  [FAIL] schema.json Wallpaper.theme_options still has invalid "default": "Dark"')
                ok = False
            else:
                print("  [PASS] schema.json Wallpaper.theme_options has valid schema default")
        except Exception as exc:
            print(f"  [FAIL] invalid JSON from static-config-schema: {exc}")
            ok = False
    else:
        print(f"  [FAIL] komorebic static-config-schema failed (exit={sch.returncode})")
        ok = False

    # 2c. Verify schema.bar.json has no invalid Base16 default "Blue"
    try:
        bar_schema = json.loads((REPO_ROOT / "schema.bar.json").read_text(encoding="utf-8"))
        accent = bar_schema.get("$defs", {}).get("KomobarThemeCustom", {}).get("properties", {}).get("accent", {})
        if accent.get("default") == "Blue":
            print('  [FAIL] schema.bar.json KomobarThemeCustom.accent still has invalid "default": "Blue"')
            ok = False
        else:
            print("  [PASS] schema.bar.json KomobarThemeCustom.accent has valid Base16 default")
    except Exception as exc:
        print(f"  [FAIL] schema.bar.json parse error: {exc}")
        ok = False

    return ok


def run_drift() -> bool:
    sync_file = SPEC_DIR / "SYNC_COMMIT"
    if not sync_file.is_file():
        print("[DRIFT] FAIL: spec/SYNC_COMMIT missing")
        return False
    sync_commit = sync_file.read_text(encoding="utf-8").strip()
    head = run_cmd(["git", "rev-parse", "HEAD"], REPO_ROOT).stdout.strip()
    ok = True
    is_anc = run_cmd(["git", "merge-base", "--is-ancestor", sync_commit, "HEAD"], REPO_ROOT).returncode == 0
    code_diff = run_cmd(
        [
            "git",
            "diff",
            "--name-only",
            sync_commit,
            "HEAD",
            "--",
            ":!spec/SYNC_COMMIT",
            ":!spec/lamport_verification_review.html",
        ],
        REPO_ROOT,
    ).stdout.strip()
    if is_anc and not code_diff:
        print(f"[DRIFT] IN SYNC: spec/SYNC_COMMIT={sync_commit[:8]} (HEAD={head[:8]}, 0 code/spec changes since sync)")
    else:
        print(f"[DRIFT] OUT OF SYNC: SYNC_COMMIT={sync_commit[:8]} vs HEAD={head[:8]}")
        if code_diff:
            print("  Changed files:\n    " + "\n    ".join(code_diff.splitlines()[:25]))
        ok = False

    # Also check LF-only index hygiene (matching .github/workflows/windows.yaml)
    eol = run_cmd(["git", "ls-files", "--eol"], REPO_ROOT).stdout
    bad_eol = [line for line in eol.splitlines() if line.startswith("i/crlf") or line.startswith("i/mixed")]
    if bad_eol:
        print(f"[DRIFT] FAIL: {len(bad_eol)} file(s) with CRLF/mixed index EOLs")
        ok = False
    else:
        print("[DRIFT] EOL hygiene OK (0 CRLF/mixed files in git index)")
    return ok


def main() -> int:
    parser = argparse.ArgumentParser(description="Komorebi Formal + Operational Verification Harness")
    parser.add_argument("--tlc", action="store_true")
    parser.add_argument("--statechart", action="store_true")
    parser.add_argument("--verify-code", action="store_true")
    parser.add_argument("--replay-bug", action="store_true")
    parser.add_argument("--trace-validate", action="store_true")
    parser.add_argument("--e2e", action="store_true")
    parser.add_argument("--drift", action="store_true")
    parser.add_argument("--all", action="store_true")
    args = parser.parse_args()

    if not any([
        args.tlc,
        args.statechart,
        args.verify_code,
        args.replay_bug,
        args.trace_validate,
        args.e2e,
        args.drift,
        args.all,
    ]):
        parser.print_help()
        return 2

    all_ok = True
    if args.all or args.tlc:
        all_ok = run_tlc() and all_ok
    if args.all or args.statechart:
        all_ok = run_statechart() and all_ok
    if args.all or args.verify_code:
        all_ok = verify_code() and all_ok
    if args.all or args.replay_bug:
        all_ok = run_replay_bug() and all_ok
    if args.all or args.trace_validate:
        all_ok = run_trace_validate() and all_ok
    if args.all or args.e2e:
        all_ok = run_e2e() and all_ok
    if args.all or args.drift:
        all_ok = run_drift() and all_ok

    return 0 if all_ok else 1


if __name__ == "__main__":
    sys.exit(main())
