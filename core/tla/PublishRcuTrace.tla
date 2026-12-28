-------------------------- MODULE PublishRcuTrace --------------------------
EXTENDS PublishRcu, Sequences

CONSTANTS
    Trace

VARIABLE traceIdx

traceVars == <<vars, traceIdx>>

MatchState(ev) ==
    /\ ("current" \in DOMAIN ev) => current' = ev.current
    /\ ("made" \in DOMAIN ev) => made' = ev.made
    /\ ("r" \in DOMAIN ev /\ "rPc" \in DOMAIN ev) => rPc'[ev.r] = ev.rPc

TraceInit ==
    /\ Init
    /\ traceIdx = 1

TraceStep ==
    /\ traceIdx <= Len(Trace)
    /\ LET ev == Trace[traceIdx]
       IN /\ CASE ev.action = "WriterBegin" -> WriterBegin
               [] ev.action = "WriterCommit" -> WriterCommit
               [] ev.action = "ReaderLoad" -> ReaderLoad(ev.r)
               [] ev.action = "ReaderCountIn" -> ReaderCountIn(ev.r)
               [] ev.action = "ReaderRecheck" -> ReaderRecheck(ev.r)
               [] ev.action = "ReaderFinish" -> ReaderFinish(ev.r)
               [] OTHER -> FALSE
          /\ MatchState(ev)
    /\ traceIdx' = traceIdx + 1

TraceDone ==
    /\ traceIdx > Len(Trace)
    /\ UNCHANGED traceVars

TraceNext == TraceStep \/ TraceDone
TraceSpec == TraceInit /\ [][TraceNext]_traceVars /\ WF_traceVars(TraceStep)
TraceAccepted == <>(traceIdx > Len(Trace))

\* Valid trace: r1 loads slot 1, writer publishes slot 2, r1 counts in & recheck fails -> retries on slot 2 -> Done.
GoodTrace == <<
    [action |-> "ReaderLoad", r |-> "r1", rPc |-> "CountIn"],
    [action |-> "WriterBegin", made |-> 2],
    [action |-> "WriterCommit", current |-> 2],
    [action |-> "ReaderCountIn", r |-> "r1", rPc |-> "Recheck"],
    [action |-> "ReaderRecheck", r |-> "r1", rPc |-> "Idle"],
    [action |-> "ReaderLoad", r |-> "r1", rPc |-> "CountIn"],
    [action |-> "ReaderCountIn", r |-> "r1", rPc |-> "Recheck"],
    [action |-> "ReaderRecheck", r |-> "r1", rPc |-> "Reading"],
    [action |-> "ReaderFinish", r |-> "r1", rPc |-> "Done"]
>>

\* Invalid trace: claims r1 enters Reading on stale slot 1 after writer already committed slot 2.
BadTraceSkipRecheck == <<
    [action |-> "ReaderLoad", r |-> "r1", rPc |-> "CountIn"],
    [action |-> "WriterBegin", made |-> 2],
    [action |-> "WriterCommit", current |-> 2],
    [action |-> "ReaderCountIn", r |-> "r1", rPc |-> "Recheck"],
    [action |-> "ReaderRecheck", r |-> "r1", rPc |-> "Reading"]
>>

=============================================================================
