----------------------------- MODULE Attachment -----------------------------
(*
One node in a shared fabric and two successive grants. A generation stands
for the entire (job, attempt) pair. The first member's unresolved backing
also fences another member's use of these bytes. This complements the width
and capacity model in MemoryFabric and the driver sequence in Equipment.

The controller writes Started before publishing a grant. NodeDone, including
a synthetic loss, persists "returning". A MemoryReleased event can be seen
tentatively before its journal ticket is durable. No replacement grant or
externally effective reassignment can pass that ticket. A crash loses an
in-flight packet or a tentative event. Eviction of the job and Confirm of a
report are independent of the controller obligation and node receipt.

The original spool epoch owns a separate initialized register. "open" means
a valid register with no acquisition, never an absent register. Preparing,
claiming an owner, sealing a never-delivered grant and publishing retirement
are serialized by the node hardware lock. A stale delivery cannot activate
after a seal. The adapter and empty-workload check are trusted observations.
An enrollment marker tied to the epoch must distinguish missing proof
from a first enrollment, even if the ordinary run directory is also gone.
Authentication supplies the sender and original epoch independently of the
attempt carried in the reply. Replacement denotes a different spool epoch.

The safety run permits permanent evidence damage. Progress is checked
separately under intact durable storage, eventual return of the original
epoch, finite controller interruption, eventual quiescence, working readback
and fair delivery of retried probes. There is no automatic release when the
register or an owned intent is missing. Reconnect means the matching epoch
and actor really returned, not that a replacement declared itself repaired.
*)
EXTENDS Naturals
CONSTANTS Mutations, Damage

VARIABLES run, journal, view, job, pins, changed,
          reg, intent, actor, online, link, sent, source, replay, lost, unsafe

ctl == <<run,journal,view,job,pins,changed>>
hw == <<reg,intent,actor,online>>
net == <<link,sent,source>>
vars == <<ctl,hw,net,replay,lost,unsafe>>

Active == "active"
Returning == "returning"
Cleared == "cleared"
Bindings == {"Profile","Host","Partition","Pool"}
Positive == reg \in {"restored","never"} /\ intent = "none"
Quiet == actor \in {"stopped","forgotten","absent"}
Broken == reg = "damaged" \/ intent \in {"missing","foreign"}
Done == run = 2 /\ journal = Cleared

Init ==
    /\ run = 1 /\ journal = Active /\ view = Active /\ job = TRUE
    /\ pins = "initial" /\ changed = "initial"
    /\ reg = "open" /\ intent = "none" /\ actor = "absent" /\ online = FALSE
    /\ link = "home" /\ sent = "none" /\ source = "none"
    /\ replay = "none" /\ lost = FALSE /\ unsafe = FALSE

(* A pending relay can still deliver material until withdrawn. *)
Invite ==
    /\ view = Active /\ actor = "absent" /\ reg = "open"
    /\ actor' = "invited"
    /\ UNCHANGED <<ctl,reg,intent,online,net,replay,lost,unsafe>>
Deliver ==
    /\ reg = "open" /\ actor \in {"invited","absent"}
    /\ (view = Active \/ actor = "invited")
    /\ reg' = "preparing" /\ actor' = "starting"
    /\ UNCHANGED <<ctl,intent,online,net,replay,lost,unsafe>>
Persist ==
    /\ reg = "preparing" /\ actor = "starting" /\ intent = "none"
    /\ intent' = "current"
    /\ UNCHANGED <<ctl,reg,actor,online,net,replay,lost,unsafe>>
Own ==
    /\ reg = "preparing" /\ actor = "starting" /\ intent = "current"
    /\ reg' = "owned" /\ intent' = intent
    /\ UNCHANGED <<ctl,actor,online,net,replay,lost,unsafe>>
Attach ==
    /\ reg = "owned" /\ intent = "current" /\ actor = "starting"
    /\ online' = TRUE /\ actor' = "running"
    /\ UNCHANGED <<ctl,reg,intent,net,replay,lost,unsafe>>
Quiesce ==
    /\ actor \in {"starting","running","invited"}
    /\ (actor # "invited" \/ view = Returning)
    /\ actor' = IF actor = "invited" THEN "absent" ELSE "stopped"
    /\ UNCHANGED <<ctl,reg,intent,online,net,replay,lost,unsafe>>
Detach ==
    /\ actor = "stopped" /\ reg = "owned" /\ intent = "current" /\ online
    /\ online' = FALSE
    /\ UNCHANGED <<ctl,reg,intent,actor,net,replay,lost,unsafe>>
Verify ==
    /\ actor = "stopped" /\ reg \in {"owned","preparing"} /\ intent = "current"
    /\ (~online \/ "Readback" \in Mutations)
    /\ reg' = "restored"
    /\ UNCHANGED <<ctl,intent,actor,online,net,replay,lost,unsafe>>
ForgetIntent ==
    /\ intent = "current"
    /\ (reg = "restored" \/ "Early" \in Mutations)
    /\ intent' = "none"
    /\ UNCHANGED <<ctl,reg,actor,online,net,replay,lost,unsafe>>
Seal ==
    /\ reg \in {"open","preparing"} /\ intent = "none"
    /\ (actor = "stopped" \/ view = Returning)
    /\ (Quiet \/ "Race" \in Mutations)
    /\ reg' = "never"
    /\ UNCHANGED <<ctl,intent,actor,online,net,replay,lost,unsafe>>

(* These faults are permanent for this execution. Terminal reports, a new
   epoch and a job-table purge cannot manufacture the lost proof. *)
Corrupt ==
    /\ Damage /\ reg = "owned" /\ intent = "current" /\ actor = "stopped"
    /\ (\/ /\ reg' = "damaged" /\ intent' \in {"current","missing"}
        \/ /\ reg' = reg /\ intent' \in {"missing","foreign"})
    /\ UNCHANGED <<ctl,actor,online,net,replay,lost,unsafe>>
Reenroll ==
    /\ "Reenroll" \in Mutations /\ view = Returning /\ ~job
    /\ reg = "damaged" /\ intent = "missing" /\ online
    /\ reg' = "open" /\ intent' = "none" /\ actor' = "absent"
    /\ UNCHANGED <<ctl,online,net,replay,lost,unsafe>>

(* Registration reconciles stale actors and retries a probe when the
   original spool returns. A replacement route is never a clearance. *)
Report ==
    /\ view = Active /\ link = "home" /\ Quiet /\ (Positive \/ Broken)
    /\ journal' = Returning /\ view' = Returning
    /\ UNCHANGED <<run,job,pins,changed,hw,net,replay,lost,unsafe>>
Lose ==
    /\ view = Active /\ ~lost
    /\ journal' = Returning /\ view' = Returning /\ lost' = TRUE
    /\ link' = "down" /\ sent' = "none"
    /\ UNCHANGED <<run,job,pins,changed,hw,source,replay,unsafe>>
Foreign ==
    /\ link = "down" /\ link' = "replacement"
    /\ UNCHANGED <<ctl,hw,sent,source,replay,lost,unsafe>>
Reconnect ==
    /\ link \in {"down","replacement"} /\ link' = "home"
    /\ UNCHANGED <<ctl,hw,sent,source,replay,lost,unsafe>>
Evict ==
    /\ view = Returning /\ job /\ job' = FALSE
    /\ view' = IF "Evict" \in Mutations THEN Cleared ELSE view
    /\ UNCHANGED <<run,journal,pins,changed,hw,net,replay,lost,unsafe>>
Confirm ==
    /\ view = Returning /\ actor = "stopped" /\ Positive
    /\ actor' = "forgotten"
    /\ reg' = IF "Confirm" \in Mutations THEN "open" ELSE reg
    /\ UNCHANGED <<ctl,intent,online,net,replay,lost,unsafe>>

(* A probe preceding retirement can receive no answer. The next check
   represents a matching terminal report of a stray, re-registration,
   or renewed probing after repair. No other action can infer success. *)
Probe ==
    /\ view = Returning /\ link = "home"
    /\ (sent = "none" \/ (sent = "deferred" /\ Positive /\ Quiet /\ "NoRetry" \notin Mutations))
    /\ sent' = "check"
    /\ UNCHANGED <<ctl,hw,link,source,replay,lost,unsafe>>
Defer ==
    /\ sent = "check" /\ ~(Positive /\ Quiet)
    /\ sent' = "deferred"
    /\ UNCHANGED <<ctl,hw,link,source,replay,lost,unsafe>>
Respond ==
    /\ view = Returning /\ link = "home" /\ sent = "check" /\ Quiet
    /\ (Positive \/ (intent = "missing" /\ "Absent" \in Mutations)
                 \/ (intent = "foreign" /\ "Owner" \in Mutations)
                 \/ (reg = "damaged" /\ "Register" \in Mutations))
    /\ sent' = "reply"
    /\ UNCHANGED <<ctl,hw,link,source,replay,lost,unsafe>>
Accept(kind) ==
    /\ (view = Returning \/ (view = Active /\ "Active" \in Mutations /\ kind = "premature"))
    /\ CASE kind = "current" -> sent = "reply" /\ link = "home"
         [] kind = "premature" -> view = Active /\ link = "home" /\ Positive
         [] kind = "epoch" -> link = "replacement" /\ "Epoch" \in Mutations
         [] kind = "attempt" -> run = 2 /\ link = "home" /\ "Attempt" \in Mutations
         [] kind = "connection" -> replay # "none" /\ link = "home" /\ "Link" \in Mutations
    /\ view' = "tentative" /\ sent' = "none" /\ source' = kind
    /\ UNCHANGED <<run,journal,job,pins,changed,hw,link,replay,lost,unsafe>>
Commit ==
    /\ view = "tentative" /\ journal' = Cleared /\ view' = Cleared
    /\ UNCHANGED <<run,job,pins,changed,hw,net,replay,lost,unsafe>>
Replay ==
    /\ replay = "none" /\ journal # Cleared
    /\ replay' = IF sent = "reply" THEN "inflight" ELSE view
    /\ view' = IF "Replay" \in Mutations /\ ~job THEN Cleared ELSE journal
    /\ sent' = "none" /\ source' = "none" /\ link' = "down"
    /\ UNCHANGED <<run,journal,job,pins,changed,hw,lost,unsafe>>

(* A move changes the corresponding component of the configured identity.
   Pool resizing alone changes none of these pinned components. The four
   component mutations target the subtle case after loss and job eviction.
   An externally effective move based on an unsynced release would leave
   the old durable grant incompatible with recovery after a crash. *)
Move(which) ==
    /\ changed = "initial"
    /\ (journal = Cleared
        \/ (which \in Mutations /\ view = Returning /\ ~job /\ online)
        \/ ("Volatile" \in Mutations /\ view = "tentative"))
    /\ changed' = which
    /\ UNCHANGED <<run,journal,view,job,pins,hw,net,replay,lost,unsafe>>
Reassign ==
    /\ run = 1 /\ link = "home"
    /\ (journal = Cleared
        \/ (view = Returning /\ online /\ "Reuse" \in Mutations)
        \/ (view = "tentative" /\ "Ticket" \in Mutations))
    /\ unsafe' = (journal # Cleared \/ online \/ ~Positive \/ ~Quiet)
    /\ run' = 2 /\ journal' = Active /\ view' = Active /\ job' = TRUE
    /\ pins' = changed
    /\ actor' = "absent" /\ reg' = "open" /\ intent' = "none" /\ online' = FALSE
    /\ sent' = "none" /\ source' = "none"
    /\ UNCHANGED <<changed,link,replay,lost>>

Advance == Deliver \/ Persist \/ Own \/ Attach \/ Quiesce \/ Detach \/ Verify
           \/ ForgetIntent \/ Seal \/ Report \/ Probe \/ Respond \/ Accept("current")
           \/ Reconnect \/ Commit \/ Reassign
Next == Advance \/ Invite \/ Corrupt \/ Reenroll \/ Lose \/ Foreign \/ Evict \/ Confirm \/ Replay \/ Defer
        \/ (\E which \in Bindings : Move(which))
        \/ (\E k \in {"epoch","attempt","connection","premature"} : Accept(k))
        \/ ((Done \/ Broken \/ sent = "deferred") /\ UNCHANGED vars)
Spec == Init /\ [][Next]_vars /\ WF_vars(Advance)

Durable == view = journal \/ (view = "tentative" /\ journal = Returning)
Pinned == (journal # Cleared => pins = changed)
Retired == (reg = "restored" => ~online /\ Quiet)
Serialized == (reg = "never" => Quiet /\ ~online)
Ordered == (reg = "owned" => intent \in {"current","missing","foreign"})
Retained == (actor = "forgotten" => Positive)
Proven == (sent = "reply" \/ view \in {"tentative",Cleared}) => Positive
Exact == (view \in {"tentative",Cleared} => source = "current")
Isolated == ~unsafe
Blocked == (Broken => journal # Cleared /\ view \notin {"tentative",Cleared})
Physical == (online => journal # Cleared /\ pins = changed)
Progress == <>Done

(* Positive reachability checks are intentionally false invariants. *)
NoInterrupted == ~(Done /\ lost /\ replay = "tentative" /\ changed # "initial")
NoMissing == ~(intent = "missing" /\ reg = "owned" /\ online /\ ~job /\ replay = Returning)
NoDestroyed == ~(reg = "damaged" /\ intent = "missing" /\ online /\ ~job /\ link = "home")
NoLostReply == ~(Done /\ replay = "inflight" /\ actor = "forgotten")
NoNever == ~(view = Cleared /\ reg = "never" /\ actor = "absent")
NoDeferred == ~(sent = "deferred" /\ actor = "forgotten" /\ Positive)
=============================================================================
