--------------------------- MODULE GaplessAnchor ---------------------------
\* Protocol model of GaplessAnchor lock-free packed Phase word coordinating
\* multi-branch (Audio + Video) EOS holding, Seek flushes, SpliceSignal,
\* retire/revive rollback, and release_hold (lib/play/src/gapless.rs:140-470).

EXTENDS Integers, FiniteSets

CONSTANTS
    MaxGen,
    Mutation

Branches == {"Audio", "Video"}

VARIABLES
    globalGen,        \* Pipeline seek generation (0..MaxGen)
    phaseGen,         \* Phase.seek_gen
    retired,          \* Phase.retired
    hasNext,          \* Phase.has_next
    state,            \* "Playing" | "Ended" | "Held" | "Released"
    ended,            \* Subset of Branches ended under phaseGen
    branchGen,        \* [Branches -> 0..MaxGen] generation each branch currently runs
    branchEnded,      \* [Branches -> BOOLEAN] whether branch already emitted EOS at branchGen
    spliceSignaled,   \* SpliceSignal.requested was fired when entering Held
    spliceInFlight,   \* Player retired anchor for a successor splice attempt
    wasReleased       \* TRUE once Released until a non-retired Seek flushes back to Playing

vars == <<
    globalGen, phaseGen, retired, hasNext, state, ended,
    branchGen, branchEnded, spliceSignaled, spliceInFlight, wasReleased
>>

IsOver(endSet) == endSet = Branches

\* Phase::under(seek_gen) (gapless.rs:172-179).
UnderState(curState, curRet, curGen, gen) ==
    IF gen <= curGen THEN curState
    ELSE IF curRet /\ Mutation # "UnderClearsRetired" THEN curState
    ELSE "Playing"

UnderEnded(curEnded, curGen, gen) ==
    IF gen <= curGen THEN curEnded ELSE {}

Init ==
    /\ globalGen = 0
    /\ phaseGen = 0
    /\ retired = FALSE
    /\ hasNext = FALSE
    /\ state = "Playing"
    /\ ended = {}
    /\ branchGen = [b \in Branches |-> 0]
    /\ branchEnded = [b \in Branches |-> FALSE]
    /\ spliceSignaled = FALSE
    /\ spliceInFlight = FALSE
    /\ wasReleased = FALSE

\* App issues a Seek (bumps globalGen).
AppSeek ==
    /\ globalGen < MaxGen
    /\ state \notin {"Ended", "Released"}
    /\ globalGen' = globalGen + 1
    /\ UNCHANGED <<phaseGen, retired, hasNext, state, ended, branchGen, branchEnded,
                   spliceSignaled, spliceInFlight, wasReleased>>

\* Player queues next file: GaplessAnchor::try_mark_has_next (gapless.rs:412-419).
TryMarkHasNext ==
    /\ ~hasNext
    /\ LET over == state \in {"Ended", "Released"}
           allow == ~over /\ ~retired /\ ended = {}
       IN /\ hasNext' = allow
          /\ UNCHANGED <<globalGen, phaseGen, retired, state, ended, branchGen, branchEnded,
                         spliceSignaled, spliceInFlight, wasReleased>>

\* Branch applies Seek FlushStart: GaplessAnchor::reset_for_flush (gapless.rs:455-470).
BranchFlush(b) ==
    /\ branchGen[b] < globalGen
    /\ LET gen == globalGen
           nextGen == IF gen > phaseGen THEN gen ELSE phaseGen
           uState == UnderState(state, retired, phaseGen, gen)
           uEnded == UnderEnded(ended, phaseGen, gen) \ {b}
           nextState == IF gen < phaseGen THEN state
                        ELSE IF ~retired /\ ~IsOver(uEnded) THEN "Playing"
                        ELSE uState
           nextEnded == IF gen < phaseGen THEN ended ELSE uEnded
       IN /\ branchGen' = [branchGen EXCEPT ![b] = gen]
          /\ branchEnded' = [branchEnded EXCEPT ![b] = FALSE]
          /\ phaseGen' = nextGen
          /\ state' = nextState
          /\ ended' = nextEnded
          /\ wasReleased' = IF ~retired /\ nextState = "Playing" THEN FALSE ELSE wasReleased
          /\ UNCHANGED <<globalGen, retired, hasNext, spliceSignaled, spliceInFlight>>

\* Branch reaches EOS at its current branchGen: GaplessAnchor::mark_branch_eos (gapless.rs:422-431).
BranchEos(b) ==
    /\ ~branchEnded[b]
    /\ LET gen == branchGen[b]
           ignoreStale == (gen < phaseGen) /\ Mutation # "NoSeekGenCheckOnEos"
       IN IF ignoreStale THEN
              /\ branchEnded' = [branchEnded EXCEPT ![b] = TRUE]
              /\ UNCHANGED <<phaseGen, state, ended, spliceSignaled>>
          ELSE
              LET nextGen == IF gen > phaseGen THEN gen ELSE phaseGen
                  uState == UnderState(state, retired, phaseGen, gen)
                  uEnded == UnderEnded(ended, phaseGen, gen) \cup {b}
                  nextState ==
                      IF ~retired /\ uState = "Playing" /\ IsOver(uEnded) THEN
                          IF hasNext THEN "Held" ELSE "Ended"
                      ELSE uState
                  fireSignal ==
                      (Mutation # "NoSignalOnHeld")
                      /\ (state # "Held")
                      /\ (nextState = "Held")
              IN /\ branchEnded' = [branchEnded EXCEPT ![b] = TRUE]
                 /\ phaseGen' = nextGen
                 /\ state' = nextState
                 /\ ended' = uEnded
                 /\ spliceSignaled' = (spliceSignaled \/ fireSignal)
    /\ UNCHANGED <<globalGen, retired, hasNext, branchGen, spliceInFlight, wasReleased>>

\* Player commits successor splice attempt: GaplessAnchor::retire (gapless.rs:315-321).
PlayerRetire ==
    /\ ~retired
    /\ (state = "Held" \/ spliceSignaled)
    /\ LET nextState ==
               IF state = "Released" /\ Mutation # "RetireResetsReleased"
               THEN "Released"
               ELSE "Held"
       IN /\ retired' = TRUE
          /\ hasNext' = FALSE
          /\ state' = nextState
          /\ spliceInFlight' = TRUE
          /\ UNCHANGED <<globalGen, phaseGen, ended, branchGen, branchEnded, spliceSignaled, wasReleased>>

\* Committed splice failed at start and rolled back: GaplessAnchor::revive (gapless.rs:326-333).
PlayerRevive ==
    /\ retired
    /\ spliceInFlight
    /\ state # "Released"
    /\ LET nextState ==
               IF IsOver(ended) /\ Mutation # "ReviveIgnoresOver"
               THEN "Ended"
               ELSE "Playing"
       IN /\ retired' = FALSE
          /\ hasNext' = FALSE
          /\ state' = nextState
          /\ spliceInFlight' = FALSE
          /\ UNCHANGED <<globalGen, phaseGen, ended, branchGen, branchEnded,
                         spliceSignaled, wasReleased>>

\* Player releases held EOS (either splice finished or playback ending): release_hold (gapless.rs:446-451).
PlayerReleaseHold ==
    /\ state = "Held"
    /\ (spliceSignaled \/ retired)
    /\ state' = "Released"
    /\ spliceInFlight' = FALSE
    /\ wasReleased' = TRUE
    /\ UNCHANGED <<globalGen, phaseGen, retired, hasNext, ended, branchGen, branchEnded, spliceSignaled>>

DoneStutter ==
    /\ state \in {"Ended", "Released"}
    /\ \A b \in Branches : branchGen[b] = globalGen /\ branchEnded[b]
    /\ UNCHANGED vars

Next ==
    \/ AppSeek
    \/ TryMarkHasNext
    \/ \E b \in Branches : BranchFlush(b)
    \/ \E b \in Branches : BranchEos(b)
    \/ PlayerRetire
    \/ PlayerRevive
    \/ PlayerReleaseHold
    \/ DoneStutter

\* Fairness on branch progress and player hold release (AppSeek, TryMarkHasNext, Retire, Revive optional).
Fairness ==
    /\ \A b \in Branches : WF_vars(BranchFlush(b))
    /\ \A b \in Branches : WF_vars(BranchEos(b))
    /\ WF_vars(PlayerReleaseHold)

Spec == Init /\ [][Next]_vars /\ Fairness

\* -------------------- Contract Invariants --------------------

TypeOK ==
    /\ globalGen \in 0..MaxGen
    /\ phaseGen \in 0..MaxGen
    /\ retired \in BOOLEAN
    /\ hasNext \in BOOLEAN
    /\ state \in {"Playing", "Ended", "Held", "Released"}
    /\ ended \subseteq Branches
    /\ branchGen \in [Branches -> 0..MaxGen]
    /\ branchEnded \in [Branches -> BOOLEAN]
    /\ spliceSignaled \in BOOLEAN
    /\ spliceInFlight \in BOOLEAN

\* An anchor never enters Held without having fired SpliceSignal or being retired.
HeldImpliesSignalOrRetired ==
    state = "Held" => (spliceSignaled \/ retired)

\* A retired anchor stays in Held or Released (never re-enters Playing or Ended on a Seek).
RetiredStaysHeldOrReleased ==
    retired => state \in {"Held", "Released"}

\* Once Released (without a non-retired Seek), retire() never reverts state back to Held.
ReleasedNeverReHolds ==
    wasReleased => state = "Released"

\* A stale branch EOS from an earlier generation never ends a newer seek generation.
NoStaleEosOnNewGen ==
    (~retired /\ phaseGen = globalGen /\ \A b \in Branches : branchGen[b] < globalGen \/ ~branchEnded[b]) =>
        ended = {}

\* Liveness: once seeks stop, the item always reaches Ended or Released (never stuck in Playing or Held).
EventuallyResolves ==
    <>(state \in {"Ended", "Released"})

\* Negative witness (must fail): Seek happened, both branches ended with hasNext, retired, revived or released cleanly.
WitnessSeekHeldAndReleased ==
    ~(globalGen = MaxGen /\ state = "Released" /\ retired /\ spliceSignaled)

=============================================================================
