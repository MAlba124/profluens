----------------------------- MODULE ReactorPunt -----------------------------
\* Protocol model of adaptive RWF_NOWAIT read punting and token-guarded per-device
\* cold-cache probe ownership across concurrent random-access handles
\* (lib/reactor/src/punt.rs, lib/reactor/src/ops.rs, lib/reactor/src/lib.rs).

EXTENDS Integers, FiniteSets

CONSTANTS
    Mutation

Handles == {"h1", "h2"}
MaxInterval == 2

VARIABLES
    \* Shared DeviceEntry state for one st_dev
    devNowait,       \* Whether RWF_NOWAIT is still enabled on this device
    devTemp,         \* "Unknown" | "Warm" | "Cold"
    devProbeOwner,   \* "None" or the owning handle (models monotonic probe_token)
    devUntilProbe,   \* Countdown until next Cold probe (0..MaxInterval)
    devInterval,     \* Current Cold probe backoff interval (1..MaxInterval)
    devColdStreak,   \* Consecutive misses in Warm (0..1)
    \* Per-handle state
    hState,          \* [Handles -> "Closed" | "Open"]
    hPunt,           \* [Handles -> "Inline" | "Warming" | "Punted" | "Always"]
    hWarmSent,       \* [Handles -> BOOLEAN] Warming.probe_sent
    hProbeToken,     \* [Handles -> BOOLEAN] Slot.device_probe != 0
    hReadState       \* [Handles -> "Idle" | "Nowait" | "Punted"]

vars == <<
    devNowait, devTemp, devProbeOwner, devUntilProbe, devInterval, devColdStreak,
    hState, hPunt, hWarmSent, hProbeToken, hReadState
>>

Init ==
    /\ devNowait = TRUE
    /\ devTemp = "Unknown"
    /\ devProbeOwner = "None"
    /\ devUntilProbe = 0
    /\ devInterval = 1
    /\ devColdStreak = 0
    /\ hState = [h \in Handles |-> "Closed"]
    /\ hPunt = [h \in Handles |-> "Always"]
    /\ hWarmSent = [h \in Handles |-> FALSE]
    /\ hProbeToken = [h \in Handles |-> FALSE]
    /\ hReadState = [h \in Handles |-> "Idle"]

\* The owner submitted its probe read (Probe.reads > 0), so no open may take the probe over.
ProbeFlies == devProbeOwner # "None" /\ hReadState[devProbeOwner] = "Nowait"

\* An open on a device not known warm may probe: the countdown ran out and no probe read flies.
MayProbe ==
    /\ devUntilProbe = 0
    /\ IF Mutation = "IdleOwnerKeepsProbe" THEN devProbeOwner = "None"
       ELSE Mutation = "AllowsDoubleProbe" \/ ~ProbeFlies

\* Open a random-access file handle on the device: DeviceCache::initial_punt (punt.rs).
OpenFile(h) ==
    /\ hState[h] = "Closed"
    /\ IF ~devNowait THEN
           /\ hState' = [hState EXCEPT ![h] = "Open"]
           /\ hPunt' = [hPunt EXCEPT ![h] = "Always"]
           /\ hWarmSent' = [hWarmSent EXCEPT ![h] = FALSE]
           /\ hProbeToken' = [hProbeToken EXCEPT ![h] = FALSE]
           /\ UNCHANGED <<devTemp, devProbeOwner, devUntilProbe>>
       ELSE IF devTemp = "Warm" THEN
           /\ hState' = [hState EXCEPT ![h] = "Open"]
           /\ hPunt' = [hPunt EXCEPT ![h] = "Inline"]
           /\ hWarmSent' = [hWarmSent EXCEPT ![h] = FALSE]
           /\ hProbeToken' = [hProbeToken EXCEPT ![h] = FALSE]
           /\ UNCHANGED <<devTemp, devProbeOwner, devUntilProbe>>
       ELSE
           \* DeviceTemp::Unknown or DeviceTemp::Cold
              IF MayProbe THEN
                  /\ hState' = [hState EXCEPT ![h] = "Open"]
                  /\ hPunt' = [hPunt EXCEPT ![h] = "Inline"]
                  /\ hWarmSent' = [hWarmSent EXCEPT ![h] = FALSE]
                  /\ hProbeToken' = [hProbeToken EXCEPT ![h] = TRUE]
                  /\ devProbeOwner' = h
                  /\ devUntilProbe' = IF devTemp = "Unknown" THEN 1 ELSE devInterval
                  /\ UNCHANGED devTemp
              ELSE
                  /\ hState' = [hState EXCEPT ![h] = "Open"]
                  /\ hPunt' = [hPunt EXCEPT ![h] = "Punted"]
                  /\ hWarmSent' = [hWarmSent EXCEPT ![h] = FALSE]
                  /\ hProbeToken' = [hProbeToken EXCEPT ![h] = FALSE]
                  /\ devUntilProbe' = IF devUntilProbe > 0 THEN devUntilProbe - 1 ELSE 0
                  /\ UNCHANGED <<devTemp, devProbeOwner>>
    /\ UNCHANGED <<devNowait, devInterval, devColdStreak, hReadState>>

\* Close a handle with no active read: release_take_fd -> DeviceCache::release_probe (lib.rs:558-573, punt.rs:384-398).
CloseFile(h) ==
    /\ hState[h] = "Open"
    /\ hReadState[h] = "Idle"
    /\ LET hasToken == hProbeToken[h] /\ Mutation # "NoReleaseProbeOnClose"
           tokenMatches ==
               IF Mutation = "UncheckedReleaseProbe"
               THEN devProbeOwner # "None"
               ELSE devProbeOwner = h
       IN /\ hState' = [hState EXCEPT ![h] = "Closed"]
          /\ hPunt' = [hPunt EXCEPT ![h] = "Always"]
          /\ hWarmSent' = [hWarmSent EXCEPT ![h] = FALSE]
          /\ hProbeToken' = [hProbeToken EXCEPT ![h] = FALSE]
          /\ IF hasToken /\ tokenMatches /\ devTemp = "Unknown" THEN
                 /\ devProbeOwner' = "None"
                 /\ devUntilProbe' = 0
             ELSE IF hasToken /\ tokenMatches /\ devTemp = "Cold" /\ Mutation # "ReleaseProbeSkipsCold" THEN
                 /\ devProbeOwner' = "None"
                 /\ devUntilProbe' = 0
             ELSE
                 /\ UNCHANGED <<devProbeOwner, devUntilProbe>>
    /\ UNCHANGED <<devNowait, devTemp, devInterval, devColdStreak, hReadState>>

\* h's probe went to a later open, or resolved cold, before h read: DeviceCache::probe_lapsed.
Lapsed(h) ==
    /\ Mutation # "LapsedReadsInline"
    /\ hProbeToken[h]
    /\ devTemp # "Warm"
    /\ devProbeOwner # h

\* Start a read on open handle h: drop_lapsed_probe, ReadPunt::decide, commit_dispatch (ops.rs).
StartRead(h) ==
    /\ hState[h] = "Open"
    /\ hReadState[h] = "Idle"
    /\ hProbeToken' = [hProbeToken EXCEPT ![h] = @ /\ ~Lapsed(h)]
    /\ hPunt' = [hPunt EXCEPT ![h] = IF Lapsed(h) THEN "Punted" ELSE @]
    /\ IF hPunt[h] = "Always" \/ Lapsed(h) THEN
           /\ hReadState' = [hReadState EXCEPT ![h] = "Punted"]
           /\ UNCHANGED hWarmSent
       ELSE IF hPunt[h] = "Inline" THEN
           /\ hReadState' = [hReadState EXCEPT ![h] = "Nowait"]
           /\ UNCHANGED hWarmSent
       ELSE IF hPunt[h] = "Warming" THEN
           IF ~hWarmSent[h] THEN
               /\ hReadState' = [hReadState EXCEPT ![h] = "Nowait"]
               /\ hWarmSent' = [hWarmSent EXCEPT ![h] = TRUE]
           ELSE
               /\ hReadState' = [hReadState EXCEPT ![h] = "Punted"]
               /\ UNCHANGED hWarmSent
       ELSE
           \* Punted: per-handle probe fires Nowait.
           /\ hReadState' = [hReadState EXCEPT ![h] = "Nowait"]
           /\ UNCHANGED hWarmSent
    /\ UNCHANGED <<devNowait, devTemp, devProbeOwner, devUntilProbe, devInterval, devColdStreak,
                   hState>>

\* Punted read completes without touching device temperature.
LandPuntedRead(h) ==
    /\ hReadState[h] = "Punted"
    /\ hReadState' = [hReadState EXCEPT ![h] = "Idle"]
    /\ UNCHANGED <<devNowait, devTemp, devProbeOwner, devUntilProbe, devInterval, devColdStreak,
                   hState, hPunt, hWarmSent, hProbeToken>>

\* Nowait read hits page cache: record_read_hit (ops.rs:745-752, punt.rs:138-150, 400-406).
\* Note: only clears h's own token; any other handle's stale token is safely ignored by probe_token check!
LandNowaitHit(h) ==
    /\ hReadState[h] = "Nowait"
    /\ hReadState' = [hReadState EXCEPT ![h] = "Idle"]
    /\ hProbeToken' = [hProbeToken EXCEPT ![h] = FALSE]
    /\ hPunt' = [hPunt EXCEPT ![h] =
            IF hPunt[h] = "Punted" THEN "Warming"
            ELSE IF hPunt[h] = "Warming" THEN "Inline"
            ELSE hPunt[h]]
    /\ hWarmSent' = [hWarmSent EXCEPT ![h] = FALSE]
    /\ devTemp' = "Warm"
    /\ devProbeOwner' = "None"
    /\ devColdStreak' = 0
    /\ UNCHANGED <<devNowait, devUntilProbe, devInterval, hState>>

\* Nowait read misses (EAGAIN -> punted retry): record_read_miss (ops.rs:755-762, punt.rs:152-184, 409-447).
LandNowaitMiss(h) ==
    /\ hReadState[h] = "Nowait"
    /\ hReadState' = [hReadState EXCEPT ![h] = "Idle"]
    /\ hProbeToken' = [hProbeToken EXCEPT ![h] = FALSE]
    /\ hPunt' = [hPunt EXCEPT ![h] = IF hPunt[h] = "Always" THEN "Always" ELSE "Punted"]
    /\ hWarmSent' = [hWarmSent EXCEPT ![h] = FALSE]
    /\ IF Mutation = "FixSiblingMiss" /\ devTemp # "Warm" /\ devProbeOwner \notin {"None", h} THEN
           UNCHANGED <<devTemp, devProbeOwner, devUntilProbe, devInterval, devColdStreak>>
       ELSE IF devTemp = "Unknown" THEN
           /\ devTemp' = "Cold"
           /\ devProbeOwner' = "None"
           /\ devUntilProbe' = 1
           /\ devInterval' = 1
           /\ devColdStreak' = 0
       ELSE IF devTemp = "Warm" THEN
           IF devColdStreak + 1 >= 2 THEN
               /\ devTemp' = "Cold"
               /\ devProbeOwner' = "None"
               /\ devUntilProbe' = 1
               /\ devInterval' = 1
               /\ devColdStreak' = 0
           ELSE
               /\ devColdStreak' = devColdStreak + 1
               /\ UNCHANGED <<devTemp, devProbeOwner, devUntilProbe, devInterval>>
       ELSE
           \* Cold
           IF devProbeOwner # "None" THEN
               LET nextInt == IF devInterval * 2 > MaxInterval THEN MaxInterval ELSE devInterval * 2
               IN /\ devProbeOwner' = "None"
                  /\ devInterval' = nextInt
                  /\ devUntilProbe' = nextInt
                  /\ UNCHANGED <<devTemp, devColdStreak>>
           ELSE
               /\ UNCHANGED <<devTemp, devProbeOwner, devUntilProbe, devInterval, devColdStreak>>
    /\ UNCHANGED <<devNowait, hState>>

\* Nowait read cancelled or fails with OS error: abort_read_probe (ops.rs:727-743, punt.rs:211-215).
AbortNowaitProbe(h) ==
    /\ hReadState[h] = "Nowait"
    /\ hReadState' = [hReadState EXCEPT ![h] = "Idle"]
    /\ hWarmSent' =
           IF Mutation = "NoWarmingProbeAbort" THEN hWarmSent
           ELSE [hWarmSent EXCEPT ![h] = FALSE]
    /\ UNCHANGED <<devNowait, devTemp, devProbeOwner, devUntilProbe, devInterval, devColdStreak,
                   hState, hPunt, hProbeToken>>

\* Slow io_uring_enter submit guard: guard_nowait_latency (lib.rs:817-828, punt.rs:449-465).
SlowSubmit(latch) ==
    /\ devNowait
    /\ \E h \in Handles : hReadState[h] = "Nowait"
    /\ IF latch THEN
           /\ devNowait' = FALSE
           /\ devProbeOwner' = "None"
           /\ hPunt' = [h \in Handles |->
                   IF hState[h] = "Open" /\ (Mutation # "NoSiblingLatchOnSlowSubmit" \/ hReadState[h] = "Nowait")
                   THEN "Always" ELSE hPunt[h]]
           /\ hWarmSent' = [h \in Handles |-> FALSE]
           /\ hProbeToken' = [h \in Handles |-> FALSE]
           /\ UNCHANGED <<devTemp, devUntilProbe, devInterval, devColdStreak>>
       ELSE
           /\ devTemp' = "Cold"
           /\ devProbeOwner' = "None"
           /\ devUntilProbe' = MaxInterval
           /\ devInterval' = MaxInterval
           /\ devColdStreak' = 0
           /\ hPunt' = [h \in Handles |-> IF hState[h] = "Open" THEN "Punted" ELSE hPunt[h]]
           /\ hWarmSent' = [h \in Handles |-> FALSE]
           /\ hProbeToken' = [h \in Handles |-> FALSE]
           /\ UNCHANGED devNowait
    /\ UNCHANGED <<hState, hReadState>>

Next ==
    \/ \E h \in Handles : OpenFile(h)
    \/ \E h \in Handles : CloseFile(h)
    \/ \E h \in Handles : StartRead(h)
    \/ \E h \in Handles : LandPuntedRead(h)
    \/ \E h \in Handles : LandNowaitHit(h)
    \/ \E h \in Handles : LandNowaitMiss(h)
    \/ \E h \in Handles : AbortNowaitProbe(h)
    \/ \E latch \in BOOLEAN : SlowSubmit(latch)

Fairness ==
    /\ \A h \in Handles : WF_vars(LandPuntedRead(h))
    /\ \A h \in Handles : WF_vars(LandNowaitHit(h))

Spec == Init /\ [][Next]_vars /\ Fairness

\* -------------------- Contract Invariants --------------------

TypeOK ==
    /\ devNowait \in BOOLEAN
    /\ devTemp \in {"Unknown", "Warm", "Cold"}
    /\ devProbeOwner \in ({"None"} \cup Handles)
    /\ devUntilProbe \in 0..MaxInterval
    /\ devInterval \in 1..MaxInterval
    /\ devColdStreak \in 0..1
    /\ hState \in [Handles -> {"Closed", "Open"}]
    /\ hPunt \in [Handles -> {"Inline", "Warming", "Punted", "Always"}]
    /\ hWarmSent \in [Handles -> BOOLEAN]
    /\ hProbeToken \in [Handles -> BOOLEAN]
    /\ hReadState \in [Handles -> {"Idle", "Nowait", "Punted"}]


\* The probe never passes to another handle while its owner's probe read is in flight.
FlyingProbeKeepsOwner ==
    [][(ProbeFlies /\ devProbeOwner' # "None") => devProbeOwner' = devProbeOwner]_vars

\* A handle closing never ends the probe of another.
CloseKeepsOthersProbe ==
    [][\A h \in Handles :
        (hState[h] = "Open" /\ hState'[h] = "Closed" /\ devProbeOwner \notin {"None", h})
        => devProbeOwner' = devProbeOwner]_vars

\* OPEN, violated today: a probe whose read flies stands until that read ends, the device is shown
\* warm or a slow submit punts its handle. The miss of a handle that does not hold the probe ends
\* it too (DeviceCache::on_miss), so a later open sends a second one beside it. Holds under
\* FixSiblingMiss, where such a miss leaves the probe alone.
FlyingProbeStands ==
    [][(ProbeFlies /\ devProbeOwner' = "None") =>
        \/ hReadState'[devProbeOwner] = "Idle"
        \/ devTemp' = "Warm"
        \/ hPunt'[devProbeOwner] \in {"Punted", "Always"}]_vars

\* Every active device probe token is owned by an actually open handle (never wedged).
ActiveProbeHasOpenOwner ==
    devProbeOwner # "None" => (hState[devProbeOwner] = "Open" /\ hProbeToken[devProbeOwner])

\* Warming.probe_sent is TRUE only while an active Nowait probe read is actually in flight.
WarmingProbeConsistent ==
    \A h \in Handles : (hPunt[h] = "Warming" /\ hWarmSent[h]) => hReadState[h] = "Nowait"

\* Once RWF_NOWAIT is latched off on a device, every open handle on it is in Always.
LatchedMeansNoNowait ==
    ~devNowait => (\A h \in Handles : hState[h] = "Open" => hPunt[h] = "Always")

\* An owner that never reads does not starve the device: once the countdown is out and no probe
\* read flies, the next open gets the probe.
IdleOwnerGivesWay ==
    [][\A h \in Handles :
        (/\ hState[h] = "Closed" /\ hState'[h] = "Open"
         /\ devNowait /\ devTemp # "Warm" /\ devUntilProbe = 0
         /\ \A o \in Handles : ~(hProbeToken[o] /\ hReadState[o] = "Nowait"))
        => hProbeToken'[h]]_vars

\* A handle whose probe is no longer its own never reads inline on a device not known warm.
LapsedOwnerPunts ==
    [][\A h \in Handles :
        (/\ hReadState[h] = "Idle" /\ hReadState'[h] = "Nowait"
         /\ hProbeToken[h] /\ devTemp # "Warm")
        => devProbeOwner = h]_vars

\* Liveness: every started read eventually finishes.
EventuallyReadsComplete ==
    \A h \in Handles : (hReadState[h] # "Idle") ~> (hReadState[h] = "Idle")

\* Negative witness (must fail): a device backed off to MaxInterval, then warm again.
WitnessColdBackoffAndWarmRecovery ==
    ~(devTemp = "Warm" /\ devInterval = MaxInterval)

=============================================================================
