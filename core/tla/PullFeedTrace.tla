---------------------------- MODULE PullFeedTrace ----------------------------
EXTENDS PullFeed, Sequences

CONSTANTS
    Trace

VARIABLE traceIdx

traceVars == <<vars, traceIdx>>

MatchState(ev) ==
    /\ ("nextOff" \in DOMAIN ev) => nextOff' = ev.nextOff
    /\ ("knownEnd" \in DOMAIN ev) => knownEnd' = ev.knownEnd
    /\ ("outCount" \in DOMAIN ev) => outCount' = ev.outCount
    /\ ("over" \in DOMAIN ev) => over' = ev.over

TraceInit ==
    /\ Init
    /\ traceIdx = 1

TraceStep ==
    /\ traceIdx <= Len(Trace)
    /\ LET ev == Trace[traceIdx]
       IN /\ CASE ev.action = "AskWindow" -> AskWindow
               [] ev.action = "SendEndAsks" -> SendEndAsks
               [] ev.action = "AskAside" -> AskAside
               [] ev.action = "CompleteAside" -> CompleteAside
               [] ev.action = "ServeWindow" ->
                      \E req \in inFlight : req.epoch = ev.epoch /\ req.off = ev.off /\ ServeWindowAt(req)
               [] ev.action = "DrainEarly" ->
                      \E item \in early : item.off = ev.off /\ DrainEarlyAt(item)
               [] ev.action = "RestartFeed" -> RestartFeed
               [] OTHER -> FALSE
          /\ MatchState(ev)
    /\ traceIdx' = traceIdx + 1

TraceDone ==
    /\ traceIdx > Len(Trace)
    /\ UNCHANGED traceVars

TraceNext == TraceStep \/ TraceDone
TraceSpec == TraceInit /\ [][TraceNext]_traceVars /\ WF_traceVars(TraceStep)
TraceAccepted == <>(traceIdx > Len(Trace))

\* Valid trace: ask [0..2) & [2..4) -> [2..4) arrives early -> restart to 2 -> stale [0..2) dropped ->
\* ask [2..4) & [4..6) -> [4..5) short EOF arrives early -> [2..4) delivered -> [4..5) drained -> SendEndAsks.
GoodTrace == <<
    [action |-> "AskWindow", outCount |-> 1],
    [action |-> "AskWindow", outCount |-> 2],
    [action |-> "ServeWindow", epoch |-> 0, off |-> 2, nextOff |-> 0],
    [action |-> "RestartFeed", nextOff |-> 2, outCount |-> 0],
    [action |-> "ServeWindow", epoch |-> 0, off |-> 0, nextOff |-> 2],
    [action |-> "AskWindow", outCount |-> 1],
    [action |-> "AskWindow", outCount |-> 2],
    [action |-> "ServeWindow", epoch |-> 1, off |-> 4, nextOff |-> 2],
    [action |-> "ServeWindow", epoch |-> 1, off |-> 2, nextOff |-> 4],
    [action |-> "DrainEarly", off |-> 4, nextOff |-> 5, knownEnd |-> 5],
    [action |-> "SendEndAsks", over |-> TRUE]
>>

\* Invalid trace: claims out-of-order [2..4) advances nextOff before [0..2) arrives.
BadTraceOutOfOrder == <<
    [action |-> "AskWindow"],
    [action |-> "AskWindow"],
    [action |-> "ServeWindow", epoch |-> 0, off |-> 2, nextOff |-> 4]
>>

=============================================================================
