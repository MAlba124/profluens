--------------------------- MODULE TopologySplice ---------------------------
\* Protocol model of live topology changes in core/src/topology.rs,
\* core/src/sched.rs (judge/retire_group/splice) and core/src/command.rs
\* (CommandLog capacity, over_but, try_finish, stop).

EXTENDS Integers, Sequences, FiniteSets

CONSTANTS
    LogCap,
    Mutation

RunGroups == {"gRunA", "gRunB"}
AllGroups == {"gRunA", "gRunB", "gJoin"}

VARIABLES
    log,
    applied,
    live,
    ended,
    stopped,
    finished,
    aborted,
    busy,
    flightActive,
    flyPc,
    attachInOutbox,
    spliceInOutbox,
    rollbackInOutbox,
    stagedSteps,
    gone,
    joinStarted,
    joinPrerolled,
    joinSpliced,
    joinFailed,
    joinFailPc,
    joinTaken,
    busChanged,
    busFailed

vars == <<
    log, applied, live, ended, stopped, finished, aborted,
    busy, flightActive, flyPc,
    attachInOutbox, spliceInOutbox, rollbackInOutbox, stagedSteps, gone,
    joinStarted, joinPrerolled, joinSpliced, joinFailed, joinFailPc, joinTaken,
    busChanged, busFailed
>>

LogHasRoom ==
    LET minApp ==
            IF live = {} THEN Len(log)
            ELSE CHOOSE val \in {applied[grp] : grp \in live} :
                    \A other \in live : val <= applied[other]
    IN (Len(log) - minApp) < LogCap

\* All non-joining live groups have ended (command.rs over_but).
OverButJoining ==
    /\ ~stopped
    /\ \A grp \in (live \ {"gJoin"}) : ended[grp]

\* All live groups have ended (command.rs try_finish).
AllLiveEnded ==
    \A grp \in live : ended[grp]

OutboxEmpty ==
    ~attachInOutbox /\ ~spliceInOutbox /\ ~rollbackInOutbox

Init ==
    /\ log = <<>>
    /\ applied = [grp \in AllGroups |-> 0]
    /\ live = RunGroups
    /\ ended = [grp \in AllGroups |-> FALSE]
    /\ stopped = FALSE
    /\ finished = FALSE
    /\ aborted = FALSE
    /\ busy = FALSE
    /\ flightActive = FALSE
    /\ flyPc = "Idle"
    /\ attachInOutbox = FALSE
    /\ spliceInOutbox = FALSE
    /\ rollbackInOutbox = FALSE
    /\ stagedSteps = {}
    /\ gone = {}
    /\ joinStarted = FALSE
    /\ joinPrerolled = FALSE
    /\ joinSpliced = FALSE
    /\ joinFailed = FALSE
    /\ joinFailPc = "Idle"
    /\ joinTaken = FALSE
    /\ busChanged = 0
    /\ busFailed = 0

\* Commit stages a single topology change: Attach on gRunA, Splice on gRunB, spawn gJoin.
StageChange ==
    /\ ~stopped
    /\ ~busy
    /\ ~flightActive
    /\ busChanged = 0
    /\ busFailed = 0
    /\ ~("gJoin" \in live)
    /\ ~("gJoin" \in gone)
    /\ LET attachPart == IF "gRunA" \in gone THEN {} ELSE {<<"Attach", "gRunA">>}
           splicePart == IF "gRunB" \in gone THEN {} ELSE {<<"Splice", "gRunB">>}
       IN /\ busy' = TRUE
          /\ flightActive' = TRUE
          /\ attachInOutbox' = TRUE
          /\ stagedSteps' = attachPart \cup splicePart
          /\ live' = live \cup {"gJoin"}
          /\ applied' = [applied EXCEPT !["gJoin"] = Len(log)]
          /\ UNCHANGED <<log, ended, stopped, finished, aborted, flyPc,
                         spliceInOutbox, rollbackInOutbox, gone,
                         joinStarted, joinPrerolled, joinSpliced, joinFailed, joinFailPc, joinTaken,
                         busChanged, busFailed>>

\* Post the head of outbox to CommandLog when log has room (topology.rs post).
PostOutbox ==
    /\ busy
    /\ flyPc = "Idle"
    /\ LogHasRoom
    /\ ~OutboxEmpty
    /\ LET step ==
               IF attachInOutbox THEN "Attach"
               ELSE IF spliceInOutbox THEN "Splice"
               ELSE "Rollback"
       IN /\ log' = IF stopped THEN log ELSE Append(log, step)
          /\ attachInOutbox' = IF step = "Attach" THEN FALSE ELSE attachInOutbox
          /\ spliceInOutbox' = IF step = "Splice" THEN FALSE ELSE spliceInOutbox
          /\ rollbackInOutbox' = IF step = "Rollback" THEN FALSE ELSE rollbackInOutbox
          /\ UNCHANGED <<applied, live, ended, stopped, finished, aborted, busy, flightActive,
                         flyPc, stagedSteps, gone, joinStarted, joinPrerolled, joinSpliced,
                         joinFailed, joinFailPc, joinTaken, busChanged, busFailed>>

\* Clear busy once flight, outbox and staged steps are all empty (topology.rs advance).
AdvanceIdle ==
    /\ busy
    /\ flyPc = "Idle"
    /\ ~flightActive
    /\ OutboxEmpty
    /\ stagedSteps = {}
    /\ busy' = FALSE
    /\ UNCHANGED <<log, applied, live, ended, stopped, finished, aborted, flightActive, flyPc,
                   attachInOutbox, spliceInOutbox, rollbackInOutbox, stagedSteps, gone,
                   joinStarted, joinPrerolled, joinSpliced, joinFailed, joinFailPc, joinTaken,
                   busChanged, busFailed>>

\* Fail path of Topology::fly (topology.rs:316-341).
FlyFail ==
    /\ busy
    /\ flightActive
    /\ flyPc = "Idle"
    /\ joinFailPc = "Idle"
    /\ (joinFailed \/ (Mutation # "NoOverButCancel" /\ OverButJoining))
    /\ LET keepAttachBug == Mutation = "NoAttachCleanupOnFail"
           dropAttach == ~keepAttachBug /\ attachInOutbox
           keptSteps ==
               {pair \in stagedSteps :
                   pair[1] # "Splice" /\ ~(dropAttach /\ pair[1] = "Attach")}
           needRollback == ~("gRunA" \in gone)
           rollbackPart == IF needRollback THEN {<<"Rollback", "gRunA">>} ELSE {}
       IN /\ flightActive' = FALSE
          /\ joinFailed' = FALSE
          /\ attachInOutbox' = FALSE
          /\ spliceInOutbox' = FALSE
          /\ rollbackInOutbox' = needRollback
          /\ stagedSteps' = keptSteps \cup rollbackPart
          /\ busFailed' = busFailed + 1
          /\ UNCHANGED <<log, applied, live, ended, stopped, finished, aborted, busy, flyPc,
                         gone, joinStarted, joinPrerolled, joinSpliced, joinFailPc, joinTaken,
                         busChanged>>

\* Step 1 of commit handshake in Topology::fly: set spliced = TRUE before locking failed.
FlyMarkSpliced ==
    /\ busy
    /\ flightActive
    /\ flyPc = "Idle"
    /\ ~stopped
    /\ ~joinFailed
    /\ (Mutation = "NoOverButCancel" \/ ~OverButJoining)
    /\ ~attachInOutbox
    /\ joinStarted
    /\ (joinPrerolled \/ "gRunB" \in gone \/ Mutation = "NoPrerollWait")
    /\ joinSpliced' = TRUE
    /\ flyPc' = "MarkedSpliced"
    /\ UNCHANGED <<log, applied, live, ended, stopped, finished, aborted, busy, flightActive,
                   attachInOutbox, spliceInOutbox, rollbackInOutbox, stagedSteps, gone,
                   joinStarted, joinPrerolled, joinFailed, joinFailPc, joinTaken,
                   busChanged, busFailed>>

\* Step 2 of commit handshake in Topology::fly: lock failed, re-check, commit or roll back.
FlyFinishSplice ==
    /\ flyPc = "MarkedSpliced"
    /\ joinFailPc = "Idle"
    /\ IF joinFailed /\ Mutation # "NoFailRecheckAfterSpliced" THEN
           /\ joinSpliced' = FALSE
           /\ flyPc' = "Idle"
           /\ UNCHANGED <<flightActive, spliceInOutbox, busChanged>>
       ELSE
           /\ flightActive' = FALSE
           /\ spliceInOutbox' = TRUE
           /\ busChanged' = busChanged + 1
           /\ flyPc' = "Idle"
           /\ UNCHANGED joinSpliced
    /\ UNCHANGED <<log, applied, live, ended, stopped, finished, aborted, busy,
                   attachInOutbox, rollbackInOutbox, stagedSteps, gone,
                   joinStarted, joinPrerolled, joinFailed, joinFailPc, joinTaken,
                   busFailed>>

\* Joining group completes Group::open and calls joining.started().
JoinStart ==
    /\ ~stopped
    /\ "gJoin" \in live
    /\ joinFailPc = "Idle"
    /\ ~joinStarted
    /\ joinStarted' = TRUE
    /\ UNCHANGED <<log, applied, live, ended, stopped, finished, aborted, busy, flightActive,
                   flyPc, attachInOutbox, spliceInOutbox, rollbackInOutbox, stagedSteps, gone,
                   joinPrerolled, joinSpliced, joinFailed, joinFailPc, joinTaken,
                   busChanged, busFailed>>

\* Joining group pushes first preroll batch while gRunA is still live and feeding.
JoinPreroll ==
    /\ ~stopped
    /\ "gJoin" \in live
    /\ "gRunA" \in live
    /\ ~ended["gRunA"]
    /\ joinFailPc = "Idle"
    /\ joinStarted
    /\ Mutation # "NeverPrerolls"
    /\ ~joinPrerolled
    /\ ~(<<"Attach", "gRunA">> \in stagedSteps)
    /\ ~attachInOutbox
    /\ joinPrerolled' = TRUE
    /\ UNCHANGED <<log, applied, live, ended, stopped, finished, aborted, busy, flightActive,
                   flyPc, attachInOutbox, spliceInOutbox, rollbackInOutbox, stagedSteps, gone,
                   joinStarted, joinSpliced, joinFailed, joinFailPc, joinTaken,
                   busChanged, busFailed>>

\* Step 1 of pre-splice JoinFail: lock failed, read spliced = FALSE (can race with FlyMarkSpliced).
JoinFailBeginPreSplice ==
    /\ "gJoin" \in live
    /\ joinFailPc = "Idle"
    /\ ~joinSpliced
    /\ joinFailPc' = "ReadNotSpliced"
    /\ UNCHANGED <<log, applied, live, ended, stopped, finished, aborted, busy, flightActive,
                   flyPc, attachInOutbox, spliceInOutbox, rollbackInOutbox, stagedSteps, gone,
                   joinStarted, joinPrerolled, joinSpliced, joinFailed, joinTaken,
                   busChanged, busFailed>>

\* Step 2 of pre-splice JoinFail: write failed = TRUE, release lock, retire gJoin (taken = TRUE).
JoinFailFinishPreSplice ==
    /\ "gJoin" \in live
    /\ joinFailPc = "ReadNotSpliced"
    /\ joinFailPc' = "Idle"
    /\ joinFailed' = TRUE
    /\ joinTaken' = TRUE
    /\ live' = live \ {"gJoin"}
    /\ gone' = gone \cup {"gJoin"}
    /\ stagedSteps' = {pair \in stagedSteps : pair[2] # "gJoin"}
    /\ UNCHANGED <<log, applied, ended, stopped, finished, aborted, busy, flightActive, flyPc,
                   attachInOutbox, spliceInOutbox, rollbackInOutbox,
                   joinStarted, joinPrerolled, joinSpliced,
                   busChanged, busFailed>>

\* Post-splice JoinFail: reads spliced = TRUE (taken = FALSE), aborts the run and retires gJoin.
JoinFailPostSplice ==
    /\ "gJoin" \in live
    /\ joinFailPc = "Idle"
    /\ joinSpliced
    /\ joinTaken' = FALSE
    /\ aborted' = TRUE
    /\ stopped' = TRUE
    /\ live' = live \ {"gJoin"}
    /\ gone' = gone \cup {"gJoin"}
    /\ stagedSteps' = {pair \in stagedSteps : pair[2] # "gJoin"}
    /\ UNCHANGED <<log, applied, ended, finished, busy, flightActive, flyPc,
                   attachInOutbox, spliceInOutbox, rollbackInOutbox,
                   joinStarted, joinPrerolled, joinSpliced, joinFailed, joinFailPc,
                   busChanged, busFailed>>

\* App cancels an in-flight change before splice (topology.rs cancel).
CancelChange ==
    /\ ~stopped
    /\ flightActive
    /\ joinFailPc = "Idle"
    /\ ~joinSpliced
    /\ ~joinFailed
    /\ joinFailed' = TRUE
    /\ UNCHANGED <<log, applied, live, ended, stopped, finished, aborted, busy, flightActive,
                   flyPc, attachInOutbox, spliceInOutbox, rollbackInOutbox, stagedSteps, gone,
                   joinStarted, joinPrerolled, joinSpliced, joinFailPc, joinTaken,
                   busChanged, busFailed>>

\* App requests stop at any time (command.rs stop).
AppStop ==
    /\ ~stopped
    /\ stopped' = TRUE
    /\ UNCHANGED <<log, applied, live, ended, finished, aborted, busy, flightActive, flyPc,
                   attachInOutbox, spliceInOutbox, rollbackInOutbox, stagedSteps, gone,
                   joinStarted, joinPrerolled, joinSpliced, joinFailed, joinFailPc, joinTaken,
                   busChanged, busFailed>>

\* Live group applies next command from CommandLog and takes its part if staged.
GroupApply(grp) ==
    /\ ~stopped
    /\ grp \in live
    /\ (grp # "gJoin" \/ joinFailPc = "Idle")
    /\ applied[grp] < Len(log)
    /\ LET nextIdx == applied[grp] + 1
           step == log[nextIdx]
       IN /\ applied' = [applied EXCEPT ![grp] = nextIdx]
          /\ stagedSteps' = stagedSteps \ {<<step, grp>>}
          /\ UNCHANGED <<log, live, ended, stopped, finished, aborted, busy, flightActive, flyPc,
                         attachInOutbox, spliceInOutbox, rollbackInOutbox, gone,
                         joinStarted, joinPrerolled, joinSpliced, joinFailed, joinFailPc, joinTaken,
                         busChanged, busFailed>>

\* Live group reaches end of stream.
GroupEnd(grp) ==
    /\ ~stopped
    /\ grp \in live
    /\ (grp # "gJoin" \/ joinFailPc = "Idle")
    /\ applied[grp] = Len(log)
    /\ ~ended[grp]
    /\ (grp # "gJoin" \/ joinStarted)
    /\ ended' = [ended EXCEPT ![grp] = TRUE]
    /\ UNCHANGED <<log, applied, live, stopped, finished, aborted, busy, flightActive, flyPc,
                   attachInOutbox, spliceInOutbox, rollbackInOutbox, stagedSteps, gone,
                   joinStarted, joinPrerolled, joinSpliced, joinFailed, joinFailPc, joinTaken,
                   busChanged, busFailed>>

\* Existing group exits/seals and forgets staged parts (command.rs retire + topology.rs forget).
RunGroupRetire(grp) ==
    /\ ~stopped
    /\ grp \in (live \cap RunGroups)
    /\ live' = live \ {grp}
    /\ gone' = gone \cup {grp}
    /\ stagedSteps' = {pair \in stagedSteps : pair[2] # grp}
    /\ UNCHANGED <<log, applied, ended, stopped, finished, aborted, busy, flightActive, flyPc,
                   attachInOutbox, spliceInOutbox, rollbackInOutbox,
                   joinStarted, joinPrerolled, joinSpliced, joinFailed, joinFailPc, joinTaken,
                   busChanged, busFailed>>

\* Control::try_finish (command.rs:1150-1166).
TryFinish ==
    /\ ~stopped
    /\ (Mutation = "FinishIgnoresChanging" \/ ~busy)
    /\ AllLiveEnded
    /\ finished' = TRUE
    /\ stopped' = TRUE
    /\ UNCHANGED <<log, applied, live, ended, aborted, busy, flightActive, flyPc,
                   attachInOutbox, spliceInOutbox, rollbackInOutbox, stagedSteps, gone,
                   joinStarted, joinPrerolled, joinSpliced, joinFailed, joinFailPc, joinTaken,
                   busChanged, busFailed>>

\* Topology::over runs on shutdown once stopped (topology.rs:266-285).
RunOver ==
    /\ stopped
    /\ flyPc = "Idle"
    /\ joinFailPc = "Idle"
    /\ (busy \/ flightActive \/ ~OutboxEmpty \/ stagedSteps # {})
    /\ busy' = FALSE
    /\ flightActive' = FALSE
    /\ attachInOutbox' = FALSE
    /\ spliceInOutbox' = FALSE
    /\ rollbackInOutbox' = FALSE
    /\ stagedSteps' = {}
    /\ busFailed' = IF flightActive THEN busFailed + 1 ELSE busFailed
    /\ UNCHANGED <<log, applied, live, ended, stopped, finished, aborted, flyPc, gone,
                   joinStarted, joinPrerolled, joinSpliced, joinFailed, joinFailPc, joinTaken,
                   busChanged>>

DoneStutter ==
    /\ stopped
    /\ ~busy
    /\ ~flightActive
    /\ flyPc = "Idle"
    /\ joinFailPc = "Idle"
    /\ OutboxEmpty
    /\ stagedSteps = {}
    /\ UNCHANGED vars

Next ==
    \/ StageChange
    \/ PostOutbox
    \/ AdvanceIdle
    \/ FlyFail
    \/ FlyMarkSpliced
    \/ FlyFinishSplice
    \/ JoinStart
    \/ JoinPreroll
    \/ JoinFailBeginPreSplice
    \/ JoinFailFinishPreSplice
    \/ JoinFailPostSplice
    \/ CancelChange
    \/ AppStop
    \/ \E grp \in AllGroups : GroupApply(grp)
    \/ \E grp \in AllGroups : GroupEnd(grp)
    \/ \E grp \in RunGroups : RunGroupRetire(grp)
    \/ TryFinish
    \/ RunOver
    \/ DoneStutter

\* Fairness on driver/scheduler progress (staging, cancel, failure, stop, retire are optional).
\* Without the ends of stream it is a run that may go on forever, as a live source's does.
EndlessFairness ==
    /\ WF_vars(PostOutbox)
    /\ WF_vars(AdvanceIdle)
    /\ WF_vars(FlyFail)
    /\ WF_vars(FlyMarkSpliced)
    /\ WF_vars(FlyFinishSplice)
    /\ WF_vars(JoinStart)
    /\ WF_vars(JoinPreroll)
    /\ WF_vars(JoinFailFinishPreSplice)
    /\ \A grp \in AllGroups : WF_vars(GroupApply(grp))
    /\ WF_vars(TryFinish)
    /\ WF_vars(RunOver)

Fairness == EndlessFairness /\ \A grp \in AllGroups : WF_vars(GroupEnd(grp))

Spec == Init /\ [][Next]_vars /\ Fairness
EndlessSpec == Init /\ [][Next]_vars /\ EndlessFairness

\* -------------------- Contract Invariants --------------------

TypeOK ==
    /\ Len(log) <= 3
    /\ applied \in [AllGroups -> 0..3]
    /\ live \subseteq AllGroups
    /\ ended \in [AllGroups -> BOOLEAN]
    /\ stopped \in BOOLEAN
    /\ finished \in BOOLEAN
    /\ aborted \in BOOLEAN
    /\ busy \in BOOLEAN
    /\ flightActive \in BOOLEAN
    /\ flyPc \in {"Idle", "MarkedSpliced"}
    /\ joinFailPc \in {"Idle", "ReadNotSpliced"}
    /\ busChanged \in 0..2
    /\ busFailed \in 0..2

\* A staged change reports at most one outcome on the bus, never both Changed and ChangeFailed.
SingleOutcome ==
    busChanged + busFailed <= 1

\* Never finish while a topology change is still active or staged.
NeverFinishWhileChanging ==
    finished => (~busy /\ ~flightActive /\ stagedSteps = {} /\ OutboxEmpty)

\* A taken (pre-splice) join failure never coexists with Changed.
PreSpliceFailNeverCommits ==
    (joinTaken /\ busChanged > 0) => FALSE

\* A post-splice join failure is never swallowed silently; it aborts the run.
PostSpliceFailAborts ==
    (joinSpliced /\ ("gJoin" \in gone) /\ ~joinTaken) => aborted

\* Once idle (not busy), nothing remains staged or queued in outbox.
IdleMeansClean ==
    (~busy /\ flyPc = "Idle") => (~flightActive /\ OutboxEmpty /\ stagedSteps = {})

\* Liveness: every run eventually reaches a clean stopped/finished state with no change stuck.
EventuallyTerminatesCleanly ==
    <>(stopped /\ ~busy /\ ~flightActive /\ stagedSteps = {} /\ OutboxEmpty)

\* Liveness: if a change is staged, it eventually resolves to Changed or ChangeFailed.
ChangeEventuallyResolves ==
    flightActive ~> (busChanged + busFailed = 1)

\* What may keep a staged change from being made: a stop, a cancel or failed join, a group gone, or
\* a run group at its end.
Disturbed ==
    \/ stopped
    \/ joinFailed
    \/ gone # {}
    \/ \E grp \in RunGroups : ended[grp]

\* Liveness (EndlessSpec): a change nothing disturbs is made, not just resolved.
UndisturbedChangeIsMade ==
    flightActive ~> (busChanged = 1 \/ Disturbed)

\* A change is made only once the join has data for the consumer it is spliced into.
MadeOnlyPrerolled ==
    busChanged = 1 => (joinPrerolled \/ "gRunB" \in gone)

\* Negative witness (must fail): change committed cleanly after preroll and run finished.
WitnessCommittedAndFinished ==
    ~(finished /\ busChanged = 1 /\ ~busy)

=============================================================================
