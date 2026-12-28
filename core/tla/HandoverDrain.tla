--------------------------- MODULE HandoverDrain ---------------------------
\* Protocol model of upstream link handover (queue_behind / hand_over /
\* hand_over_dead) racing with Seek, Leave::Drain/Cut, and Station parking
\* (core/src/sched.rs:1300-1340, 1630-1745).

EXTENDS Integers, Sequences, FiniteSets

CONSTANTS
    MaxGen,
    Mutation

\* The queued producer gives another format than the one that leaves.
OldFormat == "A"
NewFormat == "B"

VARIABLES
    globalGen,
    oldPhase,
    oldClosed,
    oldRing,
    newPhase,
    newGen,
    newClosed,
    newRing,
    sinkGen,
    sinkHeadDone,
    sinkPhase,
    sinkEpoch,
    sinkSeen,
    sinkParked,
    sinkHasNext,
    sinkOnNew,
    sinkDelivered,
    sinkTold          \* What the last FormatChange told the element

vars == <<
    globalGen,
    oldPhase, oldClosed, oldRing,
    newPhase, newGen, newClosed, newRing,
    sinkGen, sinkHeadDone, sinkPhase,
    sinkEpoch, sinkSeen, sinkParked,
    sinkHasNext, sinkOnNew, sinkDelivered,
    sinkTold
>>

Init ==
    /\ globalGen = 0
    /\ oldPhase = "Running"
    /\ oldClosed = FALSE
    /\ oldRing = <<>>
    /\ newPhase = "Running"
    /\ newGen = 0
    /\ newClosed = FALSE
    /\ newRing = <<>>
    /\ sinkGen = 0
    /\ sinkHeadDone = FALSE
    /\ sinkPhase = "Running"
    /\ sinkEpoch = 0
    /\ sinkSeen = 0
    /\ sinkParked = 0
    \* Splice queued new producer's UpLink behind old producer's UpLink (queue_behind).
    /\ sinkHasNext = TRUE
    /\ sinkOnNew = FALSE
    /\ sinkDelivered = 0
    /\ sinkTold = OldFormat

\* App issues a full-pipeline Seek (bumps globalGen, wakes sink).
EmitSeek ==
    /\ globalGen < MaxGen
    /\ sinkPhase # "Ended"
    /\ globalGen' = globalGen + 1
    /\ sinkEpoch' = sinkEpoch + 1
    /\ UNCHANGED <<oldPhase, oldClosed, oldRing, newPhase, newGen, newClosed, newRing,
                   sinkGen, sinkHeadDone, sinkPhase, sinkSeen, sinkParked,
                   sinkHasNext, sinkOnNew, sinkDelivered,
                   sinkTold>>

\* Old leaving producer pushes EOS at its current gen (0) and exits, closing oldRing.
OldFinishAndClose ==
    /\ oldPhase = "Running"
    /\ ~oldClosed
    /\ oldPhase' = "Ended"
    /\ oldClosed' = TRUE
    /\ oldRing' = Append(oldRing, [gen |-> 0, eos |-> TRUE])
    /\ sinkEpoch' = sinkEpoch + 1
    /\ UNCHANGED <<globalGen, newPhase, newGen, newClosed, newRing,
                   sinkGen, sinkHeadDone, sinkPhase, sinkSeen, sinkParked,
                   sinkHasNext, sinkOnNew, sinkDelivered,
                   sinkTold>>

\* Old producer is cut immediately without EOS (Leave::Cut closes oldRing).
OldCutClose ==
    /\ oldPhase = "Running"
    /\ ~oldClosed
    /\ oldPhase' = "Ended"
    /\ oldClosed' = TRUE
    /\ sinkEpoch' = sinkEpoch + 1
    /\ UNCHANGED <<globalGen, oldRing, newPhase, newGen, newClosed, newRing,
                   sinkGen, sinkHeadDone, sinkPhase, sinkSeen, sinkParked,
                   sinkHasNext, sinkOnNew, sinkDelivered,
                   sinkTold>>

\* New producer pushes its payload + EOS at globalGen and exits, closing newRing.
NewProduceAndEnd ==
    /\ newPhase = "Running"
    /\ ~newClosed
    /\ newPhase' = "Ended"
    /\ newGen' = globalGen
    /\ newClosed' = TRUE
    /\ newRing' = Append(newRing, [gen |-> globalGen, eos |-> TRUE])
    /\ sinkEpoch' = sinkEpoch + 1
    /\ UNCHANGED <<globalGen, oldPhase, oldClosed, oldRing,
                   sinkGen, sinkHeadDone, sinkPhase, sinkSeen, sinkParked,
                   sinkHasNext, sinkOnNew, sinkDelivered,
                   sinkTold>>

\* New producer revives on a later Seek (globalGen > newGen) and re-emits EOS.
NewReviveOnSeek ==
    /\ newPhase = "Ended"
    /\ globalGen > newGen
    /\ ~sinkHeadDone
    /\ newPhase' = "Running"
    /\ newClosed' = FALSE
    /\ UNCHANGED <<globalGen, oldPhase, oldClosed, oldRing, newGen, newRing,
                   sinkGen, sinkHeadDone, sinkPhase, sinkEpoch, sinkSeen, sinkParked,
                   sinkHasNext, sinkOnNew, sinkDelivered,
                   sinkTold>>

\* Mirror feed_linear's while-loop: discard all leading stale batches on `seq`.
RECURSIVE DrainStale(_, _)
DrainStale(seq, gen) ==
    IF Len(seq) = 0 THEN <<>>
    ELSE IF Head(seq).gen < gen THEN DrainStale(Tail(seq), gen)
    ELSE seq

\* Sink executes one scheduler pass: sample epoch, apply Seek, run feed (hand_over_dead + drain),
\* then either terminate or park if !progressed (sched.rs:825-865, 1690-1745).
SinkPass ==
    /\ sinkPhase # "Ended"
    /\ sinkParked = 0
    /\ LET seen == sinkEpoch
           \* Top of pass: apply pending Seek if any.
           seekApplied == sinkGen < globalGen
           curGen == globalGen
           curHeadDone == IF seekApplied THEN FALSE ELSE sinkHeadDone
           \* Step 1: hand_over_dead() BEFORE feed.
           preHandover ==
               ~sinkOnNew /\ sinkHasNext /\ oldClosed /\ oldRing = <<>>
           onNew1 == sinkOnNew \/ preHandover
           hasNext1 == IF preHandover THEN FALSE ELSE sinkHasNext
           \* Step 2: drain leading stale batches from active ring, then pop one fresh batch if any.
           activeAfterStale == DrainStale(IF onNew1 THEN newRing ELSE oldRing, curGen)
           hasFresh == Len(activeAfterStale) > 0
           batch == IF hasFresh THEN Head(activeAfterStale) ELSE [gen |-> 0, eos |-> FALSE]
           oldRing1 == IF ~onNew1 THEN (IF hasFresh THEN Tail(activeAfterStale) ELSE activeAfterStale)
                       ELSE oldRing
           newRing1 == IF onNew1 THEN (IF hasFresh THEN Tail(activeAfterStale) ELSE activeAfterStale)
                       ELSE newRing
           \* Fresh EOS on oldRing with next queued performs handover; on newRing sets headDone.
           eosHandover == ~onNew1 /\ hasFresh /\ batch.eos /\ hasNext1
           onNew2 == onNew1 \/ eosHandover
           hasNext2 == IF eosHandover THEN FALSE ELSE hasNext1
           headDone2 == IF onNew1 /\ hasFresh /\ batch.eos THEN TRUE ELSE curHeadDone
           delivered2 == IF onNew1 /\ hasFresh /\ batch.eos THEN sinkDelivered + 1 ELSE sinkDelivered
           \* Step 3 (FIXED): hand_over_dead() AFTER feed drained stale batches from oldRing!
           postHandover ==
               Mutation # "HandoverBeforeFeed"
               /\ ~onNew2 /\ hasNext2 /\ oldClosed /\ oldRing1 = <<>>
           onNew3 == onNew2 \/ postHandover
           hasNext3 == IF postHandover THEN FALSE ELSE hasNext2
           \* Progress flag (sched.rs: stale ingest returns Ok(false) so progressed = FALSE!).
           progressed ==
               hasFresh
               \/ (Mutation \notin {"HandoverBeforeFeed", "NoProgressOnHandover"}
                   /\ (preHandover \/ postHandover))
           endNow == headDone2
           willPark == ~endNow /\ ~progressed /\ (sinkEpoch = seen)
       IN /\ sinkGen' = curGen
          /\ sinkSeen' = seen
          /\ sinkOnNew' = onNew3
          /\ sinkHasNext' = hasNext3
          /\ oldRing' = oldRing1
          /\ newRing' = newRing1
          /\ sinkHeadDone' = headDone2
          /\ sinkDelivered' = delivered2
          \* The end that hands over carries the FormatChange, off a dead link it is queued alone.
          /\ sinkTold' = IF eosHandover \/ (Mutation # "DeadHandoverTellsNothing" /\ onNew3)
                         THEN NewFormat ELSE sinkTold
          /\ sinkPhase' = IF endNow THEN "Ended" ELSE "Running"
          /\ sinkParked' = IF willPark THEN seen + 1 ELSE 0
          /\ UNCHANGED <<globalGen, oldPhase, oldClosed, newPhase, newGen, newClosed, sinkEpoch>>

\* Parked sink wakes when its Station epoch advanced past parked - 1.
SinkWake ==
    /\ sinkParked > 0
    /\ sinkEpoch >= sinkParked
    /\ sinkParked' = 0
    /\ UNCHANGED <<globalGen, oldPhase, oldClosed, oldRing, newPhase, newGen, newClosed, newRing,
                   sinkGen, sinkHeadDone, sinkPhase, sinkEpoch, sinkSeen,
                   sinkHasNext, sinkOnNew, sinkDelivered,
                   sinkTold>>

DoneStutter ==
    /\ sinkPhase = "Ended"
    /\ UNCHANGED vars

Next ==
    \/ EmitSeek
    \/ OldFinishAndClose
    \/ OldCutClose
    \/ NewProduceAndEnd
    \/ NewReviveOnSeek
    \/ SinkPass
    \/ SinkWake
    \/ DoneStutter

Fairness ==
    /\ WF_vars(OldFinishAndClose)
    /\ WF_vars(NewProduceAndEnd)
    /\ WF_vars(NewReviveOnSeek)
    /\ WF_vars(SinkPass)
    /\ WF_vars(SinkWake)

Spec == Init /\ [][Next]_vars /\ Fairness

\* -------------------- Contract Invariants --------------------

TypeOK ==
    /\ globalGen \in 0..MaxGen
    /\ oldPhase \in {"Running", "Ended"}
    /\ oldClosed \in BOOLEAN
    /\ newPhase \in {"Running", "Ended"}
    /\ newClosed \in BOOLEAN
    /\ sinkGen \in 0..MaxGen
    /\ sinkHeadDone \in BOOLEAN
    /\ sinkPhase \in {"Running", "Ended"}
    /\ sinkHasNext \in BOOLEAN
    /\ sinkOnNew \in BOOLEAN
    /\ sinkTold \in {OldFormat, NewFormat}

\* Sink never ends before handing over to the new link and receiving its fresh EOS.
EndsOnlyOnNew ==
    sinkPhase = "Ended" => (sinkOnNew /\ sinkDelivered >= 1)

\* The element is told of the new producer's format whichever way the link was handed over.
ToldItsFormat == sinkOnNew => sinkTold = NewFormat

\* Liveness: sink never parks permanently on a dead old ring while new link has data/EOS.
EventuallyHandsOverAndEnds ==
    <>(sinkPhase = "Ended" /\ sinkOnNew)

\* Negative witness (must fail): Seek happened, oldRing closed, handover completed and sink ended.
WitnessSeekAndHandoverEnded ==
    ~(sinkPhase = "Ended" /\ sinkOnNew /\ globalGen = MaxGen /\ oldClosed)

=============================================================================
