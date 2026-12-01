--------------------------- MODULE AgentBridgeLease ---------------------------
(* The agent bridge's app lease, shared by every Sona core of one user: the
   lease file lives in $TMPDIR/sona-agent-<uid> (src-tauri/src/agent_hook_wire.rs:807-819),
   not per bundle, and a portable core on macOS skips the single-instance
   plugin (src-tauri/src/lib.rs:1059-1061). So an installed Sona and a
   portable/dev build from a worktree run two cores against one lease.
   Paths below are src-tauri/src/agent_bridge.rs unless noted.
   Lease expiry is folded into "publisher alive": start() treats a lease as
   blocking only while valid AND its pid is alive (272-284); a live publisher
   keeps it valid by heartbeat (330-355). *)
EXTENDS Naturals

CONSTANTS Cores, MaxLaunches
NONE == "none"

VARIABLES
  alive,     \* core process running
  stage,     \* "off" | "read" | "remove" | "create" | "serving" | "refused" | "dark"
  lease,     \* app lock file holder, or NONE
  launches

vars == <<alive, stage, lease, launches>>

Init ==
  /\ alive = [c \in Cores |-> FALSE]
  /\ stage = [c \in Cores |-> "off"]
  /\ lease = NONE
  /\ launches = [c \in Cores |-> 0]

\* Core launch runs AgentBridgeManager::reconcile once (lib.rs:735-741).
Launch(c) ==
  /\ ~alive[c] /\ launches[c] < MaxLaunches
  /\ alive' = [alive EXCEPT ![c] = TRUE]
  /\ stage' = [stage EXCEPT ![c] = "read"]
  /\ launches' = [launches EXCEPT ![c] = @ + 1]
  /\ UNCHANGED lease

\* start(): read the lease; a valid lease of another live publisher refuses
\* with AppLockHeld (272-284). reconcile returns Err and spawns no worker
\* (1369-1372); nothing calls start again until a settings change.
Read(c) ==
  /\ stage[c] = "read"
  /\ IF lease # NONE /\ lease # c /\ alive[lease]
       THEN stage' = [stage EXCEPT ![c] = "refused"]
       ELSE stage' = [stage EXCEPT ![c] = "remove"]
  /\ UNCHANGED <<alive, lease, launches>>

\* remove_private_file(app_lock_path) by path, unconditionally (285).
Remove(c) ==
  /\ stage[c] = "remove"
  /\ lease' = NONE
  /\ stage' = [stage EXCEPT ![c] = "create"]
  /\ UNCHANGED <<alive, launches>>

\* atomic_write_json(..., CreateNew) (289-310).
Create(c) ==
  /\ stage[c] = "create"
  /\ IF lease = NONE
       THEN /\ lease' = c
            /\ stage' = [stage EXCEPT ![c] = "serving"]
       ELSE /\ stage' = [stage EXCEPT ![c] = "refused"]
            /\ UNCHANGED lease
  /\ UNCHANGED <<alive, launches>>

\* Worker tick: a lease that is not ours turns the core dark (342-346); the
\* worker keeps looping at TICK_RETRY but tick() returns Disabled forever
\* (335-337, 1404-1407), never calling start() again.
Tick(c) ==
  /\ stage[c] = "serving"
  /\ lease # c
  /\ stage' = [stage EXCEPT ![c] = "dark"]
  /\ UNCHANGED <<alive, lease, launches>>

\* Clean quit: stop() removes the lease only when it is ours (317-328).
Quit(c) ==
  /\ alive[c]
  /\ alive' = [alive EXCEPT ![c] = FALSE]
  /\ stage' = [stage EXCEPT ![c] = "off"]
  /\ lease' = IF lease = c THEN NONE ELSE lease
  /\ UNCHANGED launches

\* Crash or force quit: the lease file stays behind.
Crash(c) ==
  /\ alive[c]
  /\ alive' = [alive EXCEPT ![c] = FALSE]
  /\ stage' = [stage EXCEPT ![c] = "off"]
  /\ UNCHANGED <<lease, launches>>

Next == \E c \in Cores :
  Launch(c) \/ Read(c) \/ Remove(c) \/ Create(c) \/ Tick(c) \/ Quit(c) \/ Crash(c)

Fair == \A c \in Cores : WF_vars(Read(c)) /\ WF_vars(Remove(c)) /\ WF_vars(Create(c)) /\ WF_vars(Tick(c))
Spec == Init /\ [][Next]_vars /\ Fair

Serving(c) == stage[c] = "serving" /\ lease = c

\* Hooks are answered whenever some core with the bridge on is running.
SomeoneServes == <>[](\E c \in Cores : alive[c]) => <>[](\E c \in Cores : Serving(c))

\* At most one core runs a worker that believes it publishes the lease.
\* (Transient by design: the loser's next tick goes dark.)
OneBelievesServing == \A a, b \in Cores : (stage[a] = "serving" /\ stage[b] = "serving") => a = b
=============================================================================
