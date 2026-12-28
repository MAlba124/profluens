------------------------- MODULE GaplessAnchorTrace -------------------------
EXTENDS GaplessAnchor, Sequences

CONSTANTS
    Trace

VARIABLE traceIdx

traceVars == <<vars, traceIdx>>

MatchState(ev) ==
    /\ ("state" \in DOMAIN ev) => state' = ev.state
    /\ ("retired" \in DOMAIN ev) => retired' = ev.retired
    /\ ("phaseGen" \in DOMAIN ev) => phaseGen' = ev.phaseGen
    /\ ("spliceSignaled" \in DOMAIN ev) => spliceSignaled' = ev.spliceSignaled

TraceInit ==
    /\ Init
    /\ traceIdx = 1

TraceStep ==
    /\ traceIdx <= Len(Trace)
    /\ LET ev == Trace[traceIdx]
       IN /\ CASE ev.action = "AppSeek" -> AppSeek
               [] ev.action = "TryMarkHasNext" -> TryMarkHasNext
               [] ev.action = "BranchFlush" -> BranchFlush(ev.b)
               [] ev.action = "BranchEos" -> BranchEos(ev.b)
               [] ev.action = "PlayerRetire" -> PlayerRetire
               [] ev.action = "PlayerRevive" -> PlayerRevive
               [] ev.action = "PlayerReleaseHold" -> PlayerReleaseHold
               [] OTHER -> FALSE
          /\ MatchState(ev)
    /\ traceIdx' = traceIdx + 1

TraceDone ==
    /\ traceIdx > Len(Trace)
    /\ UNCHANGED traceVars

TraceNext == TraceStep \/ TraceDone
TraceSpec == TraceInit /\ [][TraceNext]_traceVars /\ WF_traceVars(TraceStep)
TraceAccepted == <>(traceIdx > Len(Trace))

\* Valid trace: mark hasNext -> Audio EOS -> Seek -> Audio flushes (phaseGen=1) -> stale Video EOS(0) ignored ->
\* Video flushes -> both EOS at gen=1 -> Held + spliceSignaled -> Retire -> ReleaseHold.
GoodTrace == <<
    [action |-> "TryMarkHasNext"],
    [action |-> "BranchEos", b |-> "Audio", state |-> "Playing"],
    [action |-> "AppSeek"],
    [action |-> "BranchFlush", b |-> "Audio", phaseGen |-> 1],
    [action |-> "BranchEos", b |-> "Video", state |-> "Playing", phaseGen |-> 1],
    [action |-> "BranchFlush", b |-> "Video", phaseGen |-> 1],
    [action |-> "BranchEos", b |-> "Audio", state |-> "Playing"],
    [action |-> "BranchEos", b |-> "Video", state |-> "Held", spliceSignaled |-> TRUE],
    [action |-> "PlayerRetire", retired |-> TRUE, state |-> "Held"],
    [action |-> "PlayerReleaseHold", state |-> "Released"]
>>

\* Invalid trace: claims stale Video EOS(0) after Audio flushed to gen=1 puts anchor into Held.
BadTraceStaleEosHeld == <<
    [action |-> "TryMarkHasNext"],
    [action |-> "BranchEos", b |-> "Audio"],
    [action |-> "AppSeek"],
    [action |-> "BranchFlush", b |-> "Audio", phaseGen |-> 1],
    [action |-> "BranchEos", b |-> "Video", state |-> "Held"]
>>

=============================================================================
