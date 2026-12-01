---------------------------- MODULE ModelDownload ----------------------------
(* One model id's download registry in ModelManager, as shipped.
   Paths relative to src-tauri/src/managers/model.rs unless noted.
   Registry state: cancel_flags[model_id] (one token per id, last writer wins)
   and ModelInfo.is_downloading, which the Swift row reads to choose between
   the Download button and the Cancel button (macos/Sona/Models.swift:56). *)
EXTENDS Naturals, FiniteSets

CONSTANTS Tasks          \* download_model invocations, e.g. {1,2}
NONE == 0

VARIABLES
  pc,          \* per task: "idle" | "running" | "done"
  cancelled,   \* per task: its CancellationToken was cancelled
  flag,        \* cancel_flags[id]: the task whose token is stored, or NONE
  downloading  \* ModelInfo.is_downloading

vars == <<pc, cancelled, flag, downloading>>

Init ==
  /\ pc = [t \in Tasks |-> "idle"]
  /\ cancelled = [t \in Tasks |-> FALSE]
  /\ flag = NONE
  /\ downloading = FALSE

\* User presses Download. The row offers it only while is_downloading is false
\* (Models.swift:56-64, ModelsScreen.swift:136). The core has no single-flight:
\* download_hf_model marks downloading and inserts its token unconditionally
\* (model.rs:2421-2435; URL path model.rs:2762-2775).
Start(t) ==
  /\ pc[t] = "idle"
  /\ ~downloading
  /\ pc' = [pc EXCEPT ![t] = "running"]
  /\ downloading' = TRUE
  /\ flag' = t
  /\ UNCHANGED cancelled

\* User presses Cancel (ModelsScreen.swift:110,135 -> cancel_download,
\* model.rs:3128-3160): cancels whatever token is stored, clears
\* is_downloading at once, and emits model-download-cancelled.
Cancel ==
  /\ \E t \in Tasks : pc[t] = "running"          \* a Cancel button is shown
  /\ cancelled' = IF flag = NONE THEN cancelled
                  ELSE [cancelled EXCEPT ![flag] = TRUE]
  /\ downloading' = FALSE
  /\ UNCHANGED <<pc, flag>>

\* A cancelled task unwinds (HF: up to 5 s grace, model.rs:2524-2532, then
\* returns Ok at 2537-2545; URL: download.rs:330-333 then model.rs:2799-2804).
\* DownloadCleanup::drop clears is_downloading and removes cancel_flags[id]
\* by key, whoever's token it is (model.rs:893-905).
Unwind(t) ==
  /\ pc[t] = "running"
  /\ cancelled[t]
  /\ pc' = [pc EXCEPT ![t] = "done"]
  /\ downloading' = FALSE
  /\ flag' = NONE
  /\ UNCHANGED cancelled

\* An uncancelled task completes: update_download_status and remove by key
\* (model.rs:2661-2663; URL path 2903-2912).
Finish(t) ==
  /\ pc[t] = "running"
  /\ ~cancelled[t]
  /\ pc' = [pc EXCEPT ![t] = "done"]
  /\ downloading' = FALSE
  /\ flag' = NONE
  /\ UNCHANGED cancelled

Next ==
  \/ \E t \in Tasks : Start(t) \/ Unwind(t) \/ Finish(t)
  \/ Cancel

Spec == Init /\ [][Next]_vars /\ \A t \in Tasks : WF_vars(Unwind(t)) /\ WF_vars(Finish(t))

Live(t) == pc[t] = "running" /\ ~cancelled[t]

\* A live download can be cancelled: its own token is the stored one.
CancelReachesLive == \A t \in Tasks : Live(t) => flag = t

\* The row shows a running download as downloading.
RowShowsLive == (\E t \in Tasks : Live(t)) => downloading

\* At most one task writes the model's partial file at a time.
OneWriter == Cardinality({t \in Tasks : pc[t] = "running"}) <= 1

TypeOK ==
  /\ pc \in [Tasks -> {"idle", "running", "done"}]
  /\ cancelled \in [Tasks -> BOOLEAN]
  /\ flag \in Tasks \cup {NONE}
  /\ downloading \in BOOLEAN
=============================================================================
