-------------------------- MODULE ReactorLendTrace --------------------------
EXTENDS ReactorLend, Sequences

CONSTANTS
    Trace

VARIABLE traceIdx

traceVars == <<vars, traceIdx>>

MatchState(ev) ==
    /\ ("slotState" \in DOMAIN ev) => slotState' = ev.slotState
    /\ ("recvState" \in DOMAIN ev) => recvState' = ev.recvState
    /\ ("groupActive" \in DOMAIN ev) => groupActive' = ev.groupActive
    /\ ("drying" \in DOMAIN ev) => drying' = ev.drying

TraceInit ==
    /\ Init
    /\ traceIdx = 1

TraceStep ==
    /\ traceIdx <= Len(Trace)
    /\ LET ev == Trace[traceIdx]
       IN /\ CASE ev.action = "SubmitLend" -> SubmitLend(ev.b)
               [] ev.action = "SubmitRecvMany" -> SubmitRecvMany
               [] ev.action = "StartRecvMany" -> StartRecvMany(ev.pushOk)
               [] ev.action = "LandRecvMany" -> LandRecvMany(ev.b, ev.filled, ev.more, TRUE)
               [] ev.action = "CancelLend" -> CancelLend(ev.b)
               [] ev.action = "CancelRecvMany" -> CancelRecvMany(ev.acc)
               [] ev.action = "AskOwedRecv" -> AskOwedRecv
               [] ev.action = "CloseSocket" -> CloseSocket(TRUE)
               [] OTHER -> FALSE
          /\ MatchState(ev)
    /\ traceIdx' = traceIdx + 1

TraceDone ==
    /\ traceIdx > Len(Trace)
    /\ UNCHANGED traceVars

TraceNext == TraceStep \/ TraceDone
TraceSpec == TraceInit /\ [][TraceNext]_traceVars /\ WF_traceVars(TraceStep)
TraceAccepted == <>(traceIdx > Len(Trace))

\* Valid trace: lend b1 -> start RecvMany -> fill b1 (more=TRUE) -> dry cancels recv ->
\* CloseSocket clears drying -> terminal CQE lands -> disarms & closes cleanly.
GoodTrace == <<
    [action |-> "SubmitLend", b |-> "b1"],
    [action |-> "SubmitRecvMany"],
    [action |-> "StartRecvMany", pushOk |-> TRUE, groupActive |-> TRUE, recvState |-> "Flying"],
    [action |-> "LandRecvMany", b |-> "b1", filled |-> TRUE, more |-> TRUE, drying |-> TRUE, recvState |-> "Cancelling"],
    [action |-> "CloseSocket", slotState |-> "Closing", drying |-> FALSE],
    [action |-> "LandRecvMany", b |-> "b1", filled |-> FALSE, more |-> FALSE, slotState |-> "Closed", groupActive |-> FALSE]
>>

\* Invalid trace: claims CloseSocket closes immediately while RecvMany is still Flying in kernel.
BadTraceCloseWhileRecvFlying == <<
    [action |-> "SubmitLend", b |-> "b1"],
    [action |-> "SubmitRecvMany"],
    [action |-> "StartRecvMany", pushOk |-> TRUE],
    [action |-> "CloseSocket", slotState |-> "Closed"]
>>

=============================================================================
