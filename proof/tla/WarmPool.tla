--------------------------- MODULE WarmPool ---------------------------
(*
One slot, two owners and at most two independently scheduled processes.
A reset acknowledgement belongs to a generation and call. Faults may retire
a dirty process at any point. A fresh process starts with clean private state.
*)
EXTENDS Naturals
CONSTANTS Limit, Mutations
VARIABLES phase, tenant, epoch, call, dirty, crossed, stale, crashed, leaked, served
vars == <<phase,tenant,epoch,call,dirty,crossed,stale,crashed,leaked,served>>
Init == /\ phase = "cold" /\ tenant = 0 /\ epoch = 0 /\ call = 0
        /\ dirty = FALSE /\ crossed = FALSE /\ stale = FALSE
        /\ crashed = FALSE /\ leaked = FALSE /\ served = 0
Warm == /\ phase = "cold" /\ epoch < Limit
        /\ phase' = "ready" /\ tenant' \in 1..2 /\ epoch' = epoch + 1 /\ call' = 0
        /\ dirty' = FALSE
        /\ UNCHANGED <<crossed,stale,crashed,leaked,served>>
Dispatch == /\ phase = "ready" /\ call < Limit
            /\ \E caller \in 1..2 :
                /\ (caller = tenant \/ "Cross" \in Mutations)
                /\ crossed' = (crossed \/ caller # tenant)
            /\ leaked' = (leaked \/ dirty)
            /\ phase' = "working" /\ call' = call + 1 /\ dirty' = TRUE
            /\ UNCHANGED <<tenant,epoch,stale,crashed,served>>
Result == /\ phase = "working" /\ phase' = "scrub"
          /\ UNCHANGED <<tenant,epoch,call,dirty,crossed,stale,crashed,leaked,served>>
Ack == /\ phase = "scrub"
       /\ \E e \in 1..epoch, n \in 1..call :
           /\ ((e = epoch /\ n = call) \/ "Stale" \in Mutations)
           /\ stale' = (stale \/ e # epoch \/ n # call)
       /\ phase' = IF call = Limit THEN "retired" ELSE "ready"
       /\ dirty' = ("Skip" \in Mutations)
       /\ served' = served + 1
       /\ UNCHANGED <<tenant,epoch,call,crossed,crashed,leaked>>
Crash == /\ phase \in {"working","scrub"}
         /\ phase' = IF "Reuse" \in Mutations /\ call < Limit THEN "ready" ELSE "retired"
         /\ crashed' = TRUE
         /\ UNCHANGED <<tenant,epoch,call,dirty,crossed,stale,leaked,served>>
Replace == /\ phase = "retired" /\ epoch < Limit /\ phase' = "cold"
           /\ UNCHANGED <<tenant,epoch,call,dirty,crossed,stale,crashed,leaked,served>>
Terminal == phase = "retired" /\ epoch = Limit
Next == Warm \/ Dispatch \/ Result \/ Ack \/ Crash \/ Replace \/ (Terminal /\ UNCHANGED vars)
Spec == Init /\ [][Next]_vars /\ WF_vars(Warm) /\ WF_vars(Dispatch) /\ WF_vars(Result)
        /\ WF_vars(Ack) /\ WF_vars(Replace)
Owner == ~crossed
Current == ~stale
Clean == ~leaked
NoRecovery == ~(epoch = Limit /\ crashed /\ served >= 2)
Finite == <>Terminal
======================================================================
