------------------------- MODULE FilePoolLanesTrace -------------------------
EXTENDS FilePoolLanes, Sequences

CONSTANTS
    Trace

VARIABLE traceIdx

traceVars == <<vars, traceIdx>>

MatchState(ev) ==
    /\ ("rescueLive" \in DOMAIN ev) => rescueLive' = ev.rescueLive
    /\ ("fdOwner" \in DOMAIN ev) => fdOwner' = ev.fdOwner
    /\ ("fdClosedCount" \in DOMAIN ev) => fdClosedCount' = ev.fdClosedCount

TraceInit ==
    /\ Init
    /\ traceIdx = 1

TraceStep ==
    /\ traceIdx <= Len(Trace)
    /\ LET ev == Trace[traceIdx]
       IN /\ CASE ev.action = "SubmitJob" -> SubmitJob(ev.job)
               [] ev.action = "WorkerPick" -> WorkerPick(ev.w, ev.job)
               [] ev.action = "WorkerFinish" -> WorkerFinish(ev.w)
               [] ev.action = "CancelJob" -> CancelJob(ev.job)
               [] ev.action = "QuiescePool" -> QuiescePool
               [] ev.action = "DeferCloseFd" -> DeferCloseFd
               [] OTHER -> FALSE
          /\ MatchState(ev)
    /\ traceIdx' = traceIdx + 1

TraceDone ==
    /\ traceIdx > Len(Trace)
    /\ UNCHANGED traceVars

TraceNext == TraceStep \/ TraceDone
TraceSpec == TraceInit /\ [][TraceNext]_traceVars /\ WF_traceVars(TraceStep)
TraceAccepted == <>(traceIdx > Len(Trace))

\* Valid trace: jPathA runs on wBase -> cancelled/detached -> wRescue spawns -> runs jSlot1 ->
\* quiesce times out -> DeferCloseFd defers -> both finish -> deferred fd closes once.
GoodTrace == <<
    [action |-> "SubmitJob", job |-> "jPathA"],
    [action |-> "WorkerPick", w |-> "wBase", job |-> "jPathA"],
    [action |-> "CancelJob", job |-> "jPathA", rescueLive |-> TRUE],
    [action |-> "SubmitJob", job |-> "jSlot1"],
    [action |-> "WorkerPick", w |-> "wRescue", job |-> "jSlot1"],
    [action |-> "QuiescePool"],
    [action |-> "DeferCloseFd", fdOwner |-> "Deferred", fdClosedCount |-> 0],
    [action |-> "WorkerFinish", w |-> "wRescue", fdOwner |-> "Deferred"],
    [action |-> "WorkerFinish", w |-> "wBase", fdOwner |-> "Closed", fdClosedCount |-> 1]
>>

\* Invalid trace: claims wRescue picks jSlot2 while wBase is still running jSlot1.
BadTraceConcurrentSlot == <<
    [action |-> "SubmitJob", job |-> "jSlot1"],
    [action |-> "SubmitJob", job |-> "jSlot2"],
    [action |-> "WorkerPick", w |-> "wBase", job |-> "jSlot1"],
    [action |-> "CancelJob", job |-> "jSlot1", rescueLive |-> TRUE],
    [action |-> "WorkerPick", w |-> "wRescue", job |-> "jSlot2"]
>>

=============================================================================
