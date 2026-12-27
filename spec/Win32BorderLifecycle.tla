---- MODULE Win32BorderLifecycle ----
EXTENDS Naturals

(*
 * Formal model of Komorebi's Win32 border window thread with NON-FIFO Win32 message queues
 * and heap-owned Arc<Border> vs. legacy stack-forged Box::from_raw(&raw mut border):
 *
 * Distinct Win32 queues (NOT FIFO relative to one another!):
 *   - async_show_pending : SetWindowPos(..., SWP_SHOWWINDOW | SWP_NOREDRAW | SWP_ASYNCWINDOWPOS)
 *   - post_inv_pending   : PostMessageW(hwnd, WM_INVALIDATE)
 *   - wm_paint_pending   : synthesized WM_PAINT only when InvalidateRect runs while ws_visible = TRUE
 *   - wm_close_pending   : PostMessageW(hwnd, WM_CLOSE)
 *
 * Ownership dimensions:
 *   - mgr_has_handle     : BorderManager holds BorderHandle (Arc clone #1) or forged Box
 *   - thr_alive          : Border WndProc thread is running (Arc clone #2 or stack frame)
 *   - gwlp_set           : GWLP_USERDATA holds pointer to Border
 *   - mem_alive          : backing Border allocation is valid (stack frame or heap Arc)
 *
 * Guard CONSTANTs:
 *   DeferInvalidateUntilVisible : store pending_invalidate when WM_INVALIDATE arrives before SWP_SHOWWINDOW,
 *                                 replaying InvalidateRect on WM_WINDOWPOSCHANGED / WM_SHOWWINDOW
 *   HeapArcOwnership            : heap-allocate Arc<Border> + BorderHandle Drop instead of stack Box::from_raw
 *)

CONSTANTS
    DeferInvalidateUntilVisible,
    HeapArcOwnership

VARIABLES
    phase,               \* "Created" | "Active" | "Closing" | "Freed"
    ws_visible,          \* BOOLEAN: Win32 WS_VISIBLE flag
    async_show_pending,  \* BOOLEAN: queued SWP_ASYNCWINDOWPOS | SWP_SHOWWINDOW | SWP_NOREDRAW
    post_inv_pending,    \* BOOLEAN: queued PostMessageW(WM_INVALIDATE)
    pending_invalidate,  \* BOOLEAN: Border::pending_invalidate deferred flag
    wm_paint_pending,    \* BOOLEAN: Win32 dirty region ready for WM_PAINT
    painted,             \* BOOLEAN: rounded_rect.rect.right > 0.0
    wm_close_pending,    \* BOOLEAN: queued WM_CLOSE
    is_destroying,       \* BOOLEAN: Border::is_destroying atomic
    gwlp_set,            \* BOOLEAN: GWLP_USERDATA non-null
    mgr_has_handle,      \* BOOLEAN: manager holds BorderHandle / Box
    thr_alive,           \* BOOLEAN: border window thread still running
    mem_alive,           \* BOOLEAN: memory backing Border is still valid
    uaf_detected,        \* BOOLEAN: WndProc dereferenced freed memory
    stack_free_detected, \* BOOLEAN: Box::drop attempted heap-free on stack pointer
    last_event

vars == <<
    phase, ws_visible, async_show_pending, post_inv_pending, pending_invalidate,
    wm_paint_pending, painted, wm_close_pending, is_destroying, gwlp_set,
    mgr_has_handle, thr_alive, mem_alive, uaf_detected, stack_free_detected, last_event
>>

Init ==
    /\ phase = "Created"
    /\ ws_visible = FALSE
    /\ async_show_pending = FALSE
    /\ post_inv_pending = FALSE
    /\ pending_invalidate = FALSE
    /\ wm_paint_pending = FALSE
    /\ painted = FALSE
    /\ wm_close_pending = FALSE
    /\ is_destroying = FALSE
    /\ gwlp_set = TRUE
    /\ mgr_has_handle = TRUE
    /\ thr_alive = TRUE
    /\ mem_alive = TRUE
    /\ uaf_detected = FALSE
    /\ stack_free_detected = FALSE
    /\ last_event = "CreateBorder"

\* Manager calls set_position (SWP_SHOWWINDOW | SWP_NOREDRAW | SWP_ASYNCWINDOWPOS) + invalidate (PostMessageW)
ManagerShowAndInvalidate ==
    /\ phase = "Created"
    /\ mgr_has_handle
    /\ ~is_destroying
    /\ phase' = "Active"
    /\ async_show_pending' = TRUE
    /\ post_inv_pending' = TRUE
    /\ last_event' = "ManagerShowAndInvalidate"
    /\ UNCHANGED <<ws_visible, pending_invalidate, wm_paint_pending, painted, wm_close_pending,
                   is_destroying, gwlp_set, mgr_has_handle, thr_alive, mem_alive,
                   uaf_detected, stack_free_detected>>

\* NON-FIFO: PostMessageW(WM_INVALIDATE) can run BEFORE or AFTER async_show_pending!
DispatchWmInvalidate ==
    /\ thr_alive
    /\ post_inv_pending
    /\ post_inv_pending' = FALSE
    /\ IF ~mem_alive THEN
         /\ uaf_detected' = TRUE
         /\ last_event' = "WmInvalidateUaf"
         /\ UNCHANGED <<phase, ws_visible, async_show_pending, pending_invalidate, wm_paint_pending,
                        painted, wm_close_pending, is_destroying, gwlp_set, mgr_has_handle,
                        thr_alive, mem_alive, stack_free_detected>>
       ELSE IF ws_visible THEN
         /\ pending_invalidate' = FALSE
         /\ wm_paint_pending' = TRUE
         /\ last_event' = "WmInvalidateVisible"
         /\ UNCHANGED <<phase, ws_visible, async_show_pending, painted, wm_close_pending,
                        is_destroying, gwlp_set, mgr_has_handle, thr_alive, mem_alive,
                        uaf_detected, stack_free_detected>>
       ELSE
         /\ pending_invalidate' = DeferInvalidateUntilVisible
         /\ last_event' = "WmInvalidateHidden"
         /\ UNCHANGED <<phase, ws_visible, async_show_pending, wm_paint_pending, painted,
                        wm_close_pending, is_destroying, gwlp_set, mgr_has_handle,
                        thr_alive, mem_alive, uaf_detected, stack_free_detected>>

\* Async SWP_SHOWWINDOW | SWP_NOREDRAW completes -> sets WS_VISIBLE and delivers WM_WINDOWPOSCHANGED
DispatchAsyncShow ==
    /\ thr_alive
    /\ async_show_pending
    /\ async_show_pending' = FALSE
    /\ ws_visible' = TRUE
    /\ IF ~mem_alive THEN
         /\ uaf_detected' = TRUE
         /\ last_event' = "AsyncShowUaf"
         /\ UNCHANGED <<phase, post_inv_pending, pending_invalidate, wm_paint_pending, painted,
                        wm_close_pending, is_destroying, gwlp_set, mgr_has_handle,
                        thr_alive, mem_alive, stack_free_detected>>
       ELSE IF pending_invalidate /\ ~is_destroying THEN
         /\ pending_invalidate' = FALSE
         /\ wm_paint_pending' = TRUE
         /\ last_event' = "AsyncShowReplaysInvalidate"
         /\ UNCHANGED <<phase, post_inv_pending, painted, wm_close_pending, is_destroying,
                        gwlp_set, mgr_has_handle, thr_alive, mem_alive,
                        uaf_detected, stack_free_detected>>
       ELSE
         /\ last_event' = "AsyncShowNoRedraw"
         /\ UNCHANGED <<phase, post_inv_pending, pending_invalidate, wm_paint_pending, painted,
                        wm_close_pending, is_destroying, gwlp_set, mgr_has_handle,
                        thr_alive, mem_alive, uaf_detected, stack_free_detected>>

\* Win32 delivers WM_PAINT when dirty region exists and window is visible
DispatchWmPaint ==
    /\ thr_alive
    /\ wm_paint_pending
    /\ ws_visible
    /\ wm_paint_pending' = FALSE
    /\ IF ~mem_alive THEN
         /\ uaf_detected' = TRUE
         /\ last_event' = "WmPaintUaf"
         /\ UNCHANGED <<phase, ws_visible, async_show_pending, post_inv_pending, pending_invalidate,
                        painted, wm_close_pending, is_destroying, gwlp_set, mgr_has_handle,
                        thr_alive, mem_alive, stack_free_detected>>
       ELSE IF is_destroying THEN
         /\ last_event' = "WmPaintSkippedDestroying"
         /\ UNCHANGED <<phase, ws_visible, async_show_pending, post_inv_pending, pending_invalidate,
                        painted, wm_close_pending, is_destroying, gwlp_set, mgr_has_handle,
                        thr_alive, mem_alive, uaf_detected, stack_free_detected>>
       ELSE
         /\ painted' = TRUE
         /\ last_event' = "WmPaintDone"
         /\ UNCHANGED <<phase, ws_visible, async_show_pending, post_inv_pending, pending_invalidate,
                        wm_close_pending, is_destroying, gwlp_set, mgr_has_handle,
                        thr_alive, mem_alive, uaf_detected, stack_free_detected>>

\* Manager drops handle (normal destroy OR error return / HashMap overwrite drop, even mid-flight!)
ManagerDropOrDestroy ==
    /\ phase = "Active"
    /\ mgr_has_handle
    /\ mgr_has_handle' = FALSE
    /\ phase' = "Closing"
    /\ IF HeapArcOwnership THEN
         /\ is_destroying' = TRUE
         /\ wm_close_pending' = TRUE
         /\ last_event' = "DropBorderHandle"
         /\ UNCHANGED <<ws_visible, async_show_pending, post_inv_pending, pending_invalidate,
                        wm_paint_pending, painted, gwlp_set, thr_alive, mem_alive,
                        uaf_detected, stack_free_detected>>
       ELSE
         \* Legacy forged Box::from_raw(&raw mut stack_var) dropped directly on error/overwrite -> UB!
         /\ stack_free_detected' = TRUE
         /\ mem_alive' = FALSE
         /\ is_destroying' = TRUE
         /\ wm_close_pending' = TRUE
         /\ last_event' = "LegacyStackBoxDropUB"
         /\ UNCHANGED <<ws_visible, async_show_pending, post_inv_pending, pending_invalidate,
                        wm_paint_pending, painted, gwlp_set, thr_alive, uaf_detected>>

\* Border thread receives WM_CLOSE -> WM_DESTROY -> WM_NCDESTROY -> PostQuitMessage -> exits & drops Arc
ThreadProcessCloseAndExit ==
    /\ thr_alive
    /\ wm_close_pending
    /\ wm_close_pending' = FALSE
    /\ gwlp_set' = FALSE
    /\ ws_visible' = FALSE
    /\ thr_alive' = FALSE
    /\ mem_alive' = IF HeapArcOwnership THEN mgr_has_handle ELSE FALSE
    /\ phase' = "Freed"
    /\ last_event' = "ThreadDestroyAndExit"
    /\ UNCHANGED <<async_show_pending, post_inv_pending, pending_invalidate, wm_paint_pending,
                   painted, is_destroying, mgr_has_handle, uaf_detected, stack_free_detected>>

\* Clean cyclic reset after full teardown (keeps deadlock checking active)
ResetToInitial ==
    /\ phase = "Freed"
    /\ ~thr_alive
    /\ ~mgr_has_handle
    /\ ~gwlp_set
    /\ ~mem_alive
    /\ phase' = "Created"
    /\ ws_visible' = FALSE
    /\ async_show_pending' = FALSE
    /\ post_inv_pending' = FALSE
    /\ pending_invalidate' = FALSE
    /\ wm_paint_pending' = FALSE
    /\ painted' = FALSE
    /\ wm_close_pending' = FALSE
    /\ is_destroying' = FALSE
    /\ gwlp_set' = TRUE
    /\ mgr_has_handle' = TRUE
    /\ thr_alive' = TRUE
    /\ mem_alive' = TRUE
    /\ uaf_detected' = FALSE
    /\ stack_free_detected' = FALSE
    /\ last_event' = "CreateBorder"

Next ==
    \/ ManagerShowAndInvalidate
    \/ DispatchWmInvalidate
    \/ DispatchAsyncShow
    \/ DispatchWmPaint
    \/ ManagerDropOrDestroy
    \/ ThreadProcessCloseAndExit
    \/ ResetToInitial

Spec ==
    /\ Init
    /\ [][Next]_vars
    /\ WF_vars(Next)
    /\ WF_vars(DispatchAsyncShow)
    /\ WF_vars(DispatchWmInvalidate)
    /\ WF_vars(DispatchWmPaint)
    /\ WF_vars(ThreadProcessCloseAndExit)

\* --- Safety Invariants ---

InvTypeOK ==
    /\ phase \in {"Created", "Active", "Closing", "Freed"}
    /\ (gwlp_set /\ thr_alive) => TRUE

\* WndProc must never dereference freed memory
InvNoUseAfterFree ==
    ~uaf_detected

\* Must never attempt heap-free on a stack pointer (legacy Box::from_raw UB)
InvNoStackBoxFreeUB ==
    ~stack_free_detected

\* Once both manager and thread are done, backing memory and GWLP_USERDATA must be cleanly released
InvNoLeakAfterTeardown ==
    (phase = "Freed") => (~mem_alive /\ ~gwlp_set /\ ~thr_alive /\ ~mgr_has_handle)

\* Once async show and invalidate have both finished on an active border, it MUST be painted or queued to paint
InvActiveShownBorderNotBlank ==
    (phase = "Active" /\ ~async_show_pending /\ ~post_inv_pending /\ ~wm_paint_pending /\ ws_visible)
        => painted

\* --- Temporal Liveness ---

\* Every shown active border must eventually paint unless torn down first
LiveShownBorderEventuallyPainted ==
    (phase = "Active" /\ ~is_destroying) ~> (painted \/ is_destroying)

\* Every closing border must eventually release thread, GWLP_USERDATA, and heap memory
LiveClosingBorderEventuallyFreed ==
    (phase = "Closing") ~> (phase = "Freed")

====
