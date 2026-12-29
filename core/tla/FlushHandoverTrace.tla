------------------------- MODULE FlushHandoverTrace -------------------------
EXTENDS FlushHandover

CONSTANTS
    Trace

VARIABLE traceIdx

traceVars == <<vars, traceIdx>>

MatchState(ev) ==
    /\ ("queued" \in DOMAIN ev) => Len(sink'.chain["Main"]) = ev.queued
    /\ ("takes" \in DOMAIN ev) => sink'.chain["Main"][1].src = ev.takes
    /\ ("input" \in DOMAIN ev) => Rows(sink'.input["Main"]) = ev.input
    /\ ("told" \in DOMAIN ev) => told'["Main"] = ev.told
    /\ ("parked" \in DOMAIN ev) => parked' = ev.parked
    /\ ("phase" \in DOMAIN ev) => sink'.phase = ev.phase
    /\ ("finished" \in DOMAIN ev) => finished' = ev.finished

TraceInit ==
    /\ Init
    /\ traceIdx = 1

TraceStep ==
    /\ traceIdx <= Len(Trace)
    /\ LET ev == Trace[traceIdx]
       IN /\ CASE ev.action = "EmitFlush" -> EmitFlush(ev.from)
               [] ev.action = "Commit" -> Commit(ev.leave)
               [] ev.action = "Post" -> Post
               [] ev.action = "ProducerApply" -> ProducerApply(ev.src)
               [] ev.action = "ProducerRow" -> ProducerRow(ev.src)
               [] ev.action = "ProducerEnd" -> ProducerEnd(ev.src)
               [] ev.action = "PushStaged" -> PushStaged(ev.src)
               [] ev.action = "ProducerExit" -> ProducerExit(ev.src)
               [] ev.action = "SinkTop" -> SinkTop
               [] ev.action = "SinkPop" -> SinkPop("Main")
               [] ev.action = "SinkRun" -> SinkRun
               [] ev.action = "Finish" -> Finish
               [] OTHER -> FALSE
          /\ MatchState(ev)
    /\ traceIdx' = traceIdx + 1

TraceDone ==
    /\ traceIdx > Len(Trace)
    /\ UNCHANGED traceVars

TraceNext == TraceStep \/ TraceDone
TraceSpec == TraceInit /\ [][TraceNext]_traceVars /\ WF_traceVars(TraceStep)
TraceAccepted == <>(traceIdx > Len(Trace))

\* The consumer alone is flushed between a commit and its splice. The old producer leaves with its
\* end staged behind a full ring, and the new one's row from before the flush is taken.
Handover == <<
    [action |-> "ProducerRow", src |-> 1],
    [action |-> "Commit", leave |-> "Drain"],
    [action |-> "ProducerRow", src |-> 2],
    [action |-> "EmitFlush", from |-> SINK],
    [action |-> "Post"],
    [action |-> "ProducerApply", src |-> 1],
    [action |-> "ProducerEnd", src |-> 1],
    [action |-> "SinkTop", queued |-> 2, takes |-> 1],
    [action |-> "SinkPop", input |-> 1],
    [action |-> "SinkRun", told |-> 1, parked |-> FALSE],
    [action |-> "PushStaged", src |-> 1],
    [action |-> "ProducerExit", src |-> 1],
    [action |-> "SinkTop", queued |-> 2],
    [action |-> "SinkPop", queued |-> 1, takes |-> 2]
>>

GoodTrace == Handover \o <<
    [action |-> "SinkPop", input |-> 1],
    [action |-> "SinkRun", told |-> 2, parked |-> FALSE],
    [action |-> "ProducerApply", src |-> 2],
    [action |-> "ProducerEnd", src |-> 2],
    [action |-> "SinkTop"],
    [action |-> "SinkPop"],
    [action |-> "SinkRun", phase |-> "Ended"],
    [action |-> "Finish", finished |-> TRUE]
>>

\* Drifted trace (old bug), the new producer's row is dropped by a flush that passed it by.
BadTraceQueuedRowDropped == Handover \o <<
    [action |-> "SinkPop", input |-> 0]
>>

=============================================================================
