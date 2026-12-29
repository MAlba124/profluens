-------------------------- MODULE PoolBackpressure --------------------------
\* One pool, the full links its slots sit in, the views consumers hold back and the group that waits
\* for a slot and for room (core/src/memory.rs, core/src/sched.rs, core/src/level.rs, core/src/weave.rs,
\* core/src/station.rs, core/src/ctx.rs, the pool rules of plugins/containers/src/mkv/mux_multi.rs,
\* mkv/element.rs and mp4/element.rs). Graphs, all fed by one demuxer that owns the pool:
\*   Mux    two links into a muxer that holds a pad's frames until the other pad brings one.
\*   Hold   a relay passes the views on, a last element holds Keep of them back.
\*   Sinks  two links limited in time, sink A plays on the clock sink B drives.
\*   Two    each link has a last element that holds Keep of its views back.
\* The return stack and the regions are in MemoryPoolRegion, a wake there is one step here. Left out:
\* seeks, splices, other pools (what a muxer writes comes back alone), the row cap of a head's input,
\* the lowering of a grown time limit, what a look skips (paused, changing, not timed out), and how
\* long the timer of a holder is, so it may let go of what would have come back alone.

EXTENDS Integers, Sequences, FiniteSets

CONSTANTS
    Shape,
    Stream,         \* The frames in file order, see Frame
    Slots,          \* What the pool starts with, buffers or bytes. The code gives 64 whatever the graph
    ByBytes,        \* The pool is short of bytes and not of buffers
    Ahead,          \* Windows a pulled demuxer reads ahead, 0 for a pushed one
    Joined,         \* A frame is read into two buffers of its size at once, as one that starts in a
                    \* window mkvdemux walks (mkv/element.rs Step::Frame)
    RingCap,        \* Batches a ring holds
    Keep,           \* Views a consumer holds before it lets go whatever comes
    Weighs,         \* The consumer looks at the pool it holds of, as mkvmux and mp4mux do
    Hears,          \* It also hears a group wait and lets go once that lasts, as they do. Off where
                    \* what it weighs must do alone
    Base,           \* Time limit of a link
    MaxInterleave,  \* What the weave grows it to at most
    CapMost,        \* What a demuxer grows its pool to while a track starves
    Backstop,       \* "Never" or "Any", when a park runs out by itself. "Slow" is a pass that is over
                    \* and a look taken before the next park runs out
    Watch,          \* The stall look is on
    Mutation

End == 0
Links == {"A", "B"}
Timed == Shape = "Sinks"

\* `cost` is what the slot takes of the pool, `len` the bytes in view, `at` the end stamp.
Frame(pad, cost, len, at) == [pad |-> pad, cost |-> cost, len |-> len, at |-> at]
A1(at) == Frame("A", 1, 1, at)
B1(at) == Frame("B", 1, 1, at)

FarApart == <<A1(1), A1(2), A1(3), A1(4), B1(1), B1(2)>>
Interleaved == <<A1(1), A1(2), A1(3), B1(1)>>
TwoFrames == <<A1(1), B1(1)>>
\* A frame that fits the budget twice, and once beside the small one the muxer keeps.
KeptThenLarge == <<A1(1), Frame("A", 4, 4, 2)>>
OneTrack == <<A1(1), A1(2), A1(3)>>
\* Small views of large windows, half the budget each.
Windows == <<Frame("A", 4, 1, 1), Frame("A", 4, 1, 2), Frame("A", 4, 1, 3), Frame("A", 4, 1, 4)>>
\* Small frames, then one that fits the budget and not what they leave of it.
LargeNext == <<Frame("A", 1, 1, 1), Frame("A", 1, 1, 2), Frame("A", 1, 1, 3), Frame("A", 6, 6, 4),
               Frame("A", 1, 1, 5)>>
\* The last one needs what both holders keep.
LargeForTwo == <<A1(1), B1(2), Frame("A", 8, 8, 3)>>

Groups ==
    CASE Shape = "Mux" -> {"Demux", "Mux"}
      [] Shape = "Hold" -> {"Demux", "Relay", "Holder"}
      [] Shape = "Sinks" -> {"Demux", "SinkA", "SinkB"}
      [] Shape = "Two" -> {"Demux", "HoldA", "HoldB"}
Holders == {"Mux", "Holder", "HoldA", "HoldB"} \cap Groups
Outs(grp) ==
    CASE grp = "Demux" -> IF Shape = "Hold" THEN {"A"} ELSE Links
      [] grp = "Relay" -> {"B"}
      [] OTHER -> {}
Ins(grp) ==
    CASE grp = "Mux" -> Links
      [] grp \in {"Relay", "SinkA", "HoldA"} -> {"A"}
      [] grp \in {"Holder", "SinkB", "HoldB"} -> {"B"}
      [] OTHER -> {}
Feeder(lnk) == CHOOSE grp \in Groups : lnk \in Outs(grp)
Taker(lnk) == CHOOSE grp \in Groups : lnk \in Ins(grp)
First(lnks) == IF "A" \in lnks THEN "A" ELSE "B"

VARIABLES
    \* Pool
    cap, out,
    want,       \* WANT is up on the return stacks
    enlisted,   \* The demuxer's station is in Starved
    listens,    \* The groups in the pool's holders
    \* Demuxer
    next,       \* The frame it puts out next
    own,        \* Windows read ahead, each a slot
    asked,      \* Windows asked and not served yet
    goal,       \* What the slot it takes is for
    starved,    \* The flag of its Ctx
    ended,
    \* Links
    box,        \* What the pass put out and has not routed
    staged,     \* A batch the full ring refused
    ring, room,
    fed, taken, \* The gauge of a timed link
    grown,      \* What the weave let the links grow by
    \* Consumers
    held, over,
    loose,      \* Let go of in this pass, not back in the pool yet
    clock,
    knows,      \* The wait that goes on is the one it saw at its last pass
    timer,      \* Off, Armed or Fired, how long that wait lasts
    \* Each group
    pc, todo, prog, rest,
    signaled,   \* The epoch moved since the group sampled it
    \* Stall look, each flag since a group was read in the look compared with, or in this one
    lookAt, halfRead, last, now, same, passed,
    still, stillNow, ticked, tickedNow,
    reported

poolVars == <<cap, out, want, enlisted>>
demuxVars == <<next, own, asked, goal, starved, ended>>
linkVars == <<box, staged, ring, room, fed, taken, grown>>
takerVars == <<held, over, loose, clock>>
lookVars == <<lookAt, halfRead, last, now, same, passed, reported>>
groupVars == <<pc, todo, prog, rest>>
wakeVars == <<signaled, still, stillNow>>
hearVars == <<listens, knows, timer>>
ownTicks == <<ticked, tickedNow>>
tickVars == <<ownTicks, hearVars>>
vars == <<poolVars, demuxVars, linkVars, takerVars, groupVars, wakeVars, tickVars, lookVars>>

\* -------------------- Helpers --------------------

Max(left, right) == IF left > right THEN left ELSE right
Min(left, right) == IF left < right THEN left ELSE right

Cost(item) == IF item = End THEN 0 ELSE Stream[item].cost
Data(batch) == SelectSeq(batch, LAMBDA item : item # End)
HasEnd(batch) == \E idx \in 1..Len(batch) : batch[idx] = End

RECURSIVE CostOf(_)
CostOf(batch) == IF batch = <<>> THEN 0 ELSE Cost(Head(batch)) + CostOf(Tail(batch))
RECURSIVE LenOf(_)
LenOf(batch) ==
    IF batch = <<>> THEN 0
    ELSE (IF Head(batch) = End THEN 0 ELSE Stream[Head(batch)].len) + LenOf(Tail(batch))
RECURSIVE Flat(_)
Flat(batches) == IF batches = <<>> THEN <<>> ELSE Head(batches) \o Flat(Tail(batches))

\* Every signal goes through here, `station.signal` past the change it tells.
Signals(grps) ==
    /\ signaled' = [grp \in Groups |-> signaled[grp] \/ grp \in grps]
    /\ still' = [grp \in Groups |-> still[grp] /\ grp \notin grps]
    /\ stillNow' = [grp \in Groups |-> stillNow[grp] /\ grp \notin grps]

AtRest ==
    asked = 0 /\ \A grp \in Groups : pc[grp] = "Parked" /\ ~signaled[grp] /\ timer[grp] = "Off"

Goto(grp, step, lnks) ==
    /\ pc' = [pc EXCEPT ![grp] = step]
    /\ todo' = [todo EXCEPT ![grp] = lnks]

Progress(grp) == prog' = [prog EXCEPT ![grp] = TRUE]

\* What the pass does past its staged batches and past its input (sched.rs pass_rest).
PastFeed(grp, waiting) ==
    IF \E lnk \in Outs(grp) : waiting[lnk] # <<>> THEN Goto(grp, "RestOnRing", {})
    ELSE IF Timed /\ grp = "Demux" /\ ~ended THEN Goto(grp, "Level", Outs(grp))
    ELSE Goto(grp, "Run", {})
PastStaged(grp, waiting) ==
    IF Ins(grp) # {} THEN Goto(grp, "Feed", Ins(grp)) ELSE PastFeed(grp, waiting)

HasRoom(lnk) == Len(ring[lnk]) < RingCap

\* -------------------- Levels and the weave --------------------

Limit == Min(Base + grown, Max(MaxInterleave, Base))
HeldTime(lnk) == fed[lnk] - taken[lnk]
LevelFull(lnk) == Timed /\ HeldTime(lnk) >= Limit
Starving(lnk, ahead) ==
    /\ lnk # ahead /\ staged[lnk] = <<>> /\ ~ended
    /\ HeldTime(lnk) = 0
    /\ fed[lnk] = 0 \/ fed[lnk] + Base < fed[ahead]
\* `ctx.behind()`, a track starves behind another that holds data.
Behind == Timed /\ \E ahead, lnk \in Links : HeldTime(ahead) > 0 /\ Starving(lnk, ahead)

\* The links' spread and half of it, taken at once when the link ahead is full (weave.rs measure).
\* Without it a tail that rests on a full link misses that the other one drains and starves.
Measured ==
    LET ahead == IF fed["A"] >= fed["B"] THEN "A" ELSE "B"
        spread == fed[ahead] - Min(fed["A"], fed["B"])
        wants == Min((spread * 3) \div 2, MaxInterleave)
    IN IF ~ended /\ fed["A"] > 0 /\ fed["B"] > 0 /\ LevelFull(ahead) /\ Mutation # "NoMeasure"
       THEN Max(grown, wants) ELSE grown

\* -------------------- Init --------------------

Init ==
    /\ cap = Slots /\ out = 0 /\ want = FALSE /\ enlisted = FALSE
    /\ next = 1 /\ own = 0 /\ asked = 0 /\ goal = "Out" /\ starved = FALSE /\ ended = FALSE
    /\ box = [lnk \in Links |-> <<>>] /\ staged = [lnk \in Links |-> <<>>]
    /\ ring = [lnk \in Links |-> <<>>] /\ room = [lnk \in Links |-> FALSE]
    /\ fed = [lnk \in Links |-> 0] /\ taken = [lnk \in Links |-> 0] /\ grown = 0
    /\ held = [lnk \in Links |-> <<>>] /\ over = [lnk \in Links |-> FALSE]
    /\ loose = [grp \in Groups |-> <<>>] /\ clock = 0
    /\ pc = [grp \in Groups |-> "Sample"] /\ todo = [grp \in Groups |-> {}]
    /\ prog = [grp \in Groups |-> FALSE] /\ rest = [grp \in Groups |-> "None"]
    /\ signaled = [grp \in Groups |-> FALSE]
    /\ lookAt = {} /\ halfRead = FALSE /\ same = TRUE /\ passed = TRUE /\ reported = FALSE
    /\ last = [grp \in Groups |-> "None"] /\ now = [grp \in Groups |-> "None"]
    /\ still = [grp \in Groups |-> FALSE] /\ stillNow = [grp \in Groups |-> FALSE]
    /\ ticked = [grp \in Groups |-> FALSE] /\ tickedNow = [grp \in Groups |-> FALSE]
    /\ listens = {} /\ knows = [grp \in Groups |-> FALSE] /\ timer = [grp \in Groups |-> "Off"]

\* -------------------- The pass of every group --------------------

\* The epoch is read before the pass looks at any work.
Sample(grp) ==
    /\ pc[grp] = "Sample"
    /\ signaled' = [signaled EXCEPT ![grp] = FALSE]
    /\ prog' = [prog EXCEPT ![grp] = FALSE]
    /\ LET waiting == {lnk \in Outs(grp) : staged[lnk] # <<>>}
       IN IF waiting = {} THEN PastStaged(grp, staged) ELSE Goto(grp, "Staged", waiting)
    /\ UNCHANGED <<poolVars, demuxVars, linkVars, takerVars, rest, still, stillNow, tickVars, lookVars>>

Push(lnk, batch) ==
    /\ ring' = [ring EXCEPT ![lnk] = Append(@, batch)]
    /\ fed' = [fed EXCEPT ![lnk] =
            IF Data(batch) = <<>> THEN @ ELSE Stream[Data(batch)[Len(Data(batch))]].at]
    /\ Signals({Taker(lnk)})

\* A refused push raises the room flag and looks once more, and waits staged from then on.
PushStaged(grp) ==
    /\ pc[grp] \in {"Staged", "Raise", "StagedAgain"}
    /\ LET lnk == First(todo[grp])
           left == todo[grp] \ {lnk}
           seen == Mutation # "NoLookPastRaise" \/ pc[grp] = "Staged"
       IN IF pc[grp] = "Raise" THEN
              /\ room' = [room EXCEPT ![lnk] = TRUE]
              /\ Goto(grp, "StagedAgain", todo[grp])
              /\ UNCHANGED <<staged, ring, fed, prog, wakeVars>>
          ELSE IF HasRoom(lnk) /\ ~LevelFull(lnk) /\ seen THEN
              /\ Push(lnk, staged[lnk])
              /\ staged' = [staged EXCEPT ![lnk] = <<>>]
              /\ Progress(grp)
              /\ IF left = {} THEN PastStaged(grp, staged') ELSE Goto(grp, "Staged", left)
              /\ UNCHANGED room
          ELSE IF pc[grp] = "Staged" THEN
              /\ Goto(grp, "Raise", todo[grp])
              /\ UNCHANGED <<room, staged, ring, fed, prog, wakeVars>>
          ELSE
              /\ IF left = {} THEN PastStaged(grp, staged) ELSE Goto(grp, "Staged", left)
              /\ UNCHANGED <<room, staged, ring, fed, prog, wakeVars>>
    /\ UNCHANGED <<poolVars, demuxVars, box, taken, grown, takerVars, rest, tickVars, lookVars>>

Pop(grp) ==
    /\ pc[grp] = "Feed"
    /\ LET lnk == First(todo[grp])
           left == todo[grp] \ {lnk}
       IN IF ring[lnk] = <<>> THEN
              /\ IF left = {} THEN PastFeed(grp, staged) ELSE Goto(grp, "Feed", left)
              /\ UNCHANGED <<ring, held, over, box, prog>>
          ELSE
              /\ ring' = [ring EXCEPT ![lnk] = Tail(@)]
              /\ IF grp = "Relay" THEN
                     /\ box' = [box EXCEPT !["B"] = @ \o Head(ring[lnk])]
                     /\ UNCHANGED held
                 ELSE
                     /\ held' = [held EXCEPT ![lnk] = @ \o Data(Head(ring[lnk]))]
                     /\ UNCHANGED box
              /\ over' = [over EXCEPT ![lnk] = @ \/ HasEnd(Head(ring[lnk]))]
              /\ Progress(grp)
              /\ Goto(grp, "TakeRoom", todo[grp])
    /\ UNCHANGED <<poolVars, demuxVars, staged, room, fed, taken, grown, loose, clock, rest,
                   wakeVars, tickVars, lookVars>>

TakeRoom(grp) ==
    /\ pc[grp] = "TakeRoom"
    /\ LET lnk == First(todo[grp])
       IN IF room[lnk] /\ Mutation # "PopTellsNoRoom" THEN
              /\ room' = [room EXCEPT ![lnk] = FALSE]
              /\ Signals({Feeder(lnk)})
          ELSE UNCHANGED <<room, wakeVars>>
    /\ Goto(grp, "Feed", todo[grp])
    /\ UNCHANGED <<poolVars, demuxVars, box, staged, ring, fed, taken, grown, takerVars, prog, rest,
                   tickVars, lookVars>>

\* A full level rests the tail unless a sibling starves, then its limit grows (weave.rs full).
LookLevel ==
    /\ pc["Demux"] = "Level"
    /\ LET lnk == First(todo["Demux"])
           left == todo["Demux"] \ {lnk}
           starving == \E other \in Links : Starving(other, lnk)
           onward == IF left = {} THEN Goto("Demux", "Run", {}) ELSE Goto("Demux", "Level", left)
       IN IF ~LevelFull(lnk) THEN onward /\ UNCHANGED <<grown, room>>
          ELSE IF starving /\ HeldTime(lnk) + 1 <= Max(MaxInterleave, Base) THEN
              /\ grown' = Max(grown, HeldTime(lnk) + 1 - Base)
              /\ onward
              /\ UNCHANGED room
          ELSE
              /\ room' = [room EXCEPT ![lnk] = TRUE]
              /\ Goto("Demux", "LevelAgain", todo["Demux"])
              /\ UNCHANGED grown
    /\ UNCHANGED <<poolVars, demuxVars, box, staged, ring, fed, taken, takerVars, prog, rest,
                   wakeVars, tickVars, lookVars>>

LookLevelAgain ==
    /\ pc["Demux"] = "LevelAgain"
    /\ LET lnk == First(todo["Demux"])
           left == todo["Demux"] \ {lnk}
       IN IF LevelFull(lnk) THEN Goto("Demux", "RestOnRing", {})
          ELSE IF left = {} THEN Goto("Demux", "Run", {})
          ELSE Goto("Demux", "Level", left)
    /\ UNCHANGED <<poolVars, demuxVars, linkVars, takerVars, prog, rest, wakeVars, tickVars, lookVars>>

\* A group that rests on a full link runs none of its members.
RestOnRing(grp) ==
    /\ pc[grp] = "RestOnRing"
    /\ IF prog[grp] THEN Goto(grp, "Sample", {}) /\ UNCHANGED rest
       ELSE Goto(grp, "Park", {}) /\ rest' = [rest EXCEPT ![grp] = "Ring"]
    /\ UNCHANGED <<poolVars, demuxVars, linkVars, takerVars, prog, wakeVars, tickVars, lookVars>>

ToRoute(grp, boxes) ==
    LET full == {lnk \in Outs(grp) : boxes[lnk] # <<>>}
    IN IF full = {} THEN Goto(grp, "Settle", {}) ELSE Goto(grp, "Route", full)

Route(grp) ==
    /\ pc[grp] \in {"Route", "RouteAgain"}
    /\ LET lnk == First(todo[grp])
           left == todo[grp] \ {lnk}
           onward == IF left = {} THEN Goto(grp, "Settle", {}) ELSE Goto(grp, "Route", left)
       IN IF HasRoom(lnk) THEN
              /\ Push(lnk, box[lnk])
              /\ box' = [box EXCEPT ![lnk] = <<>>]
              /\ Progress(grp)
              /\ onward
              /\ UNCHANGED <<room, staged>>
          ELSE IF pc[grp] = "Route" THEN
              /\ room' = [room EXCEPT ![lnk] = TRUE]
              /\ Goto(grp, "RouteAgain", todo[grp])
              /\ UNCHANGED <<box, staged, ring, fed, prog, wakeVars>>
          ELSE
              /\ staged' = [staged EXCEPT ![lnk] = box[lnk]]
              /\ box' = [box EXCEPT ![lnk] = <<>>]
              /\ Progress(grp)
              /\ onward
              /\ UNCHANGED <<room, ring, fed, wakeVars>>
    /\ UNCHANGED <<poolVars, demuxVars, taken, grown, takerVars, rest, tickVars, lookVars>>

\* What the group rests on, None where a read in flight or the clock ends it (sched.rs rest_on).
RestOf(grp) ==
    CASE timer[grp] # "Off" -> "None"
      [] grp = "Demux" /\ ended -> "Input"
      [] grp = "Demux" /\ (asked > 0 \/ ~starved) -> "None"
      [] grp = "Demux" -> "Pool"
      [] grp = "SinkA" /\ held["A"] # <<>> -> "None"
      [] OTHER -> "Input"

Settle(grp) ==
    /\ pc[grp] = "Settle"
    /\ starved' = IF grp = "Demux" THEN FALSE ELSE starved
    /\ IF prog[grp] THEN Goto(grp, "Sample", {}) /\ UNCHANGED rest
       ELSE Goto(grp, "Park", {}) /\ rest' = [rest EXCEPT ![grp] = RestOf(grp)]
    /\ grown' = IF grp = "Demux" /\ Timed THEN Measured ELSE grown
    /\ UNCHANGED <<poolVars, next, own, asked, goal, ended, box, staged, ring, room, fed, taken,
                   takerVars, prog, wakeVars, tickVars, lookVars>>

Park(grp) ==
    /\ pc[grp] = "Park"
    /\ Goto(grp, IF signaled[grp] \/ timer[grp] = "Fired" THEN "Sample" ELSE "Parked", {})
    /\ UNCHANGED <<poolVars, demuxVars, linkVars, takerVars, prog, rest, wakeVars, tickVars, lookVars>>

Resume(grp) ==
    /\ pc[grp] = "Parked" /\ (signaled[grp] \/ timer[grp] = "Fired")
    /\ Goto(grp, "Sample", {})
    /\ UNCHANGED <<poolVars, demuxVars, linkVars, takerVars, prog, rest, wakeVars, tickVars, lookVars>>

\* The backstop, counted before the pass that follows it (sched.rs drive).
RunOut(grp) ==
    /\ Backstop = "Any" \/ (Backstop = "Slow" /\ AtRest /\ lookAt = {})
    /\ pc[grp] = "Parked" /\ ~signaled[grp]
    /\ Goto(grp, "Sample", {})
    /\ ticked' = [ticked EXCEPT ![grp] = Watch]
    /\ tickedNow' = [tickedNow EXCEPT ![grp] = Watch]
    /\ UNCHANGED <<poolVars, demuxVars, linkVars, takerVars, prog, rest, wakeVars, lookVars, hearVars>>

\* -------------------- The demuxer --------------------

Demux ==
    /\ pc["Demux"] = "Run"
    /\ IF ended THEN
           /\ Goto("Demux", "Settle", {})
           /\ UNCHANGED <<box, ended, goal>>
       ELSE IF next > Len(Stream) THEN
           /\ box' = [lnk \in Links |-> IF lnk \in Outs("Demux") THEN Append(box[lnk], End)
                                        ELSE box[lnk]]
           /\ ended' = TRUE
           /\ ToRoute("Demux", box')
           /\ UNCHANGED goal
       ELSE
           /\ goal' = "Out"
           /\ Goto("Demux", IF Ahead > 0 /\ own = 0 THEN "Ask" ELSE "Take", {})
           /\ UNCHANGED <<box, ended>>
    /\ UNCHANGED <<poolVars, next, own, asked, starved, staged, ring, room, fed, taken, grown,
                   takerVars, prog, rest, wakeVars, tickVars, lookVars>>

\* A pass may put out less than the pool has.
EndProcess ==
    /\ pc["Demux"] = "Run" /\ Ahead = 0 /\ ~ended
    /\ \E lnk \in Outs("Demux") : box[lnk] # <<>>
    /\ ToRoute("Demux", box)
    /\ UNCHANGED <<poolVars, demuxVars, linkVars, takerVars, prog, rest, wakeVars, tickVars, lookVars>>

\* Windows past the front, once nothing read is left to put out.
AskAhead ==
    /\ pc["Demux"] = "Ask"
    /\ IF own + asked < Ahead /\ next + own + asked <= Len(Stream) THEN
           /\ goal' = "Window"
           /\ Goto("Demux", "Take", {})
       ELSE ToRoute("Demux", box) /\ UNCHANGED goal
    /\ UNCHANGED <<poolVars, next, own, asked, starved, ended, linkVars, takerVars, prog, rest,
                   wakeVars, tickVars, lookVars>>

Serve ==
    /\ asked > 0
    /\ own' = own + asked /\ asked' = 0
    /\ Signals({"Demux"})
    /\ UNCHANGED <<poolVars, next, goal, starved, ended, linkVars, takerVars, groupVars, tickVars,
                   lookVars>>

Hearing == Hears /\ Mutation # "NeverHears"

Need == IF goal = "Window" THEN 1 ELSE Stream[next].cost
Twice == Joined /\ (Mutation = "WeighsBoth" => 2 * Need <= cap)
\* The first of two buffers went back to wait for both.
HandsBack == Mutation \in {"HandsBackFirst", "WeighsBoth"}

\* A wait that was signaled is not the one a holder saw, whatever comes next (station.rs turn).
WaitEnds == knows' = [grp \in Groups |-> knows[grp] /\ enlisted']

\* One take under the pool's lock. A frame copied out of its window gives the window back, by the
\* demuxer itself, so that wake is its own.
Take ==
    /\ pc["Demux"] \in {"Take", "TakeAgain"}
    /\ IF out + Need <= cap THEN
           IF goal = "Window" THEN
               /\ out' = out + 1 /\ asked' = asked + 1
               /\ Goto("Demux", "Ask", {})
               /\ UNCHANGED <<want, enlisted, next, own, goal, box, wakeVars>>
           ELSE IF goal = "Out" /\ Twice THEN
               /\ out' = out + Need /\ goal' = "Rest"
               /\ Goto("Demux", "Take", {})
               /\ UNCHANGED <<want, enlisted, next, own, asked, box, wakeVars>>
           ELSE
               /\ box' = [box EXCEPT ![Stream[next].pad] = Append(@, next)]
               /\ next' = next + 1
               /\ out' = out + (IF goal = "Rest" THEN 0 ELSE Need) - (IF own > 0 THEN 1 ELSE 0)
               /\ own' = Max(own - 1, 0)
               /\ IF own > 0 /\ want THEN
                      /\ want' = FALSE /\ enlisted' = FALSE
                      /\ Signals({"Demux"})
                  ELSE UNCHANGED <<want, enlisted, wakeVars>>
               /\ goal' = "Out"
               /\ Goto("Demux", "Run", {})
               /\ UNCHANGED asked
       ELSE
           /\ Goto("Demux", IF pc["Demux"] = "Take" THEN "Enlist" ELSE "Refused", {})
           /\ UNCHANGED <<out, want, enlisted, next, own, asked, goal, box, wakeVars>>
    /\ WaitEnds
    /\ UNCHANGED <<cap, starved, ended, staged, ring, room, fed, taken, grown, takerVars, prog,
                   rest, ownTicks, listens, timer, lookVars>>

\* Enlisted and raised ahead of the second take, so a slot returned past it signals the group.
Enlist ==
    /\ pc["Demux"] = "Enlist"
    /\ Goto("Demux", IF Hearing THEN "TellHolders"
                     ELSE IF Mutation = "NoTakePastEnlist" THEN "Refused" ELSE "TakeAgain", {})
    /\ want' = (Mutation # "NeverEnlists") /\ enlisted' = (Mutation # "NeverEnlists")
    /\ UNCHANGED <<cap, out, demuxVars, linkVars, takerVars, prog, rest, wakeVars, tickVars, lookVars>>

\* Past the enlisting, so a holder is among them or sees the wait.
TellHolders ==
    /\ pc["Demux"] = "TellHolders"
    /\ Goto("Demux", "TakeAgain", {})
    /\ listens' = {}
    /\ IF Mutation = "TellsNoHolder" THEN UNCHANGED wakeVars ELSE Signals(listens)
    /\ UNCHANGED <<poolVars, demuxVars, linkVars, takerVars, prog, rest, ownTicks, knows, timer,
                   lookVars>>

\* A refused take ends the process call, unless the demuxer grows its pool. By what it holds itself
\* for a frame to put out (make_room), by half while a track starves (grow_pool). With one buffer of
\* two the frame is read whole into it. Handed back it wakes who is enlisted, the demuxer itself.
Refused ==
    /\ pc["Demux"] = "Refused"
    /\ starved' = TRUE
    /\ LET mine == Slots + own + asked
           makes == goal = "Out" /\ own + asked > 0 /\ mine > cap /\ Mutation # "NoMakeRoom"
           half == Min(cap + cap \div 2, CapMost)
           grows == Behind /\ half > cap /\ Mutation # "NoGrowBehind"
       IN IF goal = "Rest" /\ HandsBack THEN
              /\ out' = out - Need /\ goal' = "Out"
              /\ want' = FALSE /\ enlisted' = FALSE
              /\ IF want THEN Signals({"Demux"}) ELSE UNCHANGED wakeVars
              /\ ToRoute("Demux", box)
              /\ UNCHANGED <<cap, box, next>>
          ELSE IF goal = "Rest" THEN
              /\ box' = [box EXCEPT ![Stream[next].pad] = Append(@, next)]
              /\ next' = next + 1 /\ goal' = "Out"
              /\ Goto("Demux", "Run", {})
              /\ UNCHANGED <<poolVars, wakeVars>>
          ELSE
              /\ IF makes \/ grows THEN
                     /\ cap' = IF makes THEN mine ELSE half
                     /\ IF Mutation = "GrowThenRest" THEN ToRoute("Demux", box)
                        ELSE Goto("Demux", "Take", {})
                 ELSE ToRoute("Demux", box) /\ UNCHANGED cap
              /\ UNCHANGED <<out, want, enlisted, goal, box, next, wakeVars>>
    /\ WaitEnds
    /\ UNCHANGED <<own, asked, ended, staged, ring, room, fed, taken, grown, takerVars, prog, rest,
                   ownTicks, listens, timer, lookVars>>

\* -------------------- Consumers --------------------

\* Pad `lane` of the oldest frame of two queues.
Oldest(left, right) ==
    IF right = <<>> \/ (left # <<>> /\ Head(left) < Head(right)) THEN "A" ELSE "B"

\* What a muxer writes of its queues. A frame goes once the other pad has one or is over, or while
\* it holds Keep.
RECURSIVE Merge(_, _, _)
Merge(left, right, written) ==
    LET waits == (left = <<>> /\ ~over["A"]) \/ (right = <<>> /\ ~over["B"])
        pressed == Len(left) + Len(right) >= Keep
    IN IF (left = <<>> /\ right = <<>>) \/ (waits /\ ~pressed) THEN
           [written |-> written, left |-> left, right |-> right]
       ELSE IF Oldest(left, right) = "A" THEN
           Merge(Tail(left), right, Append(written, Head(left)))
       ELSE Merge(left, Tail(right), Append(written, Head(right)))

ShortFree == Max(cap \div 4, 1)
Widest(batch) ==
    LET costs == {Stream[batch[idx]].cost : idx \in 1..Len(batch)}
    IN CHOOSE cost \in costs : \A other \in costs : other <= cost

\* HeldPool::short of what the group holds, read live. The bytes are those of the slots kept, the
\* mutant weighs the views as before ccdaba0.
Short(batch) ==
    LET count == Len(batch)
        weight == IF Mutation = "WeighsViews" THEN LenOf(batch) ELSE CostOf(batch)
        widest == Widest(batch)
        \* A third of the budget then, an eighth now.
        share == IF Mutation = "WeighsViews" THEN 3 ELSE 8
        slots == count >= cap \div 2 /\ cap - out <= ShortFree
        bytes == weight * share >= cap /\ cap - out < widest + widest \div 4
    IN batch # <<>> /\ Weighs /\ Mutation # "NeverWeighs" /\ (IF ByBytes THEN bytes ELSE slots)

HoldsBack(grp) == \E lnk \in Ins(grp) : held[lnk] # <<>>

\* HeldPools::lets_go. A holder that sees no wait joins the pool's holders and looks once more. One
\* that sees a wait times it, and lets go when the same one outlasts the timer.
Hear(grp) ==
    /\ Hearing /\ grp \in Holders /\ pc[grp] \in {"Run", "Join", "HearAgain"}
    /\ LET again == pc[grp] = "HearAgain"
           waits == enlisted /\ (again => Mutation # "NoLookPastJoin")
           forgets == /\ knows' = [knows EXCEPT ![grp] = FALSE]
                      /\ timer' = [timer EXCEPT ![grp] = "Off"]
                      /\ Goto(grp, "Weigh", {})
                      /\ UNCHANGED listens
       IN IF pc[grp] = "Join" THEN
              /\ listens' = listens \cup {grp}
              /\ Goto(grp, "HearAgain", {})
              /\ UNCHANGED <<knows, timer>>
          ELSE IF ~HoldsBack(grp) THEN forgets
          ELSE IF waits /\ ~again /\ Mutation = "ReadsTheWaitTwice" THEN
              /\ Goto(grp, "HearAgain", {})
              /\ UNCHANGED hearVars
          ELSE IF waits THEN
              /\ knows' = [knows EXCEPT ![grp] = TRUE]
              /\ timer' = [timer EXCEPT ![grp] = IF Mutation = "NoTimer" THEN "Off" ELSE "Armed"]
              /\ Goto(grp, IF knows[grp] /\ timer[grp] = "Fired" THEN "LetGo" ELSE "Weigh", {})
              /\ UNCHANGED listens
          ELSE IF ~again THEN
              /\ Goto(grp, "Join", {})
              /\ UNCHANGED hearVars
          ELSE forgets
    /\ UNCHANGED <<poolVars, demuxVars, linkVars, takerVars, prog, rest, wakeVars, ownTicks, lookVars>>

TimerOut(grp) ==
    /\ timer[grp] = "Armed"
    /\ timer' = [timer EXCEPT ![grp] = "Fired"]
    /\ UNCHANGED <<poolVars, demuxVars, linkVars, takerVars, groupVars, wakeVars, ownTicks, listens,
                   knows, lookVars>>

Weighing(grp) == pc[grp] \in (IF Hearing THEN {"Weigh", "LetGo"} ELSE {"Run"})

PastRun(grp, gone) ==
    /\ loose' = [loose EXCEPT ![grp] = gone]
    /\ IF gone # <<>> THEN Progress(grp) ELSE UNCHANGED prog
    /\ Goto(grp, IF gone # <<>> THEN "GiveBack" ELSE IF Timed THEN "Tell" ELSE "Settle", {})

Mux ==
    /\ "Mux" \in Groups /\ Weighing("Mux")
    /\ LET all == held["A"] \o held["B"]
           merged == Merge(held["A"], held["B"], <<>>)
           \* What goes in order goes first. The rest gives its slots back, by a copy or a write, only
           \* where it alone keeps the pool short.
           short == Short(all) /\ Short(merged.left \o merged.right)
       IN IF short \/ pc["Mux"] = "LetGo" THEN
              /\ held' = [lnk \in Links |-> <<>>]
              /\ PastRun("Mux", all)
          ELSE
              /\ held' = [lnk \in Links |-> IF lnk = "A" THEN merged.left ELSE merged.right]
              /\ PastRun("Mux", merged.written)
    /\ UNCHANGED <<poolVars, demuxVars, linkVars, over, clock, rest, wakeVars, tickVars, lookVars>>

Relay ==
    /\ "Relay" \in Groups /\ pc["Relay"] = "Run"
    /\ ToRoute("Relay", box)
    /\ UNCHANGED <<poolVars, demuxVars, linkVars, takerVars, prog, rest, wakeVars, tickVars, lookVars>>

\* Lets go of all once it has Keep, as an open Cluster does at its block cap.
Holder(grp) ==
    /\ grp \in Holders \ {"Mux"} /\ Weighing(grp)
    /\ LET lnk == First(Ins(grp))
           most == IF Mutation = "KeepsOneMore" THEN Keep + 1 ELSE Keep
           lets == over[lnk] \/ Len(held[lnk]) >= most \/ Short(held[lnk]) \/ pc[grp] = "LetGo"
       IN IF lets THEN held' = [held EXCEPT ![lnk] = <<>>] /\ PastRun(grp, held[lnk])
          ELSE UNCHANGED held /\ PastRun(grp, <<>>)
    /\ UNCHANGED <<poolVars, demuxVars, linkVars, over, clock, rest, wakeVars, tickVars, lookVars>>

\* Sink B plays what it has and drives the clock, which runs free past its end.
SinkB ==
    /\ "SinkB" \in Groups /\ pc["SinkB"] = "Run"
    /\ LET plays == held["B"]
           played == IF plays = <<>> THEN clock ELSE Stream[plays[Len(plays)]].at
           ends == IF over["B"] THEN Len(Stream) ELSE played
       IN /\ clock' = Max(clock, ends)
          /\ IF clock' # clock THEN Signals({"SinkA"}) ELSE UNCHANGED wakeVars
          /\ held' = [held EXCEPT !["B"] = <<>>]
          /\ PastRun("SinkB", plays)
    /\ UNCHANGED <<poolVars, demuxVars, linkVars, over, rest, tickVars, lookVars>>

SinkA ==
    /\ "SinkA" \in Groups /\ pc["SinkA"] = "Run"
    /\ LET due(item) == Stream[item].at <= clock
       IN /\ held' = [held EXCEPT !["A"] = SelectSeq(@, LAMBDA item : ~due(item))]
          /\ PastRun("SinkA", SelectSeq(held["A"], due))
    /\ UNCHANGED <<poolVars, demuxVars, linkVars, over, clock, rest, wakeVars, tickVars, lookVars>>

PastGone(grp) == Goto(grp, IF loose'[grp] # <<>> THEN "GiveBack" ELSE IF Timed THEN "Tell"
                           ELSE "Settle", {})

\* The slot goes back on the stack, and the push that takes WANT wakes who is enlisted.
GiveBack(grp) ==
    /\ pc[grp] = "GiveBack"
    /\ out' = out - Cost(Head(loose[grp]))
    /\ loose' = [loose EXCEPT ![grp] = Tail(@)]
    /\ want' = FALSE
    /\ IF want THEN Goto(grp, "Wake", {}) ELSE PastGone(grp)
    /\ UNCHANGED <<cap, enlisted, demuxVars, linkVars, held, over, clock, prog, rest, wakeVars,
                   tickVars, lookVars>>

Wake(grp) ==
    /\ pc[grp] = "Wake"
    /\ enlisted' = FALSE
    /\ IF enlisted /\ Mutation # "ReturnWakesNobody" THEN Signals({"Demux"}) ELSE UNCHANGED wakeVars
    /\ Goto(grp, IF loose[grp] # <<>> THEN "GiveBack" ELSE IF Timed THEN "Tell" ELSE "Settle", {})
    /\ WaitEnds
    /\ UNCHANGED <<cap, out, want, demuxVars, linkVars, takerVars, prog, rest, ownTicks,
                   listens, timer, lookVars>>

\* Where the taker stands goes into the gauge, then the room flag is looked at (sched.rs tell_taken).
Tell(grp) ==
    /\ pc[grp] = "Tell"
    /\ LET lnk == First(Ins(grp))
           behind == Data(Flat(ring[lnk]))
           stands == IF held[lnk] # <<>> THEN Stream[Head(held[lnk])].at - 1
                     ELSE IF behind # <<>> THEN Stream[Head(behind)].at - 1
                     ELSE fed[lnk]
       IN taken' = [taken EXCEPT ![lnk] = stands]
    /\ Goto(grp, "TellRoom", {})
    /\ UNCHANGED <<poolVars, demuxVars, box, staged, ring, room, fed, grown, takerVars, prog, rest,
                   wakeVars, tickVars, lookVars>>

TellRoom(grp) ==
    /\ pc[grp] = "TellRoom"
    /\ LET lnk == First(Ins(grp))
       IN IF room[lnk] THEN
              /\ room' = [room EXCEPT ![lnk] = FALSE]
              /\ Signals({Feeder(lnk)})
          ELSE UNCHANGED <<room, wakeVars>>
    /\ Goto(grp, "Settle", {})
    /\ UNCHANGED <<poolVars, demuxVars, box, staged, ring, fed, taken, grown, takerVars, prog, rest,
                   tickVars, lookVars>>

\* -------------------- The stall look --------------------

Done ==
    /\ ended
    /\ \A lnk \in Links : box[lnk] = <<>> /\ staged[lnk] = <<>> /\ ring[lnk] = <<>> /\ held[lnk] = <<>>
    /\ \A grp \in Groups : loose[grp] = <<>>
    /\ \A grp \in Groups : \A lnk \in Ins(grp) : over[lnk]

CanLook == Watch /\ ~reported /\ ~Done
Clears == last' = [grp \in Groups |-> "None"] /\ lookAt' = {} /\ halfRead' = FALSE

LookStart ==
    /\ CanLook /\ lookAt = {} /\ (Backstop = "Slow" => AtRest)
    /\ lookAt' = Groups /\ halfRead' = FALSE
    /\ same' = TRUE /\ passed' = TRUE
    /\ now' = [grp \in Groups |-> "None"]
    /\ UNCHANGED <<poolVars, demuxVars, linkVars, takerVars, groupVars, wakeVars, tickVars, last,
                   reported>>

Looked == CHOOSE grp \in lookAt : TRUE

\* Station::at_rest, the park word first and the rest, the ticks and the epoch past it.
LookPark ==
    /\ CanLook /\ lookAt # {} /\ ~halfRead
    /\ IF pc[Looked] = "Parked" THEN
           /\ halfRead' = TRUE
           /\ stillNow' = [stillNow EXCEPT ![Looked] = ~signaled[Looked]]
           /\ UNCHANGED <<last, lookAt>>
       ELSE Clears /\ UNCHANGED stillNow
    /\ UNCHANGED <<poolVars, demuxVars, linkVars, takerVars, groupVars, signaled, still, tickVars,
                   now, same, passed, reported>>

LookRest ==
    /\ CanLook /\ halfRead
    /\ LET grp == Looked
           rests == stillNow[grp] /\ rest[grp] # "None"
           alike == same /\ last[grp] = rest[grp] /\ still[grp]
           ran == passed /\ ticked[grp]
           lastOne == lookAt = {grp}
           read == [now EXCEPT ![grp] = rest[grp]]
           ticks == [tickedNow EXCEPT ![grp] = FALSE]
       IN IF ~rests THEN
              Clears /\ UNCHANGED <<still, ticked, tickedNow, now, same, passed, reported>>
          ELSE
              /\ now' = read /\ same' = alike /\ passed' = ran /\ halfRead' = FALSE
              /\ lookAt' = lookAt \ {grp}
              /\ tickedNow' = ticks
              /\ reported' = (lastOne /\ (alike \/ Mutation = "LookOnce") /\ ran)
              /\ IF lastOne /\ ~alike THEN last' = read /\ still' = stillNow /\ ticked' = ticks
                 ELSE UNCHANGED <<last, still, ticked>>
    /\ UNCHANGED <<poolVars, demuxVars, linkVars, takerVars, groupVars, signaled, stillNow, hearVars>>

\* -------------------- Next --------------------

\* Not in the code. No handle of a run's pool reaches the app, so only the demuxer grows it, in its
\* own pass. A cap grown by another thread wakes nobody.
AppGrows ==
    /\ Mutation = "AppGrowsCap" /\ cap = Slots
    /\ cap' = cap + 1
    /\ UNCHANGED <<out, want, enlisted, demuxVars, linkVars, takerVars, groupVars, wakeVars, tickVars,
                   lookVars>>

DemuxSteps ==
    \/ Demux \/ EndProcess \/ AskAhead \/ Take \/ Enlist \/ TellHolders \/ Refused \/ LookLevel \/ LookLevelAgain

Pass(grp) ==
    \/ Sample(grp) \/ PushStaged(grp) \/ Pop(grp) \/ TakeRoom(grp) \/ RestOnRing(grp) \/ Route(grp)
    \/ Settle(grp) \/ Park(grp) \/ Resume(grp) \/ GiveBack(grp) \/ Wake(grp) \/ Tell(grp)
    \/ TellRoom(grp)
    \/ grp = "Demux" /\ DemuxSteps
    \/ grp = "Mux" /\ Mux
    \/ grp = "Relay" /\ Relay
    \/ Hear(grp) \/ Holder(grp)
    \/ grp = "SinkA" /\ SinkA
    \/ grp = "SinkB" /\ SinkB

Look == LookStart \/ LookPark \/ LookRest

Next ==
    \/ \E grp \in Groups :
        \/ Sample(grp) \/ PushStaged(grp) \/ Pop(grp) \/ TakeRoom(grp) \/ RestOnRing(grp)
        \/ Route(grp) \/ Settle(grp) \/ Park(grp) \/ Resume(grp) \/ RunOut(grp) \/ GiveBack(grp)
        \/ Wake(grp) \/ Tell(grp) \/ TellRoom(grp) \/ Hear(grp) \/ TimerOut(grp) \/ Holder(grp)
    \/ DemuxSteps \/ Mux \/ Relay \/ SinkA \/ SinkB
    \/ Serve \/ Look \/ AppGrows
    \/ (AtRest /\ UNCHANGED vars)

Fairness ==
    /\ \A grp \in Groups : WF_vars(Pass(grp)) /\ SF_vars(RunOut(grp)) /\ WF_vars(TimerOut(grp))
    /\ WF_vars(Serve) /\ SF_vars(Look)

Spec == Init /\ [][Next]_vars /\ Fairness

\* A step that reads and writes only what its group owns goes ahead of all others, where it stands
\* among them changes nothing. An ACTION_CONSTRAINT, off with the look, which reads what groups own.
Local(grp) ==
    CASE Watch -> FALSE
      [] pc[grp] \in {"RestOnRing", "Ask", "LetGo"} -> TRUE
      [] pc[grp] = "Settle" -> grp = "Demux" => asked = 0 /\ ~Timed
      [] pc[grp] = "Run" -> grp = "Relay" \/ (grp = "Demux" /\ asked = 0)
                                 \/ (grp = "Holder" /\ ~Weighs /\ ~Hears)
      [] OTHER -> FALSE
LocalFirst ==
    LET ready == {grp \in Groups : Local(grp)}
    IN ready = {} \/ LET first == CHOOSE grp \in ready : TRUE IN pc'[first] # pc[first]

\* -------------------- Properties --------------------

TypeOK ==
    /\ cap \in 1..(Slots + Len(Stream) + CapMost) /\ out \in 0..cap
    /\ next \in 1..(Len(Stream) + 1)
    /\ own \in 0..Ahead /\ asked \in 0..Ahead
    /\ goal \in {"Out", "Rest", "Window"}
    /\ {want, enlisted, starved, ended, reported, halfRead, same, passed} \subseteq BOOLEAN
    /\ \A lnk \in Links : Len(ring[lnk]) <= RingCap /\ room[lnk] \in BOOLEAN /\ over[lnk] \in BOOLEAN
    /\ listens \subseteq Holders
    /\ grown \in 0..Max(MaxInterleave, Base)
    /\ \A grp \in Groups :
        /\ pc[grp] \in {"Sample", "Staged", "Raise", "StagedAgain", "Feed", "TakeRoom", "Level", "LevelAgain",
                        "RestOnRing", "Run", "Ask", "Take", "Enlist", "TellHolders", "TakeAgain", "Refused", "Route",
                        "RouteAgain", "Settle", "Park", "Parked", "GiveBack", "Wake", "Tell", "TellRoom",
                        "Join", "HearAgain", "Weigh", "LetGo"}
        /\ knows[grp] \in BOOLEAN /\ timer[grp] \in {"Off", "Armed", "Fired"}
        /\ todo[grp] \subseteq Links
        /\ rest[grp] \in {"None", "Input", "Ring", "Pool"}
        /\ last[grp] \in {"None", "Input", "Ring", "Pool"}

\* Every slot out is in one place, a window, an output, a link, a consumer's hands or on its way back.
SlotsAreSomewhere ==
    LET onLink(lnk) == CostOf(box[lnk]) + CostOf(staged[lnk]) + CostOf(Flat(ring[lnk])) + CostOf(held[lnk])
        gone[grps \in SUBSET Groups] ==
            IF grps = {} THEN 0
            ELSE LET grp == CHOOSE any \in grps : TRUE
                 IN CostOf(loose[grp]) + gone[grps \ {grp}]
        inHand == IF goal = "Rest" THEN Need ELSE 0
    IN out = own + asked + inHand + onLink("A") + onLink("B") + gone[Groups]

\* The groups rest for good only once every frame went through.
NoHang == AtRest => Done

\* A demuxer parked on its pool has no slot to take, unless its wake is on the way.
NoLostSlot ==
    pc["Demux"] = "Parked" /\ ~signaled["Demux"] /\ rest["Demux"] = "Pool" /\ out + Need <= cap =>
        \E grp \in Groups : pc[grp] = "Wake"

\* A parked holder times the wait of a group, unless its wake is on the way.
NoUnheardWait ==
    \A grp \in Holders :
        pc[grp] = "Parked" /\ ~signaled[grp] /\ HoldsBack(grp) /\ enlisted =>
            timer[grp] # "Off" \/ pc["Demux"] = "TellHolders"

\* A group parked on a full link has no room, unless its wake is on the way.
NoLostRoom ==
    \A grp \in Groups :
        pc[grp] = "Parked" /\ ~signaled[grp] /\ rest[grp] = "Ring" =>
            \/ \E lnk \in Outs(grp) : staged[lnk] # <<>> /\ (~HasRoom(lnk) \/ LevelFull(lnk))
            \/ \E lnk \in Outs(grp) : LevelFull(lnk)
            \/ \E taker \in Groups : pc[taker] \in {"TakeRoom", "TellRoom"}

EventuallyDone == <>Done

\* Nothing moves past a stall the look reports. The groups pass on their backstops meanwhile.
StallIsReal ==
    [][reported => UNCHANGED <<next, own, asked, staged, ring, held, over, cap>>]_vars

\* A hang does not last unreported.
HangIsReported == <>(Done \/ reported)
\* For a graph that never hangs.
NeverReported == ~reported

\* Negative witnesses, each must fail.
\* The run ends although its pool had to grow past its start.
WitnessGrownAndDone == ~(Done /\ cap > Slots)
\* Both waits at once, a group enlisted on the dry pool that parks on a full link.
WitnessWaitsForBoth ==
    ~(pc["Demux"] = "Parked" /\ rest["Demux"] = "Ring" /\ enlisted /\ out = cap /\ ~signaled["Demux"])
WitnessReported == ~reported

=============================================================================
