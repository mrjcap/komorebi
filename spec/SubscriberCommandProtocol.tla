---- MODULE SubscriberCommandProtocol ----
EXTENDS Naturals, Sequences, FiniteSets

(*
 * Formal model of Komorebi UDS command/query framing, paused batch handling,
 * subscriber socket/option coherence, live-socket filesystem TOCTOU,
 * subscriber write failure isolation, and Windows broken-pipe eviction.
 *
 * Distinct identity dimensions separated:
 *   - Subscriber name (Sub1, Sub2) vs. socket listener incarnation generation (1..2)
 *   - Registry presence (sock_reg) vs. per-socket filter options (sock_opts) vs. filesystem inode (fs_gen)
 *   - Named pipe health (Alive, Err109_BrokenPipe, Err232_NoData, Err233_NotConnected)
 *   - Batch command queue on a UDS connection vs. WM paused state
 *   - Query outcome framing (Pending, OkPayload, ErrFramed, SilentEmpty)
 *
 * Guard CONSTANTs (FALSE = baseline 410f6775 bugs; TRUE = revised implementation):
 *   IsolateWriteErrors    : isolate per-subscriber write_all errors instead of aborting via `?`
 *   CleanOptionsOnChange  : clear SUBSCRIPTION_SOCKET_OPTIONS on Remove/Stale/Add(unfiltered)
 *   EvictAllBrokenPipes   : evict Windows error codes 109 and 233 in addition to 2 and 232
 *   SafeSocketCleanup     : do not unlink a newly bound live socket file after stale connect failure
 *   ContinueBatchOnUnpause: process remaining batch commands after TogglePause unpauses WM
 *   FailStopQueryReply    : frame errors explicitly instead of closing stream with 0 bytes (Ok(""))
 *)

CONSTANTS
    IsolateWriteErrors,
    CleanOptionsOnChange,
    EvictAllBrokenPipes,
    SafeSocketCleanup,
    ContinueBatchOnUnpause,
    FailStopQueryReply

Subs == {1, 2}

VARIABLES
    sock_reg,         \* [Subs -> BOOLEAN] registered in SUBSCRIPTION_SOCKETS
    sock_opts,        \* [Subs -> {"None", "Unfiltered", "Filtered"}] in SUBSCRIPTION_SOCKET_OPTIONS
    fs_gen,           \* [Subs -> 0..2] 0 = absent, 1..2 = live bound listener generation on disk
    sub1_live_gen,    \* 0..2: generation actually owned and listening in Sub 1's process
    sub_write_fail,   \* BOOLEAN: Sub 1 accepts then resets write_all
    pipe_state,       \* "None" | "Alive" | "Err109" | "Err232" | "Err233"
    notifier_pc,      \* "Idle" | "StaleConnectFailed"
    wm_paused,        \* BOOLEAN
    batch_rem,        \* 0..2 commands left in UDS batch [TogglePause, FocusWs]
    query_outcome,    \* "None" | "OkPayload" | "ErrFramed" | "SilentEmpty"
    sub2_delivered,   \* BOOLEAN: Sub 2 received the last broadcast
    last_event

vars == <<
    sock_reg, sock_opts, fs_gen, sub1_live_gen, sub_write_fail, pipe_state,
    notifier_pc, wm_paused, batch_rem, query_outcome, sub2_delivered, last_event
>>

Init ==
    /\ sock_reg = [s \in Subs |-> TRUE]
    /\ sock_opts = [s \in Subs |-> IF s = 1 THEN "Filtered" ELSE "Unfiltered"]
    /\ fs_gen = [s \in Subs |-> 1]
    /\ sub1_live_gen = 1
    /\ sub_write_fail = FALSE
    /\ pipe_state = "Alive"
    /\ notifier_pc = "Idle"
    /\ wm_paused = TRUE
    /\ batch_rem = 2
    /\ query_outcome = "None"
    /\ sub2_delivered = FALSE
    /\ last_event = "Init"

\* Subscriber 1 restarts: removes old socket file before rebinding gen 2
Sub1RemoveOldFile ==
    /\ notifier_pc = "Idle"
    /\ sub1_live_gen = 1
    /\ fs_gen[1] = 1
    /\ fs_gen' = [fs_gen EXCEPT ![1] = 0]
    /\ sub1_live_gen' = 0
    /\ last_event' = "Sub1RemoveOldFile"
    /\ UNCHANGED <<sock_reg, sock_opts, sub_write_fail, pipe_state,
                   notifier_pc, wm_paused, batch_rem, query_outcome, sub2_delivered>>

Sub1BindNewGen ==
    /\ sub1_live_gen = 0
    /\ fs_gen[1] = 0
    /\ fs_gen' = [fs_gen EXCEPT ![1] = 2]
    /\ sub1_live_gen' = 2
    /\ last_event' = "Sub1BindNewGen"
    /\ UNCHANGED <<sock_reg, sock_opts, sub_write_fail, pipe_state,
                   notifier_pc, wm_paused, batch_rem, query_outcome, sub2_delivered>>

\* Unsubscribe socket 1 via RemoveSubscriberSocket
RemoveSub1 ==
    /\ notifier_pc = "Idle"
    /\ sock_reg[1]
    /\ sock_reg' = [sock_reg EXCEPT ![1] = FALSE]
    /\ sock_opts' = IF CleanOptionsOnChange
                    THEN [sock_opts EXCEPT ![1] = "None"]
                    ELSE sock_opts
    /\ last_event' = "RemoveSub1"
    /\ UNCHANGED <<fs_gen, sub1_live_gen, sub_write_fail, pipe_state, notifier_pc,
                   wm_paused, batch_rem, query_outcome, sub2_delivered>>

\* Re-register socket 1 as UNFILTERED via AddSubscriberSocket
ReAddSub1Unfiltered ==
    /\ notifier_pc = "Idle"
    /\ ~sock_reg[1]
    /\ fs_gen[1] > 0
    /\ sock_reg' = [sock_reg EXCEPT ![1] = TRUE]
    /\ sock_opts' = IF CleanOptionsOnChange
                    THEN [sock_opts EXCEPT ![1] = "Unfiltered"]
                    ELSE IF sock_opts[1] = "None"
                         THEN [sock_opts EXCEPT ![1] = "Unfiltered"]
                         ELSE sock_opts
    /\ last_event' = "ReAddSub1Unfiltered"
    /\ UNCHANGED <<fs_gen, sub1_live_gen, sub_write_fail, pipe_state, notifier_pc,
                   wm_paused, batch_rem, query_outcome, sub2_delivered>>

\* Notifier attempts to connect to Sub 1 when its socket file is momentarily absent
NotifierObserveMissingSub1 ==
    /\ notifier_pc = "Idle"
    /\ sock_reg[1]
    /\ fs_gen[1] = 0
    /\ notifier_pc' = "StaleConnectFailed"
    /\ last_event' = "NotifierObserveMissingSub1"
    /\ UNCHANGED <<sock_reg, sock_opts, fs_gen, sub1_live_gen, sub_write_fail, pipe_state,
                   wm_paused, batch_rem, query_outcome, sub2_delivered>>

\* Notifier cleans up stale Sub 1 (may race with Sub1BindNewGen!)
NotifierPruneStaleSub1 ==
    /\ notifier_pc = "StaleConnectFailed"
    /\ sock_reg' = [sock_reg EXCEPT ![1] = FALSE]
    /\ sock_opts' = IF CleanOptionsOnChange
                    THEN [sock_opts EXCEPT ![1] = "None"]
                    ELSE sock_opts
    /\ fs_gen' = IF SafeSocketCleanup
                 THEN fs_gen
                 ELSE [fs_gen EXCEPT ![1] = 0]
    /\ notifier_pc' = "Idle"
    /\ last_event' = "NotifierPruneStaleSub1"
    /\ UNCHANGED <<sub1_live_gen, sub_write_fail, pipe_state,
                   wm_paused, batch_rem, query_outcome, sub2_delivered>>

\* Sub 1 fails on write_all (ECONNRESET) during broadcast
TriggerSub1WriteReset ==
    /\ notifier_pc = "Idle"
    /\ sock_reg[1] /\ fs_gen[1] > 0
    /\ ~sub_write_fail
    /\ sub_write_fail' = TRUE
    /\ last_event' = "TriggerSub1WriteReset"
    /\ UNCHANGED <<sock_reg, sock_opts, fs_gen, sub1_live_gen, pipe_state, notifier_pc,
                   wm_paused, batch_rem, query_outcome, sub2_delivered>>

\* Named pipe transitions to broken-pipe Windows error (109, 232, or 233)
PipeBreak(err) ==
    /\ notifier_pc = "Idle"
    /\ pipe_state = "Alive"
    /\ err \in {"Err109", "Err232", "Err233"}
    /\ pipe_state' = err
    /\ last_event' = "PipeBreak"
    /\ UNCHANGED <<sock_reg, sock_opts, fs_gen, sub1_live_gen, sub_write_fail, notifier_pc,
                   wm_paused, batch_rem, query_outcome, sub2_delivered>>

\* Broadcast notification to all registered sockets and pipes
NotifyBroadcast ==
    /\ notifier_pc = "Idle"
    /\ (sock_reg[1] \/ sock_reg[2] \/ pipe_state # "None")
    /\ IF sock_reg[1] /\ fs_gen[1] > 0 /\ sub_write_fail /\ ~IsolateWriteErrors THEN
         /\ sub2_delivered' = FALSE
         /\ last_event' = "NotifyAbortedOnSub1"
         /\ UNCHANGED <<sock_reg, sock_opts, fs_gen, sub1_live_gen, sub_write_fail, pipe_state,
                        notifier_pc, wm_paused, batch_rem, query_outcome>>
       ELSE
         LET evict_sub1 == sock_reg[1] /\ fs_gen[1] > 0 /\ sub_write_fail
             evict_pipe ==
               IF EvictAllBrokenPipes
               THEN pipe_state \in {"Err109", "Err232", "Err233"}
               ELSE pipe_state = "Err232"
         IN
           /\ sock_reg' = IF evict_sub1 THEN [sock_reg EXCEPT ![1] = FALSE] ELSE sock_reg
           /\ sock_opts' = IF evict_sub1 /\ CleanOptionsOnChange
                           THEN [sock_opts EXCEPT ![1] = "None"] ELSE sock_opts
           /\ sub_write_fail' = IF evict_sub1 THEN FALSE ELSE sub_write_fail
           /\ sub2_delivered' = (sock_reg[2] /\ fs_gen[2] > 0)
           /\ pipe_state' = IF evict_pipe THEN "None" ELSE pipe_state
           /\ last_event' = "NotifyDelivered"
           /\ UNCHANGED <<fs_gen, sub1_live_gen, notifier_pc,
                          wm_paused, batch_rem, query_outcome>>

\* UDS batch execution: line 1 = TogglePause, line 2 = FocusWorkspace
ProcessBatchStep1TogglePause ==
    /\ notifier_pc = "Idle"
    /\ wm_paused
    /\ batch_rem = 2
    /\ wm_paused' = FALSE
    /\ batch_rem' = IF ContinueBatchOnUnpause THEN 1 ELSE 0
    /\ last_event' = "BatchStep1TogglePause"
    /\ UNCHANGED <<sock_reg, sock_opts, fs_gen, sub1_live_gen, sub_write_fail, pipe_state,
                   notifier_pc, query_outcome, sub2_delivered>>

ProcessBatchStep2Focus ==
    /\ notifier_pc = "Idle"
    /\ ~wm_paused
    /\ batch_rem = 1
    /\ batch_rem' = 0
    /\ last_event' = "BatchStep2Focus"
    /\ UNCHANGED <<sock_reg, sock_opts, fs_gen, sub1_live_gen, sub_write_fail, pipe_state,
                   notifier_pc, wm_paused, query_outcome, sub2_delivered>>

\* Client executes a query while paused or on an empty workspace (error path)
QueryOnErrorPath ==
    /\ notifier_pc = "Idle"
    /\ query_outcome = "None"
    /\ query_outcome' = IF FailStopQueryReply THEN "ErrFramed" ELSE "SilentEmpty"
    /\ last_event' = "QueryOnErrorPath"
    /\ UNCHANGED <<sock_reg, sock_opts, fs_gen, sub1_live_gen, sub_write_fail, pipe_state,
                   notifier_pc, wm_paused, batch_rem, sub2_delivered>>

Next ==
    \/ Sub1RemoveOldFile
    \/ Sub1BindNewGen
    \/ RemoveSub1
    \/ ReAddSub1Unfiltered
    \/ NotifierObserveMissingSub1
    \/ NotifierPruneStaleSub1
    \/ TriggerSub1WriteReset
    \/ \E e \in {"Err109", "Err232", "Err233"} : PipeBreak(e)
    \/ NotifyBroadcast
    \/ ProcessBatchStep1TogglePause
    \/ ProcessBatchStep2Focus
    \/ QueryOnErrorPath

Spec ==
    Init /\ [][Next]_vars /\ WF_vars(NotifyBroadcast) /\ WF_vars(NotifierPruneStaleSub1) /\ WF_vars(Next)

\* --- Safety Invariants ---

\* Removing or re-registering Sub 1 without options must never resurrect stale Filtered option
InvOptionsRegistryCoherence ==
    /\ (~sock_reg[1] => sock_opts[1] = "None")
    /\ (last_event = "ReAddSub1Unfiltered" => sock_opts[1] = "Unfiltered")

\* Notifier pruning a stale socket must never unlink a live newly-bound socket file
InvNoLiveSocketUnlink ==
    (sub1_live_gen = 2) => (fs_gen[1] = 2)

\* A write failure on Sub 1 must not abort delivery to healthy Sub 2
InvSubscriberFailureIsolation ==
    (last_event = "NotifyAbortedOnSub1") => FALSE

\* Unpausing on line 1 of a 2-command batch must leave line 2 pending, never dropped
InvBatchProgressAfterUnpause ==
    (last_event = "BatchStep1TogglePause") => (batch_rem = 1)

\* Failed/skipped queries must never produce a silent empty Ok("") reply
InvNoSilentEmptyQuerySuccess ==
    query_outcome # "SilentEmpty"

\* --- Temporal Liveness ---

\* Every broken named pipe (109, 232, 233) is eventually evicted from SUBSCRIPTION_PIPES
LiveDeadPipeEventuallyEvicted ==
    (pipe_state \in {"Err109", "Err232", "Err233"}) ~> (pipe_state = "None")

====
