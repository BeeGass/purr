------------------------ MODULE Specialization ------------------------
(*
A complete node has two physical cores and two threads on each. Optional
site reservation, explicit core or thread replacement, one reconnect or
reload, one narrower child step and one competing normal allocation.
*)
EXTENDS Naturals, FiniteSets
CONSTANT Mutations
VARIABLES stage, site, unit, n, enabled, fence, measured, reload, restart,
          footprint, sent, active, child, charged, shared, old
base == <<site,unit,n,fence,measured>>
vars == <<stage,base,enabled,reload,restart,footprint,sent,active,child,charged,shared,old>>
All == 0..3
Default == IF site THEN {0,1} ELSE All
Kept == IF n = 0 THEN {}
        ELSE IF unit="core" THEN (IF n=1 THEN {2,3} ELSE All)
        ELSE (IF n=1 THEN {3} ELSE IF site THEN {2,3} ELSE {1,3})
App == All \ Kept
Bill == IF unit="thread" THEN Cardinality(Default)
        ELSE Cardinality(Default \cap App)
Held == stage \in {"issued","active","closing"}
Done == stage \in {"rejected","done"}
Init ==
  /\ stage="queued" /\ site \in BOOLEAN /\ unit \in {"core","thread"} /\ n \in 0..2
  /\ enabled \in BOOLEAN /\ measured \in BOOLEAN /\ fence \in BOOLEAN
  /\ restart=FALSE /\ reload=FALSE /\ shared=FALSE /\ old=FALSE
  /\ footprint={} /\ sent={} /\ active={} /\ child={} /\ charged=0

Accept == App # {} /\ (enabled \/ "Owner" \in Mutations)
          /\ (measured \/ "Topology" \in Mutations) /\ (fence \/ "Fence" \in Mutations)
Schedule ==
  /\ stage="queued" /\ stage'=IF Accept THEN "issued" ELSE "rejected"
  /\ sent'=IF Accept THEN App ELSE {}
  /\ footprint'=IF ~Accept THEN {} ELSE
       IF "Partial" \in Mutations THEN Default \cap App ELSE Default
  /\ charged'=IF ~Accept THEN 0 ELSE
       IF "Charge" \in Mutations THEN Cardinality(App) ELSE Bill
  /\ old'=~enabled
  /\ UNCHANGED <<base,enabled,reload,restart,active,child,shared>>
Reload ==
  /\ ~reload /\ stage="issued" /\ enabled=TRUE
  /\ enabled'=FALSE /\ reload'=TRUE
  /\ UNCHANGED <<base,stage,restart,footprint,sent,active,child,charged,shared,old>>
Recover ==
  /\ ~restart /\ Held /\ restart'=TRUE
  /\ footprint'=IF "Forget" \in Mutations THEN {} ELSE footprint
  /\ UNCHANGED <<base,stage,enabled,reload,sent,active,child,charged,shared,old>>
Launch ==
  /\ stage="issued"
  /\ LET good == ~reload \/ "Stale" \in Mutations
     IN /\ stage'=IF good THEN "active" ELSE "closing"
        /\ active'=IF good THEN (IF "Wide" \in Mutations THEN All ELSE sent) ELSE {}
  /\ UNCHANGED <<base,enabled,reload,restart,footprint,sent,child,charged,shared,old>>
Step ==
  /\ stage="active" /\ child={}
  /\ child' \in SUBSET (IF "Child" \in Mutations THEN All ELSE active)
  /\ child' # {}
  /\ UNCHANGED <<base,stage,enabled,reload,restart,footprint,sent,active,charged,shared,old>>
End ==
  /\ stage="active" /\ stage'="closing"
  /\ footprint'=IF "Early" \in Mutations THEN {} ELSE footprint
  /\ UNCHANGED <<base,enabled,reload,restart,sent,active,child,charged,shared,old>>
Other ==
  /\ Held /\ ~shared /\ Default \ footprint # {}
  /\ shared'=TRUE
  /\ UNCHANGED <<base,stage,enabled,reload,restart,footprint,sent,active,child,charged,old>>
Cleanup ==
  /\ stage="closing" /\ stage'="done" /\ child'={} /\ active'={} /\ footprint'={}
  /\ UNCHANGED <<base,enabled,reload,restart,sent,charged,shared,old>>
Next == Schedule \/ Reload \/ Recover \/ Launch \/ Step \/ End \/ Other \/ Cleanup
        \/ (Done /\ UNCHANGED vars)
Spec == Init /\ [][Next]_vars /\ WF_vars(Schedule) /\ WF_vars(Launch) /\ WF_vars(End)
        /\ WF_vars(Cleanup)
Permitted == Held => ~old /\ fence /\ measured
Charged == Held => charged = Bill
Exclusive == ~shared
Current == stage="active" => enabled /\ ~reload
Contained == active \subseteq App /\ child \subseteq active
Drained == Done => footprint={} /\ active={} /\ child={}
Progress == <>Done
NoReclaim == ~(stage="active" /\ restart /\ site /\ n=0 /\ Cardinality(child)=3)
=======================================================================
