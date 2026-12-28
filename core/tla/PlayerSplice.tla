---------------------------- MODULE PlayerSplice ----------------------------
\* Protocol model of the player's gapless queue: SpliceState shared by the app thread (queue_next_file,
\* clear_next, seek, poll_event) and the run thread (driver hook, splice edit, change hook), with
\* the seeks core holds for an index and the rebase of an item moved on the timeline
\* (lib/play/src/player.rs, lib/play/src/gapless.rs, core/src/command.rs).
\* An item is one branch here, GaplessAnchor has the branches. Left out: stop(), local seeks, which
\* a moved item never takes, the wakes of the driver, which is taken to look again by itself, and
\* a commit refused as Busy: only the run thread commits, and it saw no change in flight.

EXTENDS Integers, FiniteSets

CONSTANTS
    MaxItem,    \* Items 1..MaxItem, the first plays from the start
    MaxSeek,    \* Seeks the app asks for
    MaxClear,   \* Calls of clear_next
    Mutation

Items == 1..MaxItem
None == 0

VARIABLES
    \* Control
    seekGen,    \* Newest seek in the log
    held,       \* Item the seek held for an index was aimed at, None for no held seek
    misaimed,   \* Ghost: a held seek landed on another item than it was aimed at
    finished,
    \* Pipeline
    flight,     \* [new, st], the change in flight
    untold,     \* Changes that spliced, their hook not called yet
    running,    \* Items with elements in the run
    branchGen,  \* The seek the branch of each item applied last
    atEnd,      \* The branch of each item is at its end behind that seek
    \* GaplessAnchor of each item
    anchor,     \* [gen, retired, hasNext, st, over]
    armed,      \* rebase_on_next_flush
    ownBase,    \* The anchor has its item on its own stamps
    \* GaplessTimeline
    segments,   \* Items with a segment
    ownLine,    \* The segment has its item on its own stamps
    \* SpliceState
    active, queued, stashed, inEdit, commitAnchor,
    pending,    \* pending_splices, the item each new one follows
    under,      \* The newest seek as each item was committed
    \* Run thread
    signal, retry, pc, edit,
    \* App
    nextId, call, rebase, seeks, clears,
    fate,       \* What the app was told of each item
    cleared     \* Ghost: clear_next was called while the item had not been committed

coreVars == <<seekGen, held, misaimed, finished>>
pipeVars == <<flight, untold, running, branchGen, atEnd>>
lineVars == <<armed, ownBase, segments, ownLine>>
queueVars == <<active, queued, stashed, inEdit, commitAnchor, pending, under>>
runVars == <<signal, retry, pc, edit>>
appVars == <<nextId, call, rebase, seeks, clears>>
itemVars == <<fate, cleared>>
vars == <<coreVars, pipeVars, anchor, lineVars, queueVars, runVars, appVars, itemVars>>

NoFlight == [new |-> None, st |-> "None"]
NoEdit == [new |-> None, old |-> None, gen |-> 0]
NoCall == [item |-> None, moved |-> FALSE, pre |-> 0]
NoRebase == [item |-> None, pre |-> 0]
NewAnchor == [gen |-> 0, retired |-> FALSE, hasNext |-> FALSE, st |-> "Playing", over |-> FALSE]

\* -------------------- Phase steps (gapless.rs) --------------------

Holds(phase) == phase.st = "Held" \/ (phase.st = "Playing" /\ phase.hasNext)
HeldUnder(phase, gen) == phase.st = "Held" /\ phase.gen = gen

Under(phase, gen) ==
    IF gen <= phase.gen THEN phase
    ELSE [phase EXCEPT !.gen = gen, !.over = FALSE,
                       !.st = IF phase.retired THEN phase.st ELSE "Playing"]

Flushed(phase, gen) ==
    LET next == [Under(phase, gen) EXCEPT !.over = FALSE]
    IN IF next.retired THEN next ELSE [next EXCEPT !.st = "Playing"]

AtEnd(phase, gen) ==
    LET next == [Under(phase, gen) EXCEPT !.over = TRUE]
    IN IF ~next.retired /\ next.st = "Playing"
       THEN [next EXCEPT !.st = IF next.hasNext THEN "Held" ELSE "Ended"]
       ELSE next

Retired(phase) ==
    [phase EXCEPT !.retired = TRUE, !.hasNext = FALSE,
                  !.st = IF phase.st = "Released" THEN "Released" ELSE "Held"]

Revived(phase) ==
    [phase EXCEPT !.retired = FALSE, !.hasNext = FALSE,
                  !.st = IF phase.over THEN "Ended" ELSE "Playing"]

Released(phase) == IF phase.st = "Held" THEN [phase EXCEPT !.st = "Released"] ELSE phase
Forced(phase) ==
    [phase EXCEPT !.hasNext =
        ~phase.retired /\ (phase.st \notin {"Ended", "Released"} \/ Mutation = "ForcedWhenOver")]
Unmarked(phase) == [phase EXCEPT !.hasNext = FALSE]
Tried(phase) ==
    [phase EXCEPT !.hasNext =
        phase.st \notin {"Ended", "Released"} /\ ~phase.retired /\ ~phase.over]
IsEnded(phase) == phase.st \in {"Ended", "Released"}

\* -------------------- Init --------------------

Init ==
    /\ seekGen = 0 /\ held = None /\ misaimed = FALSE /\ finished = FALSE
    /\ flight = NoFlight /\ untold = {} /\ running = {1}
    /\ branchGen = [i \in Items |-> 0]
    /\ atEnd = [i \in Items |-> FALSE]
    /\ anchor = [i \in Items |-> NewAnchor]
    /\ armed = [i \in Items |-> FALSE]
    /\ ownBase = [i \in Items |-> i = 1]
    /\ segments = {1}
    /\ ownLine = [i \in Items |-> i = 1]
    /\ active = 1 /\ queued = None /\ stashed = None /\ inEdit = FALSE /\ commitAnchor = None
    /\ pending = [i \in Items |-> None] /\ under = [i \in Items |-> 0]
    /\ signal = FALSE /\ retry = FALSE /\ pc = "Idle" /\ edit = NoEdit
    /\ nextId = 2 /\ call = NoCall /\ rebase = NoRebase
    /\ seeks = 0 /\ clears = 0
    /\ fate = [i \in Items |-> IF i = 1 THEN "Live" ELSE "Unused"]
    /\ cleared = [i \in Items |-> FALSE]

\* The app holds the splice lock over the two steps of a source seek.
Unlocked == call = NoCall
AppFree == Unlocked /\ ~finished

\* -------------------- App thread --------------------

\* queue_next_file, one step under the splice lock.
QueueNext ==
    /\ AppFree
    /\ nextId <= MaxItem
    /\ LET
           target == IF inEdit THEN commitAnchor ELSE active
           before == IF inEdit THEN stashed ELSE queued
           tried == IF target = None THEN NewAnchor ELSE Tried(anchor[target])
           taken == IF target = None THEN TRUE
                    ELSE IF before # None THEN ~IsEnded(anchor[target]) /\ ~anchor[target].retired
                    ELSE tried.hasNext
       IN /\ anchor' = IF target # None /\ before = None
                       THEN [anchor EXCEPT ![target] = tried] ELSE anchor
          /\ IF taken THEN
                 /\ nextId' = nextId + 1
                 /\ fate' = [i \in Items |-> IF i = nextId THEN "Waiting"
                                             ELSE IF i = before THEN "Replaced" ELSE fate[i]]
                 /\ queued' = IF inEdit THEN queued ELSE nextId
                 /\ stashed' = IF inEdit THEN nextId ELSE stashed
             ELSE UNCHANGED <<nextId, fate, queued, stashed>>
    /\ UNCHANGED <<coreVars, pipeVars, lineVars, active, inEdit, commitAnchor, pending, under,
                   runVars, call, rebase, seeks, clears, cleared>>

ClearNext ==
    /\ AppFree
    /\ clears < MaxClear
    /\ clears' = clears + 1
    /\ fate' = [i \in Items |-> IF i \in {queued, stashed} THEN "Cleared" ELSE fate[i]]
    /\ cleared' = [i \in Items |-> cleared[i] \/ (inEdit /\ i = edit.new /\ i \notin running)]
    /\ queued' = None /\ stashed' = None /\ retry' = FALSE
    /\ anchor' = [i \in Items |->
           IF i = active THEN
               IF inEdit THEN Unmarked(anchor[i]) ELSE Released(Unmarked(anchor[i]))
           ELSE IF i = commitAnchor THEN Released(Unmarked(anchor[i])) ELSE anchor[i]]
    /\ UNCHANGED <<coreVars, pipeVars, lineVars, active, inEdit, commitAnchor, pending, under,
                   signal, pc, edit, nextId, call, rebase, seeks>>

\* GaplessTimeline::rebase: the items before are off the timeline, one that followed since stays.
ResetTo(item, segs) ==
    {item} \cup (IF Mutation = "RebaseAlone" THEN {} ELSE {i \in segs : i > item})

\* commit_rebase_entry: the item is on its own stamps.
Rebased(item) ==
    /\ ownBase' = [ownBase EXCEPT ![item] = TRUE]
    /\ IF item \in segments THEN
           /\ segments' = ResetTo(item, segments)
           /\ ownLine' = [ownLine EXCEPT ![item] = TRUE]
       ELSE UNCHANGED <<segments, ownLine>>

\* A seek from before took what was armed for one that never came.
ArmTaken(item) == Mutation # "TakenArmForgotten" /\ ~armed[item]

\* apply_pending_rebase, from poll_event and ahead of each seek.
RebaseReady == rebase # NoRebase /\ (seekGen > rebase.pre \/ held = None)
ApplyRebase ==
    /\ AppFree
    /\ RebaseReady
    /\ rebase' = NoRebase
    /\ IF seekGen > rebase.pre \/ ArmTaken(rebase.item)
       THEN Rebased(rebase.item) /\ UNCHANGED armed
       ELSE /\ armed' = [armed EXCEPT ![rebase.item] = FALSE]
            /\ UNCHANGED <<ownBase, segments, ownLine>>
    /\ UNCHANGED <<coreVars, pipeVars, anchor, queueVars, runVars, nextId, call, seeks, clears,
                   itemVars>>

\* post_source_seek up to the read of seek_gen. In an edit the seek is kept and asked again after.
SeekBegin ==
    /\ AppFree
    /\ seeks < MaxSeek
    /\ ~inEdit
    /\ ~RebaseReady
    /\ seeks' = seeks + 1
    /\ call' = [item |-> active, moved |-> ~ownLine[active], pre |-> seekGen]
    /\ armed' = [armed EXCEPT ![active] = @ \/ ~ownLine[active]]
    /\ UNCHANGED <<coreVars, pipeVars, anchor, ownBase, segments, ownLine, queueVars, runVars,
                   nextId, rebase, clears, itemVars>>

\* What core answers and what is done on it. `plan` is Seek, Held, Skip or Refused.
SeekPost(plan) ==
    /\ call # NoCall
    \* Planned from no position, the seek of a moved item is never a skip.
    /\ plan = "Skip" => ~call.moved
    /\ LET item == call.item
           prev == rebase
           onLive == prev.item = item
           landed == call.pre > prev.pre
           keepArmed == call.moved /\ plan # "Skip" /\ onLive
           \* A refusal leaves the rebase of a held seek alone.
           settles == plan # "Refused" /\ prev # NoRebase
           commits == settles /\ (landed \/ (~keepArmed /\ ArmTaken(prev.item)))
           disarmed == (IF settles /\ ~landed /\ ~keepArmed THEN {prev.item} ELSE {})
                       \cup (IF plan = "Skip" THEN {item} ELSE {})
                       \cup (IF plan = "Refused" /\ ~onLive THEN {item} ELSE {})
           \* The rebase of the item before, then the one of this seek.
           segs1 == IF commits /\ prev.item \in segments THEN ResetTo(prev.item, segments) ELSE segments
           moves == call.moved /\ (plan = "Seek" \/ (plan = "Refused" /\ ~onLive /\ ArmTaken(item)))
           segs2 == IF moves /\ item \in segs1 THEN ResetTo(item, segs1) ELSE segs1
           onOwn == (IF commits THEN {prev.item} ELSE {}) \cup (IF moves THEN {item} ELSE {})
       IN /\ held' = IF plan = "Held" THEN item ELSE None
          /\ seekGen' = IF plan = "Seek" THEN seekGen + 1 ELSE seekGen
          /\ armed' = [i \in Items |-> armed[i] /\ i \notin disarmed]
          /\ ownBase' = [i \in Items |-> ownBase[i] \/ i \in onOwn]
          /\ ownLine' = [i \in Items |-> ownLine[i] \/ (i \in onOwn /\ i \in segments)]
          /\ segments' = segs2
          /\ rebase' = IF plan = "Refused" THEN prev
                       ELSE IF plan = "Held" /\ call.moved THEN [item |-> item, pre |-> call.pre]
                       ELSE NoRebase
    /\ call' = NoCall
    /\ UNCHANGED <<misaimed, finished, pipeVars, anchor, queueVars, runVars, nextId, seeks, clears,
                   itemVars>>

\* The app seeks on its own handle of the control, which the splice lock does not keep out. Only
\* while an edit is built, nothing guards the step from the last look to the commit against it.
DirectSeek ==
    /\ AppFree
    /\ pc = "Edit"
    /\ seeks < MaxSeek
    /\ seeks' = seeks + 1
    /\ seekGen' = seekGen + 1
    /\ held' = None
    /\ UNCHANGED <<misaimed, finished, pipeVars, anchor, lineVars, queueVars, runVars, nextId, call,
                   rebase, clears, itemVars>>

\* -------------------- Core --------------------

\* resolve_pending, from a group's pass: the index is there, on whatever plays by now.
HeldLands ==
    /\ held # None
    /\ ~finished
    /\ seekGen' = seekGen + 1
    /\ misaimed' = (misaimed \/ held # active)
    /\ held' = None
    /\ UNCHANGED <<finished, pipeVars, anchor, lineVars, queueVars, runVars, appVars, itemVars>>

\* It turns out a skip, or nothing can be sought.
HeldSkips ==
    /\ held # None
    /\ ~finished
    /\ held' = None
    /\ UNCHANGED <<seekGen, misaimed, finished, pipeVars, anchor, lineVars, queueVars, runVars,
                   appVars, itemVars>>

\* The branch of an item applies the seek: reset_for_flush.
ItemFlush(item) ==
    /\ item \in running
    /\ ~finished
    /\ branchGen[item] < seekGen
    /\ branchGen' = [branchGen EXCEPT ![item] = seekGen]
    /\ atEnd' = [atEnd EXCEPT ![item] = FALSE]
    /\ IF armed[item] /\ ~anchor[item].retired THEN
           /\ armed' = [armed EXCEPT ![item] = FALSE]
           /\ ownBase' = [ownBase EXCEPT ![item] = TRUE]
       ELSE UNCHANGED <<armed, ownBase>>
    /\ anchor' = [anchor EXCEPT ![item] = Flushed(@, seekGen)]
    /\ UNCHANGED <<coreVars, flight, untold, running, segments, ownLine, queueVars, runVars, appVars,
                   itemVars>>

\* mark_branch_eos: a hold asks the run thread to splice.
ItemEos(item) ==
    /\ item \in running
    /\ ~finished
    /\ ~atEnd[item]
    /\ LET next == AtEnd(anchor[item], branchGen[item])
       IN /\ anchor' = [anchor EXCEPT ![item] = next]
          /\ signal' = (signal \/ (anchor[item].st # "Held" /\ next.st = "Held"))
    /\ atEnd' = [atEnd EXCEPT ![item] = TRUE]
    /\ UNCHANGED <<coreVars, flight, untold, running, branchGen, lineVars, queueVars, retry, pc, edit,
                   appVars, itemVars>>

\* The change in flight splices, or fails and its groups are cut.
FlightEnds(st) ==
    /\ flight.st = "Flying"
    /\ flight' = [flight EXCEPT !.st = st]
    /\ running' = IF st = "Failed" THEN running \ {flight.new} ELSE running
    /\ UNCHANGED <<coreVars, untold, branchGen, atEnd, anchor, lineVars, queueVars, runVars, appVars,
                   itemVars>>

\* Every sink is at its end behind the newest seek.
Finish ==
    /\ ~finished
    /\ pc = "Idle" /\ Unlocked
    /\ flight = NoFlight
    /\ untold = {}
    /\ branchGen[active] = seekGen
    /\ atEnd[active] /\ ~Holds(anchor[active])
    /\ finished' = TRUE
    /\ UNCHANGED <<seekGen, held, misaimed, pipeVars, anchor, lineVars, queueVars, runVars, appVars,
                   itemVars>>

\* -------------------- Run thread --------------------

\* settle: a failed change calls its hook at once, settle_pending_change(false). Core has dropped
\* the seek held for the item that goes. A seek since the commit took the old item off the
\* timeline and put the pipeline on item time, where the old one is given back.
SettleFailed ==
    /\ pc = "Idle" /\ Unlocked
    /\ flight.st = "Failed"
    /\ LET new == flight.new
           old == pending[new]
           back == active = new
           sought == back /\ seekGen > under[new] /\ Mutation # "NotGivenBack"
       IN /\ pending' = [pending EXCEPT ![new] = None]
          /\ segments' = IF sought THEN {old} ELSE segments \ {new}
          /\ ownBase' = [ownBase EXCEPT ![old] = @ \/ sought]
          /\ ownLine' = [ownLine EXCEPT ![old] = @ \/ sought]
          /\ fate' = [i \in Items |-> IF i = new THEN "Failed"
                                      ELSE IF back /\ i = queued THEN "Dropped" ELSE fate[i]]
          /\ IF back THEN
                 /\ retry' = FALSE
                 /\ queued' = None
                 /\ active' = old
                 /\ anchor' = [anchor EXCEPT ![old] =
                        IF Mutation = "NoRevive" THEN @ ELSE Revived(@)]
             ELSE UNCHANGED <<retry, queued, active, anchor>>
          /\ held' = IF held = new /\ Mutation # "HeldOutlivesFailure" THEN None ELSE held
    /\ flight' = NoFlight
    /\ UNCHANGED <<seekGen, misaimed, finished, untold, running, branchGen, atEnd, armed,
                   stashed, inEdit, commitAnchor, under, signal, pc, edit, appVars, cleared>>

SettleSpliced ==
    /\ pc = "Idle"
    /\ flight.st = "Spliced"
    /\ untold' = untold \cup {flight.new}
    /\ flight' = NoFlight
    /\ UNCHANGED <<coreVars, running, branchGen, atEnd, anchor, lineVars, queueVars, runVars, appVars,
                   itemVars>>

\* The hook of a change every group applied, settle_pending_change(true). commit_at settles too.
TellSpliced(new) ==
    /\ pc \in {"Idle", "Commit"} /\ Unlocked
    /\ new \in untold
    /\ untold' = untold \ {new}
    /\ pending' = [pending EXCEPT ![new] = None]
    /\ anchor' = [anchor EXCEPT ![pending[new]] =
           IF Mutation = "NoReleaseOnSplice" THEN @ ELSE Released(@)]
    /\ running' = running \ {pending[new]}
    /\ UNCHANGED <<coreVars, flight, branchGen, atEnd, lineVars, active, queued, stashed, inEdit,
                   commitAnchor, under, runVars, appVars, itemVars>>

\* run_driver_hook. A change in flight puts the splice off.
DriverHook ==
    /\ pc = "Idle"
    /\ ~finished
    /\ flight.st \in {"None", "Flying"}
    /\ \/ /\ signal
          /\ signal' = FALSE
          /\ IF flight.st = "Flying"
             THEN pc' = "Idle" /\ retry' = (Mutation # "BusySignalForgotten")
             ELSE pc' = "Take" /\ UNCHANGED retry
       \/ /\ ~signal /\ retry /\ flight.st = "None"
          /\ retry' = FALSE
          /\ pc' = "Take"
          /\ UNCHANGED signal
    /\ UNCHANGED <<coreVars, pipeVars, anchor, lineVars, queueVars, edit, appVars, itemVars>>

\* splice_next_on_run_thread, the first lock. A seek still held goes with the end of its item.
Take ==
    /\ pc = "Take" /\ Unlocked
    /\ IF ~HeldUnder(anchor[active], seekGen) THEN
           /\ pc' = "Idle"
           /\ UNCHANGED <<held, anchor, queued, inEdit, edit, segments>>
       ELSE IF queued = None THEN
           /\ pc' = "Idle"
           /\ anchor' = [anchor EXCEPT ![active] = Released(Unmarked(@))]
           /\ UNCHANGED <<held, queued, inEdit, edit, segments>>
       ELSE
           /\ pc' = "Edit"
           /\ edit' = [new |-> queued, old |-> active, gen |-> seekGen]
           /\ queued' = None
           /\ inEdit' = TRUE
           /\ segments' = segments \cup {queued}
           /\ held' = IF Mutation = "HeldOutlivesEnd" THEN held ELSE None
           /\ UNCHANGED anchor
    /\ UNCHANGED <<seekGen, misaimed, finished, pipeVars, armed, ownBase, ownLine, active, stashed,
                   commitAnchor, pending, under, signal, retry, appVars, itemVars>>

BuildFails ==
    /\ pc = "Edit"
    /\ pc' = "Fail"
    /\ UNCHANGED <<coreVars, pipeVars, anchor, lineVars, queueVars, signal, retry, edit, appVars,
                   itemVars>>

\* The hold, the seek and clear_next are looked at once more ahead of the commit.
Recheck ==
    /\ pc = "Edit" /\ Unlocked
    /\ IF \/ /\ Mutation # "NoRecheck"
             /\ ~HeldUnder(anchor[edit.old], edit.gen) \/ seekGen # edit.gen
          \/ Mutation # "ClearedCommits" /\ cleared[edit.new] THEN
           /\ pc' = "Cancel"
           /\ UNCHANGED <<anchor, commitAnchor>>
       ELSE
           /\ pc' = "Commit"
           /\ commitAnchor' = edit.new
           /\ anchor' = [anchor EXCEPT ![edit.new] =
                  IF stashed # None /\ Mutation # "StashNotArmed" THEN Forced(@) ELSE @]
    /\ UNCHANGED <<coreVars, pipeVars, lineVars, active, queued, stashed, inEdit, pending, under,
                   signal, retry, edit, appVars, itemVars>>

\* commit_at, without the lock. The new item runs from here on.
Commit(how) ==
    /\ pc = "Commit"
    /\ pc' = how
    /\ IF how = "Swap" THEN
           /\ flight' = [new |-> edit.new, st |-> "Flying"]
           /\ running' = running \cup {edit.new}
           /\ branchGen' = [branchGen EXCEPT ![edit.new] = seekGen]
       ELSE UNCHANGED <<flight, running, branchGen>>
    /\ UNCHANGED <<coreVars, untold, atEnd, anchor, lineVars, queueVars, signal, retry, edit, nextId,
                   call, rebase, seeks, clears, itemVars>>

\* The new item is the active one, what was stashed is next behind it.
Swap ==
    /\ pc = "Swap" /\ Unlocked
    /\ LET new == edit.new
           takes == stashed # None /\ ~IsEnded(anchor[new])
       IN /\ anchor' = [anchor EXCEPT ![edit.old] =
                                          IF Mutation = "NoRetireOnSwap" THEN @ ELSE Retired(@),
                                      ![new] = IF takes THEN Forced(@) ELSE @]
          /\ active' = new
          /\ pending' = [pending EXCEPT ![new] = edit.old]
          /\ under' = [under EXCEPT ![new] = edit.gen]
          /\ queued' = IF takes THEN stashed ELSE queued
          /\ fate' = [i \in Items |-> IF i = new THEN "Live"
                                      ELSE IF i = stashed /\ ~takes THEN "Dropped" ELSE fate[i]]
          /\ segments' = segments \cup {new}
    /\ stashed' = None /\ inEdit' = FALSE /\ commitAnchor' = None
    /\ pc' = "Idle" /\ edit' = NoEdit
    /\ UNCHANGED <<coreVars, pipeVars, armed, ownBase, ownLine, signal, retry, appVars, cleared>>

\* put_back_edit, a seek or clear_next cancelled the edit. What was stashed takes the place of its
\* item, which else goes back in the queue unless it was cleared. `file` is whether its file could
\* be put back at the start. An end still held asks for the splice again.
Cancel(file) ==
    /\ pc = "Cancel" /\ Unlocked
    /\ LET new == edit.new
           gone == cleared[new] /\ Mutation # "ClearUndone"
           next == IF stashed # None THEN stashed ELSE IF gone \/ ~file THEN None ELSE new
           forced == Forced(anchor[active])
           kept == IF next # None /\ forced.hasNext THEN next ELSE None
           now == IF kept = None THEN Released(Unmarked(anchor[active])) ELSE forced
       IN /\ queued' = kept
          /\ anchor' = [anchor EXCEPT ![active] = now]
          /\ retry' = (retry \/ (HeldUnder(now, seekGen) /\ Mutation # "NoRetry"))
          /\ fate' = [i \in Items |->
                 IF i = next THEN (IF kept = None THEN "Dropped" ELSE fate[i])
                 ELSE IF i # new THEN fate[i]
                 ELSE IF gone THEN "Cleared" ELSE IF stashed # None THEN "Replaced" ELSE "Failed"]
    /\ stashed' = None /\ inEdit' = FALSE /\ commitAnchor' = None
    /\ segments' = segments \ {edit.new}
    /\ pc' = "Idle" /\ edit' = NoEdit
    /\ UNCHANGED <<coreVars, pipeVars, armed, ownBase, ownLine, active, pending, under, signal,
                   appVars, cleared>>

\* The edit failed. The item it was behind is let go of under the same lock.
Fail ==
    /\ pc = "Fail" /\ Unlocked
    /\ fate' = [i \in Items |-> IF i = edit.new THEN "Failed"
                                ELSE IF i = stashed THEN "Dropped" ELSE fate[i]]
    /\ stashed' = None /\ inEdit' = FALSE /\ commitAnchor' = None
    /\ segments' = segments \ {edit.new}
    /\ IF Mutation = "UnlocksEarly" THEN pc' = "Unmark" /\ UNCHANGED <<anchor, edit>>
       ELSE /\ anchor' = [anchor EXCEPT ![edit.old] =
                   IF Mutation = "NoReleaseOnFail" THEN Unmarked(@) ELSE Released(Unmarked(@))]
            /\ pc' = "Idle" /\ edit' = NoEdit
    /\ UNCHANGED <<coreVars, pipeVars, armed, ownBase, ownLine, active, queued, pending, under,
                   signal, retry, appVars, cleared>>

\* Only in the mutant UnlocksEarly.
Unmark ==
    /\ pc = "Unmark"
    /\ anchor' = [anchor EXCEPT ![edit.old] = Released(Unmarked(@))]
    /\ pc' = "Idle" /\ edit' = NoEdit
    /\ UNCHANGED <<coreVars, pipeVars, lineVars, queueVars, signal, retry, appVars, itemVars>>

Done == finished /\ UNCHANGED vars

SeekPosts == \E plan \in {"Seek", "Held", "Skip", "Refused"} : SeekPost(plan)
FlightDone == \E st \in {"Spliced", "Failed"} : FlightEnds(st)
Commits == \E how \in {"Swap", "Fail"} : Commit(how)
Cancels == \E file \in BOOLEAN : Cancel(file)

RunThread ==
    \/ SettleFailed \/ SettleSpliced \/ DriverHook \/ Take \/ BuildFails \/ Recheck
    \/ Commits \/ Swap \/ Cancels \/ Fail \/ Unmark

Next ==
    \/ QueueNext \/ ClearNext \/ ApplyRebase \/ SeekBegin \/ SeekPosts \/ DirectSeek
    \/ HeldLands \/ HeldSkips
    \/ \E item \in Items : ItemFlush(item) \/ ItemEos(item) \/ TellSpliced(item)
    \/ FlightDone \/ Finish
    \/ RunThread
    \/ Done

Fairness ==
    /\ WF_vars(RunThread)
    /\ WF_vars(SeekPosts)
    /\ WF_vars(ApplyRebase)
    /\ WF_vars(HeldLands \/ HeldSkips)
    /\ WF_vars(FlightDone)
    /\ WF_vars(Finish)
    /\ \A item \in Items :
        WF_vars(ItemFlush(item)) /\ WF_vars(ItemEos(item)) /\ WF_vars(TellSpliced(item))

Spec == Init /\ [][Next]_vars /\ Fairness

\* -------------------- Contract --------------------

Fates == {"Unused", "Waiting", "Live", "Replaced", "Dropped", "Cleared", "Failed"}

TypeOK ==
    /\ seekGen \in 0..MaxSeek
    /\ held \in 0..MaxItem /\ active \in Items
    /\ queued \in 0..MaxItem /\ stashed \in 0..MaxItem /\ commitAnchor \in 0..MaxItem
    /\ fate \in [Items -> Fates]
    /\ running \subseteq Items /\ segments \subseteq Items /\ untold \subseteq Items
    /\ \A i \in Items : anchor[i].st \in {"Playing", "Ended", "Held", "Released"}
    /\ pc \in {"Idle", "Take", "Edit", "Commit", "Swap", "Cancel", "Fail", "Unmark"}

\* An item the app was not told of is queued, stashed or in the edit.
WaitingIsSomewhere ==
    \A i \in Items : fate[i] = "Waiting" => i \in {queued, stashed, edit.new}

StashOnlyInEdit == stashed # None => inEdit

\* An item in the queue behind a stashed one would be waited for by nobody.
IncomingWaitsForStash ==
    (commitAnchor # None /\ stashed # None) =>
        anchor[commitAnchor].hasNext \/ IsEnded(anchor[commitAnchor])

\* The item that plays was not retired, a failed change gives it back.
ActiveNotRetired == ~anchor[active].retired

\* An item another followed is retired, a seek does not start it over.
FollowedIsRetired == \A i \in Items : pending[i] # None => anchor[pending[i]].retired

\* The items played before the last one let go of their end.
FollowedLetGo ==
    finished => \A i \in Items \ {active} : fate[i] = "Live" => anchor[i].st = "Released"

\* An edit goes on to its commit only behind the end of the item before.
GoesOnAtTheEnd ==
    [][(pc = "Edit" /\ pc' = "Commit") => anchor[edit.old].st = "Held"]_vars

\* Whatever is asked, the run comes to its end. A hold nobody lets go of would stop it.
EventuallyOver == <>finished

\* A seek held for an index lands on the item it was asked for or not at all, and starts no item
\* over between the last look and the commit.
SeekHitsItsItem == ~misaimed
SplicesAtTheEnd ==
    [][(pc = "Commit" /\ pc' = "Swap") => anchor[edit.old].st = "Held"]_vars

\* An item clear_next took out of an edit is not queued again and not committed.
ClearedStaysOut == \A i \in Items : cleared[i] => i # queued
ClearedIsNotCommitted == [][(pc = "Edit" /\ pc' = "Commit") => ~cleared[edit.new]]_vars

QueuedIsWaitedFor == (queued # None /\ ~finished) => anchor[active].hasNext

\* The run does not end with an item in the queue the app was not told of.
NothingLeftWaiting == finished => \A i \in Items : fate[i] # "Waiting"

\* The item that plays is on the timeline, also one a failed change gave back.
ActiveOnTimeline == active \in segments

\* Once nothing is on its way, the app and the stampers have the item at the same place.
Settled ==
    /\ call = NoCall /\ rebase = NoRebase /\ held = None
    /\ branchGen[active] = seekGen
BasesAgree == Settled => (ownBase[active] = ownLine[active] /\ ~armed[active])

\* Negative witness (must fail): three items played one behind the other, over a seek and a clear.
WitnessAllPlayed ==
    ~(finished /\ seekGen > 0 /\ \A i \in Items : fate[i] = "Live")

=============================================================================
