------------------------- MODULE HandoverDrainTrace -------------------------
EXTENDS HandoverDrain

CONSTANTS
    Trace

VARIABLE traceIdx

traceVars == <<vars, traceIdx>>

MatchState(ev) ==
    /\ ("sinkOnNew" \in DOMAIN ev) => sinkOnNew' = ev.sinkOnNew
    /\ ("sinkParked" \in DOMAIN ev) => sinkParked' = ev.sinkParked
    /\ ("sinkPhase" \in DOMAIN ev) => sinkPhase' = ev.sinkPhase

TraceInit ==
    /\ Init
    /\ traceIdx = 1

TraceStep ==
    /\ traceIdx <= Len(Trace)
    /\ LET ev == Trace[traceIdx]
       IN /\ CASE ev.action = "EmitSeek" -> EmitSeek
               [] ev.action = "OldFinishAndClose" -> OldFinishAndClose
               [] ev.action = "OldCutClose" -> OldCutClose
               [] ev.action = "NewProduceAndEnd" -> NewProduceAndEnd
               [] ev.action = "NewReviveOnSeek" -> NewReviveOnSeek
               [] ev.action = "SinkPass" -> SinkPass
               [] ev.action = "SinkWake" -> SinkWake
               [] OTHER -> FALSE
          /\ MatchState(ev)
    /\ traceIdx' = traceIdx + 1

TraceDone ==
    /\ traceIdx > Len(Trace)
    /\ UNCHANGED traceVars

TraceNext == TraceStep \/ TraceDone
TraceSpec == TraceInit /\ [][TraceNext]_traceVars /\ WF_traceVars(TraceStep)
TraceAccepted == <>(traceIdx > Len(Trace))

\* Valid trace: Seek + stale EOS(0) on closed oldRing -> SinkPass drains stale, hands over to newRing without parking, then ends.
GoodTrace == <<
    [action |-> "EmitSeek"],
    [action |-> "OldFinishAndClose"],
    [action |-> "NewProduceAndEnd"],
    [action |-> "SinkPass", sinkOnNew |-> TRUE, sinkParked |-> 0],
    [action |-> "SinkPass", sinkOnNew |-> TRUE, sinkPhase |-> "Ended"]
>>

\* Drifted trace (old bug): SinkPass drains stale EOS(0) from closed oldRing and parks without handing over.
BadTraceParkedOnDeadRing == <<
    [action |-> "EmitSeek"],
    [action |-> "OldFinishAndClose"],
    [action |-> "NewProduceAndEnd"],
    [action |-> "SinkPass", sinkOnNew |-> FALSE, sinkParked |-> 4]
>>

=============================================================================
