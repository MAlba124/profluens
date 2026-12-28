-------------------------- MODULE BranchFlushTrace --------------------------
\* Constrained model checking spec for validating recorded Rust execution traces
\* against BranchFlush.tla (Markus Kuppe trace validation pattern).

EXTENDS BranchFlush

CONSTANTS
    Trace

VARIABLE traceIdx

traceVars == <<vars, traceIdx>>

ScopeByName(name) ==
    IF name = "ScopeSrc2Pivot" THEN ScopeSrc2Pivot
    ELSE IF name = "ScopeSrc1Pivot" THEN ScopeSrc1Pivot
    ELSE ScopeJoinOnly

MatchState(ev) ==
    /\ ("globalGen" \in DOMAIN ev) => globalGen' = ev.globalGen
    /\ ("finished" \in DOMAIN ev) => finished' = ev.finished
    /\ ("grp" \in DOMAIN ev /\ "phase" \in DOMAIN ev) => phase'[ev.grp] = ev.phase
    /\ ("grp" \in DOMAIN ev /\ "groupGen" \in DOMAIN ev) => groupGen'[ev.grp] = ev.groupGen
    /\ ("edge" \in DOMAIN ev /\ "upEnded" \in DOMAIN ev) => upEnded'[ev.edge] = ev.upEnded

TraceInit ==
    /\ Init
    /\ traceIdx = 1

TraceStep ==
    /\ traceIdx <= Len(Trace)
    /\ LET ev == Trace[traceIdx]
       IN /\ CASE ev.action = "EmitSeek" -> EmitSeek
               [] ev.action = "EmitBranchFlush" -> EmitBranchFlush(ScopeByName(ev.scope))
               [] ev.action = "ApplyCommands" -> ApplyCommands(ev.grp)
               [] ev.action = "SourceFinish" -> SourceFinish(ev.grp)
               [] ev.action = "Ingest" -> Ingest(ev.edge)
               [] ev.action = "DrainStep" -> DrainStep(ev.grp)
               [] ev.action = "MarkEnded" -> MarkEnded(ev.grp)
               [] ev.action = "TryFinish" -> TryFinish
               [] OTHER -> FALSE
          /\ MatchState(ev)
    /\ traceIdx' = traceIdx + 1

TraceDone ==
    /\ traceIdx > Len(Trace)
    /\ UNCHANGED traceVars

TraceNext == TraceStep \/ TraceDone

TraceSpec == TraceInit /\ [][TraceNext]_traceVars /\ WF_traceVars(TraceStep)

TraceAccepted == <>(traceIdx > Len(Trace))

\* Valid end-to-end trace exercising R3-9 + in-flight out-of-scope EOS + pivot flush + finish.
GoodTrace == <<
    [action |-> "SourceFinish", grp |-> "gSrc1"],
    [action |-> "DrainStep", grp |-> "gSrc1", phase |-> "Draining"],
    [action |-> "MarkEnded", grp |-> "gSrc1", phase |-> "Ended"],
    [action |-> "EmitBranchFlush", scope |-> "ScopeSrc2Pivot", globalGen |-> 1],
    [action |-> "ApplyCommands", grp |-> "gSrc1", groupGen |-> 1, phase |-> "Ended"],
    [action |-> "ApplyCommands", grp |-> "gSrc2", groupGen |-> 1, phase |-> "Running"],
    [action |-> "ApplyCommands", grp |-> "gJoin", groupGen |-> 1, phase |-> "Running"],
    [action |-> "Ingest", edge |-> <<"gSrc1", "gJoin">>, upEnded |-> TRUE],
    [action |-> "SourceFinish", grp |-> "gSrc2"],
    [action |-> "DrainStep", grp |-> "gSrc2", phase |-> "Draining"],
    [action |-> "DrainStep", grp |-> "gSrc2", phase |-> "Draining"],
    [action |-> "MarkEnded", grp |-> "gSrc2", phase |-> "Ended"],
    [action |-> "Ingest", edge |-> <<"gSrc2", "gJoin">>, upEnded |-> TRUE],
    [action |-> "DrainStep", grp |-> "gJoin", phase |-> "Draining"],
    [action |-> "MarkEnded", grp |-> "gJoin", phase |-> "Ended"],
    [action |-> "TryFinish", finished |-> TRUE]
>>

\* Drifted trace where gJoin incorrectly drops out-of-scope EOS(0) (upEnded stays FALSE).
BadTraceGroupWideMinGen == <<
    [action |-> "SourceFinish", grp |-> "gSrc1"],
    [action |-> "DrainStep", grp |-> "gSrc1", phase |-> "Draining"],
    [action |-> "MarkEnded", grp |-> "gSrc1", phase |-> "Ended"],
    [action |-> "EmitBranchFlush", scope |-> "ScopeSrc2Pivot", globalGen |-> 1],
    [action |-> "ApplyCommands", grp |-> "gJoin", groupGen |-> 1, phase |-> "Running"],
    [action |-> "Ingest", edge |-> <<"gSrc1", "gJoin">>, upEnded |-> FALSE]
>>

=============================================================================
