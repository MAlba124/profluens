-------------------------- MODULE ReactorPuntTrace --------------------------
EXTENDS ReactorPunt, Sequences

CONSTANTS
    Trace

VARIABLE traceIdx

traceVars == <<vars, traceIdx>>

MatchState(ev) ==
    /\ ("devTemp" \in DOMAIN ev) => devTemp' = ev.devTemp
    /\ ("devProbeOwner" \in DOMAIN ev) => devProbeOwner' = ev.devProbeOwner
    /\ ("h" \in DOMAIN ev /\ "hPunt" \in DOMAIN ev) => hPunt'[ev.h] = ev.hPunt
    /\ ("h" \in DOMAIN ev /\ "hWarmSent" \in DOMAIN ev) => hWarmSent'[ev.h] = ev.hWarmSent

TraceInit ==
    /\ Init
    /\ traceIdx = 1

TraceStep ==
    /\ traceIdx <= Len(Trace)
    /\ LET ev == Trace[traceIdx]
       IN /\ CASE ev.action = "OpenFile" -> OpenFile(ev.h)
               [] ev.action = "CloseFile" -> CloseFile(ev.h)
               [] ev.action = "StartRead" -> StartRead(ev.h)
               [] ev.action = "LandPuntedRead" -> LandPuntedRead(ev.h)
               [] ev.action = "LandNowaitHit" -> LandNowaitHit(ev.h)
               [] ev.action = "LandNowaitMiss" -> LandNowaitMiss(ev.h)
               [] ev.action = "AbortNowaitProbe" -> AbortNowaitProbe(ev.h)
               [] ev.action = "SlowSubmit" -> SlowSubmit(ev.latch)
               [] OTHER -> FALSE
          /\ MatchState(ev)
    /\ traceIdx' = traceIdx + 1

TraceDone ==
    /\ traceIdx > Len(Trace)
    /\ UNCHANGED traceVars

TraceNext == TraceStep \/ TraceDone
TraceSpec == TraceInit /\ [][TraceNext]_traceVars /\ WF_traceVars(TraceStep)
TraceAccepted == <>(traceIdx > Len(Trace))

\* Valid trace: h1 opens Unknown (owns probe), misses -> Cold; h1 probes & hits -> Warming;
\* Warming probe starts then aborts (clears hWarmSent); next probe hits -> Inline.
GoodTrace == <<
    [action |-> "OpenFile", h |-> "h1", devTemp |-> "Unknown", devProbeOwner |-> "h1"],
    [action |-> "StartRead", h |-> "h1"],
    [action |-> "LandNowaitMiss", h |-> "h1", devTemp |-> "Cold", devProbeOwner |-> "None"],
    [action |-> "StartRead", h |-> "h1"],
    [action |-> "LandNowaitHit", h |-> "h1", devTemp |-> "Warm", hPunt |-> "Warming", hWarmSent |-> FALSE],
    [action |-> "StartRead", h |-> "h1", hWarmSent |-> TRUE],
    [action |-> "AbortNowaitProbe", h |-> "h1", hWarmSent |-> FALSE],
    [action |-> "StartRead", h |-> "h1", hWarmSent |-> TRUE],
    [action |-> "LandNowaitHit", h |-> "h1", hPunt |-> "Inline", hWarmSent |-> FALSE]
>>

\* Invalid trace: claims CloseFile leaves devProbeOwner stuck on h1 after probe owner closes.
BadTraceLeakedProbe == <<
    [action |-> "OpenFile", h |-> "h1", devProbeOwner |-> "h1"],
    [action |-> "CloseFile", h |-> "h1", devProbeOwner |-> "h1"]
>>

=============================================================================
