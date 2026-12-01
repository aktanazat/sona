----------------------------- MODULE UploadExpiryFixed ----------------------------
(* A phone upload whose server session expires while the app is suspended.
   Phone: mobile/Shared/UploadQueue.swift; Worker: cloudflare/sona-companion.
   Time is abstracted: a session can expire (24 h TTL, src/constants.ts:6;
   maintenance marks it expired then purges, src/maintenance.ts:371-401,
   107-133) only while the app is suspended, which is how a day passes
   between two passes in real use. Backoff is abstracted as "due at the next
   trigger". One chunk per item.
   FIXED: the item records its server upload as an enum
   created(revision, upload, digests); upload_incomplete or not_found for a
   session that is no longer active re-mints revision and upload ids (new
   idempotency keys) and restages; only transport errors end the pass, an
   item-specific error moves on to the next item. Only Put and Commit change. *)
EXTENDS Naturals, Sequences

CONSTANTS MaxSuspends
Items == <<"A", "B">>
ItemSet == {"A", "B"}

VARIABLES fg, suspends, done, created, sent, sess, pc, queue, cur
vars == <<fg, suspends, done, created, sent, sess, pc, queue, cur>>

Init ==
  /\ fg = TRUE /\ suspends = 0
  /\ done = [i \in ItemSet |-> FALSE]
  /\ created = [i \in ItemSet |-> FALSE]   \* create key stored on the Worker
  /\ sent = [i \in ItemSet |-> FALSE]      \* chunk key stored on the Worker
  /\ sess = [i \in ItemSet |-> "none"]     \* none | active | expired | committed
  /\ pc = "idle" /\ queue = <<>> /\ cur = "A"

NotDone(i) == ~done[i]

\* A drain trigger: launch, network change, a new capture
\* (mobile/Sona/AppModel.swift:127-131, 731-737, 407, 673). Items oldest first
\* (UploadQueue.swift:152-155). Foregrounding is not a trigger.
Trigger ==
  /\ fg /\ pc = "idle"
  /\ SelectSeq(Items, NotDone) # <<>>
  /\ queue' = Tail(SelectSeq(Items, NotDone))
  /\ cur' = Head(SelectSeq(Items, NotDone))
  /\ pc' = "create"
  /\ UNCHANGED <<fg, suspends, done, created, sent, sess>>

\* createObjectUpload with the same key replays the stored reply
\* {state: active} whatever the session is now (index.ts:1291-1301).
Create ==
  /\ pc = "create" /\ fg
  /\ IF created[cur] THEN UNCHANGED <<created, sess>>
     ELSE /\ created' = [created EXCEPT ![cur] = TRUE]
          /\ sess' = [sess EXCEPT ![cur] = "active"]
  /\ pc' = "put"
  /\ UNCHANGED <<fg, suspends, done, sent, queue, cur>>

\* putChunk: a dead session re-mints the item (created/sent cleared = new
\* keys) and the pass goes on to the next item.
Advance == IF queue = <<>> THEN pc' = "idle" /\ UNCHANGED <<queue, cur>>
           ELSE pc' = "create" /\ cur' = Head(queue) /\ queue' = Tail(queue)
Put ==
  /\ pc = "put" /\ fg
  /\ IF sent[cur] \/ sess[cur] = "active"
       THEN /\ sent' = [sent EXCEPT ![cur] = TRUE]
            /\ pc' = "commit"
            /\ UNCHANGED <<created, sess, queue, cur>>
       ELSE /\ created' = [created EXCEPT ![cur] = FALSE]
            /\ sent' = [sent EXCEPT ![cur] = FALSE]
            /\ sess' = [sess EXCEPT ![cur] = "none"]
            /\ Advance
  /\ UNCHANGED <<fg, suspends, done>>

Commit ==
  /\ pc = "commit" /\ fg
  /\ IF sess[cur] = "active"
       THEN /\ sess' = [sess EXCEPT ![cur] = "committed"]
            /\ done' = [done EXCEPT ![cur] = TRUE]
            /\ UNCHANGED <<created, sent>>
       ELSE /\ created' = [created EXCEPT ![cur] = FALSE]
            /\ sent' = [sent EXCEPT ![cur] = FALSE]
            /\ sess' = [sess EXCEPT ![cur] = "none"]
            /\ UNCHANGED done
  /\ Advance
  /\ UNCHANGED <<fg, suspends>>

\* iOS suspends Sona mid-pass (the background task ends before the drain,
\* AppModel.swift:406-407); the pass is lost.
Suspend ==
  /\ fg /\ suspends < MaxSuspends
  /\ fg' = FALSE /\ suspends' = suspends + 1 /\ pc' = "idle"
  /\ UNCHANGED <<done, created, sent, sess, queue, cur>>

Resume ==
  /\ ~fg /\ fg' = TRUE
  /\ UNCHANGED <<suspends, done, created, sent, sess, pc, queue, cur>>

\* A day passes while suspended: maintenance expires the session.
Expire(i) ==
  /\ ~fg /\ sess[i] = "active"
  /\ sess' = [sess EXCEPT ![i] = "expired"]
  /\ UNCHANGED <<fg, suspends, done, created, sent, pc, queue, cur>>

Next == Trigger \/ Create \/ Put \/ Commit \/ Suspend \/ Resume \/ \E i \in ItemSet : Expire(i)

Spec == Init /\ [][Next]_vars
        /\ WF_vars(Trigger) /\ WF_vars(Create) /\ WF_vars(Put) /\ WF_vars(Commit)
        /\ WF_vars(Resume)

\* Every recording reaches the vault once the app is left running.
AllUploaded == \A i \in ItemSet : <>done[i]
=============================================================================
