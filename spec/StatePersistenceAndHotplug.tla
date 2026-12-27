---- MODULE StatePersistenceAndHotplug ----
EXTENDS Naturals, Sequences, FiniteSets

(*
 * Cross-subsystem composition model spanning 4 distinct state stores:
 *   1. StaticConfig on disk (komorebi.json: Display 1 -> rule at slot 1, Display 2 -> rule at slot 2)
 *   2. Live WindowManager (wm_monitors sequence + live_has_cfg[d] + live_rule_idx[d] + live_rule_cnt[d])
 *   3. Dumped restart state (komorebi.state.json where State::from strips workspace_config = FALSE)
 *   4. MonitorCache (monitor_reconciliator per-display cache: cache_has_cfg[d])
 *
 * Models the exact 3-module composition failure caught live on dual-monitor hotplug after quick restart:
 *   Postload -> DumpState -> ApplyState -> Disconnect(1) -> Reconnect(1) -> EnforceRules
 *
 * Guard CONSTANTs (FALSE = buggy behavior; TRUE = fixed implementation):
 *   PreserveConfigOnApplyState   : apply_state preserves workspace_config/globals/layout_defaults_cache
 *   InheritCacheConfigOnDisconnect : disconnect inherits cached workspace_config if live lacks one
 *   ReindexRulesOnReconnect      : reindex surviving monitor rules on preferred-index insertion
 *   DeduplicateRulesOnReconnect  : avoid pushing duplicate WorkspaceMatchingRule entries on reconnect
 *)

CONSTANTS
    PreserveConfigOnApplyState,
    InheritCacheConfigOnDisconnect,
    ReindexRulesOnReconnect,
    DeduplicateRulesOnReconnect

Displays == {1, 2}

VARIABLES
    wm_monitors,       \* Seq(Displays): currently managed monitors (Display 1 prefers slot 1)
    live_has_cfg,      \* [Displays -> BOOLEAN]: whether live Workspace.workspace_config is populated
    cache_has_cfg,     \* [Displays -> BOOLEAN]: whether monitor_cache[d] retains workspace_config
    dumped_valid,      \* BOOLEAN: whether komorebi.state.json snapshot exists on disk
    rule_idx,          \* [Displays -> 0..2]: monitor_index in WORKSPACE_MATCHING_RULES (0 = absent)
    rule_dup,          \* BOOLEAN: TRUE if duplicate matching rules accumulated in WORKSPACE_MATCHING_RULES
    chrome_mon,        \* Displays: physical display currently holding Chrome window (belongs on Display 2)
    last_event         \* Observable action label (also used for behavioral trace validation)

vars == <<
    wm_monitors, live_has_cfg, cache_has_cfg, dumped_valid,
    rule_idx, rule_dup, chrome_mon, last_event
>>

Range(s) == { s[i] : i \in 1..Len(s) }

IndexOf(s, d) ==
    IF d \in Range(s)
    THEN CHOOSE i \in 1..Len(s) : s[i] = d
    ELSE 0

RemoveDisplay(s, d) ==
    SelectSeq(s, LAMBDA x : x # d)

InsertWithPref(s, d) ==
    IF d \in Range(s) THEN s
    ELSE IF d = 1 THEN <<1>> \o s
    ELSE Append(s, d)

Init ==
    /\ wm_monitors = <<1, 2>>
    /\ live_has_cfg = [d \in Displays |-> TRUE]
    /\ cache_has_cfg = [d \in Displays |-> TRUE]
    /\ dumped_valid = FALSE
    /\ rule_idx = [d \in Displays |-> d]
    /\ rule_dup = FALSE
    /\ chrome_mon = 2
    /\ last_event = "Postload"

\* Write komorebi.state.json (State::from intentionally strips workspace_config)
DumpState ==
    /\ ~dumped_valid
    /\ wm_monitors = <<1, 2>>
    /\ dumped_valid' = TRUE
    /\ last_event' = "DumpState"
    /\ UNCHANGED <<wm_monitors, live_has_cfg, cache_has_cfg, rule_idx, rule_dup, chrome_mon>>

\* Quick restart: StaticConfig::postload ran, then apply_state applies stripped komorebi.state.json
ApplyState ==
    /\ dumped_valid
    /\ wm_monitors = <<1, 2>>
    /\ dumped_valid' = FALSE
    /\ live_has_cfg' = IF PreserveConfigOnApplyState
                       THEN live_has_cfg
                       ELSE [d \in Displays |-> FALSE]
    /\ last_event' = "ApplyState"
    /\ UNCHANGED <<wm_monitors, cache_has_cfg, rule_idx, rule_dup, chrome_mon>>

\* Live operator recovery: komorebic replace-configuration reloads static config from disk
ReloadStaticConfig ==
    /\ wm_monitors = <<1, 2>>
    /\ (live_has_cfg[1] = FALSE \/ live_has_cfg[2] = FALSE \/ rule_idx[1] # 1 \/ rule_idx[2] # 2 \/ rule_dup)
    /\ live_has_cfg' = [d \in Displays |-> TRUE]
    /\ cache_has_cfg' = [d \in Displays |-> TRUE]
    /\ rule_idx' = [d \in Displays |-> IndexOf(wm_monitors, d)]
    /\ rule_dup' = FALSE
    /\ chrome_mon' = 2
    /\ last_event' = "ReloadStaticConfig"
    /\ UNCHANGED <<wm_monitors, dumped_valid>>

\* Disconnect monitor d (at least 1 monitor remains connected)
Disconnect(d) ==
    /\ d \in Range(wm_monitors)
    /\ Len(wm_monitors) > 1
    /\ LET kept == RemoveDisplay(wm_monitors, d)
           new_cache_d == IF InheritCacheConfigOnDisconnect
                          THEN (live_has_cfg[d] \/ cache_has_cfg[d])
                          ELSE live_has_cfg[d]
           new_rule_idx == [x \in Displays |->
               IF x = d THEN 0
               ELSE IF rule_idx[x] = 0 THEN 0
               ELSE IndexOf(kept, x)]
       IN
         /\ wm_monitors' = kept
         /\ cache_has_cfg' = [cache_has_cfg EXCEPT ![d] = new_cache_d]
         /\ rule_idx' = new_rule_idx
         /\ chrome_mon' = IF chrome_mon = d THEN kept[1] ELSE chrome_mon
         /\ last_event' = IF d = 1 THEN "Disconnect1" ELSE "Disconnect2"
         /\ UNCHANGED <<live_has_cfg, dumped_valid, rule_dup>>

\* Reconnect monitor d at its preferred slot (Display 1 -> slot 1, Display 2 -> slot 2)
Reconnect(d) ==
    /\ d \notin Range(wm_monitors)
    /\ LET next_wm == InsertWithPref(wm_monitors, d)
           restored_has_cfg == cache_has_cfg[d]
           already_had_rule == (rule_idx[d] # 0)
           new_rule_idx == [x \in Displays |->
               IF x = d THEN (IF restored_has_cfg THEN IndexOf(next_wm, d) ELSE 0)
               ELSE IF rule_idx[x] = 0 THEN 0
               ELSE IF ReindexRulesOnReconnect THEN IndexOf(next_wm, x)
               ELSE rule_idx[x]]
       IN
         /\ wm_monitors' = next_wm
         /\ live_has_cfg' = [live_has_cfg EXCEPT ![d] = restored_has_cfg]
         /\ rule_idx' = new_rule_idx
         /\ rule_dup' = (rule_dup \/ (~DeduplicateRulesOnReconnect /\ already_had_rule /\ restored_has_cfg))
         /\ last_event' = IF d = 1 THEN "Reconnect1" ELSE "Reconnect2"
         /\ UNCHANGED <<cache_has_cfg, dumped_valid, chrome_mon>>

\* FocusChange / enforce_workspace_rules routes Chrome according to rule_idx[2]
EnforceRules ==
    /\ rule_idx[2] \in 1..Len(wm_monitors)
    /\ LET target_display == wm_monitors[rule_idx[2]]
       IN
         /\ chrome_mon # target_display
         /\ chrome_mon' = target_display
         /\ last_event' = "EnforceRules"
         /\ UNCHANGED <<wm_monitors, live_has_cfg, cache_has_cfg, dumped_valid, rule_idx, rule_dup>>

\* Clean cyclic reset when back to full topology (no artificial stuttering self-loops)
ResetToInitial ==
    /\ wm_monitors = <<1, 2>>
    /\ ~dumped_valid
    /\ chrome_mon = 2
    /\ last_event # "Postload"
    /\ wm_monitors' = <<1, 2>>
    /\ live_has_cfg' = [d \in Displays |-> TRUE]
    /\ cache_has_cfg' = [d \in Displays |-> TRUE]
    /\ dumped_valid' = FALSE
    /\ rule_idx' = [d \in Displays |-> d]
    /\ rule_dup' = FALSE
    /\ chrome_mon' = 2
    /\ last_event' = "Postload"

Next ==
    \/ DumpState
    \/ ApplyState
    \/ ReloadStaticConfig
    \/ \E d \in Displays : Disconnect(d)
    \/ \E d \in Displays : Reconnect(d)
    \/ EnforceRules
    \/ ResetToInitial

Spec ==
    /\ Init
    /\ [][Next]_vars
    /\ WF_vars(Next)
    /\ WF_vars(Reconnect(1))
    /\ WF_vars(Reconnect(2))
    /\ WF_vars(EnforceRules)

\* --- Safety Invariants ---

InvTypeOK ==
    /\ Len(wm_monitors) \in {1, 2}
    /\ \A d \in Displays : rule_idx[d] \in 0..2
    /\ chrome_mon \in Displays

\* Live managed workspaces must never lose their static workspace_config across restart/hotplug
InvLiveHasConfigWhenManaged ==
    \A d \in Range(wm_monitors) : live_has_cfg[d] = TRUE

\* Active workspace matching rules must point to each owner's current monitor index
InvRulesMatchPhysicalMonitor ==
    \A d \in Range(wm_monitors) : rule_idx[d] = IndexOf(wm_monitors, d)

\* Whenever Display 2 is connected and EnforceRules runs, Chrome must never be yanked onto Display 1
InvChromeNeverYankedToDisplay1 ==
    (2 \in Range(wm_monitors) /\ last_event = "EnforceRules") => (chrome_mon = 2)

\* Reconnect cycles must never accumulate duplicate rules
InvNoDuplicateRules ==
    ~rule_dup

\* --- Temporal Liveness ---

\* Under weak fairness, once both monitors are connected, Chrome eventually settles on Display 2
LiveChromeSettlesOnDisplay2 ==
    (wm_monitors = <<1, 2>> /\ chrome_mon # 2) ~> (chrome_mon = 2 \/ wm_monitors # <<1, 2>>)

====
