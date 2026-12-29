------------------------ MODULE PoolBackpressureTrace ------------------------
EXTENDS PoolBackpressure

CONSTANTS
    Trace

VARIABLE traceIdx

traceVars == <<vars, traceIdx>>

MatchState(ev) ==
    /\ ("out" \in DOMAIN ev) => out' = ev.out
    /\ ("want" \in DOMAIN ev) => want' = ev.want
    /\ ("enlisted" \in DOMAIN ev) => enlisted' = ev.enlisted
    /\ ("pc" \in DOMAIN ev) => pc'[ev.grp] = ev.pc
    /\ ("rest" \in DOMAIN ev) => rest'[ev.grp] = ev.rest

TraceInit ==
    /\ Init
    /\ traceIdx = 1

TraceStep ==
    /\ traceIdx <= Len(Trace)
    /\ LET ev == Trace[traceIdx]
       IN /\ CASE ev.action = "Sample" -> Sample(ev.grp)
               [] ev.action = "Pop" -> Pop(ev.grp)
               [] ev.action = "TakeRoom" -> TakeRoom(ev.grp)
               [] ev.action = "Route" -> Route(ev.grp)
               [] ev.action = "Settle" -> Settle(ev.grp)
               [] ev.action = "Park" -> Park(ev.grp)
               [] ev.action = "Resume" -> Resume(ev.grp)
               [] ev.action = "GiveBack" -> GiveBack(ev.grp)
               [] ev.action = "Wake" -> Wake(ev.grp)
               [] ev.action = "Demux" -> Demux
               [] ev.action = "Take" -> Take
               [] ev.action = "Enlist" -> Enlist
               [] ev.action = "Refused" -> Refused
               [] ev.action = "Mux" -> Mux
               [] OTHER -> FALSE
          /\ MatchState(ev)
    /\ traceIdx' = traceIdx + 1

TraceDone ==
    /\ traceIdx > Len(Trace)
    /\ UNCHANGED traceVars

TraceNext == TraceStep \/ TraceDone
TraceSpec == TraceInit /\ [][TraceNext]_traceVars /\ WF_traceVars(TraceStep)
TraceAccepted == <>(traceIdx > Len(Trace))

\* A pool of one. The first frame takes the slot, the second one is refused and waits for it.
DryPool == <<
    [action |-> "Sample", grp |-> "Demux"],
    [action |-> "Demux", grp |-> "Demux"],
    [action |-> "Take", grp |-> "Demux", out |-> 1],
    [action |-> "Demux", grp |-> "Demux"],
    [action |-> "Take", grp |-> "Demux", pc |-> "Enlist"],
    [action |-> "Enlist", grp |-> "Demux", want |-> TRUE, enlisted |-> TRUE],
    [action |-> "Take", grp |-> "Demux", pc |-> "Refused"],
    [action |-> "Refused", grp |-> "Demux"],
    [action |-> "Route", grp |-> "Demux"],
    [action |-> "Settle", grp |-> "Demux", pc |-> "Sample"],
    [action |-> "Sample", grp |-> "Demux"],
    [action |-> "Demux", grp |-> "Demux"],
    [action |-> "Take", grp |-> "Demux", pc |-> "Enlist"],
    [action |-> "Enlist", grp |-> "Demux", want |-> TRUE],
    [action |-> "Take", grp |-> "Demux", pc |-> "Refused"],
    [action |-> "Refused", grp |-> "Demux"],
    [action |-> "Settle", grp |-> "Demux", pc |-> "Park", rest |-> "Pool"],
    [action |-> "Sample", grp |-> "Mux"],
    [action |-> "Pop", grp |-> "Mux"],
    [action |-> "TakeRoom", grp |-> "Mux"],
    [action |-> "Pop", grp |-> "Mux"],
    [action |-> "Pop", grp |-> "Mux"],
    [action |-> "Mux", grp |-> "Mux", pc |-> "GiveBack"]
>>

\* Valid trace: the muxer's slot comes back while the demuxer is about to park, so it looks again.
GoodTrace == DryPool \o <<
    [action |-> "GiveBack", grp |-> "Mux", out |-> 0, want |-> FALSE, enlisted |-> TRUE],
    [action |-> "Wake", grp |-> "Mux", enlisted |-> FALSE],
    [action |-> "Park", grp |-> "Demux", pc |-> "Sample"],
    [action |-> "Sample", grp |-> "Demux"],
    [action |-> "Demux", grp |-> "Demux"],
    [action |-> "Take", grp |-> "Demux", out |-> 1]
>>

\* Invalid trace: the demuxer parks past the wake of the slot that came back.
BadTraceParksPastWake == DryPool \o <<
    [action |-> "GiveBack", grp |-> "Mux", out |-> 0, want |-> FALSE],
    [action |-> "Wake", grp |-> "Mux", enlisted |-> FALSE],
    [action |-> "Park", grp |-> "Demux", pc |-> "Parked"]
>>

=============================================================================
