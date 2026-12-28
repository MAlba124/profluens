------------------------ MODULE SeekRestartReadTrace ------------------------
EXTENDS SeekRestartRead

CONSTANTS
    Trace

VARIABLE traceIdx

traceVars == <<vars, traceIdx>>

MatchState(ev) ==
    /\ ("restart" \in DOMAIN ev) => restart' = ev.restart
    /\ ("oldReread" \in DOMAIN ev) => reread'["old"] = ev.oldReread
    /\ ("oldStaged" \in DOMAIN ev) => stagedLen'["old"] = ev.oldStaged
    /\ ("newConsumed" \in DOMAIN ev) => consumed'["new"] = ev.newConsumed

TraceInit ==
    /\ Init
    /\ traceIdx = 1

TraceStep ==
    /\ traceIdx <= Len(Trace)
    /\ LET ev == Trace[traceIdx]
       IN /\ CASE ev.action = "ProdPass" -> ProdPass
               [] ev.action = "ProdWake" -> ProdWake
               [] ev.action = "ConsStep" -> ConsStep(ev.lnk)
               [] ev.action = "ConsWake" -> ConsWake(ev.lnk)
               [] ev.action = "FlushReset" -> FlushReset
               [] OTHER -> FALSE
          /\ MatchState(ev)
    /\ traceIdx' = traceIdx + 1

TraceDone ==
    /\ traceIdx > Len(Trace)
    /\ UNCHANGED traceVars

TraceNext == TraceStep \/ TraceDone
TraceSpec == TraceInit /\ [][TraceNext]_traceVars /\ WF_traceVars(TraceStep)
TraceAccepted == <>(traceIdx > Len(Trace))

\* Valid trace: PreRestart keeps Handed, Header moves to Reading without clearing reread,
\* Media on new feeds & drains twice while old stays full, Media on old catches up & returns to Idle.
GoodTrace == <<
    [action |-> "ProdPass", restart |-> "Handed", oldReread |-> TRUE, oldStaged |-> 2],
    [action |-> "ProdPass", restart |-> "Reading", oldReread |-> TRUE, oldStaged |-> 3],
    [action |-> "ProdPass", restart |-> "Reading", oldReread |-> TRUE],
    [action |-> "ConsStep", lnk |-> "new", newConsumed |-> 1],
    [action |-> "ProdPass", restart |-> "Reading", oldReread |-> TRUE],
    [action |-> "ConsStep", lnk |-> "new", newConsumed |-> 2],
    [action |-> "ProdPass", restart |-> "Idle", oldReread |-> FALSE, oldStaged |-> 4]
>>

\* Invalid trace: claims Header frame cleared restart back to Idle prematurely.
BadTraceHeaderClearedRestart == <<
    [action |-> "ProdPass", restart |-> "Handed"],
    [action |-> "ProdPass", restart |-> "Idle"]
>>

=============================================================================
