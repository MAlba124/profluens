------------------------------ MODULE EditSeek ------------------------------
\* Protocol model of seeks planned while a live pipeline is edited: the edit steps, commit, abandon
\* and settle of the run thread, the change that splices or fails in the groups, seeks of the app
\* and the look at a held seek from any group's pass (core/src/pipeline.rs, core/src/command.rs,
\* core/src/seeker.rs, core/src/counters.rs, core/src/sched.rs).
\* A chain is a source, its demuxer and what they feed. It says its index is coming as it is built.
\* Left out: skips, the full log and the end of a run (ControlLifecycle), the steps of a splice
\* (TopologySplice), when each group applies a seek, an index published again between a commit and
\* its splice, sources addressed by time, and edits that link what a change that fails had made,
\* which their commit refuses.

EXTENDS Integers, FiniteSets

CONSTANTS
    MaxChain,   \* Chains 1..MaxChain, some run from the start
    MaxEdit,    \* Edit steps
    MaxSeek,    \* Seeks the app asks for
    Mutation

Chains == 1..MaxChain
Start == 0      \* A source restarted at its start, or told nothing

VARIABLES
    \* Pipeline, on the run thread
    books,      \* Chains linked in its tables
    rows,       \* Chains with rows in its tables
    base,       \* Chains of the last commit
    before,     \* Chains from before the change in flight, {} without one
    gone, made, touched,    \* The edit so far: chains taken out, built, and with a branch changed
    undo,       \* The revert going on
    nextChain, edits,
    \* The published View
    view,
    \* Counters of each chain, which no view holds back
    index,      \* Chains with their index published
    relinked,   \* Planning waits until the demuxer saw its links change
    unseen,     \* Ghost: chains with a committed branch their demuxer has not seen
    \* The change in flight and the groups
    flight,
    runs,       \* Chains with groups that are told of seeks
    told,       \* Whose index the byte is from that each source was sent to
    \* Control
    held,       \* The sources a held seek is held for, {} for none
    call,       \* A planner between its plan and the log, under the pending lock
    look,       \* A pass will look at the held seek
    seeks,
    outlived    \* Ghost: the change that took the sources of the held seek out has failed

bookVars == <<books, rows, base, before, gone, made, touched, undo, nextChain, edits>>
counterVars == <<index, relinked, unseen>>
groupVars == <<flight, runs, told>>
seekVars == <<held, call, look, seeks, outlived>>
vars == <<bookVars, view, counterVars, groupVars, seekVars>>

NoUndo == [why |-> "None", drop |-> {}, put |-> {}]
NoCall == [who |-> "None", kind |-> "None", seen |-> [edges |-> {}, before |-> {}, rows |-> {}]]

\* The code before the fix is AsItWas, each of its faults is a mutant of its own too.
Was(fault) == Mutation \in {fault, "AsItWas"}

Init ==
    /\ books \in {{1}, {1, 2}}
    /\ rows = books /\ base = books /\ before = {}
    /\ gone = {} /\ made = {} /\ touched = {} /\ undo = NoUndo
    /\ nextChain = Cardinality(books) + 1 /\ edits = 0
    /\ view = [edges |-> books, before |-> {}, rows |-> books]
    /\ index = {} /\ relinked = {} /\ unseen = {}
    /\ flight = "None" /\ runs = books /\ told = [chain \in Chains |-> Start]
    /\ held = {} /\ call = NoCall /\ look = FALSE /\ seeks = 0
    /\ outlived = FALSE

\* -------------------- Planner (seeker.rs) --------------------

\* A path without an index is no path, one that waits for its index holds the seek.
KindOn(edges, live, waits) ==
    IF edges \cap live = {} THEN "Unseekable"
    ELSE IF \E chain \in edges \cap live : chain \notin index \/ chain \in waits THEN "Held"
    ELSE "Seek"

\* One source is sent to its byte through the slot of every element. What the change in flight
\* takes out is spared of it. Several are told by name, and the others restart at their start.
SentTo(seen, chain) ==
    IF Cardinality(seen.edges) = 1 THEN
        IF chain \in seen.before \ seen.edges /\ ~Was("AllInFlight") THEN Start
        ELSE CHOOSE source \in seen.edges : TRUE
    ELSE IF chain \in seen.edges THEN chain ELSE Start

\* -------------------- App and passes (command.rs) --------------------

\* seek_at up to the plan, the pending lock is held until Carry.
PlanSeek ==
    /\ call = NoCall
    /\ seeks < MaxSeek
    /\ seeks' = seeks + 1
    /\ call' = [who |-> "App", kind |-> KindOn(view.edges, view.rows, relinked), seen |-> view]
    /\ UNCHANGED <<bookVars, view, counterVars, groupVars, held, look, outlived>>

\* resolve_pending up to the plan. Any pass may run it, one that is due does.
Retry ==
    /\ call = NoCall
    /\ held # {}
    /\ LET kind ==
               IF held \cap view.edges # {} \/ Mutation = "HeldForAnyone"
               THEN KindOn(view.edges, view.rows, relinked)
               ELSE IF held \cap view.before # {} /\ ~Was("DropsInFlight") THEN "Keep"
               ELSE "Drop"
       IN call' = [who |-> "Pass", kind |-> kind, seen |-> view]
    /\ look' = FALSE
    /\ UNCHANGED <<bookVars, view, counterVars, groupVars, held, seeks, outlived>>

\* The seek is in the log, held or dropped, and the lock is let go of.
Carry ==
    /\ call # NoCall
    /\ call' = NoCall
    /\ held' = IF call.kind = "Held" /\ call.who = "App" THEN call.seen.edges \cap call.seen.rows
               ELSE IF call.kind \in {"Held", "Keep"} THEN held
               ELSE {}
    /\ IF call.kind = "Seek" THEN
           /\ told' = [chain \in Chains |->
                  IF chain \in runs THEN SentTo(call.seen, chain) ELSE told[chain]]
           /\ look' = TRUE
       ELSE UNCHANGED <<told, look>>
    /\ outlived' = (outlived /\ call.who = "Pass" /\ held' # {})
    /\ UNCHANGED <<bookVars, view, counterVars, flight, runs, seeks>>

\* publish_index, of a chain that runs or of one that is only built.
Lands(chain) ==
    /\ chain \in rows
    /\ chain \notin index
    /\ index' = index \cup {chain}
    /\ look' = TRUE
    /\ UNCHANGED <<bookVars, view, relinked, unseen, groupVars, held, call, seeks, outlived>>

\* -------------------- Edit (pipeline.rs) --------------------

RunThreadFree == undo = NoUndo
\* between_seeks, no planner is between its plan and the log.
NoPlanner == call = NoCall \/ Was("CommitAmidSeek")
MayEdit == RunThreadFree /\ edits < MaxEdit

\* What an edit step leaves in the view. Rows are published at once, links with the commit.
Staged(links, live) ==
    view' = [view EXCEPT !.edges = IF Was("StagedInView") THEN links ELSE @, !.rows = live]

\* remove, a chain of this edit is forgotten at once and one that runs once it left.
Remove(chain) ==
    /\ MayEdit
    /\ chain \in books
    /\ edits' = edits + 1
    /\ books' = books \ {chain}
    /\ made' = made \ {chain}
    /\ gone' = IF chain \in made THEN gone ELSE gone \cup {chain}
    /\ touched' = touched \ {chain}
    /\ rows' = IF chain \in made THEN rows \ {chain} ELSE rows
    /\ Staged(books', rows')
    /\ UNCHANGED <<base, before, undo, nextChain, counterVars, groupVars, seekVars>>

\* add, link and preroll.
Build ==
    /\ MayEdit
    /\ nextChain <= MaxChain
    /\ edits' = edits + 1
    /\ nextChain' = nextChain + 1
    /\ books' = books \cup {nextChain}
    /\ made' = made \cup {nextChain}
    /\ rows' = rows \cup {nextChain}
    /\ Staged(books', rows')
    /\ UNCHANGED <<base, before, gone, touched, undo, counterVars, groupVars, seekVars>>

\* link or unlink of a branch at the demuxer of a chain that stays.
Touch(chain) ==
    /\ MayEdit
    /\ chain \in (books \cap base) \ touched
    /\ edits' = edits + 1
    /\ touched' = touched \cup {chain}
    /\ relinked' = IF Was("MarksAtEdit") /\ chain \in index THEN relinked \cup {chain} ELSE relinked
    /\ UNCHANGED <<books, rows, base, before, gone, made, undo, nextChain, view, index, unseen,
                   groupVars, seekVars>>

\* The branch is taken back in the same edit, its demuxer will see nothing.
Untouch(chain) ==
    /\ MayEdit
    /\ chain \in touched
    /\ edits' = edits + 1
    /\ touched' = touched \ {chain}
    /\ UNCHANGED <<books, rows, base, before, gone, made, undo, nextChain, view, counterVars,
                   groupVars, seekVars>>

Edited == gone \cup made \cup touched # {}

\* plan, the links and the groups that join are in one step for every planner.
Commit ==
    /\ RunThreadFree /\ NoPlanner
    /\ flight = "None"
    /\ Edited
    /\ LET waits == touched \cap index
       IN relinked' = relinked \cup waits /\ unseen' = unseen \cup waits
    /\ base' = books /\ before' = base
    /\ view' = [edges |-> books, before |-> base, rows |-> rows]
    /\ gone' = {} /\ made' = {} /\ touched' = {}
    /\ flight' = "Flying"
    /\ runs' = runs \cup made
    /\ told' = [chain \in Chains |-> IF chain \in made THEN Start ELSE told[chain]]
    /\ UNCHANGED <<books, rows, undo, nextChain, edits, index, seekVars>>

\* abandon, also what a refused commit does.
Abandon ==
    /\ RunThreadFree
    /\ Edited
    /\ undo' = [why |-> "Edit", drop |-> made, put |-> gone]
    /\ UNCHANGED <<books, rows, base, before, gone, made, touched, nextChain, edits, view,
                   counterVars, groupVars, seekVars>>

\* One step of revert, the newest first. What is forgotten was published with the links as they
\* were by then.
Halfway(links, live) ==
    view' = IF Was("RevertInView") THEN [view EXCEPT !.edges = links, !.rows = live] ELSE view

RevertStep ==
    /\ undo # NoUndo
    /\ \/ \E chain \in undo.drop :
              /\ undo' = [undo EXCEPT !.drop = @ \ {chain}]
              /\ books' = books \ {chain} /\ rows' = rows \ {chain}
       \/ /\ undo.drop = {}
          /\ \E chain \in undo.put :
              /\ undo' = [undo EXCEPT !.put = @ \ {chain}]
              /\ books' = books \cup {chain}
          /\ UNCHANGED rows
    /\ Halfway(books', rows')
    /\ UNCHANGED <<base, before, gone, made, touched, nextChain, edits, counterVars, groupVars,
                   seekVars>>

AbandonEnds ==
    /\ undo.why = "Edit" /\ undo.drop = {} /\ undo.put = {}
    /\ undo' = NoUndo
    /\ gone' = {} /\ made' = {} /\ touched' = {}
    /\ relinked' = IF Was("MarksAtEdit") THEN relinked \ (touched \ unseen) ELSE relinked
    /\ view' = [view EXCEPT !.edges = base, !.rows = rows]
    /\ UNCHANGED <<books, rows, base, before, nextChain, edits, index, unseen, groupVars, seekVars>>

\* -------------------- Change in flight --------------------

\* The groups apply the splice, the demuxers see their links and the chains taken out leave.
Splices ==
    /\ flight = "Flying"
    /\ flight' = "Spliced"
    /\ runs' = base
    /\ relinked' = IF Was("SharedLinkUnseen") THEN relinked ELSE relinked \ unseen
    /\ unseen' = {}
    /\ look' = TRUE
    /\ UNCHANGED <<bookVars, view, index, told, held, call, seeks, outlived>>

\* A group that joins failed or the change was cancelled, its groups are cut.
Fails ==
    /\ flight = "Flying"
    /\ flight' = "Failed"
    /\ runs' = before
    /\ look' = TRUE
    /\ UNCHANGED <<bookVars, view, counterVars, told, held, call, seeks, outlived>>

\* settle_change of a change that spliced.
SettleSpliced ==
    /\ RunThreadFree /\ NoPlanner
    /\ flight = "Spliced"
    /\ flight' = "None"
    /\ before' = {}
    /\ rows' = rows \ (before \ base)
    /\ view' = [view EXCEPT !.before = {}, !.rows = rows']
    /\ look' = (look \/ ~Was("NoLookAtSettle"))
    /\ UNCHANGED <<books, base, gone, made, touched, undo, nextChain, edits, counterVars, runs, told,
                   held, call, seeks, outlived>>

SettleFailed ==
    /\ RunThreadFree
    /\ flight = "Failed"
    /\ undo' = [why |-> "Change", drop |-> base \ before, put |-> before \ base]
    /\ UNCHANGED <<books, rows, base, before, gone, made, touched, nextChain, edits, view,
                   counterVars, groupVars, seekVars>>

\* An edit since the commit stays an edit, without what it did to a chain the change made.
FailureEnds ==
    /\ NoPlanner
    /\ undo.why = "Change" /\ undo.drop = {} /\ undo.put = {}
    /\ undo' = NoUndo
    /\ flight' = "None"
    /\ base' = before /\ before' = {}
    /\ gone' = IF Mutation = "PutsBackFailed" THEN gone ELSE gone \cap before
    /\ touched' = touched \cap before
    /\ relinked' = relinked \ unseen /\ unseen' = {}
    /\ view' = [edges |-> IF Was("StagedInView") \/ Mutation = "FailureReadsBooks" THEN books
                          ELSE before,
                before |-> {}, rows |-> rows]
    /\ look' = TRUE
    /\ outlived' = (held # {} /\ held \cap base = {})
    /\ UNCHANGED <<books, rows, made, nextChain, edits, index, runs, told, held, call, seeks>>

\* Nothing is on its way.
Rest ==
    /\ call = NoCall /\ undo = NoUndo /\ flight = "None" /\ ~(held # {} /\ look)
    /\ UNCHANGED vars

Changing == Splices \/ Fails
Reverting == RevertStep \/ AbandonEnds \/ FailureEnds
Settling == SettleSpliced \/ SettleFailed

Next ==
    \/ PlanSeek \/ Retry \/ Carry
    \/ \E chain \in Chains : Lands(chain) \/ Remove(chain) \/ Touch(chain) \/ Untouch(chain)
    \/ Build \/ Commit \/ Abandon
    \/ RevertStep \/ AbandonEnds \/ FailureEnds
    \/ Splices \/ Fails \/ SettleSpliced \/ SettleFailed
    \/ Rest

\* The run thread gets the pending lock however often passes take it.
Fairness ==
    /\ WF_vars(Carry)
    /\ WF_vars(look /\ Retry)
    /\ WF_vars(Changing) /\ SF_vars(Reverting) /\ SF_vars(Settling)
    /\ \A chain \in Chains : WF_vars(Lands(chain))

Spec == Init /\ [][Next]_vars /\ Fairness

\* -------------------- Contract --------------------

TypeOK ==
    /\ books \subseteq rows /\ rows \subseteq Chains /\ base \subseteq Chains
    /\ before \subseteq Chains /\ held \subseteq Chains /\ runs \subseteq Chains
    /\ flight \in {"None", "Flying", "Spliced", "Failed"}
    /\ call.kind \in {"None", "Seek", "Held", "Unseekable", "Keep", "Drop"}
    /\ told \in [Chains -> Chains \cup {Start}]

\* The revert gives back the chains of the last commit.
BooksAgree == undo = NoUndo => books = (base \ gone) \cup made

\* No source reads its file at a byte another file's index gave.
ReadsItsOwnBytes == \A chain \in runs : told[chain] \in {chain, Start}

\* What an edit staged changes no answer. Behind a commit a seek is for what was committed, and a
\* demuxer that has not seen its new links holds it.
WantsNow == KindOn(base, Chains, unseen)
AnswersAsCommitted ==
    [][(call = NoCall /\ call'.who = "App") => call'.kind = WantsNow]_vars

\* A seek in the log reaches every chain of the graph it is for.
SeekLands ==
    [][(call.kind = "Seek" /\ call' = NoCall) => \A chain \in base \cap runs : told'[chain] = chain]_vars

\* A held seek goes into the log, makes place for a newer one, or goes with the last of its
\* sources. One the change in flight takes out may be back.
HeldStays ==
    [][(held # {} /\ held' = {}) =>
        call.who = "App" \/ call.kind = "Seek" \/ held \cap (base \cup before) = {}]_vars

\* It is not sent to what took the place of its sources.
HeldLandsAtHome ==
    [][(call.who = "Pass" /\ call.kind = "Seek" /\ call' = NoCall) => held \cap base # {}]_vars

\* And it is not held for ever.
HeldEnds == (held # {}) ~> (held = {})

\* Negative witness (must fail): a seek held for a source is sent to it behind a change that took it
\* out and failed.
WitnessHeldOverFailure == ~(outlived /\ call.who = "Pass" /\ call.kind = "Seek")

=============================================================================
