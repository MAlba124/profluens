#!/usr/bin/env bash
set -euo pipefail

DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
FILTER="${1:-}"
CORES="$(nproc)"
# Checks run side by side, a few workers each. JOBS=1 runs them one by one.
WORKERS=4
JOBS="${JOBS:-$((CORES * 3 / 4 / WORKERS > 0 ? CORES * 3 / 4 / WORKERS : 1))}"
TMP="$DIR/.tmp-check"
rm -rf "$TMP"
mkdir -p "$TMP"
trap 'rm -rf "$TMP"' EXIT
CHECKS=()
PIDS=()
SPECS=0

should_run() {
  [ -z "$FILTER" ] || [[ "$1" == *"$FILTER"* ]]
}

section() {
  SPECS=$((SPECS + 1))
  queue printf '=== %s ===\n' "$1"
}

# Start a check once a slot is free. What it prints is kept and shown in order by `finish`.
queue() {
  local id="${#CHECKS[@]}"
  while [ "$(jobs -rp | wc -l)" -ge "$JOBS" ]; do wait -n || true; done
  CHECKS+=("$*")
  ("$@") >"$TMP/check_$id.out" 2>&1 &
  PIDS+=("$!")
}

finish() {
  local id failed=0
  for id in "${!PIDS[@]}"; do
    if ! wait "${PIDS[$id]}"; then
      failed=$((failed + 1))
      echo "FAILED: ${CHECKS[$id]}" >&2
    fi
    cat "$TMP/check_$id.out"
  done
  [ "$failed" -eq 0 ] || { echo "$failed checks FAILED" >&2; exit 1; }
}

# TLC unpacks its own modules into java.io.tmpdir, which runs side by side must not share.
run_tlc() {
  local cfg="$1"
  local spec="$2"
  local out="$3"
  shift 3
  local run_dir="$TMP/run_$(basename "$out" .log)"
  rm -rf "$run_dir"
  mkdir -p "$run_dir/tmp"
  JAVA_TOOL_OPTIONS="-Djava.io.tmpdir=$run_dir/tmp -Xmx3g -XX:ParallelGCThreads=2" \
    tlc -workers "$WORKERS" "$@" -cleanup -metadir "$run_dir/states" -config "$cfg" "$spec" >"$out" 2>&1
}

check_actions() {
  local log_file="$1"
  shift
  local action
  for action in "$@"; do
    if ! grep -Eq "^<${action} .*: [0-9]+:[1-9][0-9]*$" "$log_file"; then
      echo "FAIL: action $action had zero hits in $log_file" >&2
      grep -E "^<${action} " "$log_file" >&2 || true
      return 1
    fi
  done
}

# Reject parse/config errors as fake kills; require a real model-checking counterexample.
assert_verification_failure() {
  local label="$1"
  local log_file="$2"
  local pattern="$3"
  local reason
  reason="$(tr -d '\r' <"$log_file" | grep -Em1 "$pattern" || true)"
  if [ -z "$reason" ]; then
    echo "FAIL: ${label} did not fail with expected pattern (${pattern}); log:" >&2
    tail -n 30 "$log_file" >&2
    return 1
  fi
  echo "  PASS: ${label} -> ${reason}"
}

check_baseline() {
  local label="$1"
  local cfg="$2"
  local spec="$3"
  shift 3
  local log="$TMP/base_${label}.log"
  local coverage=()
  [ "$#" -eq 0 ] || coverage=(-coverage 1)
  if ! run_tlc "$cfg" "$spec" "$log" "${coverage[@]}"; then
    echo "FAIL: baseline ${label} failed" >&2
    cat "$log" >&2
    exit 1
  fi
  if [ "$#" -gt 0 ]; then
    check_actions "$log" "$@"
  fi
  local summary
  summary="$(tr -d '\r' <"$log" | grep -E "distinct states found" | tail -n 1 || true)"
  echo "  PASS: baseline ${label} (${summary})"
}

check_witness() {
  local label="$1"
  local base_cfg="$2"
  local spec="$3"
  local witness="$4"
  local rel_cfg=".tmp-check/witness_${label}_${witness}.cfg"
  awk -v wit="$witness" '/^INVARIANTS/{print; print "    " wit; next} {print}' "$base_cfg" >"$DIR/$rel_cfg"
  local log="$TMP/witness_${label}_${witness}.log"
  if run_tlc "$rel_cfg" "$spec" "$log"; then
    echo "FAIL: witness ${witness} in ${label} was NOT violated (unreachable state)" >&2
    exit 1
  fi
  assert_verification_failure "witness ${witness}" "$log" "^Error: Invariant ${witness} is violated"
}

check_mutant() {
  local label="$1"
  local base_cfg="$2"
  local spec="$3"
  local mutant="$4"
  local rel_cfg=".tmp-check/mutant_${label}_${mutant}.cfg"
  local log="$TMP/mutant_${label}_${mutant}.log"
  # A name the spec never reads would change nothing.
  grep -q "\"${mutant}\"" "$spec" || { echo "FAIL: ${spec} has no mutant ${mutant}" >&2; exit 1; }
  sed "s/Mutation = \"None\"/Mutation = \"${mutant}\"/" "$base_cfg" >"$DIR/$rel_cfg"
  if run_tlc "$rel_cfg" "$spec" "$log"; then
    echo "FAIL: mutant ${label}/${mutant} SURVIVED TLC" >&2
    exit 1
  fi
  assert_verification_failure "mutant ${mutant}" "$log" \
    "^Error: (Deadlock reached|Temporal properties were violated|(Invariant|Action property) .* is violated)"
}

check_mutants() {
  local mutant
  for mutant in "${@:4}"; do
    queue check_mutant "$1" "$2" "$3" "$mutant"
  done
}

# A bug the Rust still has. The property must fail as the code is and hold with the fixes, so this
# fails once the model gets them, and the property then belongs in the cfg.
check_open_bug() {
  local label="$1"
  local base_cfg="$2"
  local spec="$3"
  local section="$4"
  local property="$5"
  local fixes="$6"
  local rel_cfg=".tmp-check/open_${label}_${property}.cfg"
  local log="$TMP/open_${label}_${property}.log"
  local violated="^Error: (Invariant|Action property) ${property} is violated"
  [ "$section" != PROPERTIES ] || violated="${violated}|^Error: Temporal properties were violated"
  awk -v sec="$section" -v prop="$property" '{print} $0 == sec {print "    " prop}' \
    "$base_cfg" >"$DIR/$rel_cfg"
  if run_tlc "$rel_cfg" "$spec" "$log"; then
    echo "FAIL: ${property} holds, the bug is gone: move it into $(basename "$base_cfg")" >&2
    exit 1
  fi
  assert_verification_failure "OPEN BUG ${property}" "$log" \
    "$violated"
  sed -i "s/Fixed = {}/Fixed = {${fixes}}/" "$DIR/$rel_cfg"
  if ! run_tlc "$rel_cfg" "$spec" "$TMP/fixed_${label}_${property}.log"; then
    echo "FAIL: ${property} does not hold with ${fixes}" >&2
    tail -n 30 "$TMP/fixed_${label}_${property}.log" >&2
    exit 1
  fi
  echo "  PASS: ${property} holds with ${fixes}"
}

check_traces() {
  local label="$1"
  local trace_cfg="$2"
  local trace_spec="$3"
  local bad_trace="$4"
  local good_log="$TMP/trace_good_${label}.log"
  if ! run_tlc "$trace_cfg" "$trace_spec" "$good_log"; then
    echo "FAIL: GoodTrace for ${label} failed" >&2
    cat "$good_log" >&2
    exit 1
  fi
  echo "  PASS: GoodTrace validated"

  local rel_bad=".tmp-check/trace_bad_${label}.cfg"
  local bad_log="$TMP/trace_bad_${label}.log"
  sed "s/Trace <- GoodTrace/Trace <- ${bad_trace}/" "$trace_cfg" >"$DIR/$rel_bad"
  if run_tlc "$rel_bad" "$trace_spec" "$bad_log"; then
    echo "FAIL: ${bad_trace} for ${label} unexpectedly passed trace validation" >&2
    exit 1
  fi
  assert_verification_failure "${bad_trace}" "$bad_log" "^Error: (Deadlock reached|Invariant .* is violated)"
}

if should_run "BranchFlush"; then
section "BranchFlush (scoped flush + Seek + live join + try_finish)"
queue check_baseline "BranchFlush_Max1" "$DIR/BranchFlush.cfg" "$DIR/BranchFlush.tla" \
  EmitSeek EmitBranchFlush ApplyCommands SourceEmit SourceFinish Ingest DrainStep MarkEnded TryFinish
queue check_baseline "BranchFlush_Max2" "$DIR/BranchFlushMax2.cfg" "$DIR/BranchFlush.tla" \
  EmitSeek EmitBranchFlush ApplyCommands SourceFinish Ingest DrainStep MarkEnded TryFinish
queue check_baseline "BranchFlush_Max2Rows" "$DIR/BranchFlushMax2Rows.cfg" "$DIR/BranchFlush.tla"
queue check_baseline "BranchFlush_Join" "$DIR/BranchFlushJoin.cfg" "$DIR/BranchFlush.tla" \
  EmitSeek EmitBranchFlush JoinCommit JoinPost JoinCancel ApplyCommands SourceEmit Ingest TryFinish
queue check_baseline "BranchFlush_JoinMax2" "$DIR/BranchFlushJoinMax2.cfg" "$DIR/BranchFlush.tla"
queue check_witness "BranchFlush" "$DIR/BranchFlush.cfg" "$DIR/BranchFlush.tla" WitnessNotReached
queue check_witness "BranchFlush" "$DIR/BranchFlushJoin.cfg" "$DIR/BranchFlush.tla" WitnessFlushAheadOfSplice
check_mutants "BranchFlush" "$DIR/BranchFlush.cfg" "$DIR/BranchFlush.tla" \
  GroupWideMinGen B3_NoPivotRewind R3_9_ReviveOutOfScope NoHeadDoneRecompute NoOutOfScopeCursorBump \
  SeekKeepsFloors ScopedKeepsFloors ScopedKeepsEnded
check_mutants "BranchFlush" "$DIR/BranchFlushJoin.cfg" "$DIR/BranchFlush.tla" \
  JoinFloorIsGroupGen JoinFloorIgnoresScope JoinKeepsHeadDone
check_mutants "BranchFlush" "$DIR/BranchFlushJoinMax2.cfg" "$DIR/BranchFlush.tla" JoinFloorIgnoresSeek
queue check_traces "BranchFlush" "$DIR/BranchFlushTrace.cfg" "$DIR/BranchFlushTrace.tla" BadTraceGroupWideMinGen
fi

if should_run "TopologySplice"; then
section "TopologySplice (live attach/splice/rollback + Dekker handshake)"
queue check_baseline "TopologySplice" "$DIR/TopologySplice.cfg" "$DIR/TopologySplice.tla" \
  StageChange PostOutbox AdvanceIdle FlyFail FlyMarkSpliced FlyFinishSplice \
  JoinStart JoinPreroll JoinFailBeginPreSplice JoinFailFinishPreSplice JoinFailPostSplice \
  CancelChange AppStop GroupApply GroupEnd RunGroupRetire TryFinish RunOver
queue check_witness "TopologySplice" "$DIR/TopologySplice.cfg" "$DIR/TopologySplice.tla" WitnessCommittedAndFinished
check_mutants "TopologySplice" "$DIR/TopologySplice.cfg" "$DIR/TopologySplice.tla" \
  NoFailRecheckAfterSpliced NoAttachCleanupOnFail FinishIgnoresChanging NoOverButCancel NoPrerollWait
queue check_baseline "TopologySplice_Endless" "$DIR/TopologySpliceEndless.cfg" "$DIR/TopologySplice.tla" JoinPreroll
check_mutants "TopologySplice" "$DIR/TopologySpliceEndless.cfg" "$DIR/TopologySplice.tla" NeverPrerolls
queue check_traces "TopologySplice" "$DIR/TopologySpliceTrace.cfg" "$DIR/TopologySpliceTrace.tla" BadTraceFinishWhileBusy
fi

if should_run "BackpressureWake"; then
section "BackpressureWake (Weave growth + Room Dekker + Station + StallWatch)"
queue check_baseline "BackpressureWake" "$DIR/BackpressureWake.cfg" "$DIR/BackpressureWake.tla" \
  TailSample TailPushOrEnd TailRaiseRoom TailRecheck TailPark TailResume \
  ConsSample ConsPop ConsCheckRoom ConsEndOrPark ConsResume
queue check_witness "BackpressureWake" "$DIR/BackpressureWake.cfg" "$DIR/BackpressureWake.tla" WitnessWeaveGrewAndFinished
check_mutants "BackpressureWake" "$DIR/BackpressureWake.cfg" "$DIR/BackpressureWake.tla" \
  NoWeaveGrowth NoRecheckAfterRoomRaise NoRoomTakeOnPop NoEpochCheckInStall
queue check_traces "BackpressureWake" "$DIR/BackpressureWakeTrace.cfg" "$DIR/BackpressureWakeTrace.tla" BadTraceNoGrowth
fi

if should_run "ReactorOps"; then
section "ReactorOps (OsReactor op lifecycle, cancel-owed, fd close, drop)"
queue check_baseline "ReactorOps_Unordered" "$DIR/ReactorOps.cfg" "$DIR/ReactorOps.tla" \
  SubmitRead PumpStart CancelOp AskOwed KernelLand CloseHandle ReactorDrop
queue check_baseline "ReactorOps_Ordered" "$DIR/ReactorOpsOrdered.cfg" "$DIR/ReactorOps.tla" \
  SubmitRead PumpStart CancelOp AskOwed KernelLand CloseHandle ReactorDrop
queue check_witness "ReactorOps" "$DIR/ReactorOps.cfg" "$DIR/ReactorOps.tla" WitnessCancelOwedAndClose
check_mutants "ReactorOps" "$DIR/ReactorOps.cfg" "$DIR/ReactorOps.tla" \
  CloseReleasesImmediately CancelReturnsBufferEarly DoubleDecActiveOnOwedCancel NoAskOwedRetry \
  RefusedCancelForgotten
queue check_traces "ReactorOps" "$DIR/ReactorOpsTrace.cfg" "$DIR/ReactorOpsTrace.tla" BadTraceEarlyClose
fi

if should_run "ControlLifecycle"; then
section "ControlLifecycle (run entry, early stop, deferred seek, full log)"
queue check_baseline "ControlLifecycle" "$DIR/ControlLifecycle.cfg" "$DIR/ControlLifecycle.tla" \
  EnterRun AppStop AppSeek PublishIndex ResolveHeld AppPause GroupApply GroupEnd TryFinish
queue check_witness "ControlLifecycle" "$DIR/ControlLifecycle.cfg" "$DIR/ControlLifecycle.tla" WitnessDeferredSeekResolvedAndFinished
check_mutants "ControlLifecycle" "$DIR/ControlLifecycle.cfg" "$DIR/ControlLifecycle.tla" \
  NoStopAskedCheck StopKeepsPending DropHeldOnFullLog FinishIgnoresSeekGen SeekAfterFinish
queue check_traces "ControlLifecycle" "$DIR/ControlLifecycleTrace.cfg" "$DIR/ControlLifecycleTrace.tla" BadTraceMissedEarlyStop
fi

if should_run "HandoverDrain"; then
section "HandoverDrain (dead upstream handover after stale drain)"
queue check_baseline "HandoverDrain" "$DIR/HandoverDrain.cfg" "$DIR/HandoverDrain.tla" \
  EmitSeek OldFinishAndClose OldCutClose NewProduceAndEnd NewReviveOnSeek SinkPass SinkWake
queue check_witness "HandoverDrain" "$DIR/HandoverDrain.cfg" "$DIR/HandoverDrain.tla" WitnessSeekAndHandoverEnded
check_mutants "HandoverDrain" "$DIR/HandoverDrain.cfg" "$DIR/HandoverDrain.tla" \
  HandoverBeforeFeed NoProgressOnHandover DeadHandoverTellsNothing
queue check_traces "HandoverDrain" "$DIR/HandoverDrainTrace.cfg" "$DIR/HandoverDrainTrace.tla" BadTraceParkedOnDeadRing
fi

if should_run "FlushHandover"; then
section "FlushHandover (upstream handover, drained or cut, among scoped flushes and seeks)"
queue check_baseline "FlushHandover" "$DIR/FlushHandover.cfg" "$DIR/FlushHandover.tla" \
  EmitSeek EmitAnyFlush Commit Post Fail ProducerApply ProducerRow ProducerEnd PushStaged ProducerExit \
  SinkTop SinkPop SinkRest Finish
queue check_baseline "FlushHandover_Max2" "$DIR/FlushHandoverMax2.cfg" "$DIR/FlushHandover.tla"
queue check_baseline "FlushHandover_Side" "$DIR/FlushHandoverSide.cfg" "$DIR/FlushHandover.tla"
queue check_baseline "FlushHandover_Chain" "$DIR/FlushHandoverChain.cfg" "$DIR/FlushHandover.tla"
queue check_witness "FlushHandover" "$DIR/FlushHandoverMax2.cfg" "$DIR/FlushHandover.tla" WitnessFlushesAroundHandover
queue check_witness "FlushHandover" "$DIR/FlushHandover.cfg" "$DIR/FlushHandover.tla" WitnessStagedAcrossFlush
check_mutants "FlushHandover" "$DIR/FlushHandover.cfg" "$DIR/FlushHandover.tla" \
  QueuedTakesOldFloor QueuedTakesGroupGen GroupWideFloor LevelRestartsAll ReviveSkipsQueued \
  FlushDropsFormats FlushKeepsStaged DrainDoesNotQueue CutTellsNothing EndedHandoverTellsNothing \
  DeadHandoverTellsNothing HandoverBeforeFeed
queue check_open_bug "FlushHandover" "$DIR/FlushHandover.cfg" "$DIR/FlushHandover.tla" \
  INVARIANTS FlushReachesTheLeaving '"LeavingInScope"'
queue check_open_bug "FlushHandover" "$DIR/FlushHandover.cfg" "$DIR/FlushHandover.tla" \
  INVARIANTS LevelsAlwaysAgree '"LeavingInScope"'
queue check_open_bug "FlushHandover" "$DIR/FlushHandoverChain.cfg" "$DIR/FlushHandover.tla" \
  INVARIANTS CutTakesOnlyItsOwn '"CutOwnLink"'
queue check_traces "FlushHandover" "$DIR/FlushHandoverTrace.cfg" "$DIR/FlushHandoverTrace.tla" BadTraceQueuedRowDropped
fi

if should_run "MemoryPoolRegion"; then
section "MemoryPoolRegion (lock-free return stack, close-vs-drain unmap, Starved wake)"
queue check_baseline "MemoryPoolRegion" "$DIR/MemoryPoolRegion.cfg" "$DIR/MemoryPoolRegion.tla" \
  AcqSample AcqTry AcqEnlist AcqPark AcqWake CloseSwapHead CloseDetachState \
  HolderGiveBack HolderWakeWanted HolderDrainNote HolderDrainWake HolderDrainSub
queue check_witness "MemoryPoolRegion" "$DIR/MemoryPoolRegion.cfg" "$DIR/MemoryPoolRegion.tla" WitnessClosedDrainedUnmappedAndWoke
check_mutants "MemoryPoolRegion" "$DIR/MemoryPoolRegion.cfg" "$DIR/MemoryPoolRegion.tla" \
  CloseForgetsFold WrongUnmapCheck NoWantOnRaise NoWakeOnDrain EnlistDoesNotFold
queue check_traces "MemoryPoolRegion" "$DIR/MemoryPoolRegionTrace.cfg" "$DIR/MemoryPoolRegionTrace.tla" BadTracePrematureUnmap
fi

if should_run "SeekRestartRead"; then
section "SeekRestartRead (Restart Handed/Reading/Idle, reread, stage_behind, Room)"
queue check_baseline "SeekRestartRead" "$DIR/SeekRestartRead.cfg" "$DIR/SeekRestartRead.tla" \
  ProdPass ProdWake ConsStep ConsWake FlushReset
queue check_witness "SeekRestartRead" "$DIR/SeekRestartRead.cfg" "$DIR/SeekRestartRead.tla" WitnessCaughtUpWithoutFlush
check_mutants "SeekRestartRead" "$DIR/SeekRestartRead.cfg" "$DIR/SeekRestartRead.tla" \
  NoRestartBypass HeaderClearsRestart PreRestartClearsRestart StageBehindOverwrites NoRoomRaiseOnStaged
queue check_traces "SeekRestartRead" "$DIR/SeekRestartReadTrace.cfg" "$DIR/SeekRestartReadTrace.tla" BadTraceHeaderClearedRestart
fi

if should_run "ReactorLend"; then
section "ReactorLend (provided buffer rings, RecvMany, dry/undry/unlend/disarm)"
queue check_baseline "ReactorLend" "$DIR/ReactorLend.cfg" "$DIR/ReactorLend.tla" \
  SubmitLend SubmitRecvMany StartRecvMany LandRecvMany CancelLend CancelRecvMany AskOwedRecv CloseSocket
queue check_witness "ReactorLend" "$DIR/ReactorLend.cfg" "$DIR/ReactorLend.tla" WitnessLendAndCloseClean
queue check_witness "ReactorLend" "$DIR/ReactorLend.cfg" "$DIR/ReactorLend.tla" WitnessDryCancelOwed
check_mutants "ReactorLend" "$DIR/ReactorLend.cfg" "$DIR/ReactorLend.tla" \
  DryOnTerminalCqe LendOnClosing UnlendWhileGrouped NoUnarmOnWaitingCancel NoUndryOnCancel \
  NoAskOwedRetry RefusedCancelForgotten
queue check_traces "ReactorLend" "$DIR/ReactorLendTrace.cfg" "$DIR/ReactorLendTrace.tla" BadTraceCloseWhileRecvFlying
fi

if should_run "GaplessAnchor"; then
section "GaplessAnchor (packed Phase, multi-branch EOS hold, Seek, retire/revive)"
queue check_baseline "GaplessAnchor" "$DIR/GaplessAnchor.cfg" "$DIR/GaplessAnchor.tla" \
  AppSeek TryMarkHasNext BranchFlush BranchEos PlayerRetire PlayerRevive PlayerReleaseHold
queue check_witness "GaplessAnchor" "$DIR/GaplessAnchor.cfg" "$DIR/GaplessAnchor.tla" WitnessSeekHeldAndReleased
check_mutants "GaplessAnchor" "$DIR/GaplessAnchor.cfg" "$DIR/GaplessAnchor.tla" \
  NoSeekGenCheckOnEos RetireResetsReleased ReviveIgnoresOver NoSignalOnHeld UnderClearsRetired
queue check_traces "GaplessAnchor" "$DIR/GaplessAnchorTrace.cfg" "$DIR/GaplessAnchorTrace.tla" BadTraceStaleEosHeld
fi

if should_run "PlayerSplice"; then
section "PlayerSplice (gapless queue, splice edit, held seek, rebase, rollback)"
queue check_baseline "PlayerSplice" "$DIR/PlayerSplice.cfg" "$DIR/PlayerSplice.tla" \
  QueueNext ClearNext ApplyRebase SeekBegin SeekPost DirectSeek HeldLands HeldSkips ItemFlush ItemEos \
  FlightEnds Finish SettleFailed SettleSpliced TellSpliced DriverHook Take BuildFails Recheck \
  Commit Swap Cancel Fail
queue check_baseline "PlayerSplice_Seeks" "$DIR/PlayerSpliceSeeks.cfg" "$DIR/PlayerSplice.tla"
queue check_witness "PlayerSplice" "$DIR/PlayerSpliceSeeks.cfg" "$DIR/PlayerSplice.tla" WitnessAllPlayed
check_mutants "PlayerSplice" "$DIR/PlayerSplice.cfg" "$DIR/PlayerSplice.tla" \
  NoRevive NoRetireOnSwap NoReleaseOnSplice NoReleaseOnFail BusySignalForgotten StashNotArmed \
  NoRecheck HeldOutlivesEnd HeldOutlivesFailure NotGivenBack ClearUndone ClearedCommits \
  ForcedWhenOver NoRetry UnlocksEarly
check_mutants "PlayerSplice_Seeks" "$DIR/PlayerSpliceSeeks.cfg" "$DIR/PlayerSplice.tla" \
  RebaseAlone TakenArmForgotten
queue check_traces "PlayerSplice" "$DIR/PlayerSpliceTrace.cfg" "$DIR/PlayerSpliceTrace.tla" BadTraceCommitsOverSeek
fi

if should_run "EditSeek"; then
section "EditSeek (seeks planned while a pipeline is edited, held seeks over a change)"
queue check_baseline "EditSeek" "$DIR/EditSeek.cfg" "$DIR/EditSeek.tla" \
  PlanSeek Retry Carry Lands Remove Build Touch Untouch Commit Abandon RevertStep \
  AbandonEnds Splices Fails SettleSpliced SettleFailed FailureEnds
queue check_baseline "EditSeek_Seeks" "$DIR/EditSeekSeeks.cfg" "$DIR/EditSeek.tla"
queue check_witness "EditSeek" "$DIR/EditSeekSeeks.cfg" "$DIR/EditSeek.tla" WitnessHeldOverFailure
check_mutants "EditSeek" "$DIR/EditSeekSeeks.cfg" "$DIR/EditSeek.tla" \
  AsItWas StagedInView RevertInView AllInFlight DropsInFlight CommitAmidSeek MarksAtEdit \
  SharedLinkUnseen HeldForAnyone FailureReadsBooks PutsBackFailed
check_mutants "EditSeek_Ends" "$DIR/EditSeek.cfg" "$DIR/EditSeek.tla" NoLookAtSettle
queue check_traces "EditSeek" "$DIR/EditSeekTrace.cfg" "$DIR/EditSeekTrace.tla" BadTraceSeeksTheEdit
fi

if should_run "FilePoolLanes"; then
section "FilePoolLanes (Slot/Path lane serialization, rescue worker, deferred fds)"
queue check_baseline "FilePoolLanes" "$DIR/FilePoolLanes.cfg" "$DIR/FilePoolLanes.tla" \
  SubmitJob WorkerPick WorkerFinish CancelJob QuiescePool DeferCloseFd
queue check_witness "FilePoolLanes" "$DIR/FilePoolLanes.cfg" "$DIR/FilePoolLanes.tla" WitnessRescueAndDeferredClose
check_mutants "FilePoolLanes" "$DIR/FilePoolLanes.cfg" "$DIR/FilePoolLanes.tla" \
  DetachedUnblocksOverlap DetachedUnblocksSlot CloseFdWhileActive NoRescueWorker
queue check_traces "FilePoolLanes" "$DIR/FilePoolLanesTrace.cfg" "$DIR/FilePoolLanesTrace.tla" BadTraceConcurrentSlot
fi

if should_run "PublishRcu"; then
section "PublishRcu (lock-free hazard-pointer RCU version reuse + Dekker recheck)"
queue check_baseline "PublishRcu" "$DIR/PublishRcu.cfg" "$DIR/PublishRcu.tla" \
  WriterBegin WriterCommit ReaderLoad ReaderCountIn ReaderRecheck ReaderFinish
queue check_witness "PublishRcu" "$DIR/PublishRcu.cfg" "$DIR/PublishRcu.tla" WitnessRetryAndComplete
check_mutants "PublishRcu" "$DIR/PublishRcu.cfg" "$DIR/PublishRcu.tla" \
  NoRecheckCurrentAfterCountIn ReuseCurrentVersion ReuseWithActiveReaders NoReuseAlwaysAlloc
queue check_traces "PublishRcu" "$DIR/PublishRcuTrace.cfg" "$DIR/PublishRcuTrace.tla" BadTraceSkipRecheck
fi

if should_run "PullFeed"; then
section "PullFeed (pull-mode window reordering, short EOF, restart epoch, aside)"
queue check_baseline "PullFeed" "$DIR/PullFeed.cfg" "$DIR/PullFeed.tla" \
  AskWindow SendEndAsks AskAside CompleteAside ServeWindow DrainEarly RestartFeed
queue check_witness "PullFeed" "$DIR/PullFeed.cfg" "$DIR/PullFeed.tla" WitnessRestartAsideAndEof
check_mutants "PullFeed" "$DIR/PullFeed.cfg" "$DIR/PullFeed.tla" \
  NoEpochCheck NoClearEarlyOnShort NoDropPastEnd RestartKeepsOutCount RestartKeepsEarly
queue check_traces "PullFeed" "$DIR/PullFeedTrace.cfg" "$DIR/PullFeedTrace.tla" BadTraceOutOfOrder
fi

if should_run "ReactorPunt"; then
section "ReactorPunt (adaptive RWF_NOWAIT punting + device probe ownership)"
queue check_baseline "ReactorPunt" "$DIR/ReactorPunt.cfg" "$DIR/ReactorPunt.tla" \
  OpenFile CloseFile StartRead LandPuntedRead LandNowaitHit LandNowaitMiss AbortNowaitProbe SlowSubmit
queue check_witness "ReactorPunt" "$DIR/ReactorPunt.cfg" "$DIR/ReactorPunt.tla" WitnessColdBackoffAndWarmRecovery
check_mutants "ReactorPunt" "$DIR/ReactorPunt.cfg" "$DIR/ReactorPunt.tla" \
  AllowsDoubleProbe SiblingMissEndsProbe IdleOwnerKeepsProbe LapsedReadsInline UncheckedReleaseProbe NoReleaseProbeOnClose ReleaseProbeSkipsCold NoWarmingProbeAbort NoSiblingLatchOnSlowSubmit
queue check_traces "ReactorPunt" "$DIR/ReactorPuntTrace.cfg" "$DIR/ReactorPuntTrace.tla" BadTraceLeakedProbe
fi

if should_run "PoolBackpressure"; then
section "PoolBackpressure (one pool, full links, held views, Starved + Room, weave, stall look)"
POOL="$DIR/PoolBackpressure"
queue check_baseline "PoolBackpressure" "$POOL.cfg" "$POOL.tla" \
  Sample PushStaged Pop TakeRoom RestOnRing Route Settle Park Resume GiveBack Wake \
  Demux EndProcess Take Enlist Refused Mux
queue check_baseline "PoolBackpressure_Pulled" "${POOL}Pulled.cfg" "$POOL.tla" AskAhead Serve Take Enlist Refused Mux
queue check_baseline "PoolBackpressure_Bytes" "${POOL}Bytes.cfg" "$POOL.tla" Take Enlist Refused Mux
queue check_baseline "PoolBackpressure_Hold" "${POOL}Hold.cfg" "$POOL.tla" PushStaged Take Enlist Relay Holder
queue check_baseline "PoolBackpressure_Sinks" "${POOL}Sinks.cfg" "$POOL.tla" \
  LookLevel Take Enlist Refused Tell TellRoom SinkA SinkB
queue check_baseline "PoolBackpressure_Level" "${POOL}Level.cfg" "$POOL.tla" LookLevel LookLevelAgain RestOnRing TellRoom
queue check_baseline "PoolBackpressure_Stall" "${POOL}Stall.cfg" "$POOL.tla" RunOut LookStart LookPark LookRest
queue check_baseline "PoolBackpressure_Look" "${POOL}Look.cfg" "$POOL.tla" RunOut LookStart LookPark LookRest
queue check_baseline "PoolBackpressure_Large" "${POOL}Large.cfg" "$POOL.tla" Take Enlist Refused Mux
queue check_baseline "PoolBackpressure_Joined" "${POOL}Joined.cfg" "$POOL.tla" Take Enlist Refused
queue check_witness "PoolBackpressure" "$POOL.cfg" "$POOL.tla" WitnessWaitsForBoth
queue check_witness "PoolBackpressure_Sinks" "${POOL}Sinks.cfg" "$POOL.tla" WitnessGrownAndDone
queue check_witness "PoolBackpressure_Stall" "${POOL}Stall.cfg" "$POOL.tla" WitnessReported
queue check_open_bug "PoolBackpressure_Large" "${POOL}Large.cfg" "$POOL.tla" INVARIANTS NoHang '"HolderHearsWait"'
queue check_open_bug "PoolBackpressure_Joined" "${POOL}Joined.cfg" "$POOL.tla" PROPERTIES HangIsReported '"WeighsBoth"'
check_mutants "PoolBackpressure" "$POOL.cfg" "$POOL.tla" \
  NoLookPastRaise PopTellsNoRoom NoTakePastEnlist NeverEnlists ReturnWakesNobody NeverWeighs AppGrowsCap
check_mutants "PoolBackpressure_Pulled" "${POOL}Pulled.cfg" "$POOL.tla" NoMakeRoom GrowThenRest
check_mutants "PoolBackpressure_Bytes" "${POOL}Bytes.cfg" "$POOL.tla" WeighsViews
check_mutants "PoolBackpressure_Hold" "${POOL}Hold.cfg" "$POOL.tla" KeepsOneMore
check_mutants "PoolBackpressure_Sinks" "${POOL}Sinks.cfg" "$POOL.tla" NoGrowBehind NoMeasure
check_mutants "PoolBackpressure_Look" "${POOL}Look.cfg" "$POOL.tla" LookOnce
queue check_traces "PoolBackpressure" "${POOL}Trace.cfg" "${POOL}Trace.tla" BadTraceParksPastWake
fi

[ "$SPECS" -gt 0 ] || { echo "FAIL: no spec matches ${FILTER}" >&2; exit 1; }
finish
echo "=== ${SPECS} TLA+ SPECS PASSED ==="
