-------------------------- MODULE BackpressureWake --------------------------
\* Multi-group backpressure, Weave interleave growth, Room Dekker wake handshake,
\* Station eventcount parking, and StallWatch false-stall freedom
\* (core/src/sched.rs, core/src/station.rs, core/src/weave.rs, core/src/level.rs).

EXTENDS Integers, Sequences, FiniteSets

CONSTANTS
    BaseLimit,
    MaxInterleave,
    Mutation

\* Interleaved media stream emitted by gTail: two Track A frames before Track B's first frame,
\* then Track A and Track B finish. Forces Weave growth when BaseLimit = 1 and Track A waits on Track B.
Stream == <<"A", "A", "B", "B", "B">>
TotalA == 2
TotalB == 3
Links == {"A", "B"}
Groups == {"gTail", "gConsA", "gConsB"}

VARIABLES
    prodIdx,
    prodDone,
    ringLen,
    consumed,
    consDone,
    weaveGrowth,
    roomFlag,
    epoch,
    seenEpoch,
    parked,
    tailPc,
    tailBlockedOn,
    consPc,
    falseStall

vars == <<
    prodIdx, prodDone, ringLen, consumed, consDone,
    weaveGrowth, roomFlag, epoch, seenEpoch, parked,
    tailPc, tailBlockedOn, consPc, falseStall
>>

LinkLimit(lnk) ==
    LET grown == BaseLimit + weaveGrowth
    IN IF grown > MaxInterleave THEN MaxInterleave ELSE grown

LinkFull(lnk) ==
    ringLen[lnk] >= LinkLimit(lnk)

\* Sibling link is empty and behind while producer is not done (weave.rs starving).
SiblingStarving(lnk) ==
    LET sib == IF lnk = "A" THEN "B" ELSE "A"
    IN /\ ringLen[sib] = 0
       /\ ~consDone[sib]
       /\ consumed[sib] < consumed[lnk] + ringLen[lnk]

ConsumerOf(lnk) == IF lnk = "A" THEN "gConsA" ELSE "gConsB"
LinkOf(grp) == IF grp = "gConsA" THEN "A" ELSE "B"

\* Station::signal bumps epoch without touching parked (station.rs:120-131).
\* Parker observes epoch >= parked and clears parked = 0 on wakeup.
SignalEpoch(ep, grp) == [ep EXCEPT ![grp] = @ + 1]

Init ==
    /\ prodIdx = 1
    /\ prodDone = FALSE
    /\ ringLen = [lnk \in Links |-> 0]
    /\ consumed = [lnk \in Links |-> 0]
    /\ consDone = [lnk \in Links |-> FALSE]
    /\ weaveGrowth = 0
    /\ roomFlag = [lnk \in Links |-> FALSE]
    /\ epoch = [grp \in Groups |-> 0]
    /\ seenEpoch = [grp \in Groups |-> 0]
    /\ parked = [grp \in Groups |-> 0]
    /\ tailPc = "Sample"
    /\ tailBlockedOn = "None"
    /\ consPc = [lnk \in Links |-> "Sample"]
    /\ falseStall = FALSE

\* ---- Producer (gTail) pass: Sample -> Step (Push / WeaveGrow / RaiseRoom -> Recheck -> Park) ----

TailSample ==
    /\ ~prodDone
    /\ parked["gTail"] = 0
    /\ tailPc = "Sample"
    /\ seenEpoch' = [seenEpoch EXCEPT !["gTail"] = epoch["gTail"]]
    /\ tailPc' = "Work"
    /\ UNCHANGED <<prodIdx, prodDone, ringLen, consumed, consDone, weaveGrowth,
                   roomFlag, epoch, parked, tailBlockedOn, consPc, falseStall>>

\* Push next item when its target link has room, or mark prodDone past end of stream.
TailPushOrEnd ==
    /\ ~prodDone
    /\ parked["gTail"] = 0
    /\ tailPc = "Work"
    /\ IF prodIdx > Len(Stream) THEN
           /\ prodDone' = TRUE
           /\ tailPc' = "Done"
           \* Signal both consumers so neither stays parked waiting for EOS.
           /\ epoch' = [epoch EXCEPT !["gConsA"] = @ + 1, !["gConsB"] = @ + 1]
           /\ UNCHANGED <<prodIdx, ringLen, weaveGrowth, roomFlag, parked, tailBlockedOn>>
       ELSE
           LET lnk == Stream[prodIdx]
               cons == ConsumerOf(lnk)
           IN IF ~LinkFull(lnk) THEN
                  /\ ringLen' = [ringLen EXCEPT ![lnk] = @ + 1]
                  /\ prodIdx' = prodIdx + 1
                  /\ epoch' = SignalEpoch(epoch, cons)
                  /\ tailPc' = "Sample"
                  /\ UNCHANGED <<prodDone, weaveGrowth, roomFlag, parked, tailBlockedOn>>
              ELSE IF Mutation # "NoWeaveGrowth" /\ SiblingStarving(lnk) /\ LinkLimit(lnk) < MaxInterleave THEN
                  \* Weave::full grows interleave limit so starving sibling can be fed (weave.rs:88-114).
                  /\ weaveGrowth' = weaveGrowth + 1
                  /\ tailPc' = "Sample"
                  /\ UNCHANGED <<prodIdx, prodDone, ringLen, roomFlag, epoch, parked, tailBlockedOn>>
              ELSE
                  \* Full link with no weave growth: commit to raising Room flag in next step (non-atomic Dekker!).
                  /\ tailBlockedOn' = lnk
                  /\ tailPc' = "RaiseRoom"
                  /\ UNCHANGED <<prodIdx, prodDone, ringLen, weaveGrowth, roomFlag, epoch, parked>>
    /\ UNCHANGED <<consumed, consDone, seenEpoch, consPc, falseStall>>

\* Raise Room flag after observing full link (non-atomic with LinkFull check: sched.rs:1509).
TailRaiseRoom ==
    /\ ~prodDone
    /\ parked["gTail"] = 0
    /\ tailPc = "RaiseRoom"
    /\ roomFlag' = [roomFlag EXCEPT ![tailBlockedOn] = TRUE]
    /\ tailPc' = IF Mutation = "NoRecheckAfterRoomRaise" THEN "Park" ELSE "Recheck"
    /\ UNCHANGED <<prodIdx, prodDone, ringLen, consumed, consDone, weaveGrowth,
                   epoch, seenEpoch, parked, tailBlockedOn, consPc, falseStall>>

\* Second look after room.raise() (sched.rs:1462-1467).
TailRecheck ==
    /\ ~prodDone
    /\ parked["gTail"] = 0
    /\ tailPc = "Recheck"
    /\ LET lnk == tailBlockedOn
       IN IF ~LinkFull(lnk) THEN
              /\ tailPc' = "Sample"
              /\ tailBlockedOn' = "None"
          ELSE
              /\ tailPc' = "Park"
              /\ UNCHANGED tailBlockedOn
    /\ UNCHANGED <<prodIdx, prodDone, ringLen, consumed, consDone, weaveGrowth,
                   roomFlag, epoch, seenEpoch, parked, consPc, falseStall>>

\* Station::park checks epoch == seenEpoch before sleeping (station.rs:137-160).
TailPark ==
    /\ ~prodDone
    /\ parked["gTail"] = 0
    /\ tailPc = "Park"
    /\ IF epoch["gTail"] = seenEpoch["gTail"] THEN
           /\ parked' = [parked EXCEPT !["gTail"] = seenEpoch["gTail"] + 1]
           /\ tailPc' = "Parked"
       ELSE
           /\ tailPc' = "Sample"
           /\ UNCHANGED parked
    /\ UNCHANGED <<prodIdx, prodDone, ringLen, consumed, consDone, weaveGrowth,
                   roomFlag, epoch, seenEpoch, tailBlockedOn, consPc, falseStall>>

TailResume ==
    /\ ~prodDone
    /\ tailPc = "Parked"
    /\ parked["gTail"] > 0
    /\ epoch["gTail"] >= parked["gTail"]
    /\ parked' = [parked EXCEPT !["gTail"] = 0]
    /\ tailPc' = "Sample"
    /\ tailBlockedOn' = "None"
    /\ UNCHANGED <<prodIdx, prodDone, ringLen, consumed, consDone, weaveGrowth,
                   roomFlag, epoch, seenEpoch, consPc, falseStall>>

\* ---- Consumers (gConsA, gConsB) ----
\* Sync constraint: gConsA waits for gConsB to stay level (consumed["A"] < consumed["B"])
\* while gConsB is still running, modeling an AV sync / muxer barrier across the fan-out.
ConsumerCanDrain(lnk) ==
    IF lnk = "A" THEN
        (consumed["A"] < consumed["B"]) \/ consDone["B"]
    ELSE
        TRUE

ConsSample(lnk) ==
    LET grp == ConsumerOf(lnk)
    IN /\ ~consDone[lnk]
       /\ parked[grp] = 0
       /\ consPc[lnk] = "Sample"
       /\ seenEpoch' = [seenEpoch EXCEPT ![grp] = epoch[grp]]
       /\ consPc' = [consPc EXCEPT ![lnk] = "Work"]
       /\ UNCHANGED <<prodIdx, prodDone, ringLen, consumed, consDone, weaveGrowth,
                      roomFlag, epoch, parked, tailPc, tailBlockedOn, falseStall>>

ConsPop(lnk) ==
    LET grp == ConsumerOf(lnk)
    IN /\ ~consDone[lnk]
       /\ parked[grp] = 0
       /\ consPc[lnk] = "Work"
       /\ ringLen[lnk] > 0
       /\ ConsumerCanDrain(lnk)
       /\ ringLen' = [ringLen EXCEPT ![lnk] = @ - 1]
       /\ consumed' = [consumed EXCEPT ![lnk] = @ + 1]
       /\ consPc' = [consPc EXCEPT ![lnk] = IF Mutation = "NoRoomTakeOnPop" THEN "Sample" ELSE "CheckRoom"]
       \* Wake gConsA if gConsB's progress unblocked sync pacing.
       /\ epoch' = IF lnk = "B" THEN SignalEpoch(epoch, "gConsA") ELSE epoch
       /\ UNCHANGED <<prodIdx, prodDone, consDone, weaveGrowth, roomFlag,
                      seenEpoch, parked, tailPc, tailBlockedOn, falseStall>>

\* Consumer checks room.take() after pop and signals producer if set (sched.rs:1577-1579).
ConsCheckRoom(lnk) ==
    LET grp == ConsumerOf(lnk)
    IN /\ consPc[lnk] = "CheckRoom"
       /\ IF roomFlag[lnk] THEN
              /\ roomFlag' = [roomFlag EXCEPT ![lnk] = FALSE]
              /\ epoch' = SignalEpoch(epoch, "gTail")
          ELSE
              /\ UNCHANGED <<roomFlag, epoch>>
       /\ consPc' = [consPc EXCEPT ![lnk] = "Sample"]
       /\ UNCHANGED <<prodIdx, prodDone, ringLen, consumed, consDone, weaveGrowth,
                      seenEpoch, parked, tailPc, tailBlockedOn, falseStall>>

ConsEndOrPark(lnk) ==
    LET grp == ConsumerOf(lnk)
    IN /\ ~consDone[lnk]
       /\ parked[grp] = 0
       /\ consPc[lnk] = "Work"
       /\ (ringLen[lnk] = 0 \/ ~ConsumerCanDrain(lnk))
       /\ IF prodDone /\ ringLen[lnk] = 0 THEN
              /\ consDone' = [consDone EXCEPT ![lnk] = TRUE]
              /\ consPc' = [consPc EXCEPT ![lnk] = "Done"]
              /\ epoch' = IF lnk = "B" THEN SignalEpoch(epoch, "gConsA") ELSE epoch
              /\ UNCHANGED parked
          ELSE IF epoch[grp] = seenEpoch[grp] THEN
              /\ parked' = [parked EXCEPT ![grp] = seenEpoch[grp] + 1]
              /\ consPc' = [consPc EXCEPT ![lnk] = "Parked"]
              /\ UNCHANGED <<consDone, epoch>>
          ELSE
              /\ consPc' = [consPc EXCEPT ![lnk] = "Sample"]
              /\ UNCHANGED <<consDone, epoch, parked>>
       /\ UNCHANGED <<prodIdx, prodDone, ringLen, consumed, weaveGrowth,
                      roomFlag, seenEpoch, tailPc, tailBlockedOn, falseStall>>

ConsResume(lnk) ==
    LET grp == ConsumerOf(lnk)
    IN /\ ~consDone[lnk]
       /\ consPc[lnk] = "Parked"
       /\ parked[grp] > 0
       /\ epoch[grp] >= parked[grp]
       /\ parked' = [parked EXCEPT ![grp] = 0]
       /\ consPc' = [consPc EXCEPT ![lnk] = "Sample"]
       /\ UNCHANGED <<prodIdx, prodDone, ringLen, consumed, consDone, weaveGrowth,
                      roomFlag, epoch, seenEpoch, tailPc, tailBlockedOn, falseStall>>

\* ---- StallWatch probe (station.rs at_rest + command.rs resting) ----
\* A group is at rest only when parked != 0 AND epoch == parked - 1 (unsignaled).
GroupAtRest(grp) ==
    /\ parked[grp] > 0
    /\ (Mutation = "NoEpochCheckInStall" \/ epoch[grp] = parked[grp] - 1)

\* StallWatch checks if all active groups are simultaneously at rest.
\* In a healthy run this must never declare a false stall while progress is still possible.
StallCheck ==
    /\ ~(prodDone /\ consDone["A"] /\ consDone["B"])
    /\ \A grp \in Groups :
           (grp = "gTail" /\ prodDone)
        \/ (grp # "gTail" /\ consDone[LinkOf(grp)])
        \/ GroupAtRest(grp)
    /\ falseStall' = TRUE
    /\ UNCHANGED <<prodIdx, prodDone, ringLen, consumed, consDone, weaveGrowth,
                   roomFlag, epoch, seenEpoch, parked, tailPc, tailBlockedOn, consPc>>

DoneStutter ==
    /\ prodDone
    /\ consDone["A"]
    /\ consDone["B"]
    /\ UNCHANGED vars

Next ==
    \/ TailSample
    \/ TailPushOrEnd
    \/ TailRaiseRoom
    \/ TailRecheck
    \/ TailPark
    \/ TailResume
    \/ \E lnk \in Links : ConsSample(lnk)
    \/ \E lnk \in Links : ConsPop(lnk)
    \/ \E lnk \in Links : ConsCheckRoom(lnk)
    \/ \E lnk \in Links : ConsEndOrPark(lnk)
    \/ \E lnk \in Links : ConsResume(lnk)
    \/ StallCheck
    \/ DoneStutter

Fairness ==
    /\ WF_vars(TailSample)
    /\ WF_vars(TailPushOrEnd)
    /\ WF_vars(TailRaiseRoom)
    /\ WF_vars(TailRecheck)
    /\ WF_vars(TailPark)
    /\ WF_vars(TailResume)
    /\ \A lnk \in Links : WF_vars(ConsSample(lnk))
    /\ \A lnk \in Links : WF_vars(ConsPop(lnk))
    /\ \A lnk \in Links : WF_vars(ConsCheckRoom(lnk))
    /\ \A lnk \in Links : WF_vars(ConsEndOrPark(lnk))
    /\ \A lnk \in Links : WF_vars(ConsResume(lnk))

Spec == Init /\ [][Next]_vars /\ Fairness

\* -------------------- Contract Invariants --------------------

TypeOK ==
    /\ prodIdx \in 1..(Len(Stream) + 1)
    /\ prodDone \in BOOLEAN
    /\ ringLen \in [Links -> 0..MaxInterleave]
    /\ consumed \in [Links -> 0..3]
    /\ consDone \in [Links -> BOOLEAN]
    /\ weaveGrowth \in 0..MaxInterleave
    /\ roomFlag \in [Links -> BOOLEAN]
    /\ tailPc \in {"Sample", "Work", "RaiseRoom", "Recheck", "Park", "Parked", "Done"}
    /\ tailBlockedOn \in {"None", "A", "B"}
    /\ consPc \in [Links -> {"Sample", "Work", "CheckRoom", "Parked", "Done"}]
    /\ falseStall \in BOOLEAN

\* Ring fill never exceeds the current grown link limit.
LinkBoundRespected ==
    \A lnk \in Links : ringLen[lnk] <= LinkLimit(lnk)

\* Weave growth never exceeds MaxInterleave.
WeaveBounded ==
    \A lnk \in Links : LinkLimit(lnk) <= MaxInterleave

\* Conservation: once all groups finish, every emitted frame was consumed exactly once.
ExactConservation ==
    (prodDone /\ consDone["A"] /\ consDone["B"]) =>
        (consumed["A"] = TotalA /\ consumed["B"] = TotalB /\ ringLen["A"] = 0 /\ ringLen["B"] = 0)

\* Healthy backpressure never trips StallWatch.
NoFalseStall == ~falseStall

\* Liveness: no lost wakeups, no interleave deadlock, all items delivered and consumers finish.
EventuallyAllDelivered ==
    <>(prodDone /\ consDone["A"] /\ consDone["B"] /\ consumed["A"] = TotalA /\ consumed["B"] = TotalB)

\* Negative witness (must fail): Weave actually had to grow and all items finished.
WitnessWeaveGrewAndFinished ==
    ~(weaveGrowth > 0 /\ prodDone /\ consDone["A"] /\ consDone["B"])

=============================================================================
