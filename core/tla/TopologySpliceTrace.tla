------------------------- MODULE TopologySpliceTrace -------------------------
EXTENDS TopologySplice

CONSTANTS
    Trace

VARIABLE traceIdx

traceVars == <<vars, traceIdx>>

MatchState(ev) ==
    /\ ("busy" \in DOMAIN ev) => busy' = ev.busy
    /\ ("busChanged" \in DOMAIN ev) => busChanged' = ev.busChanged
    /\ ("busFailed" \in DOMAIN ev) => busFailed' = ev.busFailed
    /\ ("finished" \in DOMAIN ev) => finished' = ev.finished
    /\ ("aborted" \in DOMAIN ev) => aborted' = ev.aborted

TraceInit ==
    /\ Init
    /\ traceIdx = 1

TraceStep ==
    /\ traceIdx <= Len(Trace)
    /\ LET ev == Trace[traceIdx]
       IN /\ CASE ev.action = "StageChange" -> StageChange
               [] ev.action = "PostOutbox" -> PostOutbox
               [] ev.action = "AdvanceIdle" -> AdvanceIdle
               [] ev.action = "FlyFail" -> FlyFail
               [] ev.action = "FlyMarkSpliced" -> FlyMarkSpliced
               [] ev.action = "FlyFinishSplice" -> FlyFinishSplice
               [] ev.action = "JoinStart" -> JoinStart
               [] ev.action = "JoinPreroll" -> JoinPreroll
               [] ev.action = "JoinFailBeginPreSplice" -> JoinFailBeginPreSplice
               [] ev.action = "JoinFailFinishPreSplice" -> JoinFailFinishPreSplice
               [] ev.action = "JoinFailPostSplice" -> JoinFailPostSplice
               [] ev.action = "CancelChange" -> CancelChange
               [] ev.action = "AppStop" -> AppStop
               [] ev.action = "GroupApply" -> GroupApply(ev.grp)
               [] ev.action = "GroupEnd" -> GroupEnd(ev.grp)
               [] ev.action = "RunGroupRetire" -> RunGroupRetire(ev.grp)
               [] ev.action = "TryFinish" -> TryFinish
               [] ev.action = "RunOver" -> RunOver
               [] OTHER -> FALSE
          /\ MatchState(ev)
    /\ traceIdx' = traceIdx + 1

TraceDone ==
    /\ traceIdx > Len(Trace)
    /\ UNCHANGED traceVars

TraceNext == TraceStep \/ TraceDone
TraceSpec == TraceInit /\ [][TraceNext]_traceVars /\ WF_traceVars(TraceStep)
TraceAccepted == <>(traceIdx > Len(Trace))

\* Valid rollback trace: stage -> attach -> cancel before splice -> rollback -> finish.
GoodTrace == <<
    [action |-> "StageChange", busy |-> TRUE],
    [action |-> "PostOutbox"],
    [action |-> "GroupApply", grp |-> "gRunA"],
    [action |-> "GroupApply", grp |-> "gRunB"],
    [action |-> "GroupApply", grp |-> "gJoin"],
    [action |-> "CancelChange"],
    [action |-> "FlyFail", busFailed |-> 1],
    [action |-> "PostOutbox"],
    [action |-> "GroupApply", grp |-> "gRunA"],
    [action |-> "GroupApply", grp |-> "gRunB"],
    [action |-> "GroupApply", grp |-> "gJoin"],
    [action |-> "AdvanceIdle", busy |-> FALSE],
    [action |-> "JoinStart"],
    [action |-> "GroupEnd", grp |-> "gRunA"],
    [action |-> "GroupEnd", grp |-> "gRunB"],
    [action |-> "GroupEnd", grp |-> "gJoin"],
    [action |-> "TryFinish", finished |-> TRUE]
>>

\* Invalid trace: tries to finish while change is still busy.
BadTraceFinishWhileBusy == <<
    [action |-> "StageChange", busy |-> TRUE],
    [action |-> "GroupEnd", grp |-> "gRunA"],
    [action |-> "GroupEnd", grp |-> "gRunB"],
    [action |-> "JoinStart"],
    [action |-> "GroupEnd", grp |-> "gJoin"],
    [action |-> "TryFinish", finished |-> TRUE]
>>

=============================================================================
