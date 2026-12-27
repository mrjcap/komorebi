---- MODULE MonitorHotplugReconciliation ----
EXTENDS Naturals, Sequences, FiniteSets

(*
 * Formal model of Komorebi monitor hotplug reconciliation, separating distinct
 * identity dimensions:
 *   - Logical display identity (DisplayId \in {1, 2, 3})
 *   - Physical OS sequence vs. managed WM monitor sequence (volatile indices 1..N)
 *   - Preferred display index (DISPLAY_INDEX_PREFERENCES: Display 1 -> slot 1, Display 2 -> slot 2)
 *   - Focused logical monitor identity vs. focused_monitor_idx
 *   - Distinct pause causes: is_locked (SessionLocked) vs. is_suspended (EnteringSuspendedState)
 *   - Verification phase across the 3-second sleep (count-only vs. identity-aware)
 *   - Workspace matching rules target monitor index
 *
 * Guard CONSTANTs (FALSE = baseline 410f6775 bugs; TRUE = revised implementation):
 *   RemapFocusOnMutation  : remap focused_monitor_idx across removals and preferred insertions
 *   VerifyByIdentity      : classify 3s removal verification by display set identity, not just count
 *   SeparatePauseCauses   : track is_locked and is_suspended separately instead of single ACTIVE bit
 *   ReindexRulesOnAdd          : reindex surviving monitors' workspace rules on preferred-index insertion
 *   PreserveConfigOnApplyState : preserve workspace_config across apply_state() so reconnect restores rules
 *)

CONSTANTS
    RemapFocusOnMutation,
    VerifyByIdentity,
    SeparatePauseCauses,
    ReindexRulesOnAdd,
    PreserveConfigOnApplyState

Displays == {1, 2, 3}
MaxEvents == 3

VARIABLES
    os_displays,          \* SUBSET Displays currently attached in Windows
    wm_monitors,          \* Seq(Displays) currently managed by WindowManager
    focused_idx,          \* 0 if empty, else 1..Len(wm_monitors)
    expected_focus_id,    \* Logical DisplayId that should hold focus (0 if empty or disconnected)
    is_locked,            \* Real OS session lock state
    is_suspended,         \* Real OS suspend state
    active_flag,          \* Legacy single ACTIVE bit (used when ~SeparatePauseCauses)
    phase,                \* "Idle" | "Sleeping3s" | "Reconciling"
    sleep_init_count,     \* Snapshot of Len(wm_monitors) when 3s sleep started
    sleep_init_set,       \* Snapshot of Range(wm_monitors) when 3s sleep started
    rule_owner_id,        \* Logical DisplayId that owns a workspace matching rule (Display 2)
    rule_mon_idx,         \* Current 1-based monitor index stored in WORKSPACE_MATCHING_RULES (0 if cached)
    d1_has_config,        \* Whether Display 1's workspace_config survived apply_state() into monitor_cache
    d1_rule_idx,          \* Current 1-based monitor index stored for Display 1's rule (0 if absent/lost)
    last_event            \* Observable last transition label (no sticky boolean latches)

vars == <<
    os_displays, wm_monitors, focused_idx, expected_focus_id,
    is_locked, is_suspended, active_flag, phase,
    sleep_init_count, sleep_init_set, rule_owner_id, rule_mon_idx,
    d1_has_config, d1_rule_idx, last_event
>>

Range(s) == { s[i] : i \in 1..Len(s) }

IndexOf(s, d) ==
    IF d \in Range(s)
    THEN CHOOSE i \in 1..Len(s) : s[i] = d
    ELSE 0

RemoveDisplay(s, d) ==
    SelectSeq(s, LAMBDA x : x # d)

\* Insert display d at preferred slot 1 if d = 1, else append to back
InsertWithPref(s, d) ==
    IF d \in Range(s) THEN s
    ELSE IF d = 1 THEN <<1>> \o s
    ELSE Append(s, d)

ReconcilePermitted ==
    IF SeparatePauseCauses
    THEN (~is_locked /\ ~is_suspended)
    ELSE active_flag

Init ==
    /\ os_displays = {1, 2}
    /\ wm_monitors = <<1, 2>>
    /\ focused_idx = 2
    /\ expected_focus_id = 2
    /\ is_locked = FALSE
    /\ is_suspended = FALSE
    /\ active_flag = TRUE
    /\ phase = "Idle"
    /\ sleep_init_count = 0
    /\ sleep_init_set = {}
    /\ rule_owner_id = 2
    /\ rule_mon_idx = 2
    /\ d1_has_config = TRUE
    /\ d1_rule_idx = 1
    /\ last_event = "Init"

\* Quick restart applies komorebi.state.json (which strips workspace_config) after postload
ApplyRestartState ==
    /\ phase = "Idle"
    /\ d1_has_config = TRUE
    /\ last_event = "Init"
    /\ d1_has_config' = PreserveConfigOnApplyState
    /\ last_event' = "ApplyRestartState"
    /\ UNCHANGED <<os_displays, wm_monitors, focused_idx, expected_focus_id, is_locked, is_suspended,
                   active_flag, phase, sleep_init_count, sleep_init_set, rule_owner_id, rule_mon_idx,
                   d1_rule_idx>>

\* OS display topology changes (unplug or plug display 1, 2, or 3)
OsUnplug(d) ==
    /\ phase \in {"Idle", "Sleeping3s"}
    /\ d \in os_displays
    /\ Cardinality(os_displays) > 1
    /\ os_displays' = os_displays \ {d}
    /\ last_event' = "OsUnplug"
    /\ UNCHANGED <<wm_monitors, focused_idx, expected_focus_id, is_locked, is_suspended,
                   active_flag, phase, sleep_init_count, sleep_init_set, rule_owner_id, rule_mon_idx,
                   d1_has_config, d1_rule_idx>>

OsPlug(d) ==
    /\ phase \in {"Idle", "Sleeping3s"}
    /\ d \notin os_displays
    /\ Cardinality(os_displays) < 2
    /\ os_displays' = os_displays \cup {d}
    /\ last_event' = "OsPlug"
    /\ UNCHANGED <<wm_monitors, focused_idx, expected_focus_id, is_locked, is_suspended,
                   active_flag, phase, sleep_init_count, sleep_init_set, rule_owner_id, rule_mon_idx,
                   d1_has_config, d1_rule_idx>>

\* Power / session lock transitions
SessionLock ==
    /\ phase = "Idle"
    /\ ~is_locked
    /\ is_locked' = TRUE
    /\ active_flag' = FALSE
    /\ last_event' = "SessionLock"
    /\ UNCHANGED <<os_displays, wm_monitors, focused_idx, expected_focus_id, is_suspended,
                   phase, sleep_init_count, sleep_init_set, rule_owner_id, rule_mon_idx,
                   d1_has_config, d1_rule_idx>>

SessionUnlock ==
    /\ phase = "Idle"
    /\ is_locked
    /\ is_locked' = FALSE
    /\ active_flag' = IF SeparatePauseCauses THEN (~is_suspended) ELSE TRUE
    /\ last_event' = "SessionUnlock"
    /\ UNCHANGED <<os_displays, wm_monitors, focused_idx, expected_focus_id, is_suspended,
                   phase, sleep_init_count, sleep_init_set, rule_owner_id, rule_mon_idx,
                   d1_has_config, d1_rule_idx>>

EnterSuspend ==
    /\ phase = "Idle"
    /\ ~is_suspended
    /\ is_suspended' = TRUE
    /\ active_flag' = FALSE
    /\ last_event' = "EnterSuspend"
    /\ UNCHANGED <<os_displays, wm_monitors, focused_idx, expected_focus_id, is_locked,
                   phase, sleep_init_count, sleep_init_set, rule_owner_id, rule_mon_idx,
                   d1_has_config, d1_rule_idx>>

ResumeSuspend ==
    /\ phase = "Idle"
    /\ is_suspended
    /\ is_suspended' = FALSE
    /\ active_flag' = IF SeparatePauseCauses THEN (~is_locked) ELSE TRUE
    /\ last_event' = "ResumeSuspend"
    /\ UNCHANGED <<os_displays, wm_monitors, focused_idx, expected_focus_id, is_locked,
                   phase, sleep_init_count, sleep_init_set, rule_owner_id, rule_mon_idx,
                   d1_has_config, d1_rule_idx>>

\* Start reconciliation when OS displays diverge from WM monitors
BeginRemovalSleep ==
    /\ phase = "Idle"
    /\ ReconcilePermitted
    /\ Range(wm_monitors) \ os_displays # {}
    /\ phase' = "Sleeping3s"
    /\ sleep_init_count' = Len(wm_monitors)
    /\ sleep_init_set' = Range(wm_monitors)
    /\ last_event' = "BeginRemovalSleep"
    /\ UNCHANGED <<os_displays, wm_monitors, focused_idx, expected_focus_id,
                   is_locked, is_suspended, active_flag, rule_owner_id, rule_mon_idx,
                   d1_has_config, d1_rule_idx>>

FinishRemovalSleep ==
    /\ phase = "Sleeping3s"
    /\ IF ~ReconcilePermitted THEN
         /\ phase' = "Idle"
         /\ last_event' = "AbortSleepLocked"
         /\ UNCHANGED <<os_displays, wm_monitors, focused_idx, expected_focus_id,
                        is_locked, is_suspended, active_flag, sleep_init_count,
                        sleep_init_set, rule_owner_id, rule_mon_idx, d1_has_config, d1_rule_idx>>
       ELSE
         LET is_transient ==
               IF VerifyByIdentity
               THEN (sleep_init_set \subseteq os_displays)
               ELSE (Cardinality(os_displays) >= sleep_init_count)
         IN IF is_transient THEN
              /\ phase' = "Idle"
              /\ last_event' = "ClassifyTransient"
              /\ UNCHANGED <<os_displays, wm_monitors, focused_idx, expected_focus_id,
                             is_locked, is_suspended, active_flag, sleep_init_count,
                             sleep_init_set, rule_owner_id, rule_mon_idx, d1_has_config, d1_rule_idx>>
            ELSE
              LET kept == SelectSeq(wm_monitors, LAMBDA d : d \in os_displays)
                  prev_focus_id == IF focused_idx > 0 /\ focused_idx <= Len(wm_monitors)
                                   THEN wm_monitors[focused_idx] ELSE 0
                  new_exp_focus == IF prev_focus_id \in Range(kept) THEN prev_focus_id
                                   ELSE IF Len(kept) > 0 THEN kept[1] ELSE 0
                  new_focus_idx ==
                    IF Len(kept) = 0 THEN 0
                    ELSE IF RemapFocusOnMutation THEN IndexOf(kept, new_exp_focus)
                    ELSE IF focused_idx > Len(kept) THEN 1 ELSE focused_idx
                  new_rule_idx == IndexOf(kept, rule_owner_id)
                  new_d1_rule_idx == IF 1 \in Range(kept) THEN IndexOf(kept, 1) ELSE 0
              IN
                /\ wm_monitors' = kept
                /\ focused_idx' = new_focus_idx
                /\ expected_focus_id' = new_exp_focus
                /\ rule_mon_idx' = new_rule_idx
                /\ d1_rule_idx' = new_d1_rule_idx
                /\ phase' = IF os_displays \ Range(kept) # {} THEN "Reconciling" ELSE "Idle"
                /\ last_event' = "ConfirmRemoval"
                /\ UNCHANGED <<os_displays, is_locked, is_suspended, active_flag,
                               sleep_init_count, sleep_init_set, rule_owner_id, d1_has_config>>

\* Add a newly connected display (direct from Idle or after ConfirmRemoval)
ReconcileAdd(d) ==
    /\ phase \in {"Idle", "Reconciling"}
    /\ ReconcilePermitted
    /\ d \in os_displays \ Range(wm_monitors)
    /\ LET prev_focus_id == IF focused_idx > 0 /\ focused_idx <= Len(wm_monitors)
                            THEN wm_monitors[focused_idx] ELSE 0
           next_wm == InsertWithPref(wm_monitors, d)
           new_exp_focus == IF prev_focus_id \in Range(next_wm) THEN prev_focus_id
                            ELSE IF Len(next_wm) > 0 THEN next_wm[1] ELSE 0
           new_focus_idx ==
             IF RemapFocusOnMutation THEN IndexOf(next_wm, new_exp_focus)
             ELSE IF focused_idx = 0 /\ Len(next_wm) > 0 THEN 1 ELSE focused_idx
           new_rule_idx ==
             IF rule_owner_id \notin Range(next_wm) THEN 0
             ELSE IF rule_owner_id = d THEN IndexOf(next_wm, d)
             ELSE IF ReindexRulesOnAdd THEN IndexOf(next_wm, rule_owner_id)
             ELSE rule_mon_idx
           new_d1_rule_idx ==
             IF 1 \notin Range(next_wm) THEN 0
             ELSE IF d = 1 THEN (IF d1_has_config THEN IndexOf(next_wm, 1) ELSE 0)
             ELSE IF ReindexRulesOnAdd THEN IndexOf(next_wm, 1)
             ELSE d1_rule_idx
       IN
         /\ wm_monitors' = next_wm
         /\ focused_idx' = new_focus_idx
         /\ expected_focus_id' = new_exp_focus
         /\ rule_mon_idx' = new_rule_idx
         /\ d1_rule_idx' = new_d1_rule_idx
         /\ phase' = IF (os_displays \ Range(next_wm)) = {} THEN "Idle" ELSE "Reconciling"
         /\ last_event' = "ReconcileAdd"
         /\ UNCHANGED <<os_displays, is_locked, is_suspended, active_flag,
                        sleep_init_count, sleep_init_set, rule_owner_id, d1_has_config>>

\* Clean reset transition (no artificial stuttering self-loops)
ResetToInitial ==
    /\ phase = "Idle"
    /\ os_displays = {1, 2}
    /\ wm_monitors = <<1, 2>>
    /\ ~is_locked
    /\ ~is_suspended
    /\ last_event # "Init"
    /\ Init

Next ==
    \/ ApplyRestartState
    \/ \E d \in Displays : OsUnplug(d)
    \/ \E d \in Displays : OsPlug(d)
    \/ SessionLock
    \/ SessionUnlock
    \/ EnterSuspend
    \/ ResumeSuspend
    \/ BeginRemovalSleep
    \/ FinishRemovalSleep
    \/ \E d \in Displays : ReconcileAdd(d)
    \/ ResetToInitial

Spec ==
    Init /\ [][Next]_vars /\ WF_vars(FinishRemovalSleep) /\ WF_vars(Next)

\* --- Safety Invariants ---

InvTypeOK ==
    /\ os_displays \subseteq Displays
    /\ focused_idx \in 0..Len(wm_monitors)
    /\ phase \in {"Idle", "Sleeping3s", "Reconciling"}

\* Focus must stay on the same logical monitor whenever that monitor remains connected
InvFocusIdentityPreserved ==
    (Len(wm_monitors) > 0 /\ expected_focus_id \in Range(wm_monitors))
        => (focused_idx \in 1..Len(wm_monitors) /\ wm_monitors[focused_idx] = expected_focus_id)

\* Never reconcile while the Windows session is locked or suspended
InvNoReconcileWhileLocked ==
    (last_event \in {"BeginRemovalSleep", "ConfirmRemoval", "ReconcileAdd"})
        => (~is_locked /\ ~is_suspended)

\* After ClassifyTransient, no disconnected monitor may remain stranded as a phantom
InvNoPhantomAfterTransient ==
    (last_event = "ClassifyTransient") => (Range(wm_monitors) \subseteq os_displays)

\* Workspace matching rule monitor indices must match their owners' current slots (both surviving & reconnected)
InvWorkspaceRulesConsistent ==
    /\ (rule_owner_id \in Range(wm_monitors)) => (rule_mon_idx = IndexOf(wm_monitors, rule_owner_id))
    /\ (1 \in Range(wm_monitors)) => (d1_rule_idx = IndexOf(wm_monitors, 1))

\* --- Temporal Liveness ---

\* Under weak fairness, once a 3s verification sleep starts it eventually completes
LiveSleepTerminates ==
    (phase = "Sleeping3s") ~> (phase # "Sleeping3s")

====
