--------------------------- MODULE EditSeekTrace ---------------------------
EXTENDS EditSeek, Sequences

CONSTANTS
    Trace

VARIABLE traceIdx

traceVars == <<vars, traceIdx>>

MatchState(ev) ==
    /\ ("kind" \in DOMAIN ev) => call'.kind = ev.kind
    /\ ("held" \in DOMAIN ev) => held' = ev.held
    /\ ("told" \in DOMAIN ev) => told' = ev.told
    /\ ("links" \in DOMAIN ev) => view'.edges = ev.links

TraceInit ==
    /\ Init
    /\ books = {1}
    /\ traceIdx = 1

TraceStep ==
    /\ traceIdx <= Len(Trace)
    /\ LET ev == Trace[traceIdx]
       IN /\ CASE ev.action = "PlanSeek" -> PlanSeek
               [] ev.action = "Retry" -> Retry
               [] ev.action = "Carry" -> Carry
               [] ev.action = "Lands" -> Lands(ev.chain)
               [] ev.action = "Remove" -> Remove(ev.chain)
               [] ev.action = "Build" -> Build
               [] ev.action = "Commit" -> Commit
               [] ev.action = "Abandon" -> Abandon
               [] ev.action = "RevertStep" -> RevertStep
               [] ev.action = "AbandonEnds" -> AbandonEnds
               [] ev.action = "Fails" -> Fails
               [] ev.action = "Splices" -> Splices
               [] ev.action = "SettleFailed" -> SettleFailed
               [] ev.action = "FailureEnds" -> FailureEnds
               [] ev.action = "SettleSpliced" -> SettleSpliced
               [] OTHER -> FALSE
          /\ MatchState(ev)
    /\ traceIdx' = traceIdx + 1

TraceDone ==
    /\ traceIdx > Len(Trace)
    /\ UNCHANGED traceVars

TraceNext == TraceStep \/ TraceDone
TraceSpec == TraceInit /\ [][TraceNext]_traceVars /\ WF_traceVars(TraceStep)
TraceAccepted == <>(traceIdx > Len(Trace))

\* Valid trace: a seek held for chain 1 outlives the change to chain 2, which fails, and lands on
\* chain 1. A seek in the edit to chain 3 is planned on chain 1, one behind the commit on chain 3.
GoodTrace == <<
    [action |-> "PlanSeek", kind |-> "Held"],
    [action |-> "Carry", held |-> {1}],
    [action |-> "Remove", chain |-> 1, links |-> {1}],
    [action |-> "Build", links |-> {1}],
    [action |-> "Lands", chain |-> 2],
    [action |-> "Retry", kind |-> "Held"],
    [action |-> "Carry", held |-> {1}],
    [action |-> "Commit", links |-> {2}],
    [action |-> "Retry", kind |-> "Keep"],
    [action |-> "Carry", held |-> {1}],
    [action |-> "Fails"],
    [action |-> "SettleFailed"],
    [action |-> "RevertStep", links |-> {2}],
    [action |-> "RevertStep", links |-> {2}],
    [action |-> "FailureEnds", links |-> {1}],
    [action |-> "Lands", chain |-> 1],
    [action |-> "Retry", kind |-> "Seek"],
    [action |-> "Carry", held |-> {}, told |-> <<1, 0, 0>>],
    [action |-> "Remove", chain |-> 1],
    [action |-> "Build"],
    [action |-> "Lands", chain |-> 3],
    [action |-> "PlanSeek", kind |-> "Seek"],
    [action |-> "Carry", told |-> <<1, 0, 0>>],
    [action |-> "Commit", links |-> {3}],
    [action |-> "PlanSeek", kind |-> "Seek"],
    [action |-> "Carry", told |-> <<0, 0, 3>>],
    [action |-> "Splices"],
    [action |-> "SettleSpliced"]
>>

\* Invalid trace: claims a seek is planned on a chain that is built and not committed.
BadTraceSeeksTheEdit == <<
    [action |-> "Lands", chain |-> 1],
    [action |-> "Remove", chain |-> 1],
    [action |-> "Build"],
    [action |-> "Lands", chain |-> 2],
    [action |-> "PlanSeek", kind |-> "Seek"],
    [action |-> "Carry", told |-> <<2, 0, 0>>]
>>

=============================================================================
