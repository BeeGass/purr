---------------------------- MODULE Membership ----------------------------
(*
One old leader, one surviving peer, one warm spare. Controller actions are
log transactions. A late packet may present any generation already seen.
"enabled" expresses controller permission at a single log position, without
assuming that a partitioned application has stopped writing elsewhere.
*)
EXTENDS Naturals, FiniteSets
CONSTANT Mutations
Workers == {1,2,3}
VARIABLES active, epoch, joined, saved, durable, restarted, faulted,
          resized, stale, premature, seen
vars == <<active,epoch,joined,saved,durable,restarted,faulted,
          resized,stale,premature,seen>>
Init == /\ active = {1,2} /\ epoch = 1 /\ joined = {}
        /\ saved = 0 /\ durable = 0 /\ restarted = FALSE /\ faulted = FALSE
        /\ resized = FALSE /\ stale = FALSE /\ premature = FALSE /\ seen = {}
Ready == joined = active
Join == /\ \E w \in active \ joined : joined' = joined \cup {w}
        /\ UNCHANGED <<active,epoch,saved,durable,restarted,faulted,
                       resized,stale,premature,seen>>
Save == /\ Ready /\ saved < 2
        /\ saved' = saved + 1 /\ durable' = saved'
        /\ UNCHANGED <<active,epoch,joined,restarted,faulted,
                       resized,stale,premature,seen>>
Fault == /\ ~faulted /\ 1 \in active
         /\ faulted' = TRUE /\ active' = (active \ {1}) \cup {3}
         /\ epoch' = epoch + 1
         /\ joined' = IF "Carry" \in Mutations THEN active' ELSE {}
         /\ seen' = {}
         /\ UNCHANGED <<saved,durable,restarted,resized,stale,premature>>
Shrink == /\ ~resized /\ 2 \in active
          /\ active' = active \ {2} /\ joined' = {} /\ epoch' = epoch + 1
          /\ resized' = TRUE /\ seen' = {}
          /\ UNCHANGED <<saved,durable,restarted,faulted,stale,premature>>
Restart == /\ ~restarted /\ restarted' = TRUE
           /\ saved' = IF "Forget" \in Mutations THEN 0 ELSE durable
           /\ UNCHANGED <<active,epoch,joined,durable,faulted,
                          resized,stale,premature,seen>>
Accept == /\ \E w \in Workers, e \in 1..epoch :
                /\ w \in active \/ "Removed" \in Mutations
                /\ e = epoch \/ "Old" \in Mutations
                /\ Ready \/ "Early" \in Mutations
                /\ stale' = (stale \/ e # epoch \/ w \notin active)
                /\ premature' = (premature \/ ~Ready)
                /\ seen' = seen \cup {w}
          /\ UNCHANGED <<active,epoch,joined,saved,durable,restarted,faulted,resized>>
Next == Join \/ Save \/ Fault \/ Shrink \/ Restart \/ Accept
Spec == Init /\ [][Next]_vars /\ WF_vars(Join)
Fenced == ~stale
Barrier == ~premature /\ joined \subseteq active
Preserved == saved = durable
Quiesced == [][(epoch' # epoch => joined' = {})]_vars
Progress == <>[]Ready
NoSuccess == ~(faulted /\ restarted /\ resized /\ durable > 0 /\ seen = {3})
=============================================================================
