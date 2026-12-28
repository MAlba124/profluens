-------------------------- MODULE MemoryPoolRegion --------------------------
\* Protocol model of core/src/memory.rs lock-free Region return stack,
\* WANT / CLOSED / DETACHED handshakes, two-step close-vs-drain exact-once unmap,
\* and Starved/Station Dekker wakeups (memory.rs:600-965, 1170-1280, station.rs).

EXTENDS Integers, FiniteSets

CONSTANTS
    Mutation

Slots == {"s1", "s2"}
MaxSlots == 2

VARIABLES
    \* Region state
    freeSet,          \* Slots currently in the pool-locked free stack
    returnStack,      \* Slots pushed onto lock-free head return stack
    headClosed,       \* Step 1 of close(): head swapped to CLOSED
    headWant,         \* Whether WANT bit is set on head
    closePending,     \* Between close() swap(CLOSED) and state.fetch_add(DETACHED + out)
    closeOut,         \* Local h.out computed after swap(CLOSED) + fold
    detached,         \* Step 2 of close(): DETACHED bit set on region.state
    stateCount,       \* Signed release counter in region.state (-2..2)
    unmaps,           \* Number of times unmap(region) has been called
    useAfterUnmap,    \* Safety witness: touched region memory after unmap
    \* Pool accounting + Starved wakeups
    poolOut,          \* Pool's tracked out count (may lag behind returnStack/drained)
    drainedCount,     \* Atomic pool.drained[0] counter
    starvedAny,       \* Starved.any atomic flag
    starvedList,      \* Whether acquirer's station is in Starved.list
    \* Acquirer Station eventcount
    epoch,
    seenEpoch,
    parked,
    \* Acquirer state machine
    acqPc,            \* Sample -> Try -> Enlist -> Retry -> Park -> Parked -> Done
    acqGotSlot,       \* TRUE once starved acquirer successfully got a slot
    \* Per-slot holder state machine
    holderPc,         \* Held -> RelWake -> Done | DrainNote -> DrainWake -> DrainSub -> Done
    holderSawWant     \* Whether holder observed WANT before/at CAS

vars == <<
    freeSet, returnStack, headClosed, headWant, closePending, closeOut,
    detached, stateCount, unmaps, useAfterUnmap,
    poolOut, drainedCount, starvedAny, starvedList,
    epoch, seenEpoch, parked,
    acqPc, acqGotSlot,
    holderPc, holderSawWant
>>

\* Start in the contended state: both slots are held out (pool at cap MaxSlots=2),
\* and an acquirer arrives needing a slot while holders release and/or pool closes the region.
Init ==
    /\ freeSet = {}
    /\ returnStack = {}
    /\ headClosed = FALSE
    /\ headWant = FALSE
    /\ closePending = FALSE
    /\ closeOut = 0
    /\ detached = FALSE
    /\ stateCount = 0
    /\ unmaps = 0
    /\ useAfterUnmap = FALSE
    /\ poolOut = 2
    /\ drainedCount = 0
    /\ starvedAny = FALSE
    /\ starvedList = FALSE
    /\ epoch = 0
    /\ seenEpoch = 0
    /\ parked = 0
    /\ acqPc = "Sample"
    /\ acqGotSlot = FALSE
    /\ holderPc = [slot \in Slots |-> "Held"]
    /\ holderSawWant = [slot \in Slots |-> FALSE]

\* ---- Acquirer pass: Sample -> Try -> (if full) Enlist -> Retry -> Park -> Wake ----

AcqSample ==
    /\ ~acqGotSlot
    /\ parked = 0
    /\ acqPc = "Sample"
    /\ seenEpoch' = epoch
    /\ acqPc' = "Try"
    /\ UNCHANGED <<freeSet, returnStack, headClosed, headWant, closePending, closeOut,
                   detached, stateCount, unmaps, useAfterUnmap,
                   poolOut, drainedCount, starvedAny, starvedList,
                   epoch, parked, acqGotSlot, holderPc, holderSawWant>>

\* Acquirer takes pool lock (cannot run while closePending holds the lock),
\* folds returnStack (if still attached) and drainedCount, and acquires if poolOut < MaxSlots.
AcqTry ==
    /\ ~acqGotSlot
    /\ ~closePending
    /\ parked = 0
    /\ acqPc \in {"Try", "Retry"}
    /\ LET foldedReturn == IF ~headClosed THEN Cardinality(returnStack) ELSE 0
           newFree == IF ~headClosed THEN freeSet \cup returnStack ELSE freeSet
           newReturn == IF ~headClosed THEN {} ELSE returnStack
           newOut == poolOut - foldedReturn - drainedCount
           \* take() returns early when head == END (memory.rs:630); only sets keep when folding.
           newWant == IF ~headClosed /\ returnStack # {} THEN starvedAny ELSE headWant
           canServe == newOut < MaxSlots
       IN /\ freeSet' = newFree
          /\ returnStack' = newReturn
          /\ headWant' = newWant
          /\ drainedCount' = 0
          /\ poolOut' = IF canServe THEN newOut + 1 ELSE newOut
          /\ acqGotSlot' = canServe
          /\ acqPc' = IF canServe THEN "Done"
                      ELSE IF acqPc = "Try" THEN "Enlist"
                      ELSE "Park"
          /\ UNCHANGED <<headClosed, closePending, closeOut, detached, stateCount,
                         unmaps, useAfterUnmap, starvedAny, starvedList,
                         epoch, seenEpoch, parked, holderPc, holderSawWant>>

\* PoolInner::enlist: enlist station, raise(head) to set WANT and fold returns, fold_drained.
AcqEnlist ==
    /\ ~acqGotSlot
    /\ ~closePending
    /\ parked = 0
    /\ acqPc = "Enlist"
    /\ LET doFold == ~headClosed /\ Mutation # "EnlistDoesNotFold"
           foldedReturn == IF doFold THEN Cardinality(returnStack) ELSE 0
           newFree == IF doFold THEN freeSet \cup returnStack ELSE freeSet
           \* raise() always swaps head to END|WANT; forgetting fold() loses the returned slots!
           newReturn == IF ~headClosed THEN {} ELSE returnStack
           newWant == IF ~headClosed
                      THEN (IF Mutation = "NoWantOnRaise" THEN FALSE ELSE TRUE)
                      ELSE headWant
           newOut == poolOut - foldedReturn - drainedCount
       IN /\ starvedList' = TRUE
          /\ starvedAny' = TRUE
          /\ freeSet' = newFree
          /\ returnStack' = newReturn
          /\ headWant' = newWant
          /\ drainedCount' = 0
          /\ poolOut' = newOut
          /\ acqPc' = "Retry"
          /\ UNCHANGED <<headClosed, closePending, closeOut, detached, stateCount,
                         unmaps, useAfterUnmap, epoch, seenEpoch, parked,
                         acqGotSlot, holderPc, holderSawWant>>

\* Station::park: sleep if epoch == seenEpoch, else loop back to Sample.
AcqPark ==
    /\ ~acqGotSlot
    /\ parked = 0
    /\ acqPc = "Park"
    /\ IF epoch = seenEpoch THEN
           /\ parked' = seenEpoch + 1
           /\ acqPc' = "Parked"
       ELSE
           /\ acqPc' = "Sample"
           /\ UNCHANGED parked
    /\ UNCHANGED <<freeSet, returnStack, headClosed, headWant, closePending, closeOut,
                   detached, stateCount, unmaps, useAfterUnmap,
                   poolOut, drainedCount, starvedAny, starvedList,
                   epoch, seenEpoch, acqGotSlot, holderPc, holderSawWant>>

AcqWake ==
    /\ ~acqGotSlot
    /\ acqPc = "Parked"
    /\ parked > 0
    /\ epoch >= parked
    /\ parked' = 0
    /\ acqPc' = "Sample"
    /\ UNCHANGED <<freeSet, returnStack, headClosed, headWant, closePending, closeOut,
                   detached, stateCount, unmaps, useAfterUnmap,
                   poolOut, drainedCount, starvedAny, starvedList,
                   epoch, seenEpoch, acqGotSlot, holderPc, holderSawWant>>

\* ---- Two-step close() under pool lock (memory.rs:849-858) ----
\* Step 1: swap head -> CLOSED and fold returnStack into h.out.
\* Holders can race between Step 1 and Step 2, seeing CLOSED and decrementing stateCount below 0!
CloseSwapHead ==
    /\ ~headClosed
    /\ ~closePending
    /\ ~detached
    /\ LET folded == IF Mutation = "CloseForgetsFold" THEN 0 ELSE Cardinality(returnStack)
           heldOutBefore == Cardinality(Slots) - Cardinality(freeSet)
           heldOutAfter == heldOutBefore - folded
       IN /\ headClosed' = TRUE
          /\ headWant' = FALSE
          /\ returnStack' = {}
          /\ freeSet' = {}
          /\ poolOut' = poolOut - folded
          /\ closePending' = TRUE
          /\ closeOut' = heldOutAfter
          /\ UNCHANGED <<detached, stateCount, unmaps, useAfterUnmap,
                         drainedCount, starvedAny, starvedList,
                         epoch, seenEpoch, parked, acqPc, acqGotSlot,
                         holderPc, holderSawWant>>

\* Step 2: r.state.fetch_add(DETACHED + h.out); unmap iff result lands on DETACHED (newState = 0).
CloseDetachState ==
    /\ closePending
    /\ LET newState == stateCount + closeOut
           doUnmap == IF Mutation = "WrongUnmapCheck"
                      THEN (closeOut = 0)
                      ELSE (newState = 0)
       IN /\ closePending' = FALSE
          /\ closeOut' = 0
          /\ detached' = TRUE
          /\ stateCount' = newState
          /\ unmaps' = IF doUnmap THEN unmaps + 1 ELSE unmaps
          /\ UNCHANGED <<freeSet, returnStack, headClosed, headWant, useAfterUnmap,
                         poolOut, drainedCount, starvedAny, starvedList,
                         epoch, seenEpoch, parked, acqPc, acqGotSlot,
                         holderPc, holderSawWant>>

\* ---- Slot Holders releasing buffers (release -> give_back / drain in memory.rs:878-950) ----

HolderGiveBack(slot) ==
    /\ holderPc[slot] = "Held"
    /\ LET badRead == unmaps > 0
       IN /\ useAfterUnmap' = (useAfterUnmap \/ badRead)
          /\ IF headClosed THEN
                 /\ holderPc' = [holderPc EXCEPT ![slot] = "DrainNote"]
                 /\ UNCHANGED <<returnStack, headWant, holderSawWant>>
             ELSE
                 /\ returnStack' = returnStack \cup {slot}
                 /\ headWant' = FALSE
                 /\ holderSawWant' = [holderSawWant EXCEPT ![slot] = headWant]
                 /\ holderPc' = [holderPc EXCEPT ![slot] = IF headWant THEN "RelWake" ELSE "Done"]
          /\ UNCHANGED <<freeSet, headClosed, closePending, closeOut, detached, stateCount, unmaps,
                         poolOut, drainedCount, starvedAny, starvedList,
                         epoch, seenEpoch, parked, acqPc, acqGotSlot>>

\* Holder saw WANT during give_back: wakes Starved via pinned Arc<PoolInner> (never touches region!).
HolderWakeWanted(slot) ==
    /\ holderPc[slot] = "RelWake"
    /\ holderPc' = [holderPc EXCEPT ![slot] = "Done"]
    /\ IF starvedAny THEN
           /\ starvedAny' = FALSE
           /\ starvedList' = FALSE
           /\ epoch' = IF starvedList THEN epoch + 1 ELSE epoch
       ELSE
           /\ UNCHANGED <<starvedAny, starvedList, epoch>>
    /\ UNCHANGED <<freeSet, returnStack, headClosed, headWant, closePending, closeOut,
                   detached, stateCount, unmaps, useAfterUnmap,
                   poolOut, drainedCount, seenEpoch, parked, acqPc, acqGotSlot, holderSawWant>>

\* Step 1 of drain(): note_drained increments pool.drained[0].
HolderDrainNote(slot) ==
    /\ holderPc[slot] = "DrainNote"
    /\ useAfterUnmap' = (useAfterUnmap \/ unmaps > 0)
    /\ drainedCount' = drainedCount + 1
    /\ holderPc' = [holderPc EXCEPT ![slot] =
            IF Mutation = "NoWakeOnDrain" THEN "DrainSub" ELSE "DrainWake"]
    /\ UNCHANGED <<freeSet, returnStack, headClosed, headWant, closePending, closeOut,
                   detached, stateCount, unmaps, poolOut, starvedAny, starvedList,
                   epoch, seenEpoch, parked, acqPc, acqGotSlot, holderSawWant>>

\* Step 2 of drain(): after SeqCst fence, call starved.wake().
HolderDrainWake(slot) ==
    /\ holderPc[slot] = "DrainWake"
    /\ useAfterUnmap' = (useAfterUnmap \/ unmaps > 0)
    /\ holderPc' = [holderPc EXCEPT ![slot] = "DrainSub"]
    /\ IF starvedAny THEN
           /\ starvedAny' = FALSE
           /\ starvedList' = FALSE
           /\ epoch' = IF starvedList THEN epoch + 1 ELSE epoch
       ELSE
           /\ UNCHANGED <<starvedAny, starvedList, epoch>>
    /\ UNCHANGED <<freeSet, returnStack, headClosed, headWant, closePending, closeOut,
                   detached, stateCount, unmaps, poolOut, drainedCount, seenEpoch, parked,
                   acqPc, acqGotSlot, holderSawWant>>

\* Step 3 of drain(): r.state.fetch_sub(1); unmap iff detached /\ newState = 0.
HolderDrainSub(slot) ==
    /\ holderPc[slot] = "DrainSub"
    /\ LET badRead == unmaps > 0
           newState == stateCount - 1
           doUnmap == detached /\ newState = 0
       IN /\ useAfterUnmap' = (useAfterUnmap \/ badRead)
          /\ stateCount' = newState
          /\ unmaps' = IF doUnmap THEN unmaps + 1 ELSE unmaps
          /\ holderPc' = [holderPc EXCEPT ![slot] = "Done"]
          /\ UNCHANGED <<freeSet, returnStack, headClosed, headWant, closePending, closeOut,
                         detached, poolOut, drainedCount, starvedAny, starvedList,
                         epoch, seenEpoch, parked, acqPc, acqGotSlot, holderSawWant>>

DoneStutter ==
    /\ acqGotSlot
    /\ ~closePending
    /\ (\A slot \in Slots : holderPc[slot] = "Done")
    /\ (~detached \/ unmaps = 1)
    /\ UNCHANGED vars

Next ==
    \/ AcqSample
    \/ AcqTry
    \/ AcqEnlist
    \/ AcqPark
    \/ AcqWake
    \/ CloseSwapHead
    \/ CloseDetachState
    \/ \E slot \in Slots : HolderGiveBack(slot)
    \/ \E slot \in Slots : HolderWakeWanted(slot)
    \/ \E slot \in Slots : HolderDrainNote(slot)
    \/ \E slot \in Slots : HolderDrainWake(slot)
    \/ \E slot \in Slots : HolderDrainSub(slot)
    \/ DoneStutter

\* Fairness on acquirer, close completion once started, and holder release/drain (CloseSwapHead is optional).
Fairness ==
    /\ WF_vars(AcqSample)
    /\ WF_vars(AcqTry)
    /\ WF_vars(AcqEnlist)
    /\ WF_vars(AcqPark)
    /\ WF_vars(AcqWake)
    /\ WF_vars(CloseDetachState)
    /\ \A slot \in Slots : WF_vars(HolderGiveBack(slot))
    /\ \A slot \in Slots : WF_vars(HolderWakeWanted(slot))
    /\ \A slot \in Slots : WF_vars(HolderDrainNote(slot))
    /\ \A slot \in Slots : WF_vars(HolderDrainWake(slot))
    /\ \A slot \in Slots : WF_vars(HolderDrainSub(slot))

Spec == Init /\ [][Next]_vars /\ Fairness

\* -------------------- Contract Invariants --------------------

TypeOK ==
    /\ freeSet \subseteq Slots
    /\ returnStack \subseteq Slots
    /\ headClosed \in BOOLEAN
    /\ headWant \in BOOLEAN
    /\ closePending \in BOOLEAN
    /\ closeOut \in 0..2
    /\ detached \in BOOLEAN
    /\ stateCount \in -3..3
    /\ unmaps \in 0..3
    /\ useAfterUnmap \in BOOLEAN
    /\ poolOut \in 0..3
    /\ drainedCount \in 0..2
    /\ starvedAny \in BOOLEAN
    /\ starvedList \in BOOLEAN
    /\ acqPc \in {"Sample", "Try", "Enlist", "Retry", "Park", "Parked", "Done"}
    /\ acqGotSlot \in BOOLEAN
    /\ holderPc \in [Slots -> {"Held", "RelWake", "DrainNote", "DrainWake", "DrainSub", "Done"}]
    /\ holderSawWant \in [Slots -> BOOLEAN]

\* Region memory is NEVER touched after unmap.
NoUseAfterUnmap == ~useAfterUnmap

\* Region is unmapped at most once (never double-unmapped).
UnmapAtMostOnce == unmaps <= 1

\* Never unmap while any holder is still in Held or Drain* (using region memory).
NoUnmapWhileRegionReferenced ==
    unmaps > 0 =>
        (\A slot \in Slots : holderPc[slot] \in {"RelWake", "Done"})

\* Once detached, the region is eventually unmapped exactly once (no leak).
EventuallyUnmappedIfClosed ==
    detached ~> (unmaps = 1)

\* A starved acquirer ALWAYS eventually gets a slot (no lost wakeup on WANT or drain paths).
EventuallyAcquirerUnblocks ==
    <>(acqGotSlot)

\* Negative witness (must fail): region closed while slots in flight, both drained,
\* region unmapped once, and parked acquirer woke and got its slot.
WitnessClosedDrainedUnmappedAndWoke ==
    ~(detached /\ unmaps = 1 /\ acqGotSlot /\ epoch >= 1)

=============================================================================
