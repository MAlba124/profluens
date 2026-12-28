-------------------------- MODULE ControlLifecycle --------------------------
\* Protocol model of Control run entry, early stop, deferred/held seek resolution
\* under full CommandLog backpressure, and try_finish vs Seek serialization
\* (core/src/command.rs).

EXTENDS Integers, Sequences, FiniteSets

CONSTANTS
    LogCap,
    MaxGen,
    Mutation

Groups == {"g1", "g2"}
PLAYING == -1

VARIABLES
    runState,
    stopAsked,
    stopped,
    finished,
    log,
    seekGen,
    indexReady,
    heldSeek,
    seeksIssued,
    applied,
    groupGen,
    cursorEnd

vars == <<
    runState, stopAsked, stopped, finished, log, seekGen,
    indexReady, heldSeek, seeksIssued,
    applied, groupGen, cursorEnd
>>

MinApplied ==
    CHOOSE val \in {applied[grp] : grp \in Groups} :
        \A other \in Groups : val <= applied[other]

LogHasRoom == (Len(log) - MinApplied) < LogCap

Init ==
    /\ runState = "BeforeRun"
    /\ stopAsked = FALSE
    /\ stopped = FALSE
    /\ finished = FALSE
    /\ log = <<>>
    /\ seekGen = 0
    /\ indexReady = FALSE
    /\ heldSeek = FALSE
    /\ seeksIssued = 0
    /\ applied = [grp \in Groups |-> 0]
    /\ groupGen = [grp \in Groups |-> 0]
    /\ cursorEnd = [grp \in Groups |-> PLAYING]

\* Pipeline enters run(), adopting any stop asked before startup (command.rs enter_run).
EnterRun ==
    /\ runState = "BeforeRun"
    /\ runState' = "Running"
    /\ stopped' = IF Mutation = "NoStopAskedCheck" THEN FALSE ELSE stopAsked
    /\ UNCHANGED <<stopAsked, finished, log, seekGen, indexReady, heldSeek,
                   seeksIssued, applied, groupGen, cursorEnd>>

\* App calls Control::stop() before or during a run (command.rs:765-773).
AppStop ==
    /\ ~stopAsked
    /\ ~finished
    /\ stopAsked' = TRUE
    /\ heldSeek' = IF Mutation = "StopKeepsPending" THEN heldSeek ELSE FALSE
    /\ IF runState = "Running" THEN
           /\ stopped' = TRUE
           /\ log' = IF LogHasRoom THEN Append(log, [kind |-> "Stop", gen |-> seekGen]) ELSE log
       ELSE
           /\ UNCHANGED <<stopped, log>>
    /\ UNCHANGED <<runState, finished, seekGen, indexReady, seeksIssued,
                   applied, groupGen, cursorEnd>>

\* App asks for a seek. Before indexReady it is held (SeekPlan::Deferred);
\* once indexReady it appends immediately if log has room and run is active.
AppSeek ==
    /\ runState = "Running"
    /\ ((~stopped /\ ~finished) \/ (Mutation = "SeekAfterFinish" /\ finished))
    /\ seeksIssued < MaxGen
    /\ IF ~indexReady THEN
           /\ ~heldSeek
           /\ heldSeek' = TRUE
           /\ seeksIssued' = seeksIssued + 1
           /\ UNCHANGED <<log, seekGen>>
       ELSE
           /\ LogHasRoom
           /\ seekGen < MaxGen
           /\ seekGen' = seekGen + 1
           /\ log' = Append(log, [kind |-> "Seek", gen |-> seekGen + 1])
           /\ seeksIssued' = seeksIssued + 1
           /\ UNCHANGED heldSeek
    /\ UNCHANGED <<runState, stopAsked, stopped, finished, indexReady,
                   applied, groupGen, cursorEnd>>

\* Demuxer publishes its seek index (triggers resolve_pending in command.rs).
PublishIndex ==
    /\ runState = "Running"
    /\ ~indexReady
    /\ indexReady' = TRUE
    /\ UNCHANGED <<runState, stopAsked, stopped, finished, log, seekGen, heldSeek,
                   seeksIssued, applied, groupGen, cursorEnd>>

\* Control::resolve_pending / retry_held (command.rs:514-543).
ResolveHeld ==
    /\ runState = "Running"
    /\ heldSeek
    /\ (stopped \/ indexReady)
    /\ IF stopped \/ finished THEN
           /\ heldSeek' = FALSE
           /\ UNCHANGED <<log, seekGen>>
       ELSE IF LogHasRoom /\ seekGen < MaxGen THEN
           /\ seekGen' = seekGen + 1
           /\ log' = Append(log, [kind |-> "Seek", gen |-> seekGen + 1])
           /\ heldSeek' = FALSE
       ELSE
           \* Log is full: must keep heldSeek = TRUE so retry_held fires once groups drain log.
           /\ heldSeek' = (Mutation # "DropHeldOnFullLog")
           /\ UNCHANGED <<log, seekGen>>
    /\ UNCHANGED <<runState, stopAsked, stopped, finished, indexReady, seeksIssued,
                   applied, groupGen, cursorEnd>>

\* App appends a non-seek Pause/Resume command to exercise CommandLog fullness.
AppPause ==
    /\ runState = "Running"
    /\ ~stopped
    /\ ~finished
    /\ LogHasRoom
    /\ Len(log) < MaxGen + 1
    /\ log' = Append(log, [kind |-> "Pause", gen |-> seekGen])
    /\ UNCHANGED <<runState, stopAsked, stopped, finished, seekGen, indexReady, heldSeek, seeksIssued, applied, groupGen, cursorEnd>>

\* Group drains one command from CommandLog and advances its cursor (freeing log room).
GroupApply(grp) ==
    /\ runState = "Running"
    /\ ~stopped
    /\ applied[grp] < Len(log)
    /\ LET nextIdx == applied[grp] + 1
           cmd == log[nextIdx]
       IN /\ applied' = [applied EXCEPT ![grp] = nextIdx]
          /\ IF cmd.kind = "Seek" THEN
                 /\ groupGen' = [groupGen EXCEPT ![grp] = cmd.gen]
                 /\ cursorEnd' = [cursorEnd EXCEPT ![grp] = PLAYING]
             ELSE
                 /\ UNCHANGED <<groupGen, cursorEnd>>
          /\ UNCHANGED <<runState, stopAsked, stopped, finished, log, seekGen, indexReady,
                         heldSeek, seeksIssued>>

\* Group finishes its stream at its current groupGen.
GroupEnd(grp) ==
    /\ runState = "Running"
    /\ ~stopped
    /\ applied[grp] = Len(log)
    /\ cursorEnd[grp] # groupGen[grp]
    /\ cursorEnd' = [cursorEnd EXCEPT ![grp] = groupGen[grp]]
    /\ UNCHANGED <<runState, stopAsked, stopped, finished, log, seekGen, indexReady,
                   heldSeek, seeksIssued, applied, groupGen>>

\* Control::try_finish (command.rs:1150-1166).
TryFinish ==
    /\ runState = "Running"
    /\ ~stopped
    /\ ~finished
    /\ IF Mutation = "FinishIgnoresSeekGen" THEN
           \A grp \in Groups : cursorEnd[grp] # PLAYING
       ELSE
           \A grp \in Groups : cursorEnd[grp] = seekGen
    /\ finished' = TRUE
    /\ stopped' = TRUE
    /\ UNCHANGED <<runState, stopAsked, log, seekGen, indexReady, heldSeek,
                   seeksIssued, applied, groupGen, cursorEnd>>

DoneStutter ==
    /\ runState = "Running"
    /\ stopped
    /\ ~heldSeek
    /\ UNCHANGED vars

Next ==
    \/ EnterRun
    \/ AppStop
    \/ AppSeek
    \/ PublishIndex
    \/ ResolveHeld
    \/ AppPause
    \/ \E grp \in Groups : GroupApply(grp)
    \/ \E grp \in Groups : GroupEnd(grp)
    \/ TryFinish
    \/ DoneStutter

\* Fairness on run entry, index publication, held-seek resolution, and group progress.
Fairness ==
    /\ WF_vars(EnterRun)
    /\ WF_vars(PublishIndex)
    /\ WF_vars(ResolveHeld)
    /\ \A grp \in Groups : WF_vars(GroupApply(grp))
    /\ \A grp \in Groups : WF_vars(GroupEnd(grp))
    /\ WF_vars(TryFinish)

Spec == Init /\ [][Next]_vars /\ Fairness

\* -------------------- Contract Invariants --------------------

TypeOK ==
    /\ runState \in {"BeforeRun", "Running"}
    /\ stopAsked \in BOOLEAN
    /\ stopped \in BOOLEAN
    /\ finished \in BOOLEAN
    /\ seekGen \in 0..MaxGen
    /\ indexReady \in BOOLEAN
    /\ heldSeek \in BOOLEAN
    /\ seeksIssued \in 0..MaxGen
    /\ applied \in [Groups -> 0..(MaxGen + 2)]
    /\ groupGen \in [Groups -> 0..MaxGen]
    /\ cursorEnd \in [Groups -> ({PLAYING} \cup (0..MaxGen))]

\* A stop asked before or during a run is always reflected once the run is running.
EarlyStopHonored ==
    (runState = "Running" /\ stopAsked) => stopped

\* Once stopped by AppStop, no held seek lingers pending.
StopClearsHeldSeek ==
    stopAsked => ~heldSeek

\* While the run goes on, every seek asked is committed or still held.
HeldSeekNeverLost ==
    ~stopped => seeksIssued = seekGen + (IF heldSeek THEN 1 ELSE 0)

\* Finished implies stopped, and every group ended at the final seekGen.
FinishMatchesSeekGen ==
    finished =>
        /\ stopped
        /\ \A grp \in Groups : cursorEnd[grp] = seekGen /\ groupGen[grp] = seekGen

\* Liveness: every run eventually stops or finishes cleanly with no lingering held seek.
EventuallyDone ==
    <>(runState = "Running" /\ stopped /\ ~heldSeek)

\* Liveness: a deferred seek either resolves into the log or is cancelled by stop/finish.
HeldSeekEventuallyResolves ==
    heldSeek ~> ~heldSeek

\* Negative witness (must fail): deferred seek held before index, resolved after index, run finishes.
WitnessDeferredSeekResolvedAndFinished ==
    ~(finished /\ indexReady /\ seekGen = 1 /\ ~heldSeek)

=============================================================================
