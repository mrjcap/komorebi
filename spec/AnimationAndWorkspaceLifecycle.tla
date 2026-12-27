---- MODULE AnimationAndWorkspaceLifecycle ----
EXTENDS Naturals, Sequences, FiniteSets

(*
 * Formal model of Komorebi's animation cancellation/slot lifecycle AND workspace
 * preselect/monocle-maximize/duplicate-rule transitions:
 *
 * Distinct identity dimensions separated:
 *   - Animation key entry presence (anim_entry) vs. in_progress vs. pending_cancel_count vs. slot_owner
 *   - Stackbar temporary disable gate (stackbar_temp_disabled) coupled to count_in_progress()
 *   - Window ownership slots: Tiled, PreselectSlot, MonocleSlot, MaximizedSlot, Lost
 *   - Sibling window visibility: Visible vs. Hidden (across monocle -> maximize -> unmaximize)
 *   - Duplicate workspace rules targeting the same window
 *
 * Guard CONSTANTs (FALSE = baseline 410f6775 bugs; TRUE = revised implementation):
 *   CleanEntryOnEndCancel  : remove entry when !in_progress /\ pending_cancel == 0; saturating_sub
 *   HoldSlotThroughFinish  : hold ActiveSlotGuard until landing thread finishes post_render
 *   GuardPreselectAppend   : never append live window into PRESELECT container (replace it instead)
 *   RestoreSiblingsOnMax   : restore hidden siblings/floats when transitioning monocle -> maximize
 *   DeduplicateRuleMoves   : deduplicate per-HWND moves in enforce_workspace_rules before removing
 *)

CONSTANTS
    CleanEntryOnEndCancel,
    HoldSlotThroughFinish,
    GuardPreselectAppend,
    RestoreSiblingsOnMax,
    DeduplicateRuleMoves

VARIABLES
    anim_entry,             \* BOOLEAN: key present in ANIMATION_MANAGER.animations
    anim_in_progress,       \* BOOLEAN: entry.in_progress
    pending_cancel,         \* 0..2: entry.pending_cancel_count (99 = underflow sentinel!)
    cancel_in_flight,       \* BOOLEAN: caller entered AnimationEngine::cancel after init_cancel
    cancel_did_init,        \* BOOLEAN: init_cancel actually found entry and incremented count
    slot_gen1_landing,      \* BOOLEAN: Gen 1 landing thread running post_render
    slot_gen2_active,       \* BOOLEAN: Gen 2 concurrently acquired ActiveSlotGuard
    stackbar_temp_disabled, \* BOOLEAN: STACKBAR_TEMPORARILY_DISABLED
    preselect_present,      \* BOOLEAN: PRESELECT container exists in workspace
    preselect_has_window,   \* BOOLEAN: live window appended inside PRESELECT container!
    w_live_lost,            \* BOOLEAN: a live managed window was permanently dropped from state
    monocle_active,         \* BOOLEAN
    maximized_active,       \* BOOLEAN
    sibling_hidden,         \* BOOLEAN: sibling container hidden by monocle_on
    rule_enforced,          \* BOOLEAN: duplicate workspace rule pass executed
    last_event

vars == <<
    anim_entry, anim_in_progress, pending_cancel, cancel_in_flight, cancel_did_init,
    slot_gen1_landing, slot_gen2_active, stackbar_temp_disabled,
    preselect_present, preselect_has_window, w_live_lost,
    monocle_active, maximized_active, sibling_hidden, rule_enforced, last_event
>>

Init ==
    /\ anim_entry = TRUE
    /\ anim_in_progress = TRUE
    /\ pending_cancel = 0
    /\ cancel_in_flight = FALSE
    /\ cancel_did_init = FALSE
    /\ slot_gen1_landing = FALSE
    /\ slot_gen2_active = FALSE
    /\ stackbar_temp_disabled = TRUE
    /\ preselect_present = TRUE
    /\ preselect_has_window = FALSE
    /\ w_live_lost = FALSE
    /\ monocle_active = FALSE
    /\ maximized_active = FALSE
    /\ sibling_hidden = FALSE
    /\ rule_enforced = FALSE
    /\ last_event = "Init"

\* --- Animation Cancel + Underflow + Zombie Leak ---
StartCancel ==
    /\ ~cancel_in_flight
    /\ ~slot_gen1_landing
    /\ cancel_in_flight' = TRUE
    /\ IF anim_entry THEN
         /\ pending_cancel' = IF pending_cancel < 2 THEN pending_cancel + 1 ELSE pending_cancel
         /\ cancel_did_init' = TRUE
       ELSE
         /\ pending_cancel' = pending_cancel
         /\ cancel_did_init' = FALSE
    /\ last_event' = "StartCancel"
    /\ UNCHANGED <<anim_entry, anim_in_progress, slot_gen1_landing, slot_gen2_active,
                   stackbar_temp_disabled, preselect_present, preselect_has_window,
                   w_live_lost, monocle_active, maximized_active, sibling_hidden, rule_enforced>>

WorkerEndAnim ==
    /\ anim_entry
    /\ anim_in_progress
    /\ ~slot_gen1_landing
    /\ ~slot_gen2_active
    /\ IF pending_cancel = 0 THEN
         /\ anim_entry' = FALSE
         /\ anim_in_progress' = FALSE
         /\ slot_gen1_landing' = TRUE
         /\ last_event' = "WorkerFinishToLanding"
       ELSE
         /\ anim_entry' = TRUE
         /\ anim_in_progress' = FALSE
         /\ slot_gen1_landing' = FALSE
         /\ last_event' = "WorkerCancelEnd"
    /\ UNCHANGED <<pending_cancel, cancel_in_flight, cancel_did_init, slot_gen2_active,
                   stackbar_temp_disabled, preselect_present, preselect_has_window,
                   w_live_lost, monocle_active, maximized_active, sibling_hidden, rule_enforced>>

FinishCancel ==
    /\ cancel_in_flight
    /\ ~anim_in_progress
    /\ cancel_in_flight' = FALSE
    /\ cancel_did_init' = FALSE
    /\ IF anim_entry THEN
         IF pending_cancel = 0 THEN
           \* Underflow! Caller ran end_cancel after init_cancel saw no entry and new anim started
           /\ pending_cancel' = IF CleanEntryOnEndCancel THEN 0 ELSE 99
           /\ anim_entry' = anim_entry
           /\ stackbar_temp_disabled' = stackbar_temp_disabled
           /\ last_event' = IF CleanEntryOnEndCancel THEN "EndCancelSaturated" ELSE "EndCancelUnderflow"
         ELSE
           LET next_cnt == pending_cancel - 1 IN
             /\ pending_cancel' = next_cnt
             /\ anim_entry' = IF CleanEntryOnEndCancel /\ next_cnt = 0 THEN FALSE ELSE TRUE
             /\ stackbar_temp_disabled' = IF CleanEntryOnEndCancel /\ next_cnt = 0
                                          THEN FALSE ELSE stackbar_temp_disabled
             /\ last_event' = "EndCancel"
       ELSE
         /\ stackbar_temp_disabled' = FALSE
         /\ last_event' = "EndCancelNoEntry"
         /\ UNCHANGED <<anim_entry, pending_cancel>>
    /\ UNCHANGED <<anim_in_progress, slot_gen1_landing, slot_gen2_active,
                   preselect_present, preselect_has_window, w_live_lost,
                   monocle_active, maximized_active, sibling_hidden, rule_enforced>>

\* Gen 2 tries to acquire the slot while Gen 1's landing thread is still running post_render!
Gen2AcquireSlot ==
    /\ ~anim_entry
    /\ ~slot_gen2_active
    /\ (slot_gen1_landing => ~HoldSlotThroughFinish)
    /\ slot_gen2_active' = TRUE
    /\ anim_entry' = TRUE
    /\ anim_in_progress' = TRUE
    /\ pending_cancel' = 0
    /\ stackbar_temp_disabled' = TRUE
    /\ last_event' = "Gen2AcquireSlot"
    /\ UNCHANGED <<cancel_in_flight, cancel_did_init, slot_gen1_landing,
                   preselect_present, preselect_has_window, w_live_lost,
                   monocle_active, maximized_active, sibling_hidden, rule_enforced>>

Gen1LandingDone ==
    /\ slot_gen1_landing
    /\ slot_gen1_landing' = FALSE
    /\ stackbar_temp_disabled' = IF anim_entry THEN stackbar_temp_disabled ELSE FALSE
    /\ last_event' = "Gen1LandingDone"
    /\ UNCHANGED <<anim_entry, anim_in_progress, pending_cancel, cancel_in_flight,
                   cancel_did_init, slot_gen2_active, preselect_present,
                   preselect_has_window, w_live_lost, monocle_active,
                   maximized_active, sibling_hidden, rule_enforced>>

Gen2Finish ==
    /\ slot_gen2_active
    /\ anim_entry
    /\ anim_in_progress
    /\ slot_gen2_active' = FALSE
    /\ IF pending_cancel = 0 THEN
         /\ anim_entry' = FALSE
         /\ anim_in_progress' = FALSE
         /\ stackbar_temp_disabled' = FALSE
         /\ last_event' = "Gen2Finish"
       ELSE
         /\ anim_entry' = TRUE
         /\ anim_in_progress' = FALSE
         /\ stackbar_temp_disabled' = stackbar_temp_disabled
         /\ last_event' = "Gen2CancelEnd"
    /\ UNCHANGED <<pending_cancel, cancel_in_flight, cancel_did_init, slot_gen1_landing,
                   preselect_present, preselect_has_window, w_live_lost,
                   monocle_active, maximized_active, sibling_hidden, rule_enforced>>

\* --- PRESELECT + Append Mode Live-Window Deletion ---
AppendWindowOnPreselect ==
    /\ preselect_present
    /\ ~preselect_has_window
    /\ IF GuardPreselectAppend THEN
         \* Replace PRESELECT slot cleanly with a normal container holding the new window
         /\ preselect_present' = FALSE
         /\ preselect_has_window' = FALSE
       ELSE
         \* Baseline process_event.rs:606-610 appends live window into id == "PRESELECT"
         /\ preselect_present' = TRUE
         /\ preselect_has_window' = TRUE
    /\ last_event' = "AppendWindowOnPreselect"
    /\ UNCHANGED <<anim_entry, anim_in_progress, pending_cancel, cancel_in_flight,
                   cancel_did_init, slot_gen1_landing, slot_gen2_active,
                   stackbar_temp_disabled, w_live_lost, monocle_active,
                   maximized_active, sibling_hidden, rule_enforced>>

CancelPreselect ==
    /\ preselect_present
    /\ preselect_present' = FALSE
    /\ w_live_lost' = (w_live_lost \/ preselect_has_window)
    /\ preselect_has_window' = FALSE
    /\ last_event' = "CancelPreselect"
    /\ UNCHANGED <<anim_entry, anim_in_progress, pending_cancel, cancel_in_flight,
                   cancel_did_init, slot_gen1_landing, slot_gen2_active,
                   stackbar_temp_disabled, monocle_active, maximized_active,
                   sibling_hidden, rule_enforced>>

\* --- Monocle -> Maximize -> Unmaximize Sibling Visibility ---
ToggleMonocleOn ==
    /\ ~monocle_active /\ ~maximized_active
    /\ monocle_active' = TRUE
    /\ sibling_hidden' = TRUE
    /\ last_event' = "ToggleMonocleOn"
    /\ UNCHANGED <<anim_entry, anim_in_progress, pending_cancel, cancel_in_flight,
                   cancel_did_init, slot_gen1_landing, slot_gen2_active,
                   stackbar_temp_disabled, preselect_present, preselect_has_window,
                   w_live_lost, maximized_active, rule_enforced>>

MaximizeFromMonocle ==
    /\ monocle_active /\ ~maximized_active
    /\ monocle_active' = FALSE
    /\ maximized_active' = TRUE
    /\ sibling_hidden' = IF RestoreSiblingsOnMax THEN FALSE ELSE sibling_hidden
    /\ last_event' = "MaximizeFromMonocle"
    /\ UNCHANGED <<anim_entry, anim_in_progress, pending_cancel, cancel_in_flight,
                   cancel_did_init, slot_gen1_landing, slot_gen2_active,
                   stackbar_temp_disabled, preselect_present, preselect_has_window,
                   w_live_lost, rule_enforced>>

UnmaximizeWindow ==
    /\ maximized_active
    /\ maximized_active' = FALSE
    /\ last_event' = "UnmaximizeWindow"
    /\ UNCHANGED <<anim_entry, anim_in_progress, pending_cancel, cancel_in_flight,
                   cancel_did_init, slot_gen1_landing, slot_gen2_active,
                   stackbar_temp_disabled, preselect_present, preselect_has_window,
                   w_live_lost, monocle_active, sibling_hidden, rule_enforced>>

\* --- enforce_workspace_rules duplicate rule match ---
EnforceDuplicateWorkspaceRules ==
    /\ ~rule_enforced
    /\ rule_enforced' = TRUE
    /\ w_live_lost' = IF DeduplicateRuleMoves THEN w_live_lost ELSE TRUE
    /\ last_event' = "EnforceDuplicateWorkspaceRules"
    /\ UNCHANGED <<anim_entry, anim_in_progress, pending_cancel, cancel_in_flight,
                   cancel_did_init, slot_gen1_landing, slot_gen2_active,
                   stackbar_temp_disabled, preselect_present, preselect_has_window,
                   monocle_active, maximized_active, sibling_hidden>>

\* Clean reset once settled
ResetLifecycle ==
    /\ ~anim_entry /\ ~cancel_in_flight /\ ~slot_gen1_landing /\ ~slot_gen2_active
    /\ ~preselect_present /\ ~monocle_active /\ ~maximized_active /\ rule_enforced
    /\ Init

Next ==
    \/ StartCancel
    \/ WorkerEndAnim
    \/ FinishCancel
    \/ Gen2AcquireSlot
    \/ Gen1LandingDone
    \/ Gen2Finish
    \/ AppendWindowOnPreselect
    \/ CancelPreselect
    \/ ToggleMonocleOn
    \/ MaximizeFromMonocle
    \/ UnmaximizeWindow
    \/ EnforceDuplicateWorkspaceRules
    \/ ResetLifecycle

Spec ==
    Init /\ [][Next]_vars
         /\ WF_vars(WorkerEndAnim)
         /\ WF_vars(FinishCancel)
         /\ WF_vars(Gen1LandingDone)
         /\ WF_vars(Gen2Finish)
         /\ WF_vars(Next)

\* --- Safety Invariants ---

InvNoCancelUnderflow ==
    pending_cancel # 99

\* Once no animation is running and no cancel is in flight, no zombie key may remain
InvNoZombieAnimAfterCancel ==
    (~anim_in_progress /\ ~cancel_in_flight /\ ~slot_gen1_landing) => ~anim_entry

\* Gen 1 landing thread and Gen 2 active animation must never overlap on the same key
InvSingleActiveSlotPerKey ==
    ~(slot_gen1_landing /\ slot_gen2_active)

\* A PRESELECT placeholder container must never hold live managed windows
InvPreselectAlwaysEmpty ==
    ~preselect_has_window

\* Non-destroy operations must never lose a live managed window
InvNoSilentWindowLoss ==
    ~w_live_lost

\* When neither monocle nor maximize is active, sibling containers must not stay stranded hidden
InvNoStrandedHiddenAfterUnmaximize ==
    (~monocle_active /\ ~maximized_active) => ~sibling_hidden

\* --- Temporal Liveness ---

\* Under weak fairness, STACKBAR_TEMPORARILY_DISABLED is eventually cleared (not stuck forever)
LiveStackbarEventuallyRestored ==
    stackbar_temp_disabled ~> (~stackbar_temp_disabled)

====
