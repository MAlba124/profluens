----------------------------- MODULE PublishRcu -----------------------------
\* Protocol model of core/src/publish.rs lock-free hazard-pointer RCU:
\* Publisher::publish version reuse + Reader::read count-in/fence/recheck
\* Dekker protocol (core/src/publish.rs:58-105).

EXTENDS Integers, FiniteSets

CONSTANTS
    MaxPublishes,
    Mutation

Readers == {"r1", "r2"}
MaxSlots == 5
Slots == 1..MaxSlots

VARIABLES
    made,          \* Number of allocated Version slots (1..MaxSlots)
    current,       \* Slot index currently published in Shared.current
    pubGen,        \* Latest committed generation (0..MaxPublishes)
    slotVal,       \* [Slots -> 0..MaxPublishes] value stored in each Version
    slotReaders,   \* [Slots -> 0..2] Version.readers atomic refcount
    writerPc,      \* "Idle" | "Writing"
    writerSlot,    \* Slot currently being written (0 when Idle)
    rPc,           \* [Readers -> "Idle" | "CountIn" | "Recheck" | "Reading" | "Done"]
    rSlot,         \* [Readers -> 0..MaxSlots]
    rMinGen,       \* [Readers -> 0..MaxPublishes] linearizability lower bound at Load
    rSeen,         \* [Readers -> 0..MaxPublishes] value observed when Reading finished
    rRetries,      \* [Readers -> 0..MaxPublishes] bounds retry loops in finite model
    dataRace       \* Safety witness: writer wrote slot while a reader was reading it

vars == <<
    made, current, pubGen, slotVal, slotReaders,
    writerPc, writerSlot, rPc, rSlot, rMinGen, rSeen, rRetries, dataRace
>>

Init ==
    /\ made = 1
    /\ current = 1
    /\ pubGen = 0
    /\ slotVal = [s \in Slots |-> 0]
    /\ slotReaders = [s \in Slots |-> 0]
    /\ writerPc = "Idle"
    /\ writerSlot = 0
    /\ rPc = [r \in Readers |-> "Idle"]
    /\ rSlot = [r \in Readers |-> 0]
    /\ rMinGen = [r \in Readers |-> 0]
    /\ rSeen = [r \in Readers |-> 0]
    /\ rRetries = [r \in Readers |-> 0]
    /\ dataRace = FALSE

\* ---- Publisher::publish (publish.rs:58-82) ----

ReusableSlots ==
    IF Mutation = "NoReuseAlwaysAlloc" THEN {}
    ELSE {s \in 1..made :
            /\ (Mutation = "ReuseCurrentVersion" \/ s # current)
            /\ (Mutation = "ReuseWithActiveReaders" \/ slotReaders[s] = 0)}

\* Step 1: pick a reusable slot (smallest index) or allocate a fresh one, and begin unsafe put().
WriterBegin ==
    /\ writerPc = "Idle"
    /\ pubGen < MaxPublishes
    /\ IF ReusableSlots # {} THEN
           LET pick == CHOOSE s \in ReusableSlots : \A t \in ReusableSlots : s <= t
               race == \E r \in Readers : rPc[r] = "Reading" /\ rSlot[r] = pick
           IN /\ writerPc' = "Writing"
              /\ writerSlot' = pick
              /\ dataRace' = (dataRace \/ race)
              /\ UNCHANGED made
       ELSE
           /\ made < MaxSlots
           /\ made' = made + 1
           /\ writerPc' = "Writing"
           /\ writerSlot' = made + 1
           /\ UNCHANGED dataRace
    /\ UNCHANGED <<current, pubGen, slotVal, slotReaders, rPc, rSlot, rMinGen, rSeen, rRetries>>

\* Step 2: finish put(value), store Shared.current = writerSlot, SeqCst fence.
WriterCommit ==
    /\ writerPc = "Writing"
    /\ LET nextGen == pubGen + 1
           race == \E r \in Readers : rPc[r] = "Reading" /\ rSlot[r] = writerSlot
       IN /\ slotVal' = [slotVal EXCEPT ![writerSlot] = nextGen]
          /\ current' = writerSlot
          /\ pubGen' = nextGen
          /\ writerPc' = "Idle"
          /\ writerSlot' = 0
          /\ dataRace' = (dataRace \/ race)
          /\ UNCHANGED <<made, slotReaders, rPc, rSlot, rMinGen, rSeen, rRetries>>

\* ---- Reader::read (publish.rs:90-105) ----

\* Step 1: load current pointer.
ReaderLoad(r) ==
    /\ rPc[r] = "Idle"
    /\ rSlot' = [rSlot EXCEPT ![r] = current]
    /\ rMinGen' = [rMinGen EXCEPT ![r] = IF rRetries[r] = 0 THEN slotVal[current] ELSE rMinGen[r]]
    /\ rPc' = [rPc EXCEPT ![r] = "CountIn"]
    /\ UNCHANGED <<made, current, pubGen, slotVal, slotReaders,
                   writerPc, writerSlot, rSeen, rRetries, dataRace>>

\* Step 2: version.readers.fetch_add(1) + SeqCst fence.
ReaderCountIn(r) ==
    /\ rPc[r] = "CountIn"
    /\ slotReaders' = [slotReaders EXCEPT ![rSlot[r]] = @ + 1]
    /\ rPc' = [rPc EXCEPT ![r] = "Recheck"]
    /\ UNCHANGED <<made, current, pubGen, slotVal, writerPc, writerSlot,
                   rSlot, rMinGen, rSeen, rRetries, dataRace>>

\* Step 3: recheck Shared.current == version; if stale, decrement readers and retry.
ReaderRecheck(r) ==
    /\ rPc[r] = "Recheck"
    /\ IF current = rSlot[r] \/ Mutation = "NoRecheckCurrentAfterCountIn" THEN
           /\ rPc' = [rPc EXCEPT ![r] = "Reading"]
           /\ dataRace' = (dataRace \/ (writerPc = "Writing" /\ writerSlot = rSlot[r]))
           /\ UNCHANGED <<slotReaders, rSlot, rRetries>>
       ELSE
           /\ slotReaders' = [slotReaders EXCEPT ![rSlot[r]] = @ - 1]
           /\ rPc' = [rPc EXCEPT ![r] = "Idle"]
           /\ rSlot' = [rSlot EXCEPT ![r] = 0]
           /\ rRetries' = [rRetries EXCEPT ![r] = IF @ < MaxPublishes THEN @ + 1 ELSE @]
           /\ UNCHANGED dataRace
    /\ UNCHANGED <<made, current, pubGen, slotVal, writerPc, writerSlot, rMinGen, rSeen>>

\* Step 4: read value from version and release reader count.
ReaderFinish(r) ==
    /\ rPc[r] = "Reading"
    /\ LET s == rSlot[r]
           race == (writerPc = "Writing" /\ writerSlot = s)
       IN /\ dataRace' = (dataRace \/ race)
          /\ rSeen' = [rSeen EXCEPT ![r] = slotVal[s]]
          /\ slotReaders' = [slotReaders EXCEPT ![s] = @ - 1]
          /\ rPc' = [rPc EXCEPT ![r] = "Done"]
          /\ rSlot' = [rSlot EXCEPT ![r] = 0]
          /\ UNCHANGED <<made, current, pubGen, slotVal, writerPc, writerSlot, rMinGen, rRetries>>

DoneStutter ==
    /\ writerPc = "Idle"
    /\ pubGen = MaxPublishes
    /\ \A r \in Readers : rPc[r] = "Done"
    /\ UNCHANGED vars

Next ==
    \/ WriterBegin
    \/ WriterCommit
    \/ \E r \in Readers : ReaderLoad(r)
    \/ \E r \in Readers : ReaderCountIn(r)
    \/ \E r \in Readers : ReaderRecheck(r)
    \/ \E r \in Readers : ReaderFinish(r)
    \/ DoneStutter

Fairness ==
    /\ WF_vars(WriterBegin)
    /\ WF_vars(WriterCommit)
    /\ \A r \in Readers : WF_vars(ReaderLoad(r))
    /\ \A r \in Readers : WF_vars(ReaderCountIn(r))
    /\ \A r \in Readers : WF_vars(ReaderRecheck(r))
    /\ \A r \in Readers : WF_vars(ReaderFinish(r))

Spec == Init /\ [][Next]_vars /\ Fairness

\* -------------------- Contract Invariants --------------------

TypeOK ==
    /\ made \in 1..MaxSlots
    /\ current \in 1..made
    /\ pubGen \in 0..MaxPublishes
    /\ slotVal \in [Slots -> 0..MaxPublishes]
    /\ slotReaders \in [Slots -> 0..Cardinality(Readers)]
    /\ writerPc \in {"Idle", "Writing"}
    /\ writerSlot \in 0..MaxSlots
    /\ rPc \in [Readers -> {"Idle", "CountIn", "Recheck", "Reading", "Done"}]
    /\ rSlot \in [Readers -> 0..MaxSlots]
    /\ rMinGen \in [Readers -> 0..MaxPublishes]
    /\ rSeen \in [Readers -> 0..MaxPublishes]
    /\ dataRace \in BOOLEAN

\* Writer NEVER writes a version slot while any reader is reading it (zero data races).
NoDataRace == ~dataRace

\* Every completed read observes a complete generation >= what was current when read began.
LinearizableRead ==
    \A r \in Readers : rPc[r] = "Done" => (rSeen[r] >= rMinGen[r] /\ rSeen[r] <= pubGen)

\* Version count stays bounded at NumReaders + 2 (4 for 2 readers) thanks to hazard-pointer reuse.
BoundedVersions == made <= Cardinality(Readers) + 2

\* Liveness: all publishes and reads finish lock-free with all reader counts back at 0.
EventuallyAllComplete ==
    <>(writerPc = "Idle" /\ pubGen = MaxPublishes /\ (\A r \in Readers : rPc[r] = "Done")
       /\ (\A s \in Slots : slotReaders[s] = 0))

\* Negative witness (must fail): a reader retried after a concurrent publish, and all finished cleanly.
WitnessRetryAndComplete ==
    ~(pubGen = MaxPublishes /\ (\A r \in Readers : rPc[r] = "Done")
      /\ (\E r \in Readers : rRetries[r] > 0))

=============================================================================
