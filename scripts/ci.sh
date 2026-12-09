#!/usr/bin/env bash
set -euo pipefail

# Canonical local verification suite run directly or via `nix run .#ci`.
# Crate list lives in scripts/ci-crates.txt and is shared with flake.nix checks.rust-format.
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

PLAY_SUITE_CRATES=(
  -p profluens-core
  -p profluens-audio
  -p profluens-video
  -p profluens-core-elements
  -p profluens-pipewire
  -p profluens-play
  -p profluens-libav
)

ALL_CI_CRATES=()
while IFS= read -r line || [ -n "$line" ]; do
  line="${line#"${line%%[![:space:]]*}"}"
  [ -z "$line" ] && continue
  case "$line" in \#*) continue ;; esac
  read -r crate dir <<< "$line"
  if [ -z "${crate:-}" ] || [ -z "${dir:-}" ]; then
    echo "Invalid ci-crates.txt line: $line" >&2
    exit 1
  fi
  ALL_CI_CRATES+=(-p "$crate")
done < "$SCRIPT_DIR/ci-crates.txt"

FAILED_STEPS=()
run_step() {
  local label="$1"
  shift
  echo "=== CI step: $label ==="
  if ! "$@"; then
    echo "=== CI step FAILED: $label ===" >&2
    FAILED_STEPS+=("$label")
  fi
}

run_step "rustfmt" cargo fmt --check "${ALL_CI_CRATES[@]}"

# Generate gitignored test fixtures before running suites that require fixtures/out.
run_step "fixtures" cargo xtask fixtures

# Run unit and integration tests via nextest (one process per test) plus doc tests across all CI crates.
run_step "nextest-all" cargo nextest run --hide-progress-bar --no-fail-fast "${ALL_CI_CRATES[@]}"
run_step "doctest-all" cargo test --no-fail-fast --doc "${ALL_CI_CRATES[@]}"

# Feature-gated builds and tests.
run_step "nextest-pipewire-no-default" cargo nextest run --hide-progress-bar --no-fail-fast -p profluens-pipewire --no-default-features
run_step "doctest-pipewire-no-default" cargo test --no-fail-fast --doc -p profluens-pipewire --no-default-features

# Run live PipeWire tests (including the live RT guard and D4-N3 reconnect recovery) against an
# isolated headless PipeWire daemon with a null sink so CI covers live RT callbacks too (R2-6).
run_pipewire_live_tests() {
  (
    set -euo pipefail
    unset PIPEWIRE_REMOTE PIPEWIRE_CORE
    export PIPEWIRE_REMOTE=pipewire-0
    local rt_dir="" pw_pid="" linker_pid=""
    # Keep runtime socket path short so Unix sun_path stays well under 108 bytes.
    rt_dir="$(mktemp -d /tmp/pf-pw-XXXXXX)" || return 1
    cleanup() {
      [ -n "$linker_pid" ] && kill "$linker_pid" 2>/dev/null || true
      [ -n "$pw_pid" ] && kill "$pw_pid" 2>/dev/null || true
      local attempt alive
      for attempt in $(seq 1 50); do
        alive=0
        if [ -n "$linker_pid" ] && kill -0 "$linker_pid" 2>/dev/null; then
          alive=1
        fi
        if [ -n "$pw_pid" ] && kill -0 "$pw_pid" 2>/dev/null; then
          alive=1
        fi
        [ "$alive" -eq 0 ] && break
        sleep 0.1
      done
      if [ -n "$linker_pid" ] && kill -0 "$linker_pid" 2>/dev/null; then
        kill -9 "$linker_pid" 2>/dev/null || true
      fi
      if [ -n "$pw_pid" ] && kill -0 "$pw_pid" 2>/dev/null; then
        kill -9 "$pw_pid" 2>/dev/null || true
      fi
      wait 2>/dev/null || true
      [ -n "$rt_dir" ] && rm -rf "$rt_dir"
    }
    trap cleanup EXIT

    mkdir -p "$rt_dir/cfg/pipewire/pipewire.conf.d" "$rt_dir/cfg/pipewire/client.conf.d" || return 1
    cat > "$rt_dir/cfg/pipewire/pipewire.conf.d/99-ci.conf" <<'EOF' || return 1
context.properties = {
    support.dbus = false
    default.clock.rate = 48000
    default.clock.quantum = 1024
}
context.objects = [
    { factory = adapter
      args = {
          factory.name = support.null-audio-sink
          node.name = ci-null-sink
          node.description = "CI Null Sink"
          media.class = Audio/Sink
          object.linger = true
          audio.channels = 2
          audio.position = [ FL FR ]
          adapter.auto-port-config = {
              mode = dsp
              monitor = false
          }
      }
    }
]
EOF
    cat > "$rt_dir/cfg/pipewire/client.conf.d/99-ci.conf" <<'EOF' || return 1
stream.properties = {
    adapter.auto-port-config = {
        mode = dsp
        monitor = false
    }
}
EOF

    XDG_RUNTIME_DIR="$rt_dir" PIPEWIRE_RUNTIME_DIR="$rt_dir" PIPEWIRE_REMOTE=pipewire-0 \
      XDG_CONFIG_HOME="$rt_dir/cfg" DBUS_SESSION_BUS_ADDRESS="" \
      pipewire </dev/null >"$rt_dir/pw.log" 2>&1 &
    pw_pid=$!

    local ready=0 poll_idx
    for poll_idx in $(seq 1 100); do
      if [ -S "$rt_dir/pipewire-0" ]; then
        ready=1
        break
      fi
      sleep 0.05
    done
    if [ "$ready" -ne 1 ]; then
      echo "Headless PipeWire daemon failed to create socket" >&2
      cat "$rt_dir/pw.log" >&2 || true
      return 1
    fi

    (
      unset PIPEWIRE_CORE
      export XDG_RUNTIME_DIR="$rt_dir" PIPEWIRE_RUNTIME_DIR="$rt_dir" PIPEWIRE_REMOTE=pipewire-0 \
        XDG_CONFIG_HOME="$rt_dir/cfg" DBUS_SESSION_BUS_ADDRESS=""
      while [ -S "$rt_dir/pipewire-0" ]; do
        while read -r port_id port_name; do
          case "$port_name" in
            *:output_FL|*:output_1) pw-link "$port_id" "ci-null-sink:playback_FL" 2>/dev/null || true ;;
            *:output_FR|*:output_2) pw-link "$port_id" "ci-null-sink:playback_FR" 2>/dev/null || true ;;
          esac
        done < <(pw-link -Io 2>/dev/null || true)
        sleep 0.02
      done
    ) </dev/null >/dev/null 2>&1 &
    linker_pid=$!

    local nextest_rc=0
    XDG_RUNTIME_DIR="$rt_dir" PIPEWIRE_RUNTIME_DIR="$rt_dir" PIPEWIRE_REMOTE=pipewire-0 \
      XDG_CONFIG_HOME="$rt_dir/cfg" DBUS_SESSION_BUS_ADDRESS="" PF_REQUIRE_PIPEWIRE=1 \
      cargo nextest run --hide-progress-bar --no-fail-fast -p profluens-pipewire --run-ignored ignored-only || nextest_rc=$?
    if [ "$nextest_rc" -ne 0 ]; then
      echo "PipeWire live tests failed (exit $nextest_rc), dumping daemon log and pw-link snapshot" >&2
      cat "$rt_dir/pw.log" >&2 || true
      XDG_RUNTIME_DIR="$rt_dir" PIPEWIRE_RUNTIME_DIR="$rt_dir" PIPEWIRE_REMOTE=pipewire-0 \
        XDG_CONFIG_HOME="$rt_dir/cfg" DBUS_SESSION_BUS_ADDRESS="" \
        pw-link -l >&2 || true
      return "$nextest_rc"
    fi
  )
}
run_step "nextest-pipewire-live" run_pipewire_live_tests
run_step "nextest-play-video-only" cargo nextest run --hide-progress-bar --no-fail-fast -p profluens-play --no-default-features --features video
run_step "doctest-play-video-only" cargo test --no-fail-fast --doc -p profluens-play --no-default-features --features video
run_step "check-play-no-default" cargo check -p profluens-play --no-default-features
run_step "check-play-pipewire-only" cargo check -p profluens-play --no-default-features --features pipewire

run_step "play-clippy-guards" cargo xtask play-guards
run_step "nextest-xtask" cargo nextest run --hide-progress-bar --no-fail-fast -p xtask

# Strict clippy with warnings denied.
run_step "clippy-play-suite" cargo clippy --no-deps "${PLAY_SUITE_CRATES[@]}" --lib --tests -- -D warnings
run_step "clippy-pipewire-no-default" cargo clippy --no-deps -p profluens-pipewire --no-default-features --lib --tests -- -D warnings
run_step "clippy-play-video-only" cargo clippy --no-deps -p profluens-play --no-default-features --features video --lib --tests -- -D warnings
run_step "clippy-xtask" cargo clippy --no-deps -p xtask --tests -- -D warnings

if [ "${#FAILED_STEPS[@]}" -ne 0 ]; then
  echo "CI failed steps: ${FAILED_STEPS[*]}" >&2
  exit 1
fi
