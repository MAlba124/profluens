-------------------------- MODULE SeekRestartRead --------------------------
\* Protocol model of Restart::{Idle, Handed, Reading}, DownLink.reread,
\* stage_behind, push_staged, and Room wakeups during a live splice restart
\* while an existing sibling ring stays full (core/src/sched.rs:315-327,
\* 850-875, 1210-1215, 1420-1435, 1490-1525, 1605-1635, 1873-1878, 1975-2040).

EXTENDS Integers, Sequences, FiniteSets

CONSTANTS
    Mutation

Links == {"old", "new"}
RingCap == 1

\* Demuxer emission sequence after Restart is handed while `old` already holds 1 full ring + 1 staged row:
\* 1. PreRestart (held in tail before head reads behind restart -> emitted while restart="Handed")
\* 2. Header on `old` (head read behind restart -> restart="Reading", HEADER is not media!)
\* 3. Media on `new` #1 (fills `new`, consumer drains)
\* 4. Media on `new` #2 (catches up `new` even while `old` stayed completely full!)
\* 5. Media on `old` (demuxer caught up to where `old` filled -> clears reread["old"], resumes backpressure!)
Script == <<
    [kind |-> "PreRestart", lnk |-> "old"],
    [kind |-> "Header",     lnk |-> "old"],
    [kind |-> "Media",      lnk |-> "new"],
    [kind |-> "Media",      lnk |-> "new"],
    [kind |-> "Media",      lnk |-> "old"]
>>

VARIABLES
    restart,          \* "Idle" | "Handed" | "Reading"
    reread,           \* [Links -> BOOLEAN]
    ringLen,          \* [Links -> 0..RingCap]
    stagedLen,        \* [Links -> 0..4]
    emitted,          \* [Links -> 0..6] total non-flushed rows produced on each link
    consumed,         \* [Links -> 0..6] total rows consumed on each link
    scriptIdx,        \* 1..(Len(Script)+1)
    flushed,          \* Whether a Flush interrupted the restart
    prodDone,         \* TRUE once all Script items emitted (or flushed)
    roomFlag,         \* [Links -> BOOLEAN]
    prodEpoch,
    prodSeen,
    prodParked,
    consEpoch,
    consSeen,
    consParked,
    oldUnlocked       \* Old consumer only drains once `new` received its 2 catchup frames (models live preroll barrier)

vars == <<
    restart, reread, ringLen, stagedLen, emitted, consumed,
    scriptIdx, flushed, prodDone, roomFlag,
    prodEpoch, prodSeen, prodParked,
    consEpoch, consSeen, consParked, oldUnlocked
>>

\* Start right after hand_restart() with `old` already full (1 in ring + 1 staged) and `new` empty.
Init ==
    /\ restart = "Handed"
    /\ reread = [lnk \in Links |-> IF lnk = "old" THEN TRUE ELSE FALSE]
    /\ ringLen = [lnk \in Links |-> IF lnk = "old" THEN 1 ELSE 0]
    /\ stagedLen = [lnk \in Links |-> IF lnk = "old" THEN 1 ELSE 0]
    /\ emitted = [lnk \in Links |-> IF lnk = "old" THEN 2 ELSE 0]
    /\ consumed = [lnk \in Links |-> 0]
    /\ scriptIdx = 1
    /\ flushed = FALSE
    /\ prodDone = FALSE
    /\ roomFlag = [lnk \in Links |-> FALSE]
    /\ prodEpoch = 0
    /\ prodSeen = 0
    /\ prodParked = 0
    /\ consEpoch = [lnk \in Links |-> 0]
    /\ consSeen = [lnk \in Links |-> 0]
    /\ consParked = [lnk \in Links |-> 0]
    /\ oldUnlocked = FALSE

\* Group::staged_rest + resting (sched.rs:850-852, 1489-1518).
LinkResting(lnk) ==
    /\ (Mutation = "NoRestartBypass" \/ ~reread[lnk])
    /\ (stagedLen[lnk] > 0 \/ ringLen[lnk] >= RingCap)

GroupRests ==
    /\ (Mutation = "NoRestartBypass" \/ restart = "Idle")
    /\ \E lnk \in Links : LinkResting(lnk)

\* Producer pass: push_staged -> check rest -> step member & route -> park if blocked (sched.rs:825-880).
ProdPass ==
    /\ ~prodDone
    /\ prodParked = 0
    /\ LET seen == prodEpoch
           \* Step 1: push_staged() on both links (sched.rs:1603-1632).
           pushOld == stagedLen["old"] > 0 /\ ringLen["old"] < RingCap
           pushNew == stagedLen["new"] > 0 /\ ringLen["new"] < RingCap
           ring1 == [lnk \in Links |->
               IF lnk = "old" /\ pushOld THEN ringLen["old"] + 1
               ELSE IF lnk = "new" /\ pushNew THEN ringLen["new"] + 1
               ELSE ringLen[lnk]]
           staged1 == [lnk \in Links |->
               IF lnk = "old" /\ pushOld THEN stagedLen["old"] - 1
               ELSE IF lnk = "new" /\ pushNew THEN stagedLen["new"] - 1
               ELSE stagedLen[lnk]]
           \* Raise room on any still-staged full link (sched.rs:1619-1623).
           raiseStagedOld == staged1["old"] > 0 /\ ring1["old"] >= RingCap
           raiseStagedNew == staged1["new"] > 0 /\ ring1["new"] >= RingCap
           room1 == [lnk \in Links |->
               IF Mutation = "NoRoomRaiseOnStaged" THEN roomFlag[lnk]
               ELSE IF lnk = "old" /\ raiseStagedOld THEN TRUE
               ELSE IF lnk = "new" /\ raiseStagedNew THEN TRUE
               ELSE roomFlag[lnk]]
           prog1 == pushOld \/ pushNew
           \* Step 2: check rest after push_staged.
           restNow ==
               /\ (Mutation = "NoRestartBypass" \/ restart = "Idle")
               /\ \E lnk \in Links :
                      (Mutation = "NoRestartBypass" \/ ~reread[lnk])
                      /\ (staged1[lnk] > 0 \/ ring1[lnk] >= RingCap)
           \* Step 3: if not resting, run member + route next Script item (if any).
           canEmit == ~restNow /\ scriptIdx <= Len(Script)
           item == IF canEmit THEN Script[scriptIdx] ELSE [kind |-> "None", lnk |-> "old"]
           lnk == item.lnk
           \* Head reading post-restart (non-PreRestart) advances Handed -> Reading (sched.rs:1873).
           restart1 ==
               IF canEmit /\ item.kind # "PreRestart" /\ restart = "Handed"
               THEN "Reading"
               ELSE restart
           \* Route semantics (sched.rs:1975-2009).
           restarted == canEmit /\ (reread[lnk] \/ restart1 # "Idle")
           isMedia ==
               IF ~canEmit THEN FALSE
               ELSE IF Mutation = "HeaderClearsRestart" THEN
                   restarted /\ restart1 # "Handed"
               ELSE IF Mutation = "PreRestartClearsRestart" THEN
                   restarted /\ item.kind # "Header"
               ELSE
                   restarted /\ restart1 # "Handed" /\ item.kind = "Media"
           reread2 == IF canEmit THEN [reread EXCEPT ![lnk] = @ /\ ~isMedia] ELSE reread
           full == canEmit /\ (staged1[lnk] > 0 \/ ring1[lnk] >= RingCap)
           \* stage_behind vs send (sched.rs:1985-1992).
           ring2 ==
               IF canEmit /\ ~full THEN [ring1 EXCEPT ![lnk] = @ + 1]
               ELSE ring1
           staged2 ==
               IF canEmit /\ full THEN
                   IF Mutation = "StageBehindOverwrites" /\ staged1[lnk] > 0 THEN staged1
                   ELSE [staged1 EXCEPT ![lnk] = @ + 1]
               ELSE staged1
           room2 ==
               IF canEmit /\ full /\ Mutation # "NoRoomRaiseOnStaged"
               THEN [room1 EXCEPT ![lnk] = TRUE]
               ELSE IF restNow /\ Mutation # "NoRoomRaiseOnStaged"
               THEN [l \in Links |->
                       IF (Mutation = "NoRestartBypass" \/ ~reread[l])
                          /\ (staged1[l] > 0 \/ ring1[l] >= RingCap)
                       THEN TRUE ELSE room1[l]]
               ELSE room1
           caughtUp ==
               canEmit /\ (restart1 = "Reading" \/ (Mutation = "PreRestartClearsRestart" /\ restart1 = "Handed"))
               /\ isMedia /\ full
           restart2 == IF caughtUp THEN "Idle" ELSE restart1
           emitted2 == IF canEmit THEN [emitted EXCEPT ![lnk] = @ + 1] ELSE emitted
           idx2 == IF canEmit THEN scriptIdx + 1 ELSE scriptIdx
           doneNow == ~restNow /\ idx2 > Len(Script) /\ staged2["old"] = 0 /\ staged2["new"] = 0
           prog2 == prog1 \/ canEmit
           \* Signal consumers if any ring received a push (push_staged or send) or producer finished.
           sigOld == pushOld \/ (canEmit /\ ~full /\ lnk = "old") \/ doneNow
           sigNew == pushNew \/ (canEmit /\ ~full /\ lnk = "new") \/ doneNow
           consEpoch2 == [l \in Links |->
               IF (l = "old" /\ sigOld) \/ (l = "new" /\ sigNew)
               THEN consEpoch[l] + 1 ELSE consEpoch[l]]
           willPark == ~doneNow /\ ~prog2 /\ (prodEpoch = seen)
       IN /\ restart' = restart2
          /\ reread' = reread2
          /\ ringLen' = ring2
          /\ stagedLen' = staged2
          /\ emitted' = emitted2
          /\ scriptIdx' = idx2
          /\ prodDone' = doneNow
          /\ roomFlag' = room2
          /\ prodSeen' = seen
          /\ prodParked' = IF willPark THEN seen + 1 ELSE 0
          /\ consEpoch' = consEpoch2
          /\ UNCHANGED <<consumed, flushed, prodEpoch, consSeen, consParked, oldUnlocked>>

ProdWake ==
    /\ ~prodDone
    /\ prodParked > 0
    /\ prodEpoch >= prodParked
    /\ prodParked' = 0
    /\ UNCHANGED <<restart, reread, ringLen, stagedLen, emitted, consumed,
                   scriptIdx, flushed, prodDone, roomFlag,
                   prodEpoch, prodSeen, consEpoch, consSeen, consParked, oldUnlocked>>

\* Consumer drains one row from its ring and signals producer if roomFlag was raised.
\* `old` only begins draining once `new` has consumed its 2 catchup frames (or flushed).
ConsStep(lnk) ==
    /\ consParked[lnk] = 0
    /\ ~(prodDone /\ ringLen[lnk] = 0 /\ stagedLen[lnk] = 0)
    /\ LET canDrain == (lnk = "new") \/ oldUnlocked \/ flushed
           seen == consEpoch[lnk]
       IN IF canDrain /\ ringLen[lnk] > 0 THEN
              LET newCons == consumed[lnk] + 1
                  unlockNow == (lnk = "new" /\ newCons >= 2)
                  wakeProd == roomFlag[lnk]
              IN /\ ringLen' = [ringLen EXCEPT ![lnk] = @ - 1]
                 /\ consumed' = [consumed EXCEPT ![lnk] = newCons]
                 /\ roomFlag' = IF wakeProd THEN [roomFlag EXCEPT ![lnk] = FALSE] ELSE roomFlag
                 /\ prodEpoch' = IF wakeProd THEN prodEpoch + 1 ELSE prodEpoch
                 /\ oldUnlocked' = (oldUnlocked \/ unlockNow)
                 /\ consEpoch' = IF unlockNow THEN [consEpoch EXCEPT !["old"] = @ + 1] ELSE consEpoch
                 /\ consSeen' = [consSeen EXCEPT ![lnk] = seen]
                 /\ UNCHANGED consParked
          ELSE IF consEpoch[lnk] = seen THEN
              /\ consParked' = [consParked EXCEPT ![lnk] = seen + 1]
              /\ consSeen' = [consSeen EXCEPT ![lnk] = seen]
              /\ UNCHANGED <<ringLen, consumed, roomFlag, prodEpoch, oldUnlocked, consEpoch>>
          ELSE
              /\ consSeen' = [consSeen EXCEPT ![lnk] = seen]
              /\ UNCHANGED <<ringLen, consumed, roomFlag, prodEpoch, oldUnlocked, consEpoch, consParked>>
    /\ UNCHANGED <<restart, reread, stagedLen, emitted, scriptIdx, flushed, prodDone,
                   prodSeen, prodParked>>

ConsWake(lnk) ==
    /\ consParked[lnk] > 0
    /\ consEpoch[lnk] >= consParked[lnk]
    /\ consParked' = [consParked EXCEPT ![lnk] = 0]
    /\ UNCHANGED <<restart, reread, ringLen, stagedLen, emitted, consumed,
                   scriptIdx, flushed, prodDone, roomFlag,
                   prodEpoch, prodSeen, prodParked, consEpoch, consSeen, oldUnlocked>>

\* Optional full Flush (Seek) interrupts an in-progress restart and clears restart/reread/staged (sched.rs:1421-1435).
FlushReset ==
    /\ ~flushed
    /\ ~prodDone
    /\ restart # "Idle"
    /\ flushed' = TRUE
    /\ restart' = "Idle"
    /\ reread' = [lnk \in Links |-> FALSE]
    /\ emitted' = [lnk \in Links |-> consumed[lnk] + ringLen[lnk]]
    /\ stagedLen' = [lnk \in Links |-> 0]
    /\ prodDone' = TRUE
    /\ prodEpoch' = prodEpoch + 1
    /\ consEpoch' = [lnk \in Links |-> consEpoch[lnk] + 1]
    /\ UNCHANGED <<ringLen, consumed, scriptIdx, roomFlag, prodSeen, prodParked,
                   consSeen, consParked, oldUnlocked>>

DoneStutter ==
    /\ prodDone
    /\ \A lnk \in Links : ringLen[lnk] = 0 /\ stagedLen[lnk] = 0
    /\ UNCHANGED vars

Next ==
    \/ ProdPass
    \/ ProdWake
    \/ \E lnk \in Links : ConsStep(lnk)
    \/ \E lnk \in Links : ConsWake(lnk)
    \/ FlushReset
    \/ DoneStutter

Fairness ==
    /\ WF_vars(ProdPass)
    /\ WF_vars(ProdWake)
    /\ \A lnk \in Links : WF_vars(ConsStep(lnk))
    /\ \A lnk \in Links : WF_vars(ConsWake(lnk))

Spec == Init /\ [][Next]_vars /\ Fairness

\* -------------------- Contract Invariants --------------------

TypeOK ==
    /\ restart \in {"Idle", "Handed", "Reading"}
    /\ reread \in [Links -> BOOLEAN]
    /\ ringLen \in [Links -> 0..RingCap]
    /\ stagedLen \in [Links -> 0..5]
    /\ emitted \in [Links -> 0..6]
    /\ consumed \in [Links -> 0..6]
    /\ scriptIdx \in 1..(Len(Script) + 1)
    /\ flushed \in BOOLEAN
    /\ prodDone \in BOOLEAN
    /\ roomFlag \in [Links -> BOOLEAN]
    /\ oldUnlocked \in BOOLEAN

\* Conservation: stage_behind never overwrites or loses a non-flushed row.
NoRowLost ==
    \A lnk \in Links : ringLen[lnk] + stagedLen[lnk] + consumed[lnk] = emitted[lnk]

\* Flush always clears restart and reread flags cleanly.
FlushClearsRestart ==
    flushed => (restart = "Idle" /\ \A lnk \in Links : ~reread[lnk] /\ stagedLen[lnk] = 0)

\* Liveness: restart eventually returns to Idle (backpressure restored) and all rows drain cleanly.
EventuallyRestartIdleAndDrained ==
    <>(restart = "Idle" /\ prodDone /\ \A lnk \in Links : ringLen[lnk] = 0 /\ stagedLen[lnk] = 0)

\* Negative witness (must fail): completed full restart without flush, caught up to Idle, all rows consumed.
WitnessCaughtUpWithoutFlush ==
    ~(~flushed /\ prodDone /\ restart = "Idle" /\ consumed["new"] = 2 /\ consumed["old"] = 5)

=============================================================================
