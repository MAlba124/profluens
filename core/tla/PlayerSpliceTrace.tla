------------------------- MODULE PlayerSpliceTrace -------------------------
EXTENDS PlayerSplice, Sequences

CONSTANTS
    Trace

VARIABLE traceIdx

traceVars == <<vars, traceIdx>>

MatchState(ev) ==
    /\ ("active" \in DOMAIN ev) => active' = ev.active
    /\ ("queued" \in DOMAIN ev) => queued' = ev.queued
    /\ ("stashed" \in DOMAIN ev) => stashed' = ev.stashed
    /\ ("pc" \in DOMAIN ev) => pc' = ev.pc
    /\ ("st" \in DOMAIN ev) => anchor'[ev.item].st = ev.st

TraceInit ==
    /\ Init
    /\ traceIdx = 1

TraceStep ==
    /\ traceIdx <= Len(Trace)
    /\ LET ev == Trace[traceIdx]
       IN /\ CASE ev.action = "QueueNext" -> QueueNext
               [] ev.action = "ItemEos" -> ItemEos(ev.item)
               [] ev.action = "ItemFlush" -> ItemFlush(ev.item)
               [] ev.action = "SeekBegin" -> SeekBegin
               [] ev.action = "SeekPost" -> SeekPost(ev.plan)
               [] ev.action = "DriverHook" -> DriverHook
               [] ev.action = "Take" -> Take
               [] ev.action = "Recheck" -> Recheck
               [] ev.action = "Commit" -> Commit(ev.how)
               [] ev.action = "Swap" -> Swap
               [] ev.action = "FlightEnds" -> FlightEnds(ev.how)
               [] ev.action = "SettleFailed" -> SettleFailed
               [] ev.action = "SettleSpliced" -> SettleSpliced
               [] ev.action = "TellSpliced" -> TellSpliced(ev.item)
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

\* Valid trace: item 2 splices behind item 1 with item 3 stashed in the edit, the change to item 3
\* fails, item 2 is back at its end, a seek starts it over and it ends the run.
GoodTrace == <<
    [action |-> "QueueNext", queued |-> 2],
    [action |-> "ItemEos", item |-> 1, st |-> "Held"],
    [action |-> "DriverHook", pc |-> "Take"],
    [action |-> "Take", pc |-> "Edit", queued |-> 0],
    [action |-> "QueueNext", stashed |-> 3, queued |-> 0],
    [action |-> "Recheck", pc |-> "Commit"],
    [action |-> "Commit", how |-> "Swap"],
    [action |-> "Swap", active |-> 2, queued |-> 3, stashed |-> 0, item |-> 1, st |-> "Held"],
    [action |-> "FlightEnds", how |-> "Spliced"],
    [action |-> "SettleSpliced"],
    [action |-> "TellSpliced", item |-> 2],
    [action |-> "ItemEos", item |-> 2, st |-> "Held"],
    [action |-> "DriverHook", pc |-> "Take"],
    [action |-> "Take", pc |-> "Edit"],
    [action |-> "Recheck", pc |-> "Commit"],
    [action |-> "Commit", how |-> "Swap"],
    [action |-> "Swap", active |-> 3],
    [action |-> "FlightEnds", how |-> "Failed"],
    [action |-> "SettleFailed", active |-> 2, item |-> 2, st |-> "Ended"],
    [action |-> "SeekBegin"],
    [action |-> "SeekPost", plan |-> "Seek"],
    [action |-> "ItemFlush", item |-> 2, st |-> "Playing"],
    [action |-> "ItemEos", item |-> 2, st |-> "Ended"],
    [action |-> "Finish"]
>>

\* Invalid trace: claims the edit goes on to its commit behind a seek that started item 1 over.
BadTraceCommitsOverSeek == <<
    [action |-> "QueueNext", queued |-> 2],
    [action |-> "SeekBegin"],
    [action |-> "SeekPost", plan |-> "Seek"],
    [action |-> "ItemEos", item |-> 1, st |-> "Held"],
    [action |-> "DriverHook", pc |-> "Take"],
    [action |-> "Take", pc |-> "Edit"]
>>

=============================================================================
