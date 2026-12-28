--------------------------- MODULE ReadBarrier ---------------------------
(*
One qualifying report and its loser. The controller can crash once and
the losing node can disconnect and reconnect. Completion capacities are
scaled to two replies. A reader can continue asking forever. Progress
assumes eventual sync and a serviced node link, with no timing assumption.
*)
EXTENDS Naturals
CONSTANT Mutations
VARIABLES phase, link, crashed, sent, released, held, cache,
          earlyOrder, earlyView, staleView
world == <<phase, link, crashed>>
effects == <<sent, released>>
reads == <<held, cache>>
violations == <<earlyOrder, earlyView, staleView>>
vars == <<world, effects, reads, violations>>
online == link # 1

Init == /\ phase = 0 /\ link = 0 /\ crashed = FALSE
        /\ sent = FALSE /\ released = FALSE /\ held = 0 /\ cache = 0
        /\ earlyOrder = FALSE /\ earlyView = FALSE /\ staleView = FALSE
Decide == /\ phase = 0 /\ phase' = 1
          /\ UNCHANGED <<link, crashed, effects, reads, violations>>
Sync == /\ phase = 1 /\ phase' = 2
        /\ UNCHANGED <<link, crashed, effects, reads, violations>>
Break == /\ link = 0 /\ link' = 1 /\ sent' = released
         /\ UNCHANGED <<phase, crashed, released, reads, violations>>
Recover == /\ link = 1 /\ link' = 2
           /\ UNCHANGED <<phase, crashed, effects, reads, violations>>
Crash == /\ ~crashed /\ crashed' = TRUE
         /\ phase' = IF phase = 1 THEN 0 ELSE phase
         /\ sent' = released /\ held' = 0 /\ cache' = 0
         /\ UNCHANGED <<link, released, violations>>
Dispatch == /\ online /\ ~sent
            /\ (phase = 2 \/ (phase = 1 /\ "Early" \in Mutations))
            /\ ("Behind" \notin Mutations \/ held = 0)
            /\ sent' = TRUE /\ earlyOrder' = (earlyOrder \/ phase # 2)
            /\ UNCHANGED <<world, released, reads, earlyView, staleView>>
Confirm == /\ sent /\ ~released /\ released' = TRUE
           /\ UNCHANGED <<world, sent, reads, violations>>

Ask == /\ phase # 0 /\ (held < 2 \/ ("Overflow" \in Mutations /\ held = 2))
       /\ held' = held + 1
       /\ UNCHANGED <<world, effects, cache, violations>>
Reply == /\ held > 0 /\ (phase = 2 \/ "Publish" \in Mutations)
         /\ held' = held - 1 /\ earlyView' = (earlyView \/ phase # 2)
         /\ UNCHANGED <<world, effects, cache, earlyOrder, staleView>>
Cached == /\ phase = 2
          /\ staleView' = (staleView \/ ("Stale" \in Mutations /\ cache # phase))
          /\ cache' = phase
          /\ UNCHANGED <<world, effects, held, earlyView, earlyOrder>>

Next == Decide \/ Sync \/ Break \/ Recover \/ Crash \/ Dispatch \/ Confirm
        \/ Ask \/ Reply \/ Cached
Spec == Init /\ [][Next]_vars /\ WF_vars(Decide) /\ WF_vars(Sync)
        /\ WF_vars(Recover) /\ WF_vars(Dispatch) /\ WF_vars(Confirm)
        /\ WF_vars(Reply)
DurableOrder == ~earlyOrder
DurableView == ~earlyView
Current == ~staleView
Bounded == held <= 2
Completion == <>(phase = 2 /\ released)
===========================================================================
