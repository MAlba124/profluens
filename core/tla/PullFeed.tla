------------------------------ MODULE PullFeed ------------------------------
\* Protocol model of core/src/pull.rs::Feed pull-mode byte-window reordering,
\* out-of-order completions, short-read EOF truncation, restart epoch filtering,
\* aside range pass-through, and end_asks signaling (core/src/pull.rs:110-307).

EXTENDS Integers, Sequences, FiniteSets

CONSTANTS
    FileLen,      \* Actual file length (e.g. 5 with WindowSize = 2 -> windows [0..2), [2..4), [4..5), [6..))
    WindowSize,   \* Window bytes per ask (2)
    Depth,        \* Max windows out + early (2)
    MaxRestarts,  \* Max restart epochs (1)
    Mutation

NONE == -1
ASIDE_TAG == -2

VARIABLES
    asked,          \* Next byte offset to ask
    nextOff,        \* Next expected byte offset to hand to consumer
    outCount,       \* Number of current-epoch windows in flight
    knownEnd,       \* NONE or discovered EOF byte offset
    restarts,       \* Current restart epoch (0..MaxRestarts)
    over,           \* Whether end_asks was sent to source
    holdEnd,        \* Whether hold_end suppresses end_asks
    inFlight,       \* Set of [epoch, off, want] currently in source/reactor
    early,          \* Set of [off, len] buffered early waiting for nextOff
    asks,           \* Set of [off, want] outstanding asks for short-read check
    asideInFlight,  \* Whether an aside read is currently in flight
    asideDone,      \* Count of completed aside reads
    delivered,      \* Sequence of [off, len] windows handed to consumer since last restart
    outOfOrderBug,  \* Safety witness: window handed out of byte order or stale epoch handed
    doubleHandBug   \* Safety witness: window past EOF handed to consumer

vars == <<
    asked, nextOff, outCount, knownEnd, restarts, over, holdEnd,
    inFlight, early, asks, asideInFlight, asideDone, delivered,
    outOfOrderBug, doubleHandBug
>>

LastLimit == IF knownEnd = NONE THEN FileLen + WindowSize ELSE knownEnd
HeldCount == outCount + Cardinality(early)

Init ==
    /\ asked = 0
    /\ nextOff = 0
    /\ outCount = 0
    /\ knownEnd = NONE
    /\ restarts = 0
    /\ over = FALSE
    /\ holdEnd = FALSE
    /\ inFlight = {}
    /\ early = {}
    /\ asks = {}
    /\ asideInFlight = FALSE
    /\ asideDone = 0
    /\ delivered = <<>>
    /\ outOfOrderBug = FALSE
    /\ doubleHandBug = FALSE

\* Feed::ask: ask one window while held < Depth and asked < last (pull.rs:196-230).
AskWindow ==
    /\ HeldCount < Depth
    /\ asked < LastLimit
    /\ LET room == LastLimit - asked
           want == IF WindowSize < room THEN WindowSize ELSE room
           req == [epoch |-> restarts, off |-> asked, want |-> want]
       IN /\ inFlight' = inFlight \cup {req}
          /\ asks' = asks \cup {[off |-> asked, want |-> want]}
          /\ asked' = asked + want
          /\ outCount' = outCount + 1
          /\ UNCHANGED <<nextOff, knownEnd, restarts, over, holdEnd, early,
                         asideInFlight, asideDone, delivered, outOfOrderBug, doubleHandBug>>

\* Feed::ask end signaling: send end_asks once asked >= knownEnd and !holdEnd (pull.rs:226-229, 243-245).
SendEndAsks ==
    /\ ~over
    /\ ~holdEnd
    /\ knownEnd # NONE
    /\ asked >= knownEnd
    /\ over' = TRUE
    /\ UNCHANGED <<asked, nextOff, outCount, knownEnd, restarts, holdEnd,
                   inFlight, early, asks, asideInFlight, asideDone, delivered,
                   outOfOrderBug, doubleHandBug>>

\* Feed::aside: request an out-of-band range beside sequential windows (pull.rs:249-258).
AskAside ==
    /\ ~asideInFlight
    /\ asideDone = 0
    /\ asideInFlight' = TRUE
    /\ UNCHANGED <<asked, nextOff, outCount, knownEnd, restarts, over, holdEnd,
                   inFlight, early, asks, asideDone, delivered, outOfOrderBug, doubleHandBug>>

CompleteAside ==
    /\ asideInFlight
    /\ asideInFlight' = FALSE
    /\ asideDone' = asideDone + 1
    /\ UNCHANGED <<asked, nextOff, outCount, knownEnd, restarts, over, holdEnd,
                   inFlight, early, asks, delivered, outOfOrderBug, doubleHandBug>>

\* Source serves an in-flight window (may complete OUT OF ORDER relative to ask order!).
\* Actual bytes read = min(want, max(0, FileLen - off)).
ServeWindowAt(req) ==
    /\ req \in inFlight
    /\ LET actualLen ==
               IF req.off >= FileLen THEN 0
               ELSE IF req.off + req.want > FileLen THEN FileLen - req.off
               ELSE req.want
           stale == req.epoch # restarts
       IN /\ inFlight' = inFlight \ {req}
          /\ IF stale /\ Mutation # "NoEpochCheck" THEN
                 \* Stale window from before restart(): dropped cleanly (pull.rs:273-275).
                 UNCHANGED <<nextOff, outCount, knownEnd, early, asks, delivered,
                             outOfOrderBug, doubleHandBug>>
             ELSE IF stale THEN
                 \* Mutant NoEpochCheck: delivers stale window from old epoch!
                 /\ outOfOrderBug' = TRUE
                 /\ UNCHANGED <<nextOff, outCount, knownEnd, early, asks, delivered, doubleHandBug>>
             ELSE
                 LET newOut == IF outCount > 0 THEN outCount - 1 ELSE 0
                     pastEnd == knownEnd # NONE /\ req.off >= knownEnd
                 IN IF req.off = nextOff THEN
                        \* Hand directly (pull.rs:278-280, 290-303).
                        LET isShort == actualLen < req.want
                            newEnd == IF isShort /\ (knownEnd = NONE \/ req.off + actualLen < knownEnd)
                                      THEN req.off + actualLen ELSE knownEnd
                            dropEarly == isShort /\ (knownEnd = NONE \/ req.off + actualLen < knownEnd)
                                         /\ Mutation # "NoClearEarlyOnShort"
                            newEarly == IF dropEarly THEN {} ELSE early
                            newAsks == {a \in asks : a.off # req.off /\ (~dropEarly \/ a.off < newEnd)}
                        IN /\ outCount' = newOut
                           /\ knownEnd' = newEnd
                           /\ early' = newEarly
                           /\ asks' = newAsks
                           /\ nextOff' = req.off + actualLen
                           /\ delivered' = Append(delivered, [off |-> req.off, len |-> actualLen])
                           /\ doubleHandBug' = (doubleHandBug \/ (knownEnd # NONE /\ req.off >= knownEnd))
                           /\ UNCHANGED outOfOrderBug
                    ELSE IF pastEnd /\ Mutation # "NoDropPastEnd" THEN
                        \* Past discovered short EOF: drop and reclaim slot (pull.rs:282-285).
                        /\ outCount' = newOut
                        /\ asks' = {a \in asks : a.off # req.off}
                        /\ UNCHANGED <<nextOff, knownEnd, early, delivered, outOfOrderBug, doubleHandBug>>
                    ELSE
                        \* Arrived early: buffer in early queue (pull.rs:286).
                        /\ outCount' = newOut
                        /\ early' = early \cup {[off |-> req.off, len |-> actualLen]}
                        /\ UNCHANGED <<nextOff, knownEnd, asks, delivered, outOfOrderBug, doubleHandBug>>
          /\ UNCHANGED <<asked, restarts, over, holdEnd, asideInFlight, asideDone>>

\* Feed::take_from drains a matching buffered window from `early` (pull.rs:265-268).
DrainEarlyAt(item) ==
    /\ item \in early
    /\ item.off = nextOff
    /\ LET askMatches == {a \in asks : a.off = item.off}
           want == IF askMatches = {} THEN item.len
                   ELSE (CHOOSE a \in askMatches : TRUE).want
           isShort == item.len < want
           newEnd == IF isShort /\ (knownEnd = NONE \/ item.off + item.len < knownEnd)
                     THEN item.off + item.len ELSE knownEnd
           dropEarly == isShort /\ (knownEnd = NONE \/ item.off + item.len < knownEnd)
                        /\ Mutation # "NoClearEarlyOnShort"
           restEarly == early \ {item}
           newEarly == IF dropEarly THEN {} ELSE restEarly
           newAsks == {a \in asks : a.off # item.off /\ (~dropEarly \/ a.off < newEnd)}
       IN /\ early' = newEarly
          /\ asks' = newAsks
          /\ knownEnd' = newEnd
          /\ nextOff' = item.off + item.len
          /\ delivered' = Append(delivered, [off |-> item.off, len |-> item.len])
          /\ doubleHandBug' = (doubleHandBug \/ (knownEnd # NONE /\ item.off >= knownEnd))
          /\ UNCHANGED <<asked, outCount, restarts, over, holdEnd, inFlight,
                         asideInFlight, asideDone, outOfOrderBug>>

\* Feed::restart(at): bump restart epoch, seek to `at`, clear early & asks (pull.rs:148-153).
RestartFeed ==
    /\ restarts < MaxRestarts
    /\ LET target == WindowSize \* Seek to byte 2
       IN /\ restarts' = restarts + 1
          /\ asked' = target
          /\ nextOff' = target
          /\ outCount' = IF Mutation = "RestartKeepsOutCount" THEN outCount ELSE 0
          /\ over' = FALSE
          /\ early' = IF Mutation = "RestartKeepsEarly" THEN early ELSE {}
          /\ asks' = {}
          /\ delivered' = <<>>
          /\ UNCHANGED <<knownEnd, holdEnd, inFlight, asideInFlight, asideDone,
                         outOfOrderBug, doubleHandBug>>

ServeWindow == \E req \in inFlight : ServeWindowAt(req)
DrainEarly == \E item \in early : DrainEarlyAt(item)

DoneStutter ==
    /\ knownEnd = FileLen
    /\ nextOff = FileLen
    /\ over
    /\ inFlight = {}
    /\ early = {}
    /\ ~asideInFlight
    /\ UNCHANGED vars

Next ==
    \/ AskWindow
    \/ SendEndAsks
    \/ AskAside
    \/ CompleteAside
    \/ ServeWindow
    \/ DrainEarly
    \/ RestartFeed
    \/ DoneStutter

\* Fairness on asking, serving, draining early, completing aside, and end signaling (RestartFeed & AskAside optional).
Fairness ==
    /\ WF_vars(AskWindow)
    /\ WF_vars(SendEndAsks)
    /\ WF_vars(CompleteAside)
    /\ WF_vars(ServeWindow)
    /\ WF_vars(DrainEarly)

Spec == Init /\ [][Next]_vars /\ Fairness

\* -------------------- Contract Invariants --------------------

TypeOK ==
    /\ asked \in 0..(FileLen + WindowSize * 2)
    /\ nextOff \in 0..(FileLen + WindowSize)
    /\ outCount \in 0..(Depth + 2)
    /\ knownEnd \in ({NONE} \cup (0..(FileLen + WindowSize)))
    /\ restarts \in 0..MaxRestarts
    /\ over \in BOOLEAN
    /\ holdEnd \in BOOLEAN
    /\ asideInFlight \in BOOLEAN
    /\ asideDone \in 0..1
    /\ outOfOrderBug \in BOOLEAN
    /\ doubleHandBug \in BOOLEAN

\* Delivered windows since last restart are strictly contiguous and in byte order.
DeliveredContiguous ==
    /\ ~outOfOrderBug
    /\ ~doubleHandBug
    /\ \A i \in 1..Len(delivered) :
           /\ delivered[i].off + delivered[i].len <= FileLen
           /\ (i > 1 => delivered[i].off = delivered[i - 1].off + delivered[i - 1].len)

\* Held pool slots (out + early) never exceed Depth.
HeldWithinDepth == HeldCount <= Depth

\* Once EOF is known, no early window at or past EOF remains cached in `early`.
NoEarlyPastEof ==
    knownEnd # NONE => \A item \in early : item.off < knownEnd

\* Liveness: consumer always reaches EOF cleanly with all slots reclaimed and end_asks sent.
EventuallyReachesEofCleanly ==
    <>(knownEnd = FileLen /\ nextOff = FileLen /\ over /\ outCount = 0 /\ early = {})

\* Negative witness (must fail): restart happened with in-flight window, aside completed, and EOF reached cleanly.
WitnessRestartAsideAndEof ==
    ~(restarts = MaxRestarts /\ asideDone = 1 /\ knownEnd = FileLen /\ nextOff = FileLen /\ over /\ early = {})

=============================================================================
