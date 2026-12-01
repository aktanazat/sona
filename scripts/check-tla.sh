#!/bin/bash
# Model-checks every spec in tla/. A *Fixed spec models the shipped design and
# must hold over its whole state space; the others model the design before the
# fix and must still yield their counterexample, or they no longer show the bug.
# Needs Java and tla2tools.jar (TLA2TOOLS, default ~/.local/share/tla).
set -euo pipefail

root="$(git -C "$(dirname "$0")" rev-parse --show-toplevel)"
cd "$root/tla"
jar="${TLA2TOOLS:-$HOME/.local/share/tla/tla2tools.jar}"
java="${JAVA:-java}"
states="$(mktemp -d)"
trap 'rm -rf "$states"' EXIT

expect() {
  local config="$1" spec="$2" wanted="$3" output
  output="$("$java" -XX:+UseParallelGC -cp "$jar" tlc2.TLC -workers 2 \
    -metadir "$states/$config" -config "$config.cfg" "$spec.tla" 2>&1)" || true
  if grep -qF "$wanted" <<<"$output"; then
    echo "ok   $config: $wanted"
  else
    echo "FAIL $config: wanted \"$wanted\"" >&2
    grep -E "^Error|violated|distinct states" <<<"$output" >&2 || true
    exit 1
  fi
}

holds="Model checking completed. No error has been found"
expect AgentBridgeLeaseFixed AgentBridgeLeaseFixed "$holds"
expect ModelDownloadFixed ModelDownloadFixed "$holds"
expect OutboxDrainRaceFixed OutboxDrainRaceFixed "$holds"
expect UploadExpiryFixed UploadExpiryFixed "$holds"

expect AgentBridgeLease AgentBridgeLease "Temporal properties were violated"
expect AgentBridgeLeaseTwoServe AgentBridgeLease "Invariant OneBelievesServing is violated"
expect ModelDownload ModelDownload "Invariant CancelReachesLive is violated"
expect ModelDownloadRow ModelDownload "Invariant RowShowsLive is violated"
expect ModelDownloadWriters ModelDownload "Invariant OneWriter is violated"
expect OutboxDrainRace OutboxDrainRace "Invariant NoSelfInflictedPark is violated"
expect OutboxDrainRaceStuck OutboxDrainRace "Invariant NeverStuck is violated"
expect UploadExpiry UploadExpiry "Temporal properties were violated"
