--------------------------- MODULE FilePoolLanes ---------------------------
\* Protocol model of FilePool lane serialization (Lane::Slot, Lane::Path overlap),
\* cancel -> detached + rescue worker spawning, and quiesce timeout + deferred_fds
\* exact-once fd closure (lib/reactor/src/file_pool.rs).

EXTENDS Integers, FiniteSets

CONSTANTS
    Mutation

Jobs == {"jSlot1", "jSlot2", "jPathA", "jPathAB"}
Workers == {"wBase", "wRescue"}

JobLaneKind(job) ==
    IF job \in {"jSlot1", "jSlot2"} THEN "Slot" ELSE "Path"

JobPaths(job) ==
    IF job = "jPathA" THEN {"A"}
    ELSE IF job = "jPathAB" THEN {"A", "B"}
    ELSE {}

PathsOverlap(job1, job2) ==
    (JobPaths(job1) \cap JobPaths(job2)) # {}

VARIABLES
    jobState,       \* [Jobs -> "Idle" | "Pending" | "Active" | "Done" | "Cancelled"]
    jobDetached,    \* [Jobs -> BOOLEAN] active job was cancelled while running on a worker
    workerJob,      \* [Workers -> Jobs \cup {"None"}]
    rescueLive,     \* Whether the rescue worker was spawned
    shutdown,       \* FilePool::quiesce set state.shutdown = TRUE
    quiesced,       \* FilePool::quiesce has returned (either drained or timed out)
    fdOwner,        \* "Slot" | "Deferred" | "Closed"
    fdClosedCount,  \* Number of times the slot's fd has been closed
    useAfterClose   \* Safety witness: worker ran a Slot job while fd was already Closed

vars == <<
    jobState, jobDetached, workerJob, rescueLive,
    shutdown, quiesced, fdOwner, fdClosedCount, useAfterClose
>>

ActiveJobs == {j \in Jobs : jobState[j] = "Active"}
InFlightCount == Cardinality({j \in Jobs : jobState[j] \in {"Pending", "Active"}})

\* PoolState::lane_busy (file_pool.rs:163-178).
LaneBusy(job) ==
    IF JobLaneKind(job) = "Slot" THEN
        \E act \in ActiveJobs :
            /\ JobLaneKind(act) = "Slot"
            /\ (Mutation # "DetachedUnblocksSlot" \/ ~jobDetached[act])
    ELSE
        \E act \in ActiveJobs :
            /\ JobLaneKind(act) = "Path"
            /\ IF ~jobDetached[act] THEN TRUE
               ELSE (Mutation # "DetachedUnblocksOverlap" /\ PathsOverlap(act, job))

Init ==
    /\ jobState = [j \in Jobs |-> "Idle"]
    /\ jobDetached = [j \in Jobs |-> FALSE]
    /\ workerJob = [w \in Workers |-> "None"]
    /\ rescueLive = FALSE
    /\ shutdown = FALSE
    /\ quiesced = FALSE
    /\ fdOwner = "Slot"
    /\ fdClosedCount = 0
    /\ useAfterClose = FALSE

\* Reactor submits a job to FilePool (file_pool.rs:342-353).
SubmitJob(job) ==
    /\ ~shutdown
    /\ jobState[job] = "Idle"
    /\ jobState' = [jobState EXCEPT ![job] = "Pending"]
    /\ UNCHANGED <<jobDetached, workerJob, rescueLive, shutdown, quiesced,
                   fdOwner, fdClosedCount, useAfterClose>>

\* Idle live worker picks up a runnable pending job (file_pool.rs:514-530).
WorkerPick(w, job) ==
    /\ ~shutdown
    /\ (w = "wBase" \/ rescueLive)
    /\ workerJob[w] = "None"
    /\ jobState[job] = "Pending"
    /\ ~LaneBusy(job)
    /\ workerJob' = [workerJob EXCEPT ![w] = job]
    /\ jobState' = [jobState EXCEPT ![job] = "Active"]
    /\ useAfterClose' = (useAfterClose \/ (JobLaneKind(job) = "Slot" /\ fdOwner = "Closed"))
    /\ UNCHANGED <<jobDetached, rescueLive, shutdown, quiesced, fdOwner, fdClosedCount>>

\* Worker completes its active job; if shutdown and last in-flight, closes deferred fd (file_pool.rs:549-567).
WorkerFinish(w) ==
    /\ workerJob[w] # "None"
    /\ LET job == workerJob[w]
           badFd == (JobLaneKind(job) = "Slot" /\ fdOwner = "Closed")
           lastAfter == (InFlightCount = 1)
           closeDeferred == shutdown /\ lastAfter /\ fdOwner = "Deferred"
       IN /\ workerJob' = [workerJob EXCEPT ![w] = "None"]
          /\ jobState' = [jobState EXCEPT ![job] = "Done"]
          /\ jobDetached' = [jobDetached EXCEPT ![job] = FALSE]
          /\ useAfterClose' = (useAfterClose \/ badFd)
          /\ fdOwner' = IF closeDeferred THEN "Closed" ELSE fdOwner
          /\ fdClosedCount' = IF closeDeferred THEN fdClosedCount + 1 ELSE fdClosedCount
          /\ UNCHANGED <<rescueLive, shutdown, quiesced>>

\* Reactor cancels a pending or active job (file_pool.rs:360-393).
\* If active and all live workers are now detached, spawns rescue worker!
CancelJob(job) ==
    /\ ~shutdown
    /\ jobState[job] \in {"Pending", "Active"}
    /\ ~jobDetached[job]
    /\ IF jobState[job] = "Pending" THEN
           /\ jobState' = [jobState EXCEPT ![job] = "Cancelled"]
           /\ UNCHANGED <<jobDetached, rescueLive>>
       ELSE
           LET detAfter == Cardinality({j \in ActiveJobs : jobDetached[j]}) + 1
               liveCount == IF rescueLive THEN 2 ELSE 1
               spawnRescue == (Mutation # "NoRescueWorker") /\ (detAfter >= liveCount) /\ ~rescueLive
           IN /\ jobDetached' = [jobDetached EXCEPT ![job] = TRUE]
              /\ rescueLive' = (rescueLive \/ spawnRescue)
              /\ UNCHANGED jobState
    /\ UNCHANGED <<workerJob, shutdown, quiesced, fdOwner, fdClosedCount, useAfterClose>>

\* Reactor calls FilePool::quiesce(timeout): sets shutdown, drops pending jobs,
\* returns immediately if timeout expires while active workers remain (file_pool.rs:444-482).
QuiescePool ==
    /\ ~shutdown
    /\ shutdown' = TRUE
    /\ quiesced' = TRUE
    /\ jobState' = [j \in Jobs |-> IF jobState[j] = "Pending" THEN "Cancelled" ELSE jobState[j]]
    /\ UNCHANGED <<jobDetached, workerJob, rescueLive, fdOwner, fdClosedCount, useAfterClose>>

\* After quiesce returns, OsReactor::drop calls defer_close_fd(fd) (file_pool.rs:495-503).
DeferCloseFd ==
    /\ quiesced
    /\ fdOwner = "Slot"
    /\ IF InFlightCount > 0 /\ Mutation # "CloseFdWhileActive" THEN
           /\ fdOwner' = "Deferred"
           /\ UNCHANGED fdClosedCount
       ELSE
           /\ fdOwner' = "Closed"
           /\ fdClosedCount' = fdClosedCount + 1
    /\ UNCHANGED <<jobState, jobDetached, workerJob, rescueLive, shutdown, quiesced, useAfterClose>>

DoneStutter ==
    /\ quiesced
    /\ InFlightCount = 0
    /\ fdOwner = "Closed"
    /\ UNCHANGED vars

Next ==
    \/ \E job \in Jobs : SubmitJob(job)
    \/ \E w \in Workers, job \in Jobs : WorkerPick(w, job)
    \/ \E w \in Workers : WorkerFinish(w)
    \/ \E job \in Jobs : CancelJob(job)
    \/ QuiescePool
    \/ DeferCloseFd
    \/ DoneStutter

\* Fairness: non-detached workers always finish; detached workers eventually finish ONLY after
\* any runnable non-conflicting work had a chance (or after shutdown).
\* To catch NoRescueWorker: a detached jPathA blocks wBase until jSlot1 finishes if jSlot1 is Pending!
WorkerCanFinish(w) ==
    LET job == workerJob[w]
    IN /\ job # "None"
       /\ ( ~(job = "jPathA" /\ jobDetached[job] /\ jobState["jSlot1"] = "Pending" /\ ~shutdown) )

Fairness ==
    /\ \A w \in Workers, job \in Jobs : WF_vars(WorkerPick(w, job))
    /\ \A w \in Workers : WF_vars(WorkerCanFinish(w) /\ WorkerFinish(w))
    /\ WF_vars(DeferCloseFd)

Spec == Init /\ [][Next]_vars /\ Fairness

\* -------------------- Contract Invariants --------------------

TypeOK ==
    /\ jobState \in [Jobs -> {"Idle", "Pending", "Active", "Done", "Cancelled"}]
    /\ jobDetached \in [Jobs -> BOOLEAN]
    /\ workerJob \in [Workers -> (Jobs \cup {"None"})]
    /\ rescueLive \in BOOLEAN
    /\ shutdown \in BOOLEAN
    /\ quiesced \in BOOLEAN
    /\ fdOwner \in {"Slot", "Deferred", "Closed"}
    /\ fdClosedCount \in 0..2
    /\ useAfterClose \in BOOLEAN

\* At most one active worker ever touches Lane::Slot(0) at a time (even when detached).
SameSlotExclusive ==
    Cardinality({j \in ActiveJobs : JobLaneKind(j) = "Slot"}) <= 1

\* Overlapping Lane::Path jobs never run concurrently (even when one is detached),
\* and non-detached Path jobs serialize strictly against all other Path jobs.
OverlappingPathExclusive ==
    \A j1, j2 \in ActiveJobs :
        (j1 # j2 /\ JobLaneKind(j1) = "Path" /\ JobLaneKind(j2) = "Path") =>
            (jobDetached[j1] /\ jobDetached[j2] /\ ~PathsOverlap(j1, j2))

\* The slot's fd is never closed while an active Slot job still uses it.
NoUseAfterCloseFd ==
    /\ ~useAfterClose
    /\ (fdOwner = "Closed" => \A j \in ActiveJobs : JobLaneKind(j) # "Slot")

\* Deferred fd is closed at most once.
DeferredFdAtMostOnce == fdClosedCount <= 1

\* Liveness: every submitted non-overlapping Slot job finishes or cancels even if wBase is stuck on detached jPathA!
EventuallySlotJobResolves ==
    (jobState["jSlot1"] = "Pending") ~> (jobState["jSlot1"] \in {"Done", "Cancelled"})

\* Liveness: once quiesced, all active jobs drain and the fd closes exactly once.
EventuallyQuiescedAndClosed ==
    quiesced ~> (InFlightCount = 0 /\ fdOwner = "Closed" /\ fdClosedCount = 1)

\* Negative witness (must fail): rescue worker spawned while jPathA detached, ran jSlot1, then quiesced & deferred fd closed once.
WitnessRescueAndDeferredClose ==
    ~(rescueLive /\ quiesced /\ fdOwner = "Closed" /\ fdClosedCount = 1 /\ jobState["jSlot1"] = "Done")

=============================================================================
