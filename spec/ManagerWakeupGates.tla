---- MODULE ManagerWakeupGates ----
EXTENDS Naturals, Sequences

(*
 * Formal model of Komorebi's disabled-manager atomic wakeup gates across
 * border_manager, stackbar_manager, and transparency_manager:
 *   - Caller thread toggles `enabled` (TRUE -> FALSE) and calls `send_notification()`
 *   - Worker thread runs a multi-step cycle:
 *       Idle -> CheckedEnabled -> AppliedVisual -> PublishedActive -> Idle
 *     OR fails mid-apply -> Restarting -> (bounded channel send!) -> Idle
 *   - Models three concrete concurrency defects exposed in 410f6775:
 *       1. Lost disable wakeup TOCTOU: worker passed enabled-check before setting
 *          `active_hint = TRUE`; caller disables and drops notification because
 *          `~enabled /\ ~active_hint`; worker then creates visual artifacts & sleeps forever.
 *       2. Error-skip flag desync (stackbar_manager): worker creates visual artifact
 *          then returns Err before setting `active_hint = TRUE`.
 *       3. Bounded-channel self-deadlock on restart (border_manager / transparency_manager):
 *          restarting worker calls blocking `event_tx().send()` on a full bounded channel
 *          when it is the sole consumer!
 *
 * Guard CONSTANTs (FALSE = baseline 410f6775 bugs; TRUE = revised implementation):
 *   AtomicWorkerInFlight : track active_hint/in_flight BEFORE applying or force-send on disable
 *   SyncHintOnError      : update active_hint in error/drop path before returning Err
 *   NonBlockingRestart   : use try_send (never blocking send) when restarting worker loop
 *   RecheckEnabledAtCommit: re-check enabled before committing visuals/skipping disable teardown
 *)

CONSTANTS
    AtomicWorkerInFlight,
    SyncHintOnError,
    NonBlockingRestart,
    RecheckEnabledAtCommit

ChanCap == 2

VARIABLES
    enabled,        \* AtomicBool: manager feature enabled
    active_hint,    \* AtomicBool: HAS_ACTIVE_BORDERS / HAS_ACTIVE_STACKBARS / HAS_KNOWN_HWNDS
    worker_busy,    \* AtomicBool (when AtomicWorkerInFlight): worker currently inside cycle
    visual_dirty,   \* Real OS state: TRUE if border/stackbar/transparent windows exist on screen
    chan_len,       \* 0..ChanCap messages queued in bounded channel
    worker_pc,      \* "Idle" | "CheckedEnabled" | "AppliedVisual" | "RestartSend" | "Deadlocked"
    toggles_left,   \* Bound toggles (0..2) so finite state space stays crisp
    last_event

vars == <<
    enabled, active_hint, worker_busy, visual_dirty,
    chan_len, worker_pc, toggles_left, last_event
>>

Init ==
    /\ enabled = TRUE
    /\ active_hint = FALSE
    /\ worker_busy = FALSE
    /\ visual_dirty = FALSE
    /\ chan_len = 1
    /\ worker_pc = "Idle"
    /\ toggles_left = 2
    /\ last_event = "Init"

\* External event attempts to send notification via gated send_notification()
SendNotification ==
    /\ worker_pc # "Deadlocked"
    /\ chan_len < ChanCap
    /\ LET should_send ==
             enabled \/ active_hint \/ (AtomicWorkerInFlight /\ worker_busy)
       IN
         /\ should_send
         /\ chan_len' = chan_len + 1
         /\ last_event' = "SendNotification"
         /\ UNCHANGED <<enabled, active_hint, worker_busy, visual_dirty, worker_pc, toggles_left>>

\* Caller disables feature (e.g. BORDER_ENABLED=false / STACKBAR_MODE=Never / TRANSPARENCY_ENABLED=false)
\* and invokes send_notification()
DisableFeature ==
    /\ worker_pc # "Deadlocked"
    /\ enabled = TRUE
    /\ toggles_left > 0
    /\ enabled' = FALSE
    /\ toggles_left' = toggles_left - 1
    /\ LET should_send ==
             IF AtomicWorkerInFlight
             THEN TRUE  \* Always enqueue cleanup wakeup on explicit disable transition
             ELSE active_hint
       IN
         /\ chan_len' = IF should_send /\ chan_len < ChanCap THEN chan_len + 1 ELSE chan_len
         /\ last_event' = IF should_send THEN "DisableAndNotify" ELSE "DisableDroppedWakeup"
         /\ UNCHANGED <<active_hint, worker_busy, visual_dirty, worker_pc>>

\* Caller re-enables feature
EnableFeature ==
    /\ worker_pc # "Deadlocked"
    /\ enabled = FALSE
    /\ toggles_left > 0
    /\ enabled' = TRUE
    /\ toggles_left' = toggles_left - 1
    /\ chan_len' = IF chan_len < ChanCap THEN chan_len + 1 ELSE chan_len
    /\ last_event' = "EnableFeature"
    /\ UNCHANGED <<active_hint, worker_busy, visual_dirty, worker_pc>>

\* Worker dequeues notification and checks `enabled`
WorkerDequeue ==
    /\ worker_pc = "Idle"
    /\ chan_len > 0
    /\ chan_len' = chan_len - 1
    /\ IF ~enabled THEN
         \* Teardown path: clean visual state and clear active_hint
         /\ visual_dirty' = FALSE
         /\ active_hint' = FALSE
         /\ worker_busy' = FALSE
         /\ worker_pc' = "Idle"
         /\ last_event' = "WorkerTeardown"
         /\ UNCHANGED <<enabled, toggles_left>>
       ELSE
         /\ worker_busy' = TRUE
         /\ worker_pc' = "CheckedEnabled"
         /\ last_event' = "WorkerCheckEnabled"
         /\ UNCHANGED <<enabled, active_hint, visual_dirty, toggles_left>>

\* Worker applies visual state (creates border/stackbar or sets window transparent)
WorkerApplyVisual ==
    /\ worker_pc = "CheckedEnabled"
    /\ IF RecheckEnabledAtCommit /\ ~enabled THEN
         /\ visual_dirty' = FALSE
         /\ active_hint' = FALSE
         /\ worker_busy' = FALSE
         /\ worker_pc' = "Idle"
         /\ last_event' = "WorkerAbortApplyDisabled"
         /\ UNCHANGED <<enabled, chan_len, toggles_left>>
       ELSE
         /\ visual_dirty' = TRUE
         /\ worker_pc' = "AppliedVisual"
         /\ last_event' = "WorkerApplyVisual"
         /\ UNCHANGED <<enabled, active_hint, worker_busy, chan_len, toggles_left>>

\* Worker finishes normal iteration and publishes active_hint = TRUE
WorkerPublishActive ==
    /\ worker_pc = "AppliedVisual"
    /\ active_hint' = TRUE
    /\ worker_busy' = FALSE
    /\ worker_pc' = "Idle"
    /\ last_event' = "WorkerPublishActive"
    /\ UNCHANGED <<enabled, visual_dirty, chan_len, toggles_left>>

\* Worker hits a Win32 error after creating a visual artifact (e.g. stackbar update_bar Err)
WorkerErrorMidApply ==
    /\ worker_pc = "AppliedVisual"
    /\ active_hint' = IF SyncHintOnError THEN TRUE ELSE active_hint
    /\ worker_busy' = FALSE
    /\ worker_pc' = "RestartSend"
    /\ last_event' = "WorkerErrorRestart"
    /\ UNCHANGED <<enabled, visual_dirty, chan_len, toggles_left>>

\* Restarting worker attempts to push initial notification into bounded channel
WorkerRestartSend ==
    /\ worker_pc = "RestartSend"
    /\ IF chan_len = ChanCap /\ ~NonBlockingRestart THEN
         \* Blocking send on full bounded channel where worker is the sole consumer -> self-deadlock!
         /\ worker_pc' = "Deadlocked"
         /\ last_event' = "WorkerSelfDeadlock"
         /\ UNCHANGED <<enabled, active_hint, worker_busy, visual_dirty, chan_len, toggles_left>>
       ELSE
         /\ chan_len' = IF chan_len < ChanCap THEN chan_len + 1 ELSE chan_len
         /\ worker_pc' = "Idle"
         /\ last_event' = "WorkerRestartReady"
         /\ UNCHANGED <<enabled, active_hint, worker_busy, visual_dirty, toggles_left>>

\* Clean reset once settled so finite graph has no artificial stuttering self-loops
ResetCycle ==
    /\ worker_pc = "Idle"
    /\ chan_len = 0
    /\ toggles_left = 0
    /\ ~visual_dirty
    /\ Init

Next ==
    \/ SendNotification
    \/ DisableFeature
    \/ EnableFeature
    \/ WorkerDequeue
    \/ WorkerApplyVisual
    \/ WorkerPublishActive
    \/ WorkerErrorMidApply
    \/ WorkerRestartSend
    \/ ResetCycle

Spec ==
    Init /\ [][Next]_vars
         /\ WF_vars(WorkerDequeue)
         /\ WF_vars(WorkerApplyVisual)
         /\ WF_vars(WorkerPublishActive)
         /\ WF_vars(WorkerRestartSend)
         /\ WF_vars(Next)

\* --- Safety Invariants ---

InvTypeOK ==
    /\ chan_len \in 0..ChanCap
    /\ worker_pc \in {"Idle", "CheckedEnabled", "AppliedVisual", "RestartSend", "Deadlocked"}

InvNoSelfDeadlock ==
    worker_pc # "Deadlocked"

\* Whenever the worker is Idle with an empty channel and feature is disabled,
\* no orphaned visual artifacts may remain on screen!
InvNoOrphanedVisualWhenDisabledAndQuiescent ==
    (worker_pc = "Idle" /\ chan_len = 0 /\ ~enabled) => ~visual_dirty

\* When worker is Idle and visual artifacts exist, active_hint MUST be TRUE
InvHintMatchesVisualWhenIdle ==
    (worker_pc = "Idle" /\ visual_dirty) => active_hint

\* --- Temporal Liveness ---

\* Whenever the feature stays disabled, visuals are eventually cleaned up
LiveDisabledEventuallyClean ==
    ([]~enabled) => <>(~visual_dirty)

====
