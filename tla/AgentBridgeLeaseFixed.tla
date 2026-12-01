------------------------ MODULE AgentBridgeLeaseFixed ------------------------
(* Fixed design for the agent bridge lease (src-tauri/src/agent_bridge.rs).
   1. Ownership is an OS lock (flock on the app lock file, held for the
      core's lifetime) instead of read / remove-by-path / create-new
      (272-310): acquiring is one step, and the OS drops it when the holder
      dies, so no core ever deletes another's lock (285).
   2. The worker always runs while the bridge is on. A core that is not the
      holder is in an explicit Standby state and retries the acquire every
      TICK_RETRY (today tick() returns Disabled forever, 335-337, and
      reconcile never calls start() again, 1362-1368).
   Core state is one enum: Off | Standby | Serving. *)
EXTENDS Naturals

CONSTANTS Cores, MaxLaunches
NONE == "none"

VARIABLES alive, stage, lease, launches
vars == <<alive, stage, lease, launches>>

Init ==
  /\ alive = [c \in Cores |-> FALSE]
  /\ stage = [c \in Cores |-> "off"]
  /\ lease = NONE
  /\ launches = [c \in Cores |-> 0]

Launch(c) ==
  /\ ~alive[c] /\ launches[c] < MaxLaunches
  /\ alive' = [alive EXCEPT ![c] = TRUE]
  /\ stage' = [stage EXCEPT ![c] = "standby"]
  /\ launches' = [launches EXCEPT ![c] = @ + 1]
  /\ UNCHANGED lease

\* flock(LOCK_EX | LOCK_NB) succeeds only when no live process holds it.
Acquire(c) ==
  /\ stage[c] = "standby"
  /\ lease = NONE
  /\ lease' = c
  /\ stage' = [stage EXCEPT ![c] = "serving"]
  /\ UNCHANGED <<alive, launches>>

Quit(c) ==
  /\ alive[c]
  /\ alive' = [alive EXCEPT ![c] = FALSE]
  /\ stage' = [stage EXCEPT ![c] = "off"]
  /\ lease' = IF lease = c THEN NONE ELSE lease
  /\ UNCHANGED launches

\* The kernel releases a dead process's flock.
Crash(c) == Quit(c)

Next == \E c \in Cores : Launch(c) \/ Acquire(c) \/ Quit(c) \/ Crash(c)

Spec == Init /\ [][Next]_vars /\ \A c \in Cores : WF_vars(Acquire(c))

Serving(c) == stage[c] = "serving" /\ lease = c
SomeoneServes == <>[](\E c \in Cores : alive[c]) => <>[](\E c \in Cores : Serving(c))
OneBelievesServing == \A a, b \in Cores : (stage[a] = "serving" /\ stage[b] = "serving") => a = b
ServingHoldsLease == \A c \in Cores : stage[c] = "serving" => lease = c
=============================================================================
