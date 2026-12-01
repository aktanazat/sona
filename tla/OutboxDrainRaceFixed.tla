--------------------------- MODULE OutboxDrainRaceFixed -----------------------
(* Phone outbox (mobile/Shared/UploadQueue.swift) against the companion Worker
   (cloudflare/sona-companion/src/index.ts). UploadQueue is an actor, but
   drain() awaits network calls, so two drains interleave at every await.
   Each drain iterates its own snapshot from items() taken at loop start
   (UploadQueue.swift:152-155), and stage() trusts that copy (249-251).
   One chunk per item; staging draws a fresh nonce, so its digest is new.
   FIXED: drain() is single-flight inside the actor (a `draining` task that a
   second caller awaits instead of starting its own pass, the pattern
   mobile/Shared/VaultReader.swift:173,197 already uses). Only StartDrain
   changes. *)
EXTENDS Naturals, Sequences, FiniteSets

CONSTANTS Drains, MaxNonce, MaxLaunches
Items == <<"A", "B">>              \* oldest first (UploadQueue.swift:85,153)
ItemSet == {"A", "B"}
Permanent == {"conflict", "integrity"}

VARIABLES
  present, digest, parked, reason,     \* phone disk: item.json + staged chunk
  srvPlan, srvState, idemCreate, idemChunk, idemCommit,   \* Worker D1
  pc, snap, queue, cur, plan,          \* per drain
  nonce, launches, started

vars == <<present, digest, parked, reason, srvPlan, srvState, idemCreate,
          idemChunk, idemCommit, pc, snap, queue, cur, plan, nonce, launches, started>>

Init ==
  /\ present = [i \in ItemSet |-> TRUE]
  /\ digest = [i \in ItemSet |-> 0]           \* 0 = unstaged
  /\ parked = [i \in ItemSet |-> FALSE]
  /\ reason = [i \in ItemSet |-> "none"]
  /\ srvPlan = [i \in ItemSet |-> 0]
  /\ srvState = [i \in ItemSet |-> "none"]
  /\ idemCreate = [i \in ItemSet |-> 0]
  /\ idemChunk = [i \in ItemSet |-> 0]
  /\ idemCommit = [i \in ItemSet |-> FALSE]
  /\ pc = [d \in Drains |-> "idle"]
  /\ snap = [d \in Drains |-> [i \in ItemSet |-> 0]]
  /\ queue = [d \in Drains |-> <<>>]
  /\ cur = [d \in Drains |-> "A"]
  /\ plan = [d \in Drains |-> 0]
  /\ nonce = 0
  /\ launches = 1
  /\ started = 0

Due(i) == present[i] /\ ~parked[i]
DueSeq == SelectSeq(Items, Due)

\* Pick the next snapshot item and stage() it synchronously (no await) using
\* the snapshot copy: a staged copy reuses its digest; otherwise seal again
\* with a fresh nonce and overwrite chunk + item.json
\* (UploadQueue.swift:153-157, 185-191, 229-294). Everything from an await's
\* return to the next request is one actor turn, so this runs in the same
\* step as the action that precedes it. An item another drain already
\* discarded makes the chunk read fail (retryable): the pass ends.
Begin(d, q, s) ==
  IF q = <<>>
    THEN /\ pc' = [pc EXCEPT ![d] = "done"]
         /\ queue' = [queue EXCEPT ![d] = <<>>]
         /\ UNCHANGED <<cur, plan, digest, nonce>>
    ELSE LET i == Head(q) IN
         /\ queue' = [queue EXCEPT ![d] = Tail(q)]
         /\ cur' = [cur EXCEPT ![d] = i]
         /\ IF ~present[i]
              THEN /\ pc' = [pc EXCEPT ![d] = "done"]
                   /\ UNCHANGED <<plan, digest, nonce>>
            ELSE IF s[i] # 0
              THEN /\ plan' = [plan EXCEPT ![d] = s[i]]
                   /\ pc' = [pc EXCEPT ![d] = "create"]
                   /\ UNCHANGED <<digest, nonce>>
              ELSE /\ nonce < MaxNonce
                   /\ nonce' = nonce + 1
                   /\ digest' = [digest EXCEPT ![i] = nonce + 1]
                   /\ plan' = [plan EXCEPT ![d] = nonce + 1]
                   /\ pc' = [pc EXCEPT ![d] = "create"]

\* Launch drain (mobile/Sona/AppModel.swift:127-131) and the NWPathMonitor's
\* first satisfied path (AppModel.swift:731-737) each call drain().
\* Snapshot: items() at loop start (UploadQueue.swift:152-155).
StartDrain(d) ==
  /\ pc[d] = "idle" /\ started < Cardinality(Drains)
  /\ \A e \in Drains : pc[e] \in {"idle", "done"}     \* single-flight
  /\ LET s == [i \in ItemSet |-> digest[i]] IN
     /\ snap' = [snap EXCEPT ![d] = s]
     /\ Begin(d, DueSeq, s)
  /\ started' = started + 1
  /\ UNCHANGED <<present, parked, reason, srvPlan, srvState, idemCreate,
                 idemChunk, idemCommit, launches>>

\* Permanent failure parks the item and moves on in the same turn
\* (UploadQueue.swift:156-161, 492-504; CompanionClient.swift:97-112).
Park(d, r) ==
  /\ parked' = [parked EXCEPT ![cur[d]] = present[cur[d]] \/ parked[cur[d]]]
  /\ reason' = [reason EXCEPT ![cur[d]] = IF present[cur[d]] THEN r ELSE reason[cur[d]]]
  /\ Begin(d, queue[d], snap[d])

Stay == UNCHANGED <<queue, cur, plan, digest, nonce>>

\* createObjectUpload with key (scope, object, revision, "create")
\* (UploadQueue.swift:193-198); Worker replays a stored reply for the same key
\* or refuses a different body (index.ts:1291-1292, 498-503).
Create(d) ==
  /\ pc[d] = "create"
  /\ LET i == cur[d] IN
     IF idemCreate[i] # 0
       THEN IF idemCreate[i] = plan[d]
              THEN /\ pc' = [pc EXCEPT ![d] = "put"]
                   /\ Stay
                   /\ UNCHANGED <<parked, reason, srvPlan, srvState, idemCreate>>
              ELSE /\ Park(d, "conflict")
                   /\ UNCHANGED <<srvPlan, srvState, idemCreate>>
       ELSE /\ idemCreate' = [idemCreate EXCEPT ![i] = plan[d]]
            /\ srvPlan' = [srvPlan EXCEPT ![i] = plan[d]]
            /\ srvState' = [srvState EXCEPT ![i] = "active"]
            /\ pc' = [pc EXCEPT ![d] = "put"]
            /\ Stay
            /\ UNCHANGED <<parked, reason>>
  /\ UNCHANGED <<present, idemChunk, idemCommit, snap, launches, started>>

\* putChunk reads the ciphertext from disk, not from the plan
\* (UploadQueue.swift:200-212); Worker: replay, or integrity check against the
\* session plan (index.ts:1496-1516).
Put(d) ==
  /\ pc[d] = "put"
  /\ LET i == cur[d] IN
     IF ~present[i]
       THEN /\ pc' = [pc EXCEPT ![d] = "done"]        \* file read throws: retryable
            /\ Stay
            /\ UNCHANGED <<parked, reason, idemChunk>>
     ELSE IF idemChunk[i] # 0
       THEN IF idemChunk[i] = digest[i]
              THEN /\ pc' = [pc EXCEPT ![d] = "commit"]
                   /\ Stay
                   /\ UNCHANGED <<parked, reason, idemChunk>>
              ELSE /\ Park(d, "conflict")
                   /\ UNCHANGED idemChunk
     ELSE IF srvState[i] # "active"
       THEN /\ pc' = [pc EXCEPT ![d] = "done"]        \* upload_incomplete: retryable
            /\ Stay
            /\ UNCHANGED <<parked, reason, idemChunk>>
     ELSE IF digest[i] # srvPlan[i]
       THEN /\ Park(d, "integrity")
            /\ UNCHANGED idemChunk
     ELSE /\ idemChunk' = [idemChunk EXCEPT ![i] = digest[i]]
          /\ pc' = [pc EXCEPT ![d] = "commit"]
          /\ Stay
          /\ UNCHANGED <<parked, reason>>
  /\ UNCHANGED <<present, srvPlan, srvState, idemCreate, idemCommit, snap,
                 launches, started>>

\* commitUpload, discard the directory, and go on to the next item in the
\* same turn (UploadQueue.swift:213-222, 153; index.ts:1792-1805).
Commit(d) ==
  /\ pc[d] = "commit"
  /\ LET i == cur[d] IN
     IF idemCommit[i] \/ (srvState[i] = "active" /\ idemChunk[i] # 0)
       THEN /\ idemCommit' = [idemCommit EXCEPT ![i] = TRUE]
            /\ srvState' = [srvState EXCEPT ![i] = "committed"]
            /\ present' = [present EXCEPT ![i] = FALSE]
            /\ Begin(d, queue[d], snap[d])
       ELSE /\ pc' = [pc EXCEPT ![d] = "done"]
            /\ Stay
            /\ UNCHANGED <<idemCommit, srvState, present>>
  /\ UNCHANGED <<parked, reason, srvPlan, idemCreate, idemChunk, snap,
                 launches, started>>

\* Next launch: retryParked() clears every park (UploadQueue.swift:170-177),
\* then drains run again.
Relaunch ==
  /\ \A d \in Drains : pc[d] \in {"idle", "done"}
  /\ launches < MaxLaunches
  /\ launches' = launches + 1
  /\ parked' = [i \in ItemSet |-> FALSE]
  /\ pc' = [d \in Drains |-> "idle"]
  /\ started' = 0
  /\ UNCHANGED <<present, digest, reason, srvPlan, srvState, idemCreate, idemChunk,
                 idemCommit, snap, queue, cur, plan, nonce>>

Next == Relaunch \/ \E d \in Drains :
  StartDrain(d) \/ Create(d) \/ Put(d) \/ Commit(d)

Spec == Init /\ [][Next]_vars

\* No item is parked by the phone's own race.
NoSelfInflictedPark == \A i \in ItemSet : parked[i] => reason[i] \notin Permanent

\* A parked-for-conflict item is stuck for good: the key and the body never change.
NeverStuck == \A i \in ItemSet :
  ~(present[i] /\ idemCreate[i] # 0 /\ idemCreate[i] # digest[i] /\ srvState[i] # "committed")
=============================================================================
