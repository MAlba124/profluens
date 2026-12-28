----------------------------- MODULE ReactorOps -----------------------------
\* Protocol model of OsReactor op lifecycle, cancel-owed retries, slot/fd close
\* deferral, counter invariants, and Drop drain/abandon safety
\* (lib/reactor/src/lib.rs, lib/reactor/src/ops.rs).

EXTENDS Integers, FiniteSets

CONSTANTS
    QueueCap,
    Ordered,
    Endless,      \* Ops the kernel ends only when cancelled, a read of a hung network file
    Mutation

Ops == {"op1", "op2"}

VARIABLES
    slotState,
    slotFlying,
    slotBusyRead,
    opState,
    inKernel,
    bufReturned,
    completions,
    fileFlying,
    fileActiveOps,
    fileWaiting,
    owedRetried,
    nowaitRetried,
    cancelAsked,  \* [Ops -> BOOLEAN] a cancel of the op was queued
    dropped

vars == <<
    slotState, slotFlying, slotBusyRead,
    opState, inKernel, bufReturned, completions,
    fileFlying, fileActiveOps, fileWaiting, owedRetried,
    nowaitRetried, cancelAsked, dropped
>>

InKernelCount == Cardinality({op \in Ops : inKernel[op]})
ActiveStates == {"Flying", "CancelOwed", "Cancelling"}

\* ask_cancel: a cancel the queue refused is owed.
Asked(accepts) ==
    IF accepts \/ Mutation = "RefusedCancelForgotten" THEN "Cancelling" ELSE "CancelOwed"

Init ==
    /\ slotState = "Open"
    /\ slotFlying = 0
    /\ slotBusyRead = FALSE
    /\ opState = [op \in Ops |-> "Idle"]
    /\ inKernel = [op \in Ops |-> FALSE]
    /\ bufReturned = [op \in Ops |-> FALSE]
    /\ completions = [op \in Ops |-> 0]
    /\ fileFlying = 0
    /\ fileActiveOps = 0
    /\ fileWaiting = 0
    /\ owedRetried = [op \in Ops |-> FALSE]
    /\ nowaitRetried = [op \in Ops |-> FALSE]
    /\ cancelAsked = [op \in Ops |-> FALSE]
    /\ dropped = FALSE

\* Element submits a file Read op into the waiting queue (lib.rs submit -> pend + wait_at).
SubmitRead(op) ==
    /\ ~dropped
    /\ opState[op] = "Idle"
    /\ opState' = [opState EXCEPT ![op] = "Waiting"]
    /\ fileWaiting' = fileWaiting + 1
    /\ UNCHANGED <<slotState, slotFlying, slotBusyRead, inKernel, bufReturned, completions,
                   fileFlying, fileActiveOps, owedRetried, nowaitRetried, cancelAsked, dropped>>

\* Pump attempts to start a waiting op (lib.rs pump -> ops.rs start).
PumpStart(op) ==
    /\ ~dropped
    /\ opState[op] = "Waiting"
    /\ IF slotState # "Open" THEN
           \* Closing or Closed slot refuses new ops immediately with BadHandle (ops.rs:64).
           /\ opState' = [opState EXCEPT ![op] = "Done"]
           /\ bufReturned' = [bufReturned EXCEPT ![op] = TRUE]
           /\ completions' = [completions EXCEPT ![op] = @ + 1]
           /\ fileWaiting' = fileWaiting - 1
           /\ UNCHANGED <<slotState, slotFlying, slotBusyRead, inKernel,
                          fileFlying, fileActiveOps, owedRetried, nowaitRetried, cancelAsked, dropped>>
       ELSE
           /\ ~(Ordered /\ slotBusyRead)
           /\ InKernelCount < QueueCap
           /\ opState' = [opState EXCEPT ![op] = "Flying"]
           /\ inKernel' = [inKernel EXCEPT ![op] = TRUE]
           /\ fileWaiting' = fileWaiting - 1
           /\ fileFlying' = fileFlying + 1
           /\ fileActiveOps' = fileActiveOps + 1
           /\ slotFlying' = slotFlying + 1
           /\ slotBusyRead' = (slotBusyRead \/ Ordered)
           /\ UNCHANGED <<slotState, bufReturned, completions, owedRetried, nowaitRetried, cancelAsked, dropped>>

\* Helper: apply cancel_at / ask_cancel to a single op (ops.rs:990-1065).
\* `queueAccepts` models whether q.cancel(key) succeeds or refuses (SQ full).
CancelOp(op, queueAccepts) ==
    /\ ~dropped
    /\ opState[op] \in {"Waiting", "Flying", "CancelOwed"}
    /\ (opState[op] # "CancelOwed" \/ ~owedRetried[op])
    /\ IF opState[op] = "Waiting" THEN
           /\ opState' = [opState EXCEPT ![op] = "Done"]
           /\ bufReturned' = [bufReturned EXCEPT ![op] = TRUE]
           /\ completions' = [completions EXCEPT ![op] = @ + 1]
           /\ fileWaiting' = fileWaiting - 1
           /\ UNCHANGED <<slotState, slotFlying, slotBusyRead, inKernel,
                          fileFlying, fileActiveOps, owedRetried, nowaitRetried, cancelAsked, dropped>>
       ELSE
           \* Flying or CancelOwed: op is still in kernel!
           LET wasFlying == opState[op] = "Flying"
               decActive == wasFlying \/ Mutation = "DoubleDecActiveOnOwedCancel"
           IN /\ opState' = [opState EXCEPT ![op] = Asked(queueAccepts)]
              /\ cancelAsked' = [cancelAsked EXCEPT ![op] = queueAccepts]
              /\ fileActiveOps' = IF decActive THEN fileActiveOps - 1 ELSE fileActiveOps
              /\ owedRetried' =
                    IF ~wasFlying THEN [owedRetried EXCEPT ![op] = TRUE] ELSE owedRetried
              /\ bufReturned' =
                    IF Mutation = "CancelReturnsBufferEarly"
                    THEN [bufReturned EXCEPT ![op] = TRUE]
                    ELSE bufReturned
              /\ UNCHANGED <<slotState, slotFlying, slotBusyRead, inKernel, completions,
                             fileFlying, fileWaiting, nowaitRetried, dropped>>

\* Pump retries owed cancels once queue has room (ops.rs ask_owed).
AskOwed(op) ==
    /\ ~dropped
    /\ Mutation # "NoAskOwedRetry"
    /\ opState[op] = "CancelOwed"
    /\ opState' = [opState EXCEPT ![op] = "Cancelling"]
    /\ cancelAsked' = [cancelAsked EXCEPT ![op] = TRUE]
    /\ UNCHANGED <<slotState, slotFlying, slotBusyRead, inKernel, bufReturned, completions,
                   fileFlying, fileActiveOps, fileWaiting, owedRetried, nowaitRetried, dropped>>

\* Kernel completes an op (landed -> grounded -> finish or NOWAIT retry -> closable).
\* Any op may complete on its own, cancelled or not. Fairness says which must.
KernelLand(op, nowaitRetry) ==
    /\ ~dropped
    /\ inKernel[op]
    /\ opState[op] \in ActiveStates
    /\ LET wasCancelled == opState[op] \in {"CancelOwed", "Cancelling"}
           doRetry == ~wasCancelled /\ nowaitRetry /\ ~nowaitRetried[op]
           newSlotFlying == slotFlying - 1
           newFileFlying == fileFlying - 1
           newFileActive == IF wasCancelled THEN fileActiveOps ELSE fileActiveOps - 1
           \* Check closable(on) after grounding (ops.rs:495-501).
           closeNow == ~doRetry /\ slotState = "Closing" /\ newSlotFlying = 0
       IN /\ inKernel' = [inKernel EXCEPT ![op] = FALSE]
          /\ slotFlying' = newSlotFlying
          /\ slotBusyRead' = IF Ordered THEN FALSE ELSE slotBusyRead
          /\ fileFlying' = newFileFlying
          /\ fileActiveOps' = newFileActive
          /\ IF doRetry THEN
                 /\ opState' = [opState EXCEPT ![op] = "Waiting"]
                 /\ fileWaiting' = fileWaiting + 1
                 /\ nowaitRetried' = [nowaitRetried EXCEPT ![op] = TRUE]
                 /\ UNCHANGED <<slotState, bufReturned, completions>>
             ELSE
                 /\ opState' = [opState EXCEPT ![op] = "Done"]
                 /\ bufReturned' = [bufReturned EXCEPT ![op] = TRUE]
                 /\ completions' = [completions EXCEPT ![op] = @ + 1]
                 /\ slotState' = IF closeNow THEN "Closed" ELSE slotState
                 /\ UNCHANGED <<fileWaiting, nowaitRetried>>
          /\ UNCHANGED <<owedRetried, cancelAsked, dropped>>

\* Element submits Op::Close on the handle (ops.rs:924-953).
\* `refused` are the ops whose cancel the full queue did not take.
CloseHandle(refused) ==
    /\ ~dropped
    /\ slotState = "Open"
    /\ LET waitOps == {op \in Ops : opState[op] = "Waiting"}
           flyOps == {op \in Ops : opState[op] = "Flying"}
           askOps == {op \in Ops : opState[op] \in {"Flying", "CancelOwed"}}
           newOpState == [op \in Ops |->
               IF op \in waitOps THEN "Done"
               ELSE IF op \in askOps THEN Asked(op \notin refused)
               ELSE opState[op]]
           newBufRet == [op \in Ops |-> IF op \in waitOps THEN TRUE ELSE bufReturned[op]]
           newComp == [op \in Ops |-> IF op \in waitOps THEN completions[op] + 1 ELSE completions[op]]
           newFileWait == fileWaiting - Cardinality(waitOps)
           newFileActive == fileActiveOps - Cardinality(flyOps)
           newSlotState ==
               IF slotFlying = 0 \/ Mutation = "CloseReleasesImmediately" THEN "Closed"
               ELSE "Closing"
       IN /\ refused \subseteq askOps
          /\ slotState' = newSlotState
          /\ cancelAsked' = [op \in Ops |-> cancelAsked[op] \/ (op \in askOps \ refused)]
          /\ opState' = newOpState
          /\ bufReturned' = newBufRet
          /\ completions' = newComp
          /\ fileWaiting' = newFileWait
          /\ fileActiveOps' = newFileActive
          /\ UNCHANGED <<slotFlying, slotBusyRead, inKernel, fileFlying,
                         owedRetried, nowaitRetried, dropped>>

\* OsReactor::drop teardown: either quiesced cleanly or abandoned on timeout (lib.rs:342-357, 456-470).
ReactorDrop ==
    /\ ~dropped
    /\ dropped' = TRUE
    /\ IF InKernelCount = 0 THEN
           \* All kernel ops drained: close fd if still open/closing, mark remaining waiting ops done.
           /\ slotState' = IF slotState \in {"Open", "Closing"} THEN "Closed" ELSE slotState
           /\ opState' = [op \in Ops |-> IF opState[op] = "Waiting" THEN "Abandoned" ELSE opState[op]]
           /\ fileWaiting' = 0
           /\ UNCHANGED <<bufReturned, completions, inKernel, slotFlying, slotBusyRead,
                          fileFlying, fileActiveOps, owedRetried, nowaitRetried, cancelAsked>>
       ELSE
           \* Drain timed out with kernel ops in flight: leak fd and leak in-flight buffers (abandon).
           /\ slotState' = IF slotFlying > 0 THEN "Leaked"
                           ELSE IF slotState \in {"Open", "Closing"} THEN "Closed"
                           ELSE slotState
           /\ opState' = [op \in Ops |->
                   IF opState[op] \in {"Waiting", "Flying", "CancelOwed", "Cancelling"}
                   THEN "Abandoned" ELSE opState[op]]
           /\ fileWaiting' = 0
           /\ UNCHANGED <<bufReturned, completions, inKernel, slotFlying, slotBusyRead,
                          fileFlying, fileActiveOps, owedRetried, nowaitRetried, cancelAsked>>

DoneStutter ==
    /\ (dropped \/ (slotState = "Closed" /\ \A op \in Ops : opState[op] \in {"Idle", "Done"}))
    /\ UNCHANGED vars

Next ==
    \/ \E op \in Ops : SubmitRead(op)
    \/ \E op \in Ops : PumpStart(op)
    \/ \E op \in Ops, accepts \in BOOLEAN : CancelOp(op, accepts)
    \/ \E op \in Ops : AskOwed(op)
    \/ \E op \in Ops, retry \in BOOLEAN : KernelLand(op, retry)
    \/ \E refused \in SUBSET Ops : CloseHandle(refused)
    \/ ReactorDrop
    \/ DoneStutter

\* Fairness on reactor pump, cancel retries, and kernel completions (submit/cancel/close/drop optional).
Fairness ==
    /\ \A op \in Ops : WF_vars(PumpStart(op))
    /\ \A op \in Ops : WF_vars(AskOwed(op))
    /\ \A op \in Ops \ Endless : WF_vars(KernelLand(op, FALSE))
    /\ \A op \in Ops : WF_vars(cancelAsked[op] /\ KernelLand(op, FALSE))

Spec == Init /\ [][Next]_vars /\ Fairness

\* -------------------- Contract Invariants --------------------

TypeOK ==
    /\ slotState \in {"Open", "Closing", "Closed", "Leaked"}
    /\ slotFlying \in 0..Cardinality(Ops)
    /\ slotBusyRead \in BOOLEAN
    /\ opState \in [Ops -> {"Idle", "Waiting", "Flying", "CancelOwed", "Cancelling", "Done", "Abandoned"}]
    /\ inKernel \in [Ops -> BOOLEAN]
    /\ bufReturned \in [Ops -> BOOLEAN]
    /\ completions \in [Ops -> 0..2]
    /\ fileFlying \in 0..Cardinality(Ops)
    /\ fileActiveOps \in -2..Cardinality(Ops)
    /\ fileWaiting \in 0..Cardinality(Ops)
    /\ cancelAsked \in [Ops -> BOOLEAN]
    /\ dropped \in BOOLEAN

\* Kernel DMA safety: a buffer is NEVER returned to the element while the kernel still owns it.
NoBufferUseAfterFree ==
    \A op \in Ops : ~(inKernel[op] /\ bufReturned[op])

\* FD lifetime safety: the fd is NEVER closed while any op is still in flight in the kernel.
NoFdCloseWhileFlying ==
    slotState = "Closed" => (\A op \in Ops : ~inKernel[op])

\* Every submitted op completes at most once.
AtMostOnceCompletion ==
    \A op \in Ops : completions[op] <= 1

\* Bookkeeping counters always match ground truth while the reactor is alive.
ExactCounters ==
    ~dropped =>
        /\ fileFlying = Cardinality({op \in Ops : opState[op] \in ActiveStates})
        /\ fileActiveOps = Cardinality({op \in Ops : opState[op] = "Flying"})
        /\ fileWaiting = Cardinality({op \in Ops : opState[op] = "Waiting"})
        /\ slotFlying = fileFlying

\* If Ordered is enabled, at most one read is in the kernel at a time.
OrderedAtMostOneRead ==
    Ordered => InKernelCount <= 1

\* Liveness: every op the kernel gets done eventually finishes or is abandoned on drop.
EventuallyOpsResolve ==
    \A op \in Ops \ Endless :
        (opState[op] \in {"Waiting", "Flying", "CancelOwed", "Cancelling"})
            ~> (opState[op] \in {"Done", "Abandoned"})

\* Liveness: a cancelled op finishes whether or not it would have, even if its cancel was refused.
EventuallyCancelsResolve ==
    \A op \in Ops :
        (opState[op] \in {"CancelOwed", "Cancelling"}) ~> (opState[op] \in {"Done", "Abandoned"})

\* Liveness: once CloseHandle starts, the slot eventually closes or leaks on drop.
EventuallyCloseResolves ==
    (slotState = "Closing") ~> (slotState \in {"Closed", "Leaked"})

\* Negative witness (must fail): a read retried after a NOWAIT miss, its cancel refused and asked
\* again, then closed clean.
WitnessCancelOwedAndClose ==
    ~(slotState = "Closed" /\ ~dropped /\ completions["op1"] = 1 /\ nowaitRetried["op1"] /\ owedRetried["op1"])

=============================================================================
