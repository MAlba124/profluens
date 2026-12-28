------------------------ MODULE BackpressureWakeTrace ------------------------
EXTENDS BackpressureWake

CONSTANTS
    Trace

VARIABLE traceIdx

traceVars == <<vars, traceIdx>>

MatchState(ev) ==
    /\ ("weaveGrowth" \in DOMAIN ev) => weaveGrowth' = ev.weaveGrowth
    /\ ("prodDone" \in DOMAIN ev) => prodDone' = ev.prodDone
    /\ ("lnk" \in DOMAIN ev /\ "consumed" \in DOMAIN ev) => consumed'[ev.lnk] = ev.consumed

TraceInit ==
    /\ Init
    /\ traceIdx = 1

TraceStep ==
    /\ traceIdx <= Len(Trace)
    /\ LET ev == Trace[traceIdx]
       IN /\ CASE ev.action = "TailSample" -> TailSample
               [] ev.action = "TailPushOrEnd" -> TailPushOrEnd
               [] ev.action = "TailRaiseRoom" -> TailRaiseRoom
               [] ev.action = "TailRecheck" -> TailRecheck
               [] ev.action = "TailPark" -> TailPark
               [] ev.action = "TailResume" -> TailResume
               [] ev.action = "ConsSample" -> ConsSample(ev.lnk)
               [] ev.action = "ConsPop" -> ConsPop(ev.lnk)
               [] ev.action = "ConsCheckRoom" -> ConsCheckRoom(ev.lnk)
               [] ev.action = "ConsEndOrPark" -> ConsEndOrPark(ev.lnk)
               [] ev.action = "ConsResume" -> ConsResume(ev.lnk)
               [] OTHER -> FALSE
          /\ MatchState(ev)
    /\ traceIdx' = traceIdx + 1

TraceDone ==
    /\ traceIdx > Len(Trace)
    /\ UNCHANGED traceVars

TraceNext == TraceStep \/ TraceDone
TraceSpec == TraceInit /\ [][TraceNext]_traceVars /\ WF_traceVars(TraceStep)
TraceAccepted == <>(traceIdx > Len(Trace))

\* Valid trace: A fills base limit 1 -> Weave grows to 2 -> B arrives -> A & B drain cleanly.
GoodTrace == <<
    [action |-> "TailSample"],
    [action |-> "TailPushOrEnd"],
    [action |-> "TailSample"],
    [action |-> "TailPushOrEnd", weaveGrowth |-> 1],
    [action |-> "TailSample"],
    [action |-> "TailPushOrEnd"],
    [action |-> "TailSample"],
    [action |-> "TailPushOrEnd"],
    [action |-> "ConsSample", lnk |-> "B"],
    [action |-> "ConsPop", lnk |-> "B", consumed |-> 1],
    [action |-> "ConsCheckRoom", lnk |-> "B"],
    [action |-> "ConsSample", lnk |-> "A"],
    [action |-> "ConsPop", lnk |-> "A", consumed |-> 1],
    [action |-> "ConsCheckRoom", lnk |-> "A"]
>>

\* Invalid trace: claims link A accepted 2nd item without growing Weave first.
BadTraceNoGrowth == <<
    [action |-> "TailSample"],
    [action |-> "TailPushOrEnd"],
    [action |-> "TailSample"],
    [action |-> "TailPushOrEnd", weaveGrowth |-> 0],
    [action |-> "ConsSample", lnk |-> "A"],
    [action |-> "ConsPop", lnk |-> "A", consumed |-> 1]
>>

=============================================================================
