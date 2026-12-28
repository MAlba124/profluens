--------------------------- MODULE ReactorOpsTrace ---------------------------
EXTENDS ReactorOps, Sequences

CONSTANTS
    Trace

VARIABLE traceIdx

traceVars == <<vars, traceIdx>>

MatchState(ev) ==
    /\ ("slotState" \in DOMAIN ev) => slotState' = ev.slotState
    /\ ("fileFlying" \in DOMAIN ev) => fileFlying' = ev.fileFlying
    /\ ("op" \in DOMAIN ev /\ "opState" \in DOMAIN ev) => opState'[ev.op] = ev.opState

TraceInit ==
    /\ Init
    /\ traceIdx = 1

TraceStep ==
    /\ traceIdx <= Len(Trace)
    /\ LET ev == Trace[traceIdx]
       IN /\ CASE ev.action = "SubmitRead" -> SubmitRead(ev.op)
               [] ev.action = "PumpStart" -> PumpStart(ev.op)
               [] ev.action = "CancelOp" -> CancelOp(ev.op, ev.accepts)
               [] ev.action = "AskOwed" -> AskOwed(ev.op)
               [] ev.action = "KernelLand" -> KernelLand(ev.op, ev.retry)
               [] ev.action = "CloseHandle" -> CloseHandle({})
               [] ev.action = "ReactorDrop" -> ReactorDrop
               [] OTHER -> FALSE
          /\ MatchState(ev)
    /\ traceIdx' = traceIdx + 1

TraceDone ==
    /\ traceIdx > Len(Trace)
    /\ UNCHANGED traceVars

TraceNext == TraceStep \/ TraceDone
TraceSpec == TraceInit /\ [][TraceNext]_traceVars /\ WF_traceVars(TraceStep)
TraceAccepted == <>(traceIdx > Len(Trace))

\* Valid trace: submit -> flying -> cancel refused (CancelOwed) -> AskOwed -> Close deferred -> land -> Closed.
GoodTrace == <<
    [action |-> "SubmitRead", op |-> "op1", opState |-> "Waiting"],
    [action |-> "PumpStart", op |-> "op1", opState |-> "Flying", fileFlying |-> 1],
    [action |-> "CancelOp", op |-> "op1", accepts |-> FALSE, opState |-> "CancelOwed"],
    [action |-> "AskOwed", op |-> "op1", opState |-> "Cancelling"],
    [action |-> "CloseHandle", slotState |-> "Closing"],
    [action |-> "KernelLand", op |-> "op1", retry |-> FALSE, opState |-> "Done", slotState |-> "Closed"]
>>

\* Invalid trace: claims CloseHandle transitions straight to Closed while op1 is still flying.
BadTraceEarlyClose == <<
    [action |-> "SubmitRead", op |-> "op1", opState |-> "Waiting"],
    [action |-> "PumpStart", op |-> "op1", opState |-> "Flying", fileFlying |-> 1],
    [action |-> "CloseHandle", slotState |-> "Closed"]
>>

=============================================================================
