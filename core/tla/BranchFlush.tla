---------------------------- MODULE BranchFlush ----------------------------
\* Scoped flushes, full seeks and a live join over rings that carry rows and ends of stream
\* (core/src/sched.rs apply_commands/branch_flush/flush_scoped/splice/ingest, core/src/command.rs).
\*
\* Every batch carries a ghost, `made`: how many commands its producer had applied. What is stale
\* follows from it and the log alone, so the per-link floors the code compares are checked against
\* something they do not feed.
\*
\* Not modelled: rows popped into a head's input, which a flush of that group discards, batches
\* staged behind a full ring, and leaving producers (HandoverDrain).

EXTENDS Integers, Sequences, FiniteSets

CONSTANTS
    Groups,
    TerminalGroups,
    SourceGroups,
    MemberCount,
    Edges,
    Scopes,
    JoinGroups,   \* {} or the one source that joins a running consumer
    MaxGen,
    MaxRows,      \* [Groups -> Nat] rows a source has to give from each start
    RingCap,
    Mutation

PLAYING == -1

VARIABLES
    log,
    globalGen,
    finished,
    applied,
    groupGen,
    upMinGen,     \* UpLink.in_seek_gen, None spelled as the group's own generation
    fullGen,      \* Group.full_seek_gen
    phase,
    drainNext,
    headDone,
    upEnded,
    sent,         \* Rows a source gave since it last restarted
    ring,         \* [gen, eos, made], `made` is the ghost
    cursorEnd,
    linked,       \* Whether the consumer holds the edge's UpLink
    join,         \* "None" | "Staged" | "Posted" | "Done" | "Failed"
    joinedAt,     \* Part.seek_gen
    endMade,      \* Ghost: `made` of the end each link took last
    wrongDrop,    \* Ghost: a batch no command made stale was dropped
    wrongTake     \* Ghost: a batch a command had made stale was taken

vars == <<
    log, globalGen, finished,
    applied, groupGen, upMinGen, fullGen, phase, drainNext, headDone,
    upEnded, sent, ring, cursorEnd,
    linked, join, joinedAt, endMade, wrongDrop, wrongTake
>>

joinVars == <<linked, join, joinedAt>>
ghosts == <<endMade, wrongDrop, wrongTake>>

UpstreamEdges(grp) == {edge \in Edges : edge[2] = grp}
JoinEdges == {edge \in Edges : edge[1] \in JoinGroups}
Live == Groups \ (IF join \in {"None", "Failed"} THEN JoinGroups ELSE {})
DownstreamEdges(grp) == {edge \in Edges : edge[1] = grp}

\* Whether the producer element of `edge` is inside `scope` (pivots or flush).
UpstreamInScope(edge, scope) ==
    LET prodGrp == edge[1]
        prodTail == <<prodGrp, MemberCount[prodGrp]>>
    IN prodTail \in (scope.pivots \cup scope.flush)

\* The truth: whether `cmd` restarts what the producer of `edge` puts on it.
Reaches(cmd, edge) ==
    CASE cmd.kind = "Seek" -> TRUE
      [] cmd.kind = "BranchFlush" -> UpstreamInScope(edge, cmd.scope)
      [] OTHER -> FALSE

\* A batch made after `made` commands is stale to a consumer that applied `upto`.
Stale(edge, made, upto) == \E idx \in (made + 1)..upto : Reaches(log[idx], edge)

\* Smallest pivot member index in `grp`, or 0 if `grp` has no pivot in `scope`.
PivotIdx(grp, scope) ==
    LET pivs == {idx \in 1..MemberCount[grp] : <<grp, idx>> \in scope.pivots}
    IN IF pivs = {} THEN 0 ELSE CHOOSE idx \in pivs : \A other \in pivs : idx <= other

GroupInFlush(grp, scope) ==
    \E idx \in 1..MemberCount[grp] : <<grp, idx>> \in scope.flush

\* Group::join_floor: the oldest generation the joined link may still carry.
JoinFloor(edge, st, cmdLog) ==
    LET after == IF Mutation = "JoinFloorIgnoresSeek" \/ st.fullGen < joinedAt THEN joinedAt
                 ELSE st.fullGen
        reached == {cmdLog[idx].gen : idx \in
            {idx \in 1..Len(cmdLog) :
                /\ cmdLog[idx].kind = "BranchFlush"
                /\ cmdLog[idx].gen > after
                /\ cmdLog[idx].gen <= st.groupGen
                /\ UpstreamInScope(edge, cmdLog[idx].scope)}}
    IN IF Mutation = "JoinFloorIsGroupGen" THEN st.groupGen
       ELSE IF reached = {} \/ Mutation = "JoinFloorIgnoresScope" THEN after
       ELSE CHOOSE gen \in reached : \A other \in reached : gen >= other

\* Command::Splice: the consumer takes the joined UpLink, and one at its end runs again
\* (sched.rs splice_adds, splice_verdict, flush_as(false)). Other groups take no part.
ApplySplice(grp, st, cmdLog) ==
    LET mine == UpstreamEdges(grp) \cap JoinEdges
    IN IF mine = {} THEN st
       ELSE [st EXCEPT
            !.linked = [edge \in UpstreamEdges(grp) |-> @[edge] \/ edge \in mine],
            !.upMinGen = [edge \in UpstreamEdges(grp) |->
                IF edge \in mine THEN JoinFloor(edge, st, cmdLog) ELSE @[edge]],
            !.headDone = IF Mutation = "JoinKeepsHeadDone" THEN @ ELSE FALSE,
            !.phase = IF Mutation = "JoinKeepsHeadDone" THEN @ ELSE "Running",
            !.drainNext = IF Mutation = "JoinKeepsHeadDone" THEN @ ELSE 0,
            !.cursorEnd = IF Mutation = "JoinKeepsHeadDone" THEN @ ELSE PLAYING]

\* Whether every link the consumer holds has ended.
AllEnded(grp, isLinked, isEnded) ==
    /\ ~(grp \in SourceGroups)
    /\ \A edge \in UpstreamEdges(grp) : isLinked[edge] => isEnded[edge]

\* Apply one command `cmd` to group state record `st` (mirrors sched.rs apply_commands/seek/branch_flush).
ApplyOne(grp, st, cmd, cmdLog) ==
    IF cmd.kind = "Splice" THEN ApplySplice(grp, st, cmdLog)
    ELSE IF cmd.kind = "Seek" THEN
        LET newUp == [edge \in UpstreamEdges(grp) |-> FALSE]
            newUpMin == [edge \in UpstreamEdges(grp) |->
                IF Mutation = "SeekKeepsFloors" THEN st.upMinGen[edge] ELSE cmd.gen]
        IN [st EXCEPT
            !.groupGen = cmd.gen,
            !.upMinGen = newUpMin,
            !.fullGen = cmd.gen,
            !.phase = "Running",
            !.drainNext = 0,
            !.headDone = AllEnded(grp, st.linked, newUp),
            !.upEnded = newUp,
            !.sent = 0,
            !.cursorEnd = PLAYING
        ]
    ELSE
        \* Command::BranchFlush
        LET scope == cmd.scope
            pivIdx == PivotIdx(grp, scope)
        IN IF pivIdx > 0 THEN
            \* Pivot group keeps upstream min gen, rewinds drain/ended past pivot_idx (sched.rs:956-995).
            LET rewind == Mutation # "B3_NoPivotRewind"
                newPhase ==
                    IF rewind /\ st.phase = "Ended" THEN "Draining"
                    ELSE st.phase
                newDrain ==
                    IF rewind /\ st.phase = "Ended" THEN pivIdx
                    ELSE IF rewind /\ st.phase = "Draining" /\ st.drainNext > pivIdx THEN pivIdx
                    ELSE st.drainNext
                newCursor ==
                    IF rewind /\ st.phase = "Ended" THEN PLAYING
                    ELSE st.cursorEnd
            IN [
                st EXCEPT
                    !.groupGen = cmd.gen,
                    !.phase = newPhase,
                    !.drainNext = newDrain,
                    !.sent = 0,
                    !.cursorEnd = newCursor
            ]
        ELSE IF GroupInFlush(grp, scope) THEN
            \* Flushed group revives only in-scope upstreams and only raises min gen for in-scope links.
            LET newUp == [edge \in UpstreamEdges(grp) |->
                    IF Mutation = "R3_9_ReviveOutOfScope" THEN FALSE
                    ELSE IF Mutation = "ScopedKeepsEnded" THEN st.upEnded[edge]
                    ELSE st.upEnded[edge] /\ ~UpstreamInScope(edge, scope)]
                newUpMin == [edge \in UpstreamEdges(grp) |->
                    IF Mutation = "ScopedKeepsFloors" THEN st.upMinGen[edge]
                    ELSE IF Mutation = "GroupWideMinGen" \/ UpstreamInScope(edge, scope)
                    THEN cmd.gen
                    ELSE st.upMinGen[edge]]
                newHeadDone ==
                    IF Mutation = "NoHeadDoneRecompute" THEN FALSE
                    ELSE AllEnded(grp, st.linked, newUp)
            IN [st EXCEPT
                !.groupGen = cmd.gen,
                !.upMinGen = newUpMin,
                !.phase = "Running",
                !.drainNext = 0,
                !.headDone = newHeadDone,
                !.upEnded = newUp,
                !.sent = 0,
                !.cursorEnd = PLAYING
            ]
        ELSE
            \* Out-of-scope group advances seek_gen and updates ended cursor if terminal.
            LET bumpCursor == Mutation # "NoOutOfScopeCursorBump"
                newCursor ==
                    IF bumpCursor /\ grp \in TerminalGroups /\ st.phase = "Ended" THEN cmd.gen
                    ELSE st.cursorEnd
            IN [
                st EXCEPT
                    !.groupGen = cmd.gen,
                    !.cursorEnd = newCursor
            ]

\* Fold all pending commands in log[from..to] with sched.rs coalescing (sched.rs:881-912).
RECURSIVE FoldLog(_, _, _, _, _, _)
FoldLog(grp, st, seqIdx, toIdx, lastSeek, cmdLog) ==
    IF seqIdx > toIdx THEN st
    ELSE
        LET cmd == cmdLog[seqIdx]
            shouldApply ==
                CASE cmd.kind = "Seek" -> seqIdx = lastSeek
                  [] cmd.kind = "BranchFlush" -> lastSeek < seqIdx
                  [] OTHER -> TRUE
            \* CHOOSE from one value makes TLC evaluate each step once.
            nextSt == CHOOSE next \in
                {IF shouldApply THEN ApplyOne(grp, st, cmd, cmdLog) ELSE st} : TRUE
        IN FoldLog(grp, nextSt, seqIdx + 1, toIdx, lastSeek, cmdLog)

StateOf(grp) == [
    groupGen |-> groupGen[grp],
    upMinGen |-> [edge \in UpstreamEdges(grp) |-> upMinGen[edge]],
    fullGen |-> fullGen[grp],
    phase |-> phase[grp],
    drainNext |-> drainNext[grp],
    headDone |-> headDone[grp],
    upEnded |-> [edge \in UpstreamEdges(grp) |-> upEnded[edge]],
    linked |-> [edge \in UpstreamEdges(grp) |-> linked[edge]],
    sent |-> sent[grp],
    cursorEnd |-> cursorEnd[grp]
]

ApplyPendingFor(grp, cmdLog) ==
    LET fromIdx == applied[grp] + 1
        toIdx == Len(cmdLog)
        seekIdxs == {idx \in fromIdx..toIdx : cmdLog[idx].kind = "Seek"}
        lastSeek == IF seekIdxs = {} THEN 0 ELSE CHOOSE idx \in seekIdxs : \A other \in seekIdxs : idx >= other
    IN FoldLog(grp, StateOf(grp), fromIdx, toIdx, lastSeek, cmdLog)

\* Write `st` back as the state of `grp`.
Store(grp, st) ==
    /\ groupGen' = [groupGen EXCEPT ![grp] = st.groupGen]
    /\ upMinGen' = [edge \in Edges |->
          IF edge \in UpstreamEdges(grp) THEN st.upMinGen[edge] ELSE upMinGen[edge]]
    /\ fullGen' = [fullGen EXCEPT ![grp] = st.fullGen]
    /\ phase' = [phase EXCEPT ![grp] = st.phase]
    /\ drainNext' = [drainNext EXCEPT ![grp] = st.drainNext]
    /\ headDone' = [headDone EXCEPT ![grp] = st.headDone]
    /\ upEnded' = [edge \in Edges |->
          IF edge \in UpstreamEdges(grp) THEN st.upEnded[edge] ELSE upEnded[edge]]
    /\ linked' = [edge \in Edges |->
          IF edge \in UpstreamEdges(grp) THEN st.linked[edge] ELSE linked[edge]]
    /\ sent' = [sent EXCEPT ![grp] = st.sent]
    /\ cursorEnd' = [cursorEnd EXCEPT ![grp] = st.cursorEnd]
    \* The change is over once the consumer took its part (topology.rs take_part).
    /\ join' = IF join = "Posted" /\ (\E edge \in JoinEdges : linked'[edge]) THEN "Done" ELSE join

Init ==
    /\ log = <<>>
    /\ globalGen = 0
    /\ finished = FALSE
    /\ applied = [grp \in Groups |-> 0]
    /\ groupGen = [grp \in Groups |-> 0]
    /\ upMinGen = [edge \in Edges |-> 0]
    /\ fullGen = [grp \in Groups |-> 0]
    /\ phase = [grp \in Groups |-> "Running"]
    /\ drainNext = [grp \in Groups |-> 0]
    /\ headDone = [grp \in Groups |-> FALSE]
    /\ upEnded = [edge \in Edges |-> FALSE]
    /\ sent = [grp \in Groups |-> 0]
    /\ ring = [edge \in Edges |-> <<>>]
    /\ cursorEnd = [grp \in Groups |-> PLAYING]
    /\ linked = [edge \in Edges |-> edge \notin JoinEdges]
    /\ join = "None"
    /\ joinedAt = 0
    /\ endMade = [edge \in Edges |-> 0]
    /\ wrongDrop = FALSE
    /\ wrongTake = FALSE

groupVars == <<applied, groupGen, upMinGen, fullGen, phase, drainNext, headDone, upEnded, sent,
               cursorEnd>>

\* App appends a full-pipeline Seek (command.rs commit).
EmitSeek ==
    /\ ~finished
    /\ globalGen < MaxGen
    /\ globalGen' = globalGen + 1
    /\ log' = Append(log, [kind |-> "Seek", gen |-> globalGen + 1])
    /\ UNCHANGED <<finished, groupVars, ring, joinVars, ghosts>>

\* App appends a scoped BranchFlush (command.rs branch_flush_scope).
EmitBranchFlush(scope) ==
    /\ ~finished
    /\ globalGen < MaxGen
    /\ \A elem \in scope.pivots \cup scope.flush : elem[1] \in Live
    /\ globalGen' = globalGen + 1
    /\ log' = Append(log, [kind |-> "BranchFlush", gen |-> globalGen + 1, scope |-> scope])
    /\ UNCHANGED <<finished, groupVars, ring, joinVars, ghosts>>

\* Pipeline::commit of a source that joins: it runs from here on, its link waits for the splice.
JoinCommit ==
    /\ ~finished
    /\ join = "None"
    /\ JoinGroups # {}
    /\ join' = "Staged"
    /\ joinedAt' = globalGen
    /\ applied' = [grp \in Groups |-> IF grp \in JoinGroups THEN Len(log) ELSE applied[grp]]
    /\ groupGen' = [grp \in Groups |-> IF grp \in JoinGroups THEN globalGen ELSE groupGen[grp]]
    /\ fullGen' = [grp \in Groups |-> IF grp \in JoinGroups THEN globalGen ELSE fullGen[grp]]
    /\ UNCHANGED <<log, globalGen, finished, upMinGen, phase, drainNext, headDone, upEnded, sent,
                   cursorEnd, ring, linked, ghosts>>

\* Control::over_but, everything but the joining groups is at its end.
OverBut == \A grp \in TerminalGroups \ JoinGroups : cursorEnd[grp] = globalGen

\* Topology::fly posts the splice once the joined link has a batch. It may take any time to, as
\* another link of the same change can be the one it waits on.
JoinPost ==
    /\ ~finished
    /\ join = "Staged"
    /\ ~OverBut
    /\ \A edge \in JoinEdges : Len(ring[edge]) > 0
    /\ join' = "Posted"
    /\ log' = Append(log, [kind |-> "Splice"])
    /\ UNCHANGED <<globalGen, finished, groupVars, ring, linked, joinedAt, ghosts>>

\* Topology::fly cancels a change whose run ended under it.
JoinCancel ==
    /\ ~finished
    /\ join = "Staged"
    /\ OverBut
    /\ join' = "Failed"
    /\ UNCHANGED <<log, globalGen, finished, groupVars, ring, linked, joinedAt, ghosts>>

\* Group drains pending commands at top of pass (sched.rs apply_commands).
ApplyCommands(grp) ==
    /\ ~finished
    /\ grp \in Live
    /\ applied[grp] < Len(log)
    /\ \E st \in {ApplyPendingFor(grp, log)} : Store(grp, st)
    /\ applied' = [applied EXCEPT ![grp] = Len(log)]
    /\ UNCHANGED <<log, globalGen, finished, ring, joinedAt, ghosts>>

Room(grp) == \A edge \in DownstreamEdges(grp) : Len(ring[edge]) < RingCap

Push(grp, eos) ==
    ring' = [edge \in Edges |->
        IF edge \in DownstreamEdges(grp)
        THEN Append(ring[edge], [gen |-> groupGen[grp], eos |-> eos, made |-> applied[grp]])
        ELSE ring[edge]]

\* A source gives one row. A command may have landed since the top of its pass, so here and below
\* the group need not have applied the whole log.
SourceEmit(grp) ==
    /\ ~finished
    /\ grp \in SourceGroups \cap Live
    /\ phase[grp] # "Ended"
    /\ sent[grp] < MaxRows[grp]
    /\ Room(grp)
    /\ Push(grp, FALSE)
    /\ sent' = [sent EXCEPT ![grp] = @ + 1]
    /\ UNCHANGED <<log, globalGen, finished, applied, groupGen, upMinGen, fullGen, phase,
                   drainNext, headDone, upEnded, cursorEnd, joinVars, ghosts>>

\* Source group finishes producing its finite stream (sched.rs Flow::Eos).
SourceFinish(grp) ==
    /\ ~finished
    /\ grp \in SourceGroups \cap Live
    /\ phase[grp] = "Running"
    /\ ~headDone[grp]
    /\ headDone' = [headDone EXCEPT ![grp] = TRUE]
    /\ UNCHANGED <<log, globalGen, finished, applied, groupGen, upMinGen, fullGen, phase,
                   drainNext, upEnded, sent, cursorEnd, ring, joinVars, ghosts>>

\* Consumer pops one batch from an upstream ring (sched.rs ingest).
Ingest(edge) ==
    LET dst == edge[2]
    IN /\ ~finished
       /\ linked[edge]
       /\ Len(ring[edge]) > 0
       /\ phase[dst] # "Ended"
       /\ LET batch == Head(ring[edge])
              needApply == batch.gen > groupGen[dst] /\ applied[dst] < Len(log)
              nowApplied == IF needApply THEN Len(log) ELSE applied[dst]
              stale == Stale(edge, batch.made, nowApplied)
          IN \E base \in {IF needApply THEN ApplyPendingFor(dst, log) ELSE StateOf(dst)} :
             LET dropped == batch.gen < base.upMinGen[edge]
                 ends == ~dropped /\ batch.eos
                 newUp == IF ends THEN [base.upEnded EXCEPT ![edge] = TRUE] ELSE base.upEnded
                 done == base.headDone \/ (ends /\ AllEnded(dst, base.linked, newUp))
             IN /\ ring' = [ring EXCEPT ![edge] = Tail(@)]
                /\ applied' = [applied EXCEPT ![dst] = nowApplied]
                /\ \E st \in {[base EXCEPT !.upEnded = newUp, !.headDone = done]} : Store(dst, st)
                /\ endMade' = IF ends THEN [endMade EXCEPT ![edge] = batch.made] ELSE endMade
                /\ wrongDrop' = (wrongDrop \/ (dropped /\ ~stale))
                /\ wrongTake' = (wrongTake \/ (~dropped /\ stale))
                /\ UNCHANGED <<log, globalGen, finished, joinedAt>>

\* Group advances member-by-member EOS drain (sched.rs terminate).
DrainStep(grp) ==
    /\ ~finished
    /\ grp \in Live
    /\ headDone[grp]
    /\ phase[grp] \in {"Running", "Draining"}
    /\ LET curNext == IF phase[grp] = "Running" THEN 0 ELSE drainNext[grp]
       IN /\ curNext < MemberCount[grp]
          /\ phase' = [phase EXCEPT ![grp] = "Draining"]
          /\ drainNext' = [drainNext EXCEPT ![grp] = curNext + 1]
          /\ UNCHANGED <<log, globalGen, finished, applied, groupGen, upMinGen, fullGen, headDone,
                         upEnded, sent, cursorEnd, ring, joinVars, ghosts>>

\* Group finishes draining and emits EOS downstream or marks cursor ended (sched.rs mark_ended).
MarkEnded(grp) ==
    /\ ~finished
    /\ grp \in Live
    /\ headDone[grp]
    /\ phase[grp] = "Draining"
    /\ drainNext[grp] = MemberCount[grp]
    /\ Room(grp)
    /\ Push(grp, TRUE)
    /\ phase' = [phase EXCEPT ![grp] = "Ended"]
    /\ cursorEnd' = [cursorEnd EXCEPT ![grp] =
            IF grp \in TerminalGroups THEN groupGen[grp] ELSE @]
    /\ UNCHANGED <<log, globalGen, finished, applied, groupGen, upMinGen, fullGen, drainNext,
                   headDone, upEnded, sent, joinVars, ghosts>>

\* Control checks whether all terminal groups ended at globalGen (command.rs try_finish).
TryFinish ==
    /\ ~finished
    /\ join \notin {"Staged", "Posted"}
    /\ \A grp \in TerminalGroups : cursorEnd[grp] = globalGen
    /\ finished' = TRUE
    /\ UNCHANGED <<log, globalGen, groupVars, ring, joinVars, ghosts>>

\* Terminal stuttering step once finished so TLC deadlock check catches true deadlocks only.
DoneStutter ==
    /\ finished
    /\ UNCHANGED vars

Next ==
    \/ EmitSeek
    \/ \E scope \in Scopes : EmitBranchFlush(scope)
    \/ JoinCommit
    \/ JoinPost
    \/ JoinCancel
    \/ \E grp \in Groups : ApplyCommands(grp)
    \/ \E grp \in SourceGroups : SourceEmit(grp)
    \/ \E grp \in SourceGroups : SourceFinish(grp)
    \/ \E edge \in Edges : Ingest(edge)
    \/ \E grp \in Groups : DrainStep(grp)
    \/ \E grp \in Groups : MarkEnded(grp)
    \/ TryFinish
    \/ DoneStutter

\* Weak fairness on scheduler and driver progress only (app commands, the join and rows are
\* optional).
Fairness ==
    /\ WF_vars(JoinPost)
    /\ WF_vars(JoinCancel)
    /\ \A grp \in Groups : WF_vars(ApplyCommands(grp))
    /\ \A grp \in SourceGroups : WF_vars(SourceFinish(grp))
    /\ \A edge \in Edges : WF_vars(Ingest(edge))
    /\ \A grp \in Groups : WF_vars(DrainStep(grp))
    /\ \A grp \in Groups : WF_vars(MarkEnded(grp))
    /\ WF_vars(TryFinish)

Spec == Init /\ [][Next]_vars /\ Fairness

\* -------------------- Contract Invariants --------------------

TypeOK ==
    /\ globalGen \in 0..MaxGen
    /\ finished \in BOOLEAN
    /\ Len(log) <= MaxGen + 1
    /\ applied \in [Groups -> 0..(MaxGen + 1)]
    /\ groupGen \in [Groups -> 0..MaxGen]
    /\ upMinGen \in [Edges -> 0..MaxGen]
    /\ fullGen \in [Groups -> 0..MaxGen]
    /\ phase \in [Groups -> {"Running", "Draining", "Ended"}]
    /\ drainNext \in [Groups -> 0..2]
    /\ headDone \in [Groups -> BOOLEAN]
    /\ upEnded \in [Edges -> BOOLEAN]
    /\ \A grp \in Groups : sent[grp] \in 0..MaxRows[grp]
    /\ cursorEnd \in [Groups -> ({PLAYING} \cup (0..MaxGen))]
    /\ linked \in [Edges -> BOOLEAN]
    /\ join \in {"None", "Staged", "Posted", "Done", "Failed"}

\* The assertion at the top of sched.rs terminate, on phase and head_done.
HeadDoneMatchesPhase ==
    \A grp \in Groups : phase[grp] # "Running" => headDone[grp]

\* Group generation never exceeds globalGen and edge min gen never exceeds consumer groupGen.
GenBounds ==
    /\ \A grp \in Groups : groupGen[grp] <= globalGen
    /\ \A edge \in Edges : linked[edge] => upMinGen[edge] <= groupGen[edge[2]]

\* Nothing is dropped that no applied command made stale, no row and no end of stream.
NothingValidDropped == ~wrongDrop

\* Nothing is taken that an applied command had made stale.
NothingStaleTaken == ~wrongTake

\* A link counted as ended took an end that still holds.
EndedLinksHoldTheirEnd ==
    \A edge \in Edges : (linked[edge] /\ upEnded[edge]) => ~Stale(edge, endMade[edge], applied[edge[2]])

\* A finished run means every terminal group is Ended at globalGen with all commands applied, and
\* took the end of every link it holds.
FinishIsSound ==
    finished =>
        /\ \A grp \in TerminalGroups :
            /\ phase[grp] = "Ended"
            /\ cursorEnd[grp] = globalGen
            /\ applied[grp] = Len(log)
        /\ \A edge \in Edges : (edge[2] \in TerminalGroups /\ linked[edge]) => upEnded[edge]

\* Liveness: every finite run eventually finishes without hanging.
EventuallyFinishes == <>(finished = TRUE)

\* Liveness: a posted splice is taken, no run ends around it.
PostedJoinLinks == (join = "Posted") ~> (join = "Done")

\* Negative witness (must fail when checked) proving multi-gen branch flush + finish is reachable.
WitnessNotReached ==
    ~(finished /\ globalGen = MaxGen /\ (\E idx \in 1..Len(log) : log[idx].kind = "BranchFlush"))

\* Negative witness (must fail): a flush of the consumer alone lands between a commit and its
\* splice, and the run still finishes with the join in.
WitnessFlushAheadOfSplice ==
    ~(finished /\ join = "Done" /\ \E idx \in 2..Len(log) :
        log[idx].kind = "Splice" /\ log[idx - 1].kind = "BranchFlush"
        /\ joinedAt < log[idx - 1].gen)

\* -------------------- Concrete Topology Instance --------------------

gSrc1 == "gSrc1"
gSrc2 == "gSrc2"
gJoin == "gJoin"
gSide == "gSide"
gNew == "gNew"

TopoGroups == {gSrc1, gSrc2, gJoin, gSide}
TopoTerminal == {gJoin, gSide}
TopoSources == {gSrc1, gSrc2, gSide}

TopoMemberCount ==
    [grp \in TopoGroups |-> IF grp = gSrc2 THEN 2 ELSE 1]

TopoRows == [grp \in TopoGroups |-> IF grp \in {gSrc1, gSrc2} THEN 1 ELSE 0]

TopoEdges == {<<gSrc1, gJoin>>, <<gSrc2, gJoin>>}

\* Expanded scopes (matching expand_branch_scope in command.rs).
ScopeSrc2Pivot == [
    pivots |-> {<<gSrc2, 1>>},
    flush  |-> {<<gSrc2, 2>>, <<gJoin, 1>>}
]

ScopeSrc1Pivot == [
    pivots |-> {<<gSrc1, 1>>},
    flush  |-> {<<gJoin, 1>>}
]

ScopeJoinOnly == [
    pivots |-> {},
    flush  |-> {<<gJoin, 1>>}
]

TopoScopes == {ScopeSrc2Pivot, ScopeSrc1Pivot, ScopeJoinOnly}

\* 3-group sub-topology for exhaustive MaxGen = 2 (consecutive flushes and seek coalescing).
Topo3Groups == {gSrc1, gSrc2, gJoin}
Topo3Terminal == {gJoin}
Topo3Sources == {gSrc1, gSrc2}
Topo3NoRows == [grp \in Topo3Groups |-> 0]
Topo3Rows == [grp \in Topo3Groups |-> IF grp = gJoin THEN 0 ELSE 1]
Topo3MemberCount == [grp \in Topo3Groups |-> IF grp = gSrc2 THEN 2 ELSE 1]

\* A source joins a running consumer that has one source already.
TopoJoinGroups == {gSrc1, gNew, gJoin}
TopoJoinJoining == {gNew}
TopoJoinTerminal == {gJoin}
TopoJoinSources == {gSrc1, gNew}
TopoJoinMemberCount == [grp \in TopoJoinGroups |-> 1]
\* The end of the source that was there stands for its data, both join sizes stay checkable.
TopoJoinRows == [grp \in TopoJoinGroups |-> IF grp = gNew THEN 1 ELSE 0]
TopoJoinEdges == {<<gSrc1, gJoin>>, <<gNew, gJoin>>}
ScopeNew == [
    pivots |-> {},
    flush  |-> {<<gNew, 1>>, <<gJoin, 1>>}
]
TopoJoinScopes == {ScopeSrc1Pivot, ScopeJoinOnly, ScopeNew}
NoJoin == {}

=============================================================================
