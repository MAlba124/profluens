----------------------------- MODULE ReactorLend -----------------------------
\* Protocol model of OsReactor provided buffer rings and multishot receive:
\* Op::Lend, Op::RecvMany, filled/dry/undry/unlend/disarm/restart, and Op::Close
\* (lib/reactor/src/lend.rs, lib/reactor/src/ops.rs).

EXTENDS Integers, FiniteSets

CONSTANTS
    Mutation

Lends == {"b1", "b2"}

VARIABLES
    slotState,        \* "Open" | "Closing" | "Closed"
    groupActive,      \* Whether a provided buffer group is registered with the kernel
    recvState,        \* "Idle" | "Waiting" | "Flying" | "CancelOwed" | "Cancelling" | "Done"
    recvInKernel,     \* Whether RecvMany is currently active in the kernel
    recvCompletions,  \* Total completions emitted for RecvMany (at most 1)
    drying,           \* lent.drying flag
    lendState,        \* [Lends -> "Idle" | "Lent" | "Done"]
    lendInRing,       \* [Lends -> BOOLEAN] provided to kernel buffer ring
    lendCompletions,  \* [Lends -> 0..2]
    bufUseAfterFree,  \* Safety witness: buffer returned to element while kernel still owns it
    cancelSqe,        \* Whether a cancel of RecvMany was queued and the kernel has yet to act on it
    restartedClosing, \* Safety witness: RecvMany restarted on a Closing/Closed slot
    owedRetried       \* Bounds repeated CancelRecvMany on CancelOwed

vars == <<
    slotState, groupActive, recvState, recvInKernel, recvCompletions, drying,
    lendState, lendInRing, lendCompletions,
    bufUseAfterFree, cancelSqe, restartedClosing, owedRetried
>>

HeldCount == Cardinality({b \in Lends : lendState[b] = "Lent"})
ActiveRecv == recvState \in {"Flying", "CancelOwed", "Cancelling"}

\* ask_cancel: a cancel the queue refused is owed.
Asked(accepts) ==
    IF accepts \/ Mutation = "RefusedCancelForgotten" THEN "Cancelling" ELSE "CancelOwed"

Init ==
    /\ slotState = "Open"
    /\ groupActive = FALSE
    /\ recvState = "Idle"
    /\ recvInKernel = FALSE
    /\ recvCompletions = 0
    /\ drying = FALSE
    /\ lendState = [b \in Lends |-> "Idle"]
    /\ lendInRing = [b \in Lends |-> FALSE]
    /\ lendCompletions = [b \in Lends |-> 0]
    /\ bufUseAfterFree = FALSE
    /\ cancelSqe = FALSE
    /\ restartedClosing = FALSE
    /\ owedRetried = FALSE

\* Element submits Op::Lend for buffer `b` (lend.rs:55-104).
SubmitLend(b) ==
    /\ lendState[b] = "Idle"
    /\ IF slotState # "Open" /\ Mutation # "LendOnClosing" THEN
           /\ lendState' = [lendState EXCEPT ![b] = "Done"]
           /\ lendCompletions' = [lendCompletions EXCEPT ![b] = @ + 1]
           /\ UNCHANGED lendInRing
       ELSE
           /\ lendState' = [lendState EXCEPT ![b] = "Lent"]
           /\ lendInRing' = [lendInRing EXCEPT ![b] = groupActive]
           /\ UNCHANGED lendCompletions
    /\ UNCHANGED <<slotState, groupActive, recvState, recvInKernel, recvCompletions, drying,
                   bufUseAfterFree, cancelSqe, restartedClosing, owedRetried>>

\* Element submits Op::RecvMany (enters Waiting queue).
SubmitRecvMany ==
    /\ recvState = "Idle"
    /\ recvState' = "Waiting"
    /\ UNCHANGED <<slotState, groupActive, recvInKernel, recvCompletions, drying,
                   lendState, lendInRing, lendCompletions,
                   bufUseAfterFree, cancelSqe, restartedClosing, owedRetried>>

\* Pump starts waiting Op::RecvMany (lend.rs:107-156).
\* `pushOk` models whether q.push succeeds (TRUE) or returns Wait on full SQ (FALSE).
StartRecvMany(pushOk) ==
    /\ recvState = "Waiting"
    /\ IF slotState # "Open" THEN
           \* BadHandle on Closing/Closed slot; if groupActive, disarm returns all lends.
           /\ recvState' = "Done"
           /\ recvCompletions' = recvCompletions + 1
           /\ groupActive' = FALSE
           /\ drying' = FALSE
           /\ lendState' = [b \in Lends |-> IF groupActive /\ lendState[b] = "Lent" THEN "Done" ELSE lendState[b]]
           /\ lendInRing' = [b \in Lends |-> IF groupActive THEN FALSE ELSE lendInRing[b]]
           /\ lendCompletions' = [b \in Lends |->
                   IF groupActive /\ lendState[b] = "Lent" THEN lendCompletions[b] + 1 ELSE lendCompletions[b]]
           /\ UNCHANGED recvInKernel
       ELSE IF HeldCount = 0 THEN
           /\ recvState' = "Done"
           /\ recvCompletions' = recvCompletions + 1
           /\ UNCHANGED <<groupActive, drying, lendState, lendInRing, lendCompletions, recvInKernel>>
       ELSE
           \* Register group if absent and provide all currently Lent buffers.
           /\ groupActive' = TRUE
           /\ lendInRing' = [b \in Lends |-> IF lendState[b] = "Lent" THEN TRUE ELSE lendInRing[b]]
           /\ drying' = FALSE
           /\ IF pushOk THEN
                  /\ recvState' = "Flying"
                  /\ recvInKernel' = TRUE
              ELSE
                  /\ UNCHANGED <<recvState, recvInKernel>>
           /\ UNCHANGED <<recvCompletions, lendState, lendCompletions>>
    /\ UNCHANGED <<slotState, bufUseAfterFree, cancelSqe, restartedClosing, owedRetried>>

\* Kernel delivers a CQE for RecvMany with an optional filled buffer `b` and `more` flag (lend.rs:167-230).
\* `filled` is TRUE if kernel consumed buffer `b` from the ring; `more` is CQE_F_MORE.
\* `accepts` is whether the queue takes the cancel that a dry receive asks for.
LandRecvMany(b, filled, more, accepts) ==
    /\ recvInKernel
    /\ ActiveRecv
    /\ (filled => lendInRing[b] /\ lendState[b] = "Lent")
    /\ (more => filled) \* A continuing multishot CQE always carries a buffer here.
    /\ LET heldAfter == IF filled THEN HeldCount - 1 ELSE HeldCount
           \* filled() calls dry(), on a last completion too before the fix.
           doDry == /\ filled /\ heldAfter = 0 /\ recvState = "Flying"
                    /\ (more \/ Mutation = "DryOnTerminalCqe")
           \* If more=TRUE, RecvMany stays Flying (or enters Cancelling if doDry).
           \* If more=FALSE, RecvMany is grounded and either restarts (if heldAfter > 0 and not user-cancelled) or disarms & finishes.
           wasCancelled == (recvState \in {"CancelOwed", "Cancelling"}) \/ doDry
           effDrying == drying \/ doDry
           shouldRestart ==
               ~more
               /\ heldAfter > 0
               /\ ( (wasCancelled /\ effDrying)
                    \/ (~wasCancelled /\ filled) )
           restartBadSlot == shouldRestart /\ slotState # "Open"
           disarmNow == ~more /\ ~shouldRestart
           closeNow == disarmNow /\ slotState = "Closing"
       IN /\ cancelSqe' = ((doDry /\ accepts) \/ (more /\ cancelSqe))
          /\ restartedClosing' = (restartedClosing \/ restartBadSlot)
          /\ IF more THEN
                 /\ lendState' = [x \in Lends |-> IF filled /\ x = b THEN "Done" ELSE lendState[x]]
                 /\ lendInRing' = [x \in Lends |-> IF filled /\ x = b THEN FALSE ELSE lendInRing[x]]
                 /\ lendCompletions' = [x \in Lends |-> IF filled /\ x = b THEN lendCompletions[x] + 1 ELSE lendCompletions[x]]
                 /\ drying' = (drying \/ doDry)
                 /\ recvState' = IF doDry THEN Asked(accepts) ELSE recvState
                 /\ UNCHANGED <<slotState, groupActive, recvInKernel, recvCompletions, owedRetried>>
             ELSE IF shouldRestart THEN
                 \* Grounded, then restart() re-queues RecvMany at front of Waiting (or immediate start).
                 /\ lendState' = [x \in Lends |-> IF filled /\ x = b THEN "Done" ELSE lendState[x]]
                 /\ lendInRing' = [x \in Lends |-> IF filled /\ x = b THEN FALSE ELSE lendInRing[x]]
                 /\ lendCompletions' = [x \in Lends |-> IF filled /\ x = b THEN lendCompletions[x] + 1 ELSE lendCompletions[x]]
                 /\ recvInKernel' = FALSE
                 /\ recvState' = "Waiting"
                 /\ drying' = FALSE
                 /\ UNCHANGED <<slotState, groupActive, recvCompletions, owedRetried>>
             ELSE
                 \* Grounded -> disarm(on) removes group & cancels remaining lends -> finish(recv) -> closable(on).
                 /\ recvInKernel' = FALSE
                 /\ recvState' = "Done"
                 /\ recvCompletions' = recvCompletions + 1
                 /\ groupActive' = FALSE
                 /\ drying' = FALSE
                 /\ lendState' = [x \in Lends |->
                         IF (filled /\ x = b) \/ (lendState[x] = "Lent") THEN "Done" ELSE lendState[x]]
                 /\ lendInRing' = [x \in Lends |-> FALSE]
                 /\ lendCompletions' = [x \in Lends |->
                         IF (filled /\ x = b) \/ (lendState[x] = "Lent") THEN lendCompletions[x] + 1 ELSE lendCompletions[x]]
                 /\ slotState' = IF closeNow THEN "Closed" ELSE slotState
                 /\ UNCHANGED owedRetried
          /\ UNCHANGED bufUseAfterFree

\* User cancels a lent buffer (lend.rs:281-297 unlend).
CancelLend(b) ==
    /\ lendState[b] = "Lent"
    /\ IF groupActive /\ Mutation # "UnlendWhileGrouped" THEN
           \* Buffer is in kernel ring; must wait until RecvMany ends & disarms!
           UNCHANGED <<lendState, lendInRing, lendCompletions, bufUseAfterFree>>
       ELSE
           /\ bufUseAfterFree' = (bufUseAfterFree \/ (lendInRing[b] /\ recvInKernel))
           /\ lendState' = [lendState EXCEPT ![b] = "Done"]
           /\ lendInRing' = [lendInRing EXCEPT ![b] = FALSE]
           /\ lendCompletions' = [lendCompletions EXCEPT ![b] = @ + 1]
    /\ UNCHANGED <<slotState, groupActive, recvState, recvInKernel, recvCompletions, drying,
                   cancelSqe, restartedClosing, owedRetried>>

\* User explicitly cancels RecvMany (ops.rs:1062-1086).
CancelRecvMany(queueAccepts) ==
    /\ recvState \in {"Waiting", "Flying", "CancelOwed", "Cancelling"}
    /\ (recvState # "CancelOwed" \/ ~owedRetried)
    /\ (recvState # "Cancelling" \/ drying)
    /\ IF recvState = "Waiting" THEN
           /\ recvState' = "Done"
           /\ recvCompletions' = recvCompletions + 1
           /\ IF groupActive /\ Mutation # "NoUnarmOnWaitingCancel" THEN
                  /\ groupActive' = FALSE
                  /\ drying' = FALSE
                  /\ lendState' = [b \in Lends |-> IF lendState[b] = "Lent" THEN "Done" ELSE lendState[b]]
                  /\ lendInRing' = [b \in Lends |-> FALSE]
                  /\ lendCompletions' = [b \in Lends |->
                          IF lendState[b] = "Lent" THEN lendCompletions[b] + 1 ELSE lendCompletions[b]]
              ELSE
                  /\ UNCHANGED <<groupActive, drying, lendState, lendInRing, lendCompletions>>
           /\ UNCHANGED <<cancelSqe, owedRetried>>
       ELSE
           \* Flying, CancelOwed, or Cancelling: explicit cancel clears drying (undry)!
           /\ drying' = IF Mutation = "NoUndryOnCancel" THEN drying ELSE FALSE
           /\ IF recvState \in {"Flying", "CancelOwed"} THEN
                  /\ recvState' = Asked(queueAccepts)
                  /\ cancelSqe' = queueAccepts
                  /\ owedRetried' = (owedRetried \/ recvState = "CancelOwed")
              ELSE
                  /\ UNCHANGED <<recvState, cancelSqe, owedRetried>>
           /\ UNCHANGED <<groupActive, recvCompletions, lendState, lendInRing, lendCompletions>>
    /\ UNCHANGED <<slotState, recvInKernel, bufUseAfterFree, restartedClosing>>

\* Pump retries owed cancel on RecvMany (ops.rs ask_owed).
AskOwedRecv ==
    /\ Mutation # "NoAskOwedRetry"
    /\ recvState = "CancelOwed"
    /\ recvState' = "Cancelling"
    /\ cancelSqe' = TRUE
    /\ owedRetried' = FALSE
    /\ UNCHANGED <<slotState, groupActive, recvInKernel, recvCompletions, drying,
                   lendState, lendInRing, lendCompletions,
                   bufUseAfterFree, restartedClosing>>

\* Element closes the socket handle (ops.rs:924-943).
\* Cancels all ops on handle (unlend if ungrouped, unarm if waiting, undry + ask_cancel if flying).
CloseSocket(accepts) ==
    /\ slotState = "Open"
    /\ LET recvWait == recvState = "Waiting"
           recvFly == ActiveRecv
           asks == recvState \in {"Flying", "CancelOwed"}
           disarmNow == recvWait \/ (~recvFly /\ groupActive)
           \* Unlends any Lent buffers when not held by a flying RecvMany.
           cancelLends == ~recvFly
       IN /\ slotState' = IF recvInKernel THEN "Closing" ELSE "Closed"
          /\ drying' = IF Mutation = "NoUndryOnCancel" THEN drying ELSE FALSE
          /\ cancelSqe' = (cancelSqe \/ (asks /\ accepts))
          /\ recvState' =
                IF recvWait THEN "Done"
                ELSE IF asks THEN Asked(accepts)
                ELSE recvState
          /\ recvCompletions' = IF recvWait THEN recvCompletions + 1 ELSE recvCompletions
          /\ groupActive' = IF disarmNow THEN FALSE ELSE groupActive
          /\ lendState' = [b \in Lends |->
                IF cancelLends /\ lendState[b] = "Lent" THEN "Done" ELSE lendState[b]]
          /\ lendInRing' = [b \in Lends |->
                IF cancelLends THEN FALSE ELSE lendInRing[b]]
          /\ lendCompletions' = [b \in Lends |->
                IF cancelLends /\ lendState[b] = "Lent" THEN lendCompletions[b] + 1 ELSE lendCompletions[b]]
          /\ UNCHANGED <<recvInKernel, bufUseAfterFree, restartedClosing, owedRetried>>

DoneStutter ==
    /\ slotState = "Closed"
    /\ recvState \in {"Idle", "Done"}
    /\ (\A b \in Lends : lendState[b] \in {"Idle", "Done"})
    /\ UNCHANGED vars

Next ==
    \/ \E b \in Lends : SubmitLend(b)
    \/ SubmitRecvMany
    \/ \E pushOk \in BOOLEAN : StartRecvMany(pushOk)
    \/ \E b \in Lends, filled \in BOOLEAN, more \in BOOLEAN, acc \in BOOLEAN :
           LandRecvMany(b, filled, more, acc)
    \/ \E b \in Lends : CancelLend(b)
    \/ \E acc \in BOOLEAN : CancelRecvMany(acc)
    \/ AskOwedRecv
    \/ \E acc \in BOOLEAN : CloseSocket(acc)
    \/ DoneStutter

\* The kernel ends a receive it was told to cancel. One it was not may go on forever, so what is
\* owed has to be asked again.
LandCancelled == cancelSqe /\ \E b \in Lends : LandRecvMany(b, FALSE, FALSE, TRUE)

\* Fairness on pump, owed cancel retry, and cancelled receives (submits/cancels/close optional).
Fairness ==
    /\ WF_vars(StartRecvMany(TRUE))
    /\ WF_vars(AskOwedRecv)
    /\ WF_vars(LandCancelled)

Spec == Init /\ [][Next]_vars /\ Fairness

\* -------------------- Contract Invariants --------------------

TypeOK ==
    /\ slotState \in {"Open", "Closing", "Closed"}
    /\ groupActive \in BOOLEAN
    /\ recvState \in {"Idle", "Waiting", "Flying", "CancelOwed", "Cancelling", "Done"}
    /\ recvInKernel \in BOOLEAN
    /\ recvCompletions \in 0..2
    /\ drying \in BOOLEAN
    /\ lendState \in [Lends -> {"Idle", "Lent", "Done"}]
    /\ lendInRing \in [Lends -> BOOLEAN]
    /\ lendCompletions \in [Lends -> 0..2]
    /\ bufUseAfterFree \in BOOLEAN
    /\ cancelSqe \in BOOLEAN
    /\ restartedClosing \in BOOLEAN

\* No buffer returned to element while kernel still owns it.
NoBufferUseAfterFree == ~bufUseAfterFree

\* A cancel is queued only for a receive the kernel still holds.
CancelOnlyWhatFlies == cancelSqe => recvInKernel

\* A receive counts as cancelling only once its cancel is queued.
CancellingWasAsked == recvState = "Cancelling" => cancelSqe

\* A Closing or Closed socket never re-arms RecvMany.
NeverRestartOnClosing == ~restartedClosing

\* Once Closed, no group remains active, no op is in kernel, and no buffer remains Lent.
ClosedMeansClean ==
    slotState = "Closed" =>
        /\ ~groupActive
        /\ ~recvInKernel
        /\ (\A b \in Lends : lendState[b] # "Lent" /\ ~lendInRing[b])

\* A provided buffer group never outlives its RecvMany op.
GroupOnlyWhileRecvActive ==
    groupActive => recvState \in {"Waiting", "Flying", "CancelOwed", "Cancelling"}

\* Every op completes at most once.
AtMostOnce ==
    /\ recvCompletions <= 1
    /\ \A b \in Lends : lendCompletions[b] <= 1

\* Liveness: once CloseSocket starts, the socket eventually closes cleanly.
EventuallyClosesCleanly ==
    (slotState = "Closing") ~> (slotState = "Closed")

\* Liveness: a receive that ran dry is ended or started again, refused cancel or not.
EventuallyDryEnds == drying ~> ~drying

\* Liveness: once CloseSocket starts, every lent buffer eventually resolves.
EventuallyLendsResolve ==
    \A b \in Lends :
        (lendState[b] = "Lent" /\ slotState = "Closing")
            ~> (lendState[b] = "Done")

\* Negative witness (must fail): a dry receive has its cancel refused.
WitnessDryCancelOwed == ~(drying /\ recvState = "CancelOwed")

\* Negative witness (must fail): both lends submitted, RecvMany landed a buffer, then dried/closed cleanly.
WitnessLendAndCloseClean ==
    ~(slotState = "Closed" /\ recvCompletions = 1 /\ lendCompletions["b1"] = 1 /\ lendCompletions["b2"] = 1)

=============================================================================
