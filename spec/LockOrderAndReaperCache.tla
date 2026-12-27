---- MODULE LockOrderAndReaperCache ----
EXTENDS Naturals, Sequences, FiniteSets

(*
 * Formal model of Komorebi's cross-thread mutex lock graph, WINDOW_META_CACHE
 * eviction on Destroy, and reaper multi-HWND batch fault safety:
 *
 * Distinct identity dimensions separated:
 *   - Threads: HookThread (winevent_listener) vs. ReloadThread (StaticConfig::reload)
 *   - Locks: L_OBJ_NAME (OBJECT_NAME_CHANGE_ON_LAUNCH) vs. L_REGEX (REGEX_IDENTIFIERS)
 *   - Window HWNDs: W1 (managed), W2 (managed), U1 (unmanaged)
 *   - OS liveness vs. WM workspace membership vs. HWNDS_CACHE vs. WINDOW_META_CACHE
 *   - Multi-HWND reaper batch in flight with mid-batch Win32 error injection
 *
 * Guard CONSTANTs (FALSE = baseline 410f6775 bugs; TRUE = revised implementation):
 *   CanonicalLockOrder   : both HookThread and ReloadThread lock L_REGEX before L_OBJ_NAME
 *   EvictBeforeShouldMgr : evict WINDOW_META_CACHE on Destroy BEFORE should_manage() early return
 *   FaultSafeReaperBatch : isolate per-HWND errors in reaper batch / restore unprocessed HWNDs
 *)

CONSTANTS
    CanonicalLockOrder,
    EvictBeforeShouldMgr,
    FaultSafeReaperBatch

ManagedWins == {1, 2}

VARIABLES
    hook_pc,          \* "Idle" | "HasFirstLock" | "HasBothLocks"
    reload_pc,        \* "Idle" | "HasFirstLock" | "HasBothLocks"
    owner_obj_name,   \* "None" | "Hook" | "Reload"
    owner_regex,      \* "None" | "Hook" | "Reload"
    unmanaged_alive,  \* BOOLEAN: unmanaged HWND U1 still exists in OS
    unmanaged_cached, \* BOOLEAN: U1 present in WINDOW_META_CACHE
    u1_destroy_done,  \* BOOLEAN: ObjectDestroy for U1 already processed by process_event
    managed_in_wm,    \* SUBSET ManagedWins: still in workspace state
    hwnds_cache,      \* SUBSET ManagedWins: currently tracked in reaper HWNDS_CACHE
    reaper_batch,     \* SUBSET ManagedWins: drained from hwnds_cache and sent on CHANNEL
    batch_err_used,   \* BOOLEAN: bound fault injection to at most once per cycle
    last_event

vars == <<
    hook_pc, reload_pc, owner_obj_name, owner_regex,
    unmanaged_alive, unmanaged_cached, u1_destroy_done,
    managed_in_wm, hwnds_cache, reaper_batch, batch_err_used, last_event
>>

Init ==
    /\ hook_pc = "Idle"
    /\ reload_pc = "Idle"
    /\ owner_obj_name = "None"
    /\ owner_regex = "None"
    /\ unmanaged_alive = TRUE
    /\ unmanaged_cached = TRUE
    /\ u1_destroy_done = FALSE
    /\ managed_in_wm = {1, 2}
    /\ hwnds_cache = {1, 2}
    /\ reaper_batch = {}
    /\ batch_err_used = FALSE
    /\ last_event = "Init"

\* --- Thread 1: winevent_listener on ObjectNameChange ---
HookAcquireFirst ==
    /\ hook_pc = "Idle"
    /\ IF CanonicalLockOrder THEN
         /\ owner_regex = "None"
         /\ owner_regex' = "Hook"
         /\ UNCHANGED owner_obj_name
       ELSE
         \* Baseline window_manager_event.rs:193-196 locks OBJECT_NAME_CHANGE_ON_LAUNCH first!
         /\ owner_obj_name = "None"
         /\ owner_obj_name' = "Hook"
         /\ UNCHANGED owner_regex
    /\ hook_pc' = "HasFirstLock"
    /\ last_event' = "HookAcquireFirst"
    /\ UNCHANGED <<reload_pc, unmanaged_alive, unmanaged_cached, u1_destroy_done,
                   managed_in_wm, hwnds_cache, reaper_batch, batch_err_used>>

HookAcquireSecond ==
    /\ hook_pc = "HasFirstLock"
    /\ IF CanonicalLockOrder THEN
         /\ owner_obj_name = "None"
         /\ owner_obj_name' = "Hook"
         /\ UNCHANGED owner_regex
       ELSE
         /\ owner_regex = "None"
         /\ owner_regex' = "Hook"
         /\ UNCHANGED owner_obj_name
    /\ hook_pc' = "HasBothLocks"
    /\ last_event' = "HookAcquireSecond"
    /\ UNCHANGED <<reload_pc, unmanaged_alive, unmanaged_cached, u1_destroy_done,
                   managed_in_wm, hwnds_cache, reaper_batch, batch_err_used>>

HookRelease ==
    /\ hook_pc = "HasBothLocks"
    /\ hook_pc' = "Idle"
    /\ owner_obj_name' = "None"
    /\ owner_regex' = "None"
    /\ last_event' = "HookRelease"
    /\ UNCHANGED <<reload_pc, unmanaged_alive, unmanaged_cached, u1_destroy_done,
                   managed_in_wm, hwnds_cache, reaper_batch, batch_err_used>>

\* --- Thread 2: StaticConfig::reload -> apply_globals ---
ReloadAcquireFirst ==
    /\ reload_pc = "Idle"
    /\ owner_regex = "None"
    /\ owner_regex' = "Reload"
    /\ reload_pc' = "HasFirstLock"
    /\ last_event' = "ReloadAcquireFirst"
    /\ UNCHANGED <<hook_pc, owner_obj_name, unmanaged_alive, unmanaged_cached, u1_destroy_done,
                   managed_in_wm, hwnds_cache, reaper_batch, batch_err_used>>

ReloadAcquireSecond ==
    /\ reload_pc = "HasFirstLock"
    /\ owner_obj_name = "None"
    /\ owner_obj_name' = "Reload"
    /\ reload_pc' = "HasBothLocks"
    /\ last_event' = "ReloadAcquireSecond"
    /\ UNCHANGED <<hook_pc, owner_regex, unmanaged_alive, unmanaged_cached, u1_destroy_done,
                   managed_in_wm, hwnds_cache, reaper_batch, batch_err_used>>

ReloadRelease ==
    /\ reload_pc = "HasBothLocks"
    /\ reload_pc' = "Idle"
    /\ owner_obj_name' = "None"
    /\ owner_regex' = "None"
    /\ last_event' = "ReloadRelease"
    /\ UNCHANGED <<hook_pc, unmanaged_alive, unmanaged_cached, u1_destroy_done,
                   managed_in_wm, hwnds_cache, reaper_batch, batch_err_used>>

\* --- Unmanaged window U1 destruction & WINDOW_META_CACHE eviction ---
UnmanagedDestroy ==
    /\ unmanaged_alive
    /\ unmanaged_alive' = FALSE
    /\ last_event' = "UnmanagedDestroy"
    /\ UNCHANGED <<hook_pc, reload_pc, owner_obj_name, owner_regex, unmanaged_cached,
                   u1_destroy_done, managed_in_wm, hwnds_cache, reaper_batch, batch_err_used>>

ProcessDestroyEventU1 ==
    /\ ~unmanaged_alive
    /\ ~u1_destroy_done
    /\ u1_destroy_done' = TRUE
    \* Baseline calls should_manage() first -> !is_window() returns false -> skips evict_meta_cache!
    /\ unmanaged_cached' = IF EvictBeforeShouldMgr THEN FALSE ELSE unmanaged_cached
    /\ last_event' = "ProcessDestroyEventU1"
    /\ UNCHANGED <<hook_pc, reload_pc, owner_obj_name, owner_regex, unmanaged_alive,
                   managed_in_wm, hwnds_cache, reaper_batch, batch_err_used>>

\* --- Reaper multi-HWND batch collection & fault injection ---
ReaperDrainBatch ==
    /\ reaper_batch = {}
    /\ hwnds_cache = {1, 2}
    /\ reaper_batch' = {1, 2}
    /\ hwnds_cache' = {}
    /\ last_event' = "ReaperDrainBatch"
    /\ UNCHANGED <<hook_pc, reload_pc, owner_obj_name, owner_regex, unmanaged_alive,
                   unmanaged_cached, u1_destroy_done, managed_in_wm, batch_err_used>>

\* Item 1 in batch encounters a Win32 error (e.g. workspace.update() Err) while item 2 is unprocessed
ReaperProcessBatchWithItem1Error ==
    /\ reaper_batch = {1, 2}
    /\ ~batch_err_used
    /\ batch_err_used' = TRUE
    /\ IF FaultSafeReaperBatch THEN
         \* Fault-safe reaper continues / restores unprocessed item 2 and keeps item 1 tracked on err
         /\ managed_in_wm' = {1}
         /\ hwnds_cache' = {1}
         /\ reaper_batch' = {}
         /\ last_event' = "ReaperBatchErrorRecovered"
       ELSE
         \* Baseline `?` aborts loop after removing 1 from workspace; item 2 was drained from hwnds_cache!
         /\ managed_in_wm' = {2}
         /\ hwnds_cache' = {}
         /\ reaper_batch' = {}
         /\ last_event' = "ReaperBatchAbortedMidLoop"
    /\ UNCHANGED <<hook_pc, reload_pc, owner_obj_name, owner_regex, unmanaged_alive,
                   unmanaged_cached, u1_destroy_done>>

ReaperProcessBatchClean ==
    /\ reaper_batch # {}
    /\ managed_in_wm' = managed_in_wm \ reaper_batch
    /\ reaper_batch' = {}
    /\ last_event' = "ReaperBatchClean"
    /\ UNCHANGED <<hook_pc, reload_pc, owner_obj_name, owner_regex, unmanaged_alive,
                   unmanaged_cached, u1_destroy_done, hwnds_cache, batch_err_used>>

\* Clean reset once everything is idle and settled (never fires while locks are held -> never masks AB-BA deadlock!)
ResetAll ==
    /\ hook_pc = "Idle"
    /\ reload_pc = "Idle"
    /\ u1_destroy_done
    /\ reaper_batch = {}
    /\ last_event # "Init"
    /\ Init

Next ==
    \/ HookAcquireFirst
    \/ HookAcquireSecond
    \/ HookRelease
    \/ ReloadAcquireFirst
    \/ ReloadAcquireSecond
    \/ ReloadRelease
    \/ UnmanagedDestroy
    \/ ProcessDestroyEventU1
    \/ ReaperDrainBatch
    \/ ReaperProcessBatchWithItem1Error
    \/ ReaperProcessBatchClean
    \/ ResetAll

Spec ==
    Init /\ [][Next]_vars /\ WF_vars(ProcessDestroyEventU1) /\ WF_vars(Next)

\* --- Safety Invariants ---

\* No AB-BA lock-order cycle between HookThread and ReloadThread
InvNoLockDeadlockCycle ==
    ~(hook_pc = "HasFirstLock" /\ reload_pc = "HasFirstLock"
      /\ owner_obj_name = "Hook" /\ owner_regex = "Reload")

\* Once ObjectDestroy is processed for U1, U1 must be evicted from WINDOW_META_CACHE
InvNoStaleMetaAfterDestroy ==
    u1_destroy_done => ~unmanaged_cached

\* Every live managed window in WM must be tracked in HWNDS_CACHE or in an active reaper batch
InvNoOrphanDroppedFromCache ==
    managed_in_wm \subseteq (hwnds_cache \cup reaper_batch)

\* --- Temporal Liveness ---

\* Under weak fairness, once U1 is destroyed its metadata cache entry is eventually evicted
LiveDestroyedEventuallyEvicted ==
    (~unmanaged_alive) ~> (~unmanaged_cached)

====
