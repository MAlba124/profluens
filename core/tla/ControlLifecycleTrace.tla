------------------------ MODULE ControlLifecycleTrace ------------------------
EXTENDS ControlLifecycle

CONSTANTS
    Trace

VARIABLE traceIdx

traceVars == <<vars, traceIdx>>

MatchState(ev) ==
    /\ ("runState" \in DOMAIN ev) => runState' = ev.runState
    /\ ("stopped" \in DOMAIN ev) => stopped' = ev.stopped
    /\ ("finished" \in DOMAIN ev) => finished' = ev.finished
    /\ ("heldSeek" \in DOMAIN ev) => heldSeek' = ev.heldSeek
    /\ ("seekGen" \in DOMAIN ev) => seekGen' = ev.seekGen

TraceInit ==
    /\ Init
    /\ traceIdx = 1

TraceStep ==
    /\ traceIdx <= Len(Trace)
    /\ LET ev == Trace[traceIdx]
       IN /\ CASE ev.action = "EnterRun" -> EnterRun
               [] ev.action = "AppStop" -> AppStop
               [] ev.action = "AppSeek" -> AppSeek
               [] ev.action = "PublishIndex" -> PublishIndex
               [] ev.action = "ResolveHeld" -> ResolveHeld
               [] ev.action = "AppPause" -> AppPause
               [] ev.action = "GroupApply" -> GroupApply(ev.grp)
               [] ev.action = "GroupEnd" -> GroupEnd(ev.grp)
               [] ev.action = "TryFinish" -> TryFinish
               [] OTHER -> FALSE
          /\ MatchState(ev)
    /\ traceIdx' = traceIdx + 1

TraceDone ==
    /\ traceIdx > Len(Trace)
    /\ UNCHANGED traceVars

TraceNext == TraceStep \/ TraceDone
TraceSpec == TraceInit /\ [][TraceNext]_traceVars /\ WF_traceVars(TraceStep)
TraceAccepted == <>(traceIdx > Len(Trace))

\* Valid trace: deferred seek held while log fills with Pause -> index lands -> log drains -> held seek commits -> finish.
GoodTrace == <<
    [action |-> "EnterRun", runState |-> "Running", stopped |-> FALSE],
    [action |-> "AppSeek", heldSeek |-> TRUE],
    [action |-> "AppPause"],
    [action |-> "PublishIndex"],
    [action |-> "ResolveHeld", heldSeek |-> TRUE],
    [action |-> "GroupApply", grp |-> "g1"],
    [action |-> "GroupApply", grp |-> "g2"],
    [action |-> "ResolveHeld", heldSeek |-> FALSE, seekGen |-> 1],
    [action |-> "GroupApply", grp |-> "g1"],
    [action |-> "GroupApply", grp |-> "g2"],
    [action |-> "GroupEnd", grp |-> "g1"],
    [action |-> "GroupEnd", grp |-> "g2"],
    [action |-> "TryFinish", finished |-> TRUE]
>>

\* Invalid trace: claims EnterRun starts unstopped after an early AppStop.
BadTraceMissedEarlyStop == <<
    [action |-> "AppStop"],
    [action |-> "EnterRun", runState |-> "Running", stopped |-> FALSE]
>>

=============================================================================
