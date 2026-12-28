----------------------- MODULE TenantNetwork -----------------------
(*
A UID is used twice. Activation installs a timed policy before bringing
the peer up. A session established before timeout has no bypass rule.
A failed withdrawal can leave a process alive. The next generation may
use the UID only after withdrawal has been acknowledged and the job reaped.
*)
EXTENDS Naturals
CONSTANT Mutations
VARIABLES gen, phase, key, link, ttl, process, age, session, retired, lost, bad
vars == <<gen,phase,key,link,ttl,process,age,session,retired,lost,bad>>
Init == /\ gen = 0 /\ phase = "empty" /\ key = 0 /\ link = 0 /\ ttl = 0
        /\ process = 0 /\ age = 0 /\ session = 0 /\ retired = 0
        /\ lost = FALSE /\ bad = FALSE
Issue == /\ phase = "empty" /\ gen < 2 /\ gen' = gen+1
         /\ phase' = "off" /\ key' = gen+1 /\ age' = 0
         /\ UNCHANGED <<link,ttl,process,session,retired,lost,bad>>
Rules == /\ phase = "off" /\ phase' = "filtered"
         /\ ttl' = (IF "Long" \in Mutations THEN 3 ELSE 2)
         /\ UNCHANGED <<gen,key,link,process,age,session,retired,lost,bad>>
Open == /\ phase \in {"off","filtered"} /\ (phase = "filtered" \/ "Early" \in Mutations)
        /\ phase' = "up" /\ link' = gen /\ process' = gen
        /\ bad' = (bad \/ ttl = 0)
        /\ UNCHANGED <<gen,key,ttl,age,session,retired,lost>>
Packet == /\ link # 0 /\ process # 0
          /\ (ttl > 0 \/ (session # 0 /\ "Bypass" \in Mutations))
          /\ session' = process
          /\ bad' = (bad \/ process # gen \/ age >= 2 \/ link # gen)
          /\ UNCHANGED <<gen,key,link,process,age,ttl,phase,retired,lost>>
Tick == /\ phase = "up" /\ age < 3 /\ age' = age + 1
        /\ ttl' = (IF ttl > 0 THEN ttl-1 ELSE 0)
        /\ UNCHANGED <<gen,phase,key,link,process,session,retired,lost,bad>>
Withdraw == /\ phase \in {"up","off","filtered"}
            /\ key' = 0 /\ phase' = "revoking"
            /\ UNCHANGED <<gen,link,ttl,process,age,session,retired,lost,bad>>
Failed == /\ phase = "revoking" /\ ~lost /\ lost' = TRUE
          /\ UNCHANGED <<gen,phase,key,link,ttl,process,age,session,retired,bad>>
Ack == /\ phase = "revoking" /\ phase' = "blocked" /\ retired' = gen
       /\ link' = (IF "Keep" \in Mutations THEN link ELSE 0)
       /\ session' = (IF "Residue" \in Mutations THEN session ELSE 0)
       /\ UNCHANGED <<gen,key,ttl,process,age,lost,bad>>
Late == /\ gen = 2 /\ phase = "up" /\ retired = 1
        /\ link' = (IF "Late" \in Mutations THEN 0 ELSE link)
        /\ UNCHANGED <<gen,phase,key,ttl,process,age,session,retired,lost,bad>>
Reap == /\ phase = "blocked" /\ phase' = "empty"
        /\ ttl' = 0 /\ process' = 0 /\ session' = 0
        /\ UNCHANGED <<gen,key,link,age,retired,lost,bad>>
Advance == Issue \/ Rules \/ Open \/ Withdraw \/ Ack \/ Reap
Next == Advance \/ Tick \/ Failed \/ Packet \/ Late \/ UNCHANGED vars
Spec == Init /\ [][Next]_vars /\ WF_vars(Advance)
Live == ~bad /\ (phase = "up" => link = gen) /\ (phase = "blocked" => (link = 0 /\ session = 0))
Reaped == <>(phase = "empty" /\ gen = 2)
NoExpiry == ~(phase = "up" /\ age = 2 /\ session = gen)
NoReuse == ~(phase = "up" /\ gen = 2 /\ lost /\ retired = 1 /\ link = 2)
=========================================================================
