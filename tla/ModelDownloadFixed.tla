------------------------- MODULE ModelDownloadFixed -------------------------
(* Fixed design: one registry entry per model id, an enum with payload,
   owned by ModelManager:  Idle | Running(task) | Cancelling(task).
   - Start is refused (or answered "Cancelling...") unless the entry is Idle;
     the row's state comes from the entry, not a separate is_downloading flag.
   - Cancel moves Running(t) to Cancelling(t); it never clears the entry.
   - Only the task named in the entry may clear it (cleanup compares its own
     token / generation before removing), so a late unwind cannot remove a
     newer download's token.
   Maps onto the same code as ModelDownload.tla: Start = model.rs:2421-2435,
   Cancel = model.rs:3128-3160, Unwind = model.rs:893-905, Finish =
   model.rs:2661-2663. *)
EXTENDS Naturals, FiniteSets

CONSTANTS Tasks
NONE == 0

VARIABLES pc, entry, owner
\* entry: "idle" | "running" | "cancelling"; owner: task named by the entry

vars == <<pc, entry, owner>>

Init ==
  /\ pc = [t \in Tasks |-> "idle"]
  /\ entry = "idle"
  /\ owner = NONE

Start(t) ==
  /\ pc[t] = "idle"
  /\ entry = "idle"
  /\ pc' = [pc EXCEPT ![t] = "running"]
  /\ entry' = "running"
  /\ owner' = t

Cancel ==
  /\ entry = "running"
  /\ entry' = "cancelling"
  /\ UNCHANGED <<pc, owner>>

Unwind(t) ==
  /\ pc[t] = "running"
  /\ owner = t
  /\ entry = "cancelling"
  /\ pc' = [pc EXCEPT ![t] = "done"]
  /\ entry' = "idle"
  /\ owner' = NONE

Finish(t) ==
  /\ pc[t] = "running"
  /\ owner = t
  /\ entry = "running"
  /\ pc' = [pc EXCEPT ![t] = "done"]
  /\ entry' = "idle"
  /\ owner' = NONE

Next == \/ \E t \in Tasks : Start(t) \/ Unwind(t) \/ Finish(t)
        \/ Cancel

Spec == Init /\ [][Next]_vars /\ \A t \in Tasks : WF_vars(Unwind(t)) /\ WF_vars(Finish(t))

Live(t) == pc[t] = "running" /\ entry = "running" /\ owner = t

CancelReachesLive == \A t \in Tasks : (pc[t] = "running" /\ entry = "running") => owner = t
RowShowsLive == (\E t \in Tasks : pc[t] = "running") => entry # "idle"
OneWriter == Cardinality({t \in Tasks : pc[t] = "running"}) <= 1
\* Every started download ends.
Ends == \A t \in Tasks : pc[t] = "running" ~> pc[t] = "done"
=============================================================================
