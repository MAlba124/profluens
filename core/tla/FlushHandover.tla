--------------------------- MODULE FlushHandover ---------------------------
\* A producer handed over to its successor, drained or cut, while scoped flushes and seeks are on
\* their way (core/src/sched.rs apply_commands/branch_flush/flush_scoped/splice/ingest/
\* queue_behind/hand_over/hand_over_dead/place/revive/preserve/push_staged, core/src/command.rs
\* expand_branch_scope/last_flush_of, core/src/topology.rs fly/post, core/src/pipeline.rs plan).
\*
\* One consumer runs its pass in steps. Its pad is fed by producer 1, each change puts the next one
\* in place of the last. Producer 0, where there is one, feeds a second pad and is never replaced.
\* As in BranchFlush every batch carries a ghost, `made`, how many commands its producer had
\* applied, so what is stale is judged without the floors the code compares.
\*
\* A producer is a source that starts over with a flush. One that leaves may still give rows, as a
\* transform does off what its own link holds. A row that waits in the consumer's input goes with a
\* flush of it whoever made it, a flush discards what the group holds.
\*
\* Not modelled: wakes of the producers and the room flag (BackpressureWake), what a restart stages
\* (SeekRestartRead), a pivot inside a group (BranchFlush), a successor that already ran, leaky
\* rings, sealed links, a consumer that leaves itself, and what a level holds. Of a level only the
\* stretch each end stands in is.

EXTENDS Integers, Sequences, FiniteSets

CONSTANTS
    Last,       \* Producers 1..Last take turns on the pad
    Sides,      \* {} or {0}
    Hows,       \* How a replaced producer may leave, a subset of {"Drain", "Cut"}
    MaxGen,
    MaxRows,    \* [Producers -> Nat] rows a producer has to give from each start
    RingCap,
    MaxHolds,   \* How often the consumer leaves a row in its input, as a paced one does
    Fixed,      \* Bugs of the Rust taken as fixed
    Mutation

SINK == 100     \* The consumer in a scope
ABOVE == 101    \* A source above the pad, which feeds every producer of it
Mains == 1..Last
Producers == Mains \cup Sides
Pads == {"Main"} \cup (IF Sides = {} THEN {} ELSE {"Side"})

VARIABLES
    log,
    globalGen,
    finished,
    book,       \* The producer the published graph links to the pad
    staged,     \* 0 or the producer of a change that has not spliced
    joinedAt,   \* Part.seek_gen
    how,        \* How the one before each producer leaves
    prev,       \* The producer each one replaces, after a failed change not the one before it
    prod,       \* The group of each producer
    ring,
    link,       \* The consumer's end of each ring, "None" | "Waiting" | "Linked" | "Dropped"
    sink,       \* What a command changes in the consumer's group, and as a ghost whether a cut
                \* `spilled` rows of another producer out of its input
    applied,    \* Commands it has applied
    feeding,    \* Its pass is past the top and takes from the rings
    progressed,
    rung,       \* Its station was signaled since the top of the pass
    parked,
    told,       \* The producer whose format the element was told last
    holds,
    wrong       \* Ghost: what went wrong, a subset of {"Drop", "Take", "Leak", "Told", "Cut"}

appVars == <<log, globalGen, finished, book, staged, joinedAt, how, prev>>
passVars == <<feeding, progressed, parked, told, holds>>
vars == <<appVars, prod, ring, link, sink, applied, passVars, rung, wrong>>

Reached(cmd, src) == cmd.kind = "Seek" \/ (cmd.kind = "Flush" /\ {src, SINK} \subseteq cmd.scope)

\* A batch `src` made after `made` commands is stale to a consumer that applied `upto`.
Stale(src, made, upto) == \E idx \in (made + 1)..upto : Reached(log[idx], src)

\* The same for what the app asked, whatever the graph made of it.
Unwanted(src, made, upto) ==
    \E idx \in (made + 1)..upto :
        log[idx].kind = "Seek" \/ (log[idx].kind = "Flush" /\ src \in log[idx].meant)

OnlyFormats(input) == SelectSeq(input, LAMBDA item : item.kind = "Format")
Rows(input) == Len(SelectSeq(input, LAMBDA item : item.kind = "Row"))
Format(src) == [kind |-> "Format", src |-> src]

\* -------------------- What a command does to the consumer --------------------

\* Group::place, the generation the feeder of a joined link last started over in.
Place(src, st) ==
    LET after == IF joinedAt[src] > st.full THEN joinedAt[src] ELSE st.full
        flushes == {log[idx].gen : idx \in {idx \in DOMAIN log :
            /\ log[idx].kind = "Flush"
            /\ log[idx].gen > after
            /\ log[idx].gen <= st.gen
            /\ src \in log[idx].scope}}
        floor == IF after >= st.gen THEN st.gen
                 ELSE IF flushes = {} THEN after
                 ELSE CHOOSE gen \in flushes : \A other \in flushes : gen >= other
        old == st.chain["Main"][1]
    IN [src |-> src,
        floor |-> CASE Mutation = "QueuedTakesOldFloor" -> old.floor
                    [] Mutation = "QueuedTakesGroupGen" -> st.gen
                    [] OTHER -> floor,
        stretch |-> floor]

\* Group::flush_scoped of the consumer. A flush in `scope` revives the links it reached, the queued
\* ones too.
FlushSink(st, gen, reached) ==
    LET Revive(chain) == [pos \in DOMAIN chain |->
            LET at == chain[pos]
                hit == at.src \in reached /\ ~(Mutation = "ReviveSkipsQueued" /\ pos > 1)
            IN [at EXCEPT
                !.floor = IF hit \/ Mutation = "GroupWideFloor" THEN gen ELSE @,
                !.stretch = IF hit \/ Mutation = "LevelRestartsAll" THEN gen ELSE @]]
    IN [st EXCEPT
        !.chain = [pad \in Pads |-> Revive(st.chain[pad])],
        !.ended = [pad \in Pads |-> st.ended[pad] /\ st.chain[pad][1].src \notin reached],
        !.input = [pad \in Pads |->
            IF Mutation = "FlushDropsFormats" THEN <<>> ELSE OnlyFormats(st.input[pad])],
        !.phase = "Running"]

\* Command::Splice in the consumer (splice_cuts, splice_adds, splice_verdict).
SpliceSink(st, src) ==
    LET chain == st.chain["Main"]
        queued == how[src] = "Drain" /\ ~st.ended["Main"] /\ Mutation # "DrainDoesNotQueue"
        \* A cut takes only the link of its own producer, the last one, and spares those ahead.
        behind == how[src] = "Cut" /\ Len(chain) > 1 /\ Mutation # "CutTakesTheChain"
        joined == Place(src, st)
        input == st.input["Main"]
        \* A cut takes what its own producer put in the input. Rows ahead stay, and the format is
        \* told behind them. With none it empties the input, and tells the format only where it
        \* differs.
        ahead == SelectSeq(input, LAMBDA item : item.src # chain[Len(chain)].src)
        waiting == IF how[src] = "Drain" THEN input
                   ELSE IF Rows(ahead) = 0 \/ Mutation = "CutEmptiesInput" THEN <<>> ELSE ahead
        silent == \/ how[src] = "Cut" /\ Mutation = "CutTellsNothing"
                  \/ how[src] = "Drain" /\ Mutation = "EndedHandoverTellsNothing"
    IN IF queued THEN [st EXCEPT !.chain["Main"] = Append(@, joined)]
       ELSE IF behind THEN [st EXCEPT !.chain["Main"] = [chain EXCEPT ![Len(chain)] = joined]]
       ELSE [st EXCEPT
                !.chain["Main"] = <<joined>>,
                !.input["Main"] = IF silent THEN waiting
                                  ELSE IF Mutation = "CutTellsAhead" THEN <<Format(src)>> \o waiting
                                  ELSE Append(waiting, Format(src)),
                !.spilled = @ \/ Rows(waiting) < Rows(ahead),
                !.ended["Main"] = FALSE,
                \* Ended, it runs again (flush_as(false)), and its input is empty by then.
                !.phase = "Running"]

ApplySinkOne(st, cmd) ==
    CASE cmd.kind = "Splice" -> SpliceSink(st, cmd.src)
      [] cmd.kind = "Seek" ->
            FlushSink([st EXCEPT !.gen = cmd.gen, !.full = cmd.gen], cmd.gen, Producers)
      [] SINK \in cmd.scope -> FlushSink([st EXCEPT !.gen = cmd.gen], cmd.gen, cmd.scope)
      [] OTHER -> [st EXCEPT !.gen = cmd.gen]

\* -------------------- What a command does to a producer --------------------

\* Its links in are cut once it leaves. Behind a flush it may have rows left in them that the scope
\* passed by, behind a seek or its own end it has none and no later flush brings them back.
RestartProducer(src, st, gen, full) ==
    LET dry == st.dry \/ (st.leaving /\ (full \/ st.phase = "Ended"))
    IN [st EXCEPT
        !.gen = gen, !.stretch = gen, !.phase = "Running", !.dry = dry,
        !.sent = IF dry THEN MaxRows[src] ELSE 0,
        !.held = IF Mutation = "FlushKeepsStaged" /\ @ # <<>>
                 THEN <<[@[1] EXCEPT !.gen = gen]>> ELSE <<>>]

ApplyProducerOne(src, st, cmd) ==
    CASE cmd.kind = "Splice" /\ prev[cmd.src] = src ->
            IF how[cmd.src] = "Drain" THEN [st EXCEPT !.leaving = TRUE]
            ELSE [st EXCEPT !.leaving = TRUE, !.cut = TRUE]
      [] cmd.kind = "Splice" -> st
      [] cmd.kind = "Seek" -> RestartProducer(src, st, cmd.gen, TRUE)
      [] src \in cmd.scope -> RestartProducer(src, st, cmd.gen, FALSE)
      [] OTHER -> [st EXCEPT !.gen = cmd.gen]

\* A drain of the log takes only its last seek and the flushes behind it, and every splice.
Counts(idx) ==
    CASE log[idx].kind = "Splice" -> TRUE
      [] log[idx].kind = "Seek" -> \A later \in (idx + 1)..Len(log) : log[later].kind # "Seek"
      [] OTHER -> \A later \in idx..Len(log) : log[later].kind # "Seek"

RECURSIVE FoldSink(_, _)
FoldSink(st, idx) ==
    IF idx > Len(log) THEN st
    ELSE LET next == CHOOSE next \in {IF Counts(idx) THEN ApplySinkOne(st, log[idx]) ELSE st} : TRUE
         IN FoldSink(next, idx + 1)

RECURSIVE FoldProducer(_, _, _)
FoldProducer(src, st, idx) ==
    IF idx > Len(log) THEN st
    ELSE LET next == CHOOSE next \in
                 {IF Counts(idx) THEN ApplyProducerOne(src, st, log[idx]) ELSE st} : TRUE
         IN FoldProducer(src, next, idx + 1)

\* -------------------- Init --------------------

Idle == [phase |-> "Gone", gen |-> 0, stretch |-> 0, applied |-> 0, sent |-> 0, held |-> <<>>,
         leaving |-> FALSE, cut |-> FALSE, dry |-> FALSE]

Init ==
    /\ log = <<>>
    /\ globalGen = 0
    /\ finished = FALSE
    /\ book = 1
    /\ staged = 0
    /\ joinedAt = [src \in Producers |-> 0]
    /\ how = [src \in Producers |-> "Drain"]
    /\ prev = [src \in Producers |-> 0]
    /\ prod = [src \in Producers |->
          IF src \in {0, 1} THEN [Idle EXCEPT !.phase = "Running"] ELSE Idle]
    /\ ring = [src \in Producers |-> <<>>]
    /\ link = [src \in Producers |-> IF src \in {0, 1} THEN "Linked" ELSE "None"]
    /\ sink = [gen |-> 0, full |-> 0, phase |-> "Running",
               chain |-> [pad \in Pads |->
                    <<[src |-> IF pad = "Main" THEN 1 ELSE 0, floor |-> 0, stretch |-> 0]>>],
               ended |-> [pad \in Pads |-> FALSE],
               input |-> [pad \in Pads |-> <<>>],
               spilled |-> FALSE]
    /\ applied = 0
    /\ feeding = FALSE
    /\ progressed = FALSE
    /\ rung = FALSE
    /\ parked = FALSE
    /\ told = [pad \in Pads |-> IF pad = "Main" THEN 1 ELSE 0]
    /\ holds = 0
    /\ wrong = {}

\* -------------------- App and driver --------------------

Rests == sink.phase = "Ended" /\ sink.gen = globalGen

EmitSeek ==
    /\ ~finished
    /\ globalGen < MaxGen
    /\ globalGen' = globalGen + 1
    /\ log' = Append(log, [kind |-> "Seek", gen |-> globalGen + 1])
    /\ rung' = TRUE
    /\ UNCHANGED <<finished, book, staged, joinedAt, how, prev, prod, ring, link, sink, applied,
                   passVars, wrong>>

\* What feeds the pad in truth. A producer that leaves does until the consumer let go of its link.
Feeding == {src \in Mains : link[src] \in {"Waiting", "Linked"}}

\* Control::branch_flush_scope from `from`, what is above the pad, the consumer or one producer.
\* The scope grows along the published links and those changes took away until the consumer let go
\* of them (View::running). No commit lands between the read and the log.
EmitFlush(from) ==
    LET meant == CASE from = ABOVE -> Feeding \cup {SINK}
                   [] from = SINK -> {SINK}
                   [] OTHER -> {from, SINK}
        \* What a mutant that forgets links knows the consumer to be fed by.
        known == IF Mutation = "ScopeForgetsAtSplice" /\ staged # 0
                 THEN {book, prev[staged]} ELSE {book}
        seen == CASE from = ABOVE -> known \cup {SINK}
                  [] from = SINK -> {SINK}
                  [] OTHER -> {from} \cup (IF from \in {0} \cup known THEN {SINK} ELSE {})
        forgets == Mutation \in {"ScopeForgetsAtCommit", "ScopeForgetsAtSplice"}
    IN /\ ~finished
       /\ globalGen < MaxGen
       /\ globalGen' = globalGen + 1
       /\ log' = Append(log, [kind |-> "Flush", gen |-> globalGen + 1, meant |-> meant,
                              scope |-> IF forgets THEN seen ELSE meant])
       /\ rung' = TRUE
       /\ UNCHANGED <<finished, book, staged, joinedAt, how, prev, prod, ring, link, sink, applied,
                      passVars, wrong>>

\* On its own, as the coverage of TLC names it so.
EmitAnyFlush ==
    \E from \in {ABOVE, SINK} \cup Sides \cup Feeding : EmitFlush(from)

\* Pipeline::plan. The new producer runs from here on, its link waits for the splice.
Commit(leave) ==
    LET src == CHOOSE src \in Mains : link[src] = "None" /\ (src = 1 \/ link[src - 1] # "None")
    IN /\ ~finished
       /\ staged = 0
       /\ \E free \in Mains : link[free] = "None"
       /\ staged' = src
       /\ book' = src
       /\ joinedAt' = [joinedAt EXCEPT ![src] = globalGen]
       /\ how' = [how EXCEPT ![src] = leave]
       /\ prev' = [prev EXCEPT ![src] = book]
       /\ prod' = [prod EXCEPT ![src] = [Idle EXCEPT
              !.phase = "Running", !.gen = globalGen, !.stretch = globalGen, !.applied = Len(log)]]
       /\ link' = [link EXCEPT ![src] = "Waiting"]
       /\ UNCHANGED <<log, globalGen, finished, ring, sink, applied, passVars, rung, wrong>>

\* Topology::fly. Only a cut waits for the first batch of the new producer.
Post ==
    /\ ~finished
    /\ staged # 0
    /\ ~Rests
    /\ how[staged] = "Cut" => ring[staged] # <<>>
    /\ log' = Append(log, [kind |-> "Splice", src |-> staged])
    /\ staged' = 0
    /\ rung' = TRUE
    /\ UNCHANGED <<globalGen, finished, book, joinedAt, how, prev, prod, ring, link, sink, applied,
                   passVars, wrong>>

\* A change that fails or is cancelled ahead of its splice leaves the old producer in place.
Fail ==
    /\ ~finished
    /\ staged # 0
    /\ staged' = 0
    /\ book' = prev[staged]
    /\ prod' = [prod EXCEPT ![staged] = Idle]
    /\ ring' = [ring EXCEPT ![staged] = <<>>]
    /\ link' = [link EXCEPT ![staged] = "Dropped"]
    /\ UNCHANGED <<log, globalGen, finished, joinedAt, how, prev, sink, applied, passVars, rung,
                   wrong>>

\* -------------------- Producers --------------------

Alive(src) == ~finished /\ prod[src].phase # "Gone"

\* The top of a pass, which a cut ends the group in.
ProducerApply(src) ==
    /\ Alive(src)
    /\ prod[src].applied < Len(log)
    /\ \E st \in {FoldProducer(src, prod[src], prod[src].applied + 1)} :
          prod' = [prod EXCEPT ![src] = [st EXCEPT
              !.applied = Len(log),
              !.phase = IF st.cut THEN "Gone" ELSE @,
              !.held = IF st.cut THEN <<>> ELSE @]]
    /\ rung' = (rung \/ prod'[src].cut)
    /\ UNCHANGED <<appVars, ring, link, sink, applied, passVars, wrong>>

\* sched.rs send, a batch the ring refuses waits staged.
Send(src, batch, st) ==
    IF Len(ring[src]) < RingCap
    THEN /\ ring' = [ring EXCEPT ![src] = Append(@, batch)]
         /\ rung' = TRUE
         /\ prod' = [prod EXCEPT ![src] = st]
    ELSE prod' = [prod EXCEPT ![src] = [st EXCEPT !.held = <<batch>>]] /\ UNCHANGED <<ring, rung>>

Made(src, eos) == [gen |-> prod[src].gen, eos |-> eos, made |-> prod[src].applied]

ProducerRow(src) ==
    /\ Alive(src)
    /\ prod[src].phase = "Running"
    /\ prod[src].held = <<>>
    /\ prod[src].sent < MaxRows[src]
    /\ Send(src, Made(src, FALSE), [prod[src] EXCEPT !.sent = @ + 1])
    /\ UNCHANGED <<appVars, link, sink, applied, passVars, wrong>>

ProducerEnd(src) ==
    /\ Alive(src)
    /\ prod[src].phase = "Running"
    /\ prod[src].held = <<>>
    /\ Send(src, Made(src, TRUE), [prod[src] EXCEPT !.phase = "Ended"])
    /\ UNCHANGED <<appVars, link, sink, applied, passVars, wrong>>

PushStaged(src) ==
    /\ Alive(src)
    /\ prod[src].held # <<>>
    /\ Len(ring[src]) < RingCap
    /\ Send(src, prod[src].held[1], [prod[src] EXCEPT !.held = <<>>])
    /\ UNCHANGED <<appVars, link, sink, applied, passVars, wrong>>

\* rest_ended, a producer that leaves goes once its ring took what it staged.
ProducerExit(src) ==
    /\ Alive(src)
    /\ prod[src].leaving
    /\ prod[src].phase = "Ended"
    /\ prod[src].held = <<>>
    /\ prod' = [prod EXCEPT ![src].phase = "Gone"]
    /\ rung' = TRUE
    /\ UNCHANGED <<appVars, ring, link, sink, applied, passVars, wrong>>

\* -------------------- The consumer's pass --------------------

Linked(st) == {st.chain[pad][pos].src : <<pad, pos>> \in
    {<<pad, pos>> \in Pads \X (1..Last) : pos <= Len(st.chain[pad])}}

\* A producer is out of the model once the consumer let go of its link, where nothing it gives gets
\* to any more.
Close(links) ==
    /\ ring' = [src \in Producers |-> IF links[src] = "Dropped" THEN <<>> ELSE ring[src]]
    /\ prod' = [src \in Producers |-> IF links[src] = "Dropped" THEN Idle ELSE prod[src]]

\* The producers whose splice is among the first `upto` commands.
Spliced(upto) == {log[idx].src : idx \in {idx \in 1..upto : log[idx].kind = "Splice"}}

\* The links once the consumer is in `st`. One it let go of has its ring closed.
LinksOf(st, upto) == [src \in Producers |->
    IF src \in Linked(st) THEN "Linked"
    ELSE IF link[src] = "Linked" \/ src \in Spliced(upto) THEN "Dropped" ELSE link[src]]

\* Whether rows were left in the rings let go of. A handover leaves none, and a cut only those its
\* own producer gave. An end left there asked for no more than the handover.
Lost(st, upto) ==
    LET links == LinksOf(st, upto)
        left == {src \in Producers :
            /\ links[src] = "Dropped"
            /\ \E batches \in {ring[src] \o prod[src].held} : \E pos \in DOMAIN batches :
                  ~batches[pos].eos /\ ~Stale(src, batches[pos].made, upto)}
        spared == {src \in left :
            \A next \in Spliced(upto) : ~(prev[next] = src /\ how[next] = "Cut")}
    IN IF spared = {} THEN {}
       ELSE IF \E src \in Linked(st) : how[src] = "Cut" THEN {"Cut"}
       ELSE {"Drop"}

\* Group::hand_over_dead.
RECURSIVE HandOverDead(_)
HandOverDead(st) ==
    LET chain == st.chain["Main"]
    IN IF Len(chain) > 1 /\ prod[chain[1].src].phase = "Gone" /\ ring[chain[1].src] = <<>>
       THEN HandOverDead([st EXCEPT
                !.chain["Main"] = Tail(chain),
                !.input["Main"] = IF Mutation = "DeadHandoverTellsNothing" THEN @
                                  ELSE Append(@, Format(chain[2].src))])
       ELSE st

SinkApplied == FoldSink(sink, applied + 1)

\* The top of a pass and the first hand_over_dead of its feed.
SinkTop ==
    /\ ~finished
    /\ ~feeding
    /\ ~parked \/ rung
    /\ \E st \in {SinkApplied} :
       \E dead \in {IF st.phase = "Ended" THEN st ELSE HandOverDead(st)} :
          /\ sink' = dead
          /\ link' = LinksOf(dead, Len(log))
          /\ wrong' = wrong \cup Lost(dead, Len(log))
          /\ Close(link')
          /\ progressed' = (dead # st)
          /\ feeding' = (st.phase # "Ended")
          /\ parked' = (st.phase = "Ended")
    /\ applied' = Len(log)
    /\ rung' = FALSE
    /\ UNCHANGED <<appVars, told, holds>>

\* INLINE_INPUT_CAP, where a cfg does not say otherwise.
InputCap == 1
InputRoom(pad) == Rows(sink.input[pad]) < InputCap

\* pop and ingest of one batch. One newer than the group has it apply the log first.
SinkPop(pad) ==
    LET src == sink.chain[pad][1].src
        batch == Head(ring[src])
        behind == batch.gen > sink.gen
        upto == IF behind THEN Len(log) ELSE applied
    IN /\ ~finished
       /\ feeding
       /\ InputRoom(pad)
       /\ ring[src] # <<>>
       /\ \E st \in {IF behind THEN SinkApplied ELSE sink} :
          \* The splice may have moved the link or cut it.
          LET here == st.chain[pad][1].src = src
              at == st.chain[pad][1]
              drops == batch.gen < at.floor
              hands == ~drops /\ batch.eos /\ Len(st.chain[pad]) > 1
              row == IF drops \/ batch.eos THEN <<>>
                     ELSE <<[kind |-> "Row", src |-> src]>>
              next == IF ~here THEN st
                      ELSE IF hands
                      THEN [st EXCEPT
                          !.chain[pad] = Tail(@),
                          !.input[pad] = Append(@, Format(st.chain[pad][2].src))]
                      ELSE [st EXCEPT
                          !.input[pad] = @ \o row,
                          !.ended[pad] = @ \/ (~drops /\ batch.eos)]
          IN /\ sink' = next
             /\ link' = LinksOf(next, upto)
             /\ ring' = [other \in Producers |->
                    IF link'[other] = "Dropped" THEN <<>>
                    ELSE IF other = src THEN Tail(ring[other]) ELSE ring[other]]
             /\ prod' = [other \in Producers |->
                    IF link'[other] = "Dropped" THEN Idle ELSE prod[other]]
             /\ progressed' = (progressed \/ (here /\ ~drops))
             /\ wrong' = wrong
                    \cup (IF here /\ drops /\ ~Stale(src, batch.made, upto) THEN {"Drop"} ELSE {})
                    \cup (IF here /\ ~drops /\ Stale(src, batch.made, upto) THEN {"Take"} ELSE {})
                    \cup (IF here /\ ~drops /\ Unwanted(src, batch.made, upto)
                          THEN {"Leak"} ELSE {})
                    \cup (IF here /\ ~hands THEN Lost(st, upto) ELSE {})
       /\ applied' = upto
       /\ UNCHANGED <<appVars, feeding, parked, told, holds, rung>>

\* What the element was told last once it took `input`, and whether each row came behind its format.
LastTold(pad, input) ==
    LET formats == OnlyFormats(input)
    IN IF formats = <<>> THEN told[pad] ELSE formats[Len(formats)].src
Misread(pad, input) ==
    \E pos \in DOMAIN input :
        input[pos].kind = "Row" /\ LastTold(pad, SubSeq(input, 1, pos)) # input[pos].src

\* The feed found nothing more to take and looks for dead links once more. The members run then, and
\* the group ends or rests until it is signaled. A paced element may leave its row for a later
\* pass, which a timer starts.
SinkRest(holding) ==
    /\ ~finished
    /\ feeding
    /\ \A pad \in Pads : ~InputRoom(pad) \/ ring[sink.chain[pad][1].src] = <<>>
    /\ holding => holds < MaxHolds /\ \E pad \in Pads : Rows(sink.input[pad]) > 0
    /\ \E st \in {IF Mutation = "HandoverBeforeFeed" THEN sink ELSE HandOverDead(sink)} :
       LET ends == ~holding /\ \A pad \in Pads : st.ended[pad]
           moved == \/ progressed \/ st # sink \/ ends
                    \/ \E pad \in Pads : st.input[pad] # <<>>
       IN /\ sink' = [st EXCEPT
                !.input = IF holding THEN @ ELSE [pad \in Pads |-> <<>>],
                !.phase = IF ends THEN "Ended" ELSE @]
          /\ link' = LinksOf(st, applied)
          /\ Close(link')
          /\ told' = [pad \in Pads |->
                IF holding THEN told[pad] ELSE LastTold(pad, st.input[pad])]
          /\ wrong' = wrong \cup
                (IF ~holding /\ \E pad \in Pads : Misread(pad, st.input[pad]) THEN {"Told"} ELSE {})
          /\ parked' = ~moved
    /\ holds' = IF holding THEN holds + 1 ELSE holds
    /\ feeding' = FALSE
    /\ progressed' = FALSE
    /\ UNCHANGED <<appVars, applied, rung>>

SinkRun == SinkRest(FALSE)
SinkHold == SinkRest(TRUE)

\* Control::try_finish. A change is under way until each group with a part in it took that part.
\* The one before it took its own with the consumer or goes on its own, which delays no one here.
Taken == \A idx \in DOMAIN log : log[idx].kind = "Splice" => applied >= idx
Finish ==
    /\ ~finished
    /\ Rests
    /\ staged = 0
    /\ Taken
    /\ finished' = TRUE
    /\ UNCHANGED <<log, globalGen, book, staged, joinedAt, how, prev, prod, ring, link, sink,
                   applied, passVars, rung, wrong>>

DoneStutter == finished /\ UNCHANGED vars

Next ==
    \/ EmitSeek
    \/ EmitAnyFlush
    \/ \E leave \in Hows : Commit(leave)
    \/ Post
    \/ Fail
    \/ \E src \in Producers : ProducerApply(src)
    \/ \E src \in Producers : ProducerRow(src)
    \/ \E src \in Producers : ProducerEnd(src)
    \/ \E src \in Producers : PushStaged(src)
    \/ \E src \in Producers : ProducerExit(src)
    \/ SinkTop
    \/ \E pad \in Pads : SinkPop(pad)
    \/ SinkRun
    \/ SinkHold
    \/ Finish
    \/ DoneStutter

\* The app, rows and a paced element are free to do nothing.
Fairness ==
    /\ WF_vars(Post)
    /\ WF_vars(Rests /\ Fail)
    /\ \A src \in Producers :
        /\ WF_vars(ProducerApply(src))
        /\ WF_vars(ProducerEnd(src))
        /\ WF_vars(PushStaged(src))
        /\ WF_vars(ProducerExit(src))
    /\ WF_vars(SinkTop)
    /\ \A pad \in Pads : WF_vars(SinkPop(pad))
    /\ WF_vars(SinkRun)
    /\ WF_vars(Finish)

Spec == Init /\ [][Next]_vars /\ Fairness

\* -------------------- Contract Invariants --------------------

TypeOK ==
    /\ globalGen \in 0..MaxGen
    /\ Len(log) <= MaxGen + Last
    /\ staged \in 0..Last
    /\ book \in Mains
    /\ applied \in 0..Len(log)
    /\ sink.phase \in {"Running", "Ended"}
    /\ \A src \in Producers :
        /\ prod[src].phase \in {"Running", "Ended", "Gone"}
        /\ Len(ring[src]) <= RingCap
        /\ Len(prod[src].held) <= 1
        /\ link[src] \in {"None", "Waiting", "Linked", "Dropped"}

\* Nothing is dropped that no command made stale, no row and no end, not at a handover either.
NothingValidDropped == "Drop" \notin wrong

\* Nothing is taken that a command had made stale.
NothingStaleTaken == "Take" \notin wrong

\* Each row comes behind the format of its producer, so none of the old behind one of the new.
ToldItsFormat == "Told" \notin wrong

\* The consumer ends on the end of the producer that is linked last, never on one before it.
EndsOnTheLast ==
    sink.phase = "Ended" => \A pad \in Pads : Len(sink.chain[pad]) = 1 /\ sink.ended[pad]

\* A finished run ended on the producer the books name.
FinishIsSound == finished => sink.chain["Main"][1].src = book /\ applied = Len(log)

\* The producers whose level the consumer holds in another stretch than they do, once both applied
\* the whole log. Its time limit then holds nothing back, or all of it for good (level.rs held).
Split ==
    {src \in Producers : \E pad \in Pads : \E pos \in DOMAIN sink.chain[pad] :
        LET at == sink.chain[pad][pos]
        IN /\ at.src = src
           /\ applied = Len(log)
           /\ prod[src].applied = Len(log)
           /\ prod[src].phase # "Gone"
           /\ at.stretch # prod[src].stretch}

LevelsAgree == Split = {}

\* A flush from above the pad reaches a producer that leaves, one of that producer the consumer.
\* Else what it made before the flush is played behind it, or its end taken for the new one.
FlushReachesTheLeaving == "Leak" \notin wrong

\* A cut of a producer that is still queued leaves the one ahead of it to drain, and one of a
\* producer handed over to leaves the rows of the last one that wait in the input.
CutTakesOnlyItsOwn == "Cut" \notin wrong /\ ~sink.spilled

EventuallyFinishes == <>finished

\* Negative witness (must fail): a flush of the consumer alone lands ahead of the splice of a
\* drain, one of the new producer behind it, and the old one leaves with a batch staged.
WitnessFlushesAroundHandover ==
    ~(/\ finished
      /\ \E early, late \in DOMAIN log : \E at \in (early + 1)..(late - 1) :
            /\ log[at].kind = "Splice"
            /\ how[log[at].src] = "Drain"
            /\ log[early].kind = "Flush"
            /\ log[early].scope = {SINK}
            /\ log[early].gen > joinedAt[log[at].src]
            /\ log[late].kind = "Flush"
            /\ log[late].scope = {log[at].src, SINK})

\* Negative witness (must fail): the old producer holds a batch its full ring refused, with a flush
\* that passed it by applied, while the new one waits behind it.
WitnessStagedAcrossFlush ==
    ~(/\ Len(sink.chain["Main"]) > 1
      /\ LET old == sink.chain["Main"][1].src
         IN /\ prod[old].leaving
            /\ prod[old].held # <<>>
            /\ prod[old].held[1].gen < prod[old].gen)

\* -------------------- Concrete instances --------------------

NoRows == [src \in Producers |-> 0]
TwoRows == 2
OneRow == [src \in Producers |-> IF src = 0 THEN 0 ELSE 1]
\* The end of a later producer stands for its data.
FirstRow == [src \in Producers |-> IF src = 1 THEN 1 ELSE 0]
LastRow == [src \in Producers |-> IF src = Last THEN 1 ELSE 0]

=============================================================================
