------------------------ MODULE MemoryPoolRegionTrace ------------------------
EXTENDS MemoryPoolRegion, Sequences

CONSTANTS
    Trace

VARIABLE traceIdx

traceVars == <<vars, traceIdx>>

MatchState(ev) ==
    /\ ("detached" \in DOMAIN ev) => detached' = ev.detached
    /\ ("unmaps" \in DOMAIN ev) => unmaps' = ev.unmaps
    /\ ("acqGotSlot" \in DOMAIN ev) => acqGotSlot' = ev.acqGotSlot
    /\ ("parked" \in DOMAIN ev) => parked' = ev.parked
    /\ ("stateCount" \in DOMAIN ev) => stateCount' = ev.stateCount

TraceInit ==
    /\ Init
    /\ traceIdx = 1

TraceStep ==
    /\ traceIdx <= Len(Trace)
    /\ LET ev == Trace[traceIdx]
       IN /\ CASE ev.action = "AcqSample" -> AcqSample
               [] ev.action = "AcqTry" -> AcqTry
               [] ev.action = "AcqEnlist" -> AcqEnlist
               [] ev.action = "AcqPark" -> AcqPark
               [] ev.action = "AcqWake" -> AcqWake
               [] ev.action = "CloseSwapHead" -> CloseSwapHead
               [] ev.action = "CloseDetachState" -> CloseDetachState
               [] ev.action = "HolderGiveBack" -> HolderGiveBack(ev.slot)
               [] ev.action = "HolderWakeWanted" -> HolderWakeWanted(ev.slot)
               [] ev.action = "HolderDrainNote" -> HolderDrainNote(ev.slot)
               [] ev.action = "HolderDrainWake" -> HolderDrainWake(ev.slot)
               [] ev.action = "HolderDrainSub" -> HolderDrainSub(ev.slot)
               [] OTHER -> FALSE
          /\ MatchState(ev)
    /\ traceIdx' = traceIdx + 1

TraceDone ==
    /\ traceIdx > Len(Trace)
    /\ UNCHANGED traceVars

TraceNext == TraceStep \/ TraceDone
TraceSpec == TraceInit /\ [][TraceNext]_traceVars /\ WF_traceVars(TraceStep)
TraceAccepted == <>(traceIdx > Len(Trace))

\* Valid trace: acquirer parks -> CloseSwapHead -> s1 drains BEFORE CloseDetachState (stateCount=-1) ->
\* CloseDetachState (stateCount=1) -> acquirer wakes & gets slot -> s2 drains (stateCount=0 -> unmap=1).
GoodTrace == <<
    [action |-> "AcqSample"],
    [action |-> "AcqTry"],
    [action |-> "AcqEnlist"],
    [action |-> "AcqTry"],
    [action |-> "AcqPark", parked |-> 1],
    [action |-> "CloseSwapHead"],
    [action |-> "HolderGiveBack", slot |-> "s1"],
    [action |-> "HolderDrainNote", slot |-> "s1"],
    [action |-> "HolderDrainWake", slot |-> "s1"],
    [action |-> "HolderDrainSub", slot |-> "s1", stateCount |-> -1, unmaps |-> 0],
    [action |-> "CloseDetachState", detached |-> TRUE, stateCount |-> 1, unmaps |-> 0],
    [action |-> "AcqWake", parked |-> 0],
    [action |-> "AcqSample"],
    [action |-> "AcqTry", acqGotSlot |-> TRUE],
    [action |-> "HolderGiveBack", slot |-> "s2"],
    [action |-> "HolderDrainNote", slot |-> "s2"],
    [action |-> "HolderDrainWake", slot |-> "s2"],
    [action |-> "HolderDrainSub", slot |-> "s2", stateCount |-> 0, unmaps |-> 1]
>>

\* Invalid trace: claims CloseDetachState unmaps immediately while s1 and s2 are still held.
BadTracePrematureUnmap == <<
    [action |-> "CloseSwapHead"],
    [action |-> "CloseDetachState", detached |-> TRUE, unmaps |-> 1]
>>

=============================================================================
