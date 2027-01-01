------------------------- MODULE PipelinedTreeBcast -------------------------
(*
Models pipelined encode-once tree broadcast (FileRelay) with TreeWidth = 2:
- TargetNodes == {1, 2, 3, 4}, TopRoots == {1, 2}, Descendants(1) == <<3, 4>>,
  Descendants(2) == <<>>.
- The client compresses payload chunks (Chunks == {1, 2}) once and forwards
  them only to TopRoots. Node 1 pipelines received chunks directly to nodes 3
  and 4 without re-compressing.
- Each node writes incoming chunks to staging storage (.purr-tmp) and
  atomically publishes to dest[n] only after every chunk is staged.
- At most MaxFaults == 1 link or writer fault aborts delivery cleanly and
  removes staging state on affected nodes.
*)
EXTENDS Naturals, Sequences, FiniteSets

CONSTANTS Mutations

TargetNodes == {1, 2, 3, 4}
TopRoots == {1, 2}
RelayDescendants == {3, 4}
Chunks == {1, 2}
TreeWidth == 2
MaxFaults == 1

Descendants(n) ==
    IF n = 1 THEN <<3, 4>>
    ELSE <<>>

AssignedParent(n) ==
    IF n \in TopRoots THEN 0
    ELSE 1

VARIABLES
    clientReady,       \* TRUE once client has compressed payload chunks
    encodedRoots,      \* Subset of TopRoots prepared by client
    clientEncodeCount, \* Number of payload compression passes by client (0..2)
    sentMsgs,          \* Set of <<src, dst, chunk>> already transmitted once
    inFlight,          \* Set of <<src, dst, chunk>> currently in transit
    nodeState,         \* [TargetNodes -> {"Idle", "Staging", "Published", "Failed"}]
    stagedChunks,      \* [TargetNodes -> SUBSET Chunks] staged before atomic rename
    stagingExists,     \* [TargetNodes -> BOOLEAN] staging file present on disk
    publishedChunks,   \* [TargetNodes -> SUBSET Chunks] atomically visible destination
    deliveryCount,     \* [TargetNodes -> [Chunks -> 0..2]] deliveries per node/chunk
    recvSources,       \* [TargetNodes -> [Chunks -> SUBSET {0, 1}]] sender IDs observed
    faultsUsed,        \* Number of link/writer faults injected (0..MaxFaults)
    sawRootWave,       \* Witness: both top roots received at least one chunk from client
    sawRelayWave       \* Witness: both descendants received at least one chunk from node 1

vars == <<
    clientReady, encodedRoots, clientEncodeCount, sentMsgs, inFlight,
    nodeState, stagedChunks, stagingExists, publishedChunks,
    deliveryCount, recvSources, faultsUsed, sawRootWave, sawRelayWave
>>

Init ==
    /\ clientReady = FALSE
    /\ encodedRoots = {}
    /\ clientEncodeCount = 0
    /\ sentMsgs = {}
    /\ inFlight = {}
    /\ nodeState = [n \in TargetNodes |-> "Idle"]
    /\ stagedChunks = [n \in TargetNodes |-> {}]
    /\ stagingExists = [n \in TargetNodes |-> FALSE]
    /\ publishedChunks = [n \in TargetNodes |-> {}]
    /\ deliveryCount = [n \in TargetNodes |-> [c \in Chunks |-> 0]]
    /\ recvSources = [n \in TargetNodes |-> [c \in Chunks |-> {}]]
    /\ faultsUsed = 0
    /\ sawRootWave = FALSE
    /\ sawRelayWave = FALSE

TypeOK ==
    /\ clientReady \in BOOLEAN
    /\ encodedRoots \in SUBSET TopRoots
    /\ clientEncodeCount \in 0..2
    /\ sentMsgs \in SUBSET ({0, 1} \X TargetNodes \X Chunks)
    /\ inFlight \in SUBSET ({0, 1} \X TargetNodes \X Chunks)
    /\ nodeState \in [TargetNodes -> {"Idle", "Staging", "Published", "Failed"}]
    /\ stagedChunks \in [TargetNodes -> SUBSET Chunks]
    /\ stagingExists \in [TargetNodes -> BOOLEAN]
    /\ publishedChunks \in [TargetNodes -> SUBSET Chunks]
    /\ deliveryCount \in [TargetNodes -> [Chunks -> 0..2]]
    /\ recvSources \in [TargetNodes -> [Chunks -> SUBSET {0, 1}]]
    /\ faultsUsed \in 0..MaxFaults
    /\ sawRootWave \in BOOLEAN
    /\ sawRelayWave \in BOOLEAN

\* Client prepares a root entry; reuses the single compressed payload unless mutated.
ClientPrepareRoot(r) ==
    /\ r \in TopRoots
    /\ r \notin encodedRoots
    /\ nodeState[r] \in {"Idle", "Staging"}
    /\ encodedRoots' = encodedRoots \cup {r}
    /\ IF ~clientReady THEN
           /\ clientReady' = TRUE
           /\ clientEncodeCount' = 1
       ELSE IF "RecompressPerTarget" \in Mutations /\ clientEncodeCount < 2 THEN
           /\ clientReady' = TRUE
           /\ clientEncodeCount' = clientEncodeCount + 1
       ELSE
           /\ UNCHANGED <<clientReady, clientEncodeCount>>
    /\ UNCHANGED <<
        sentMsgs, inFlight, nodeState, stagedChunks, stagingExists,
        publishedChunks, deliveryCount, recvSources, faultsUsed,
        sawRootWave, sawRelayWave
       >>

\* Client sends one prepared chunk (in order) to an assigned top-level subtree root.
ClientSendChunk(r, c) ==
    /\ r \in encodedRoots
    /\ c \in Chunks
    /\ (c = 1 \/ <<0, r, 1>> \in sentMsgs)
    /\ <<0, r, c>> \notin sentMsgs
    /\ nodeState[r] \in {"Idle", "Staging"}
    /\ sentMsgs' = sentMsgs \cup {<<0, r, c>>}
    /\ inFlight' = inFlight \cup {<<0, r, c>>}
    /\ UNCHANGED <<
        clientReady, encodedRoots, clientEncodeCount, nodeState, stagedChunks,
        stagingExists, publishedChunks, deliveryCount, recvSources, faultsUsed,
        sawRootWave, sawRelayWave
       >>

\* Node 1 pipelines a received chunk to its descendants without re-compressing.
RelayChunk(d, c) ==
    /\ d \in {Descendants(1)[i] : i \in 1..Len(Descendants(1))}
    /\ c \in Chunks
    /\ (c \in stagedChunks[1] \/ c \in publishedChunks[1])
    /\ nodeState[1] \in {"Staging", "Published"}
    /\ nodeState[d] \in {"Idle", "Staging"}
    /\ <<1, d, c>> \notin sentMsgs
    /\ sentMsgs' = sentMsgs \cup {<<1, d, c>>}
    /\ inFlight' = inFlight \cup {<<1, d, c>>}
    /\ UNCHANGED <<
        clientReady, encodedRoots, clientEncodeCount, nodeState, stagedChunks,
        stagingExists, publishedChunks, deliveryCount, recvSources, faultsUsed,
        sawRootWave, sawRelayWave
       >>

\* Recipient accepts an in-flight chunk into its staging file.
DeliverChunk(src, n, c) ==
    /\ <<src, n, c>> \in inFlight
    /\ nodeState[n] \in {"Idle", "Staging"}
    /\ deliveryCount[n][c] < 2
    /\ LET nextDelivery == [deliveryCount EXCEPT ![n][c] = deliveryCount[n][c] + 1]
           nextSources == [recvSources EXCEPT ![n][c] = recvSources[n][c] \cup {src}]
           nextStaged == [stagedChunks EXCEPT ![n] = stagedChunks[n] \cup {c}]
       IN  /\ inFlight' = inFlight \ {<<src, n, c>>}
           /\ stagedChunks' = nextStaged
           /\ stagingExists' = [stagingExists EXCEPT ![n] = TRUE]
           /\ nodeState' = [nodeState EXCEPT ![n] = "Staging"]
           /\ deliveryCount' = nextDelivery
           /\ recvSources' = nextSources
           /\ sawRootWave' = (
                sawRootWave
                \/ \A r \in TopRoots : (\E ch \in Chunks : 0 \in nextSources[r][ch])
              )
           /\ sawRelayWave' = (
                sawRelayWave
                \/ \A d \in RelayDescendants : (\E ch \in Chunks : 1 \in nextSources[d][ch])
              )
    /\ UNCHANGED <<
        clientReady, encodedRoots, clientEncodeCount, sentMsgs,
        publishedChunks, faultsUsed
       >>

\* Mutant DupDelivery: client bypasses subtree root and resends directly to a descendant.
MutantClientDuplicateToDescendant(d, c) ==
    /\ "DupDelivery" \in Mutations
    /\ clientReady
    /\ d \in RelayDescendants
    /\ c \in Chunks
    /\ deliveryCount[d][c] = 1
    /\ nodeState[d] \in {"Staging", "Published"}
    /\ deliveryCount' = [deliveryCount EXCEPT ![d][c] = 2]
    /\ recvSources' = [recvSources EXCEPT ![d][c] = recvSources[d][c] \cup {0}]
    /\ UNCHANGED <<
        clientReady, encodedRoots, clientEncodeCount, sentMsgs, inFlight,
        nodeState, stagedChunks, stagingExists, publishedChunks, faultsUsed,
        sawRootWave, sawRelayWave
       >>

\* Atomically renames staged payload to dest[n] once all chunks verify present.
PublishComplete(n) ==
    /\ nodeState[n] = "Staging"
    /\ stagedChunks[n] = Chunks
    /\ publishedChunks' = [publishedChunks EXCEPT ![n] = stagedChunks[n]]
    /\ stagedChunks' = [stagedChunks EXCEPT ![n] = {}]
    /\ stagingExists' = [stagingExists EXCEPT ![n] = FALSE]
    /\ nodeState' = [nodeState EXCEPT ![n] = "Published"]
    /\ UNCHANGED <<
        clientReady, encodedRoots, clientEncodeCount, sentMsgs, inFlight,
        deliveryCount, recvSources, faultsUsed, sawRootWave, sawRelayWave
       >>

\* Mutant PublishPartial: publishes incomplete staging file before all chunks arrive.
MutantPublishPartial(n) ==
    /\ "PublishPartial" \in Mutations
    /\ nodeState[n] = "Staging"
    /\ stagedChunks[n] # {}
    /\ stagedChunks[n] # Chunks
    /\ publishedChunks' = [publishedChunks EXCEPT ![n] = stagedChunks[n]]
    /\ stagedChunks' = [stagedChunks EXCEPT ![n] = {}]
    /\ stagingExists' = [stagingExists EXCEPT ![n] = FALSE]
    /\ nodeState' = [nodeState EXCEPT ![n] = "Published"]
    /\ UNCHANGED <<
        clientReady, encodedRoots, clientEncodeCount, sentMsgs, inFlight,
        deliveryCount, recvSources, faultsUsed, sawRootWave, sawRelayWave
       >>

\* Bounded link/writer fault fails one non-terminal node and drops inbound frames to it.
InjectFault(n) ==
    /\ faultsUsed < MaxFaults
    /\ nodeState[n] \in {"Idle", "Staging"}
    /\ faultsUsed' = faultsUsed + 1
    /\ nodeState' = [nodeState EXCEPT ![n] = "Failed"]
    /\ inFlight' = {m \in inFlight : m[2] # n}
    /\ UNCHANGED <<
        clientReady, encodedRoots, clientEncodeCount, sentMsgs,
        stagedChunks, stagingExists, publishedChunks,
        deliveryCount, recvSources, sawRootWave, sawRelayWave
       >>

\* Descendant aborts cleanly if relay root 1 failed before delivering all chunks.
AbortDescendantOnRelayFault(d) ==
    /\ d \in RelayDescendants
    /\ nodeState[1] = "Failed"
    /\ nodeState[d] \in {"Idle", "Staging"}
    /\ ~\E c \in Chunks : <<1, d, c>> \in inFlight
    /\ stagedChunks[d] # Chunks
    /\ nodeState' = [nodeState EXCEPT ![d] = "Failed"]
    /\ UNCHANGED <<
        clientReady, encodedRoots, clientEncodeCount, sentMsgs, inFlight,
        stagedChunks, stagingExists, publishedChunks,
        deliveryCount, recvSources, faultsUsed, sawRootWave, sawRelayWave
       >>

\* Removes leftover staging state after a node aborts with a fault.
CleanStaging(n) ==
    /\ nodeState[n] = "Failed"
    /\ stagingExists[n]
    /\ stagedChunks' = [stagedChunks EXCEPT ![n] = {}]
    /\ stagingExists' = [stagingExists EXCEPT ![n] = FALSE]
    /\ UNCHANGED <<
        clientReady, encodedRoots, clientEncodeCount, sentMsgs, inFlight,
        nodeState, publishedChunks, deliveryCount, recvSources, faultsUsed,
        sawRootWave, sawRelayWave
       >>

NodeTerminal(n) ==
    nodeState[n] \in {"Published", "Failed"} /\ ~stagingExists[n]

Done ==
    /\ clientReady
    /\ \A n \in TargetNodes : NodeTerminal(n)

Next ==
    \/ \E r \in TopRoots : ClientPrepareRoot(r)
    \/ \E r \in TopRoots, c \in Chunks : ClientSendChunk(r, c)
    \/ \E d \in RelayDescendants, c \in Chunks : RelayChunk(d, c)
    \/ \E m \in inFlight : DeliverChunk(m[1], m[2], m[3])
    \/ \E d \in RelayDescendants, c \in Chunks : MutantClientDuplicateToDescendant(d, c)
    \/ \E n \in TargetNodes : PublishComplete(n)
    \/ \E n \in TargetNodes : MutantPublishPartial(n)
    \/ \E n \in TargetNodes : InjectFault(n)
    \/ \E d \in RelayDescendants : AbortDescendantOnRelayFault(d)
    \/ \E n \in TargetNodes : CleanStaging(n)
    \/ (Done /\ UNCHANGED vars)

Spec == Init /\ [][Next]_vars

SingleClientEncodeBound ==
    clientEncodeCount <= 1

NoPartialFilePublished ==
    \A n \in TargetNodes : (publishedChunks[n] = {} \/ publishedChunks[n] = Chunks)

UniqueParentDelivery ==
    \A n \in TargetNodes, c \in Chunks :
        /\ deliveryCount[n][c] <= 1
        /\ recvSources[n][c] \subseteq {AssignedParent(n)}

NoStagingLeftAfterPublish ==
    \A n \in TargetNodes : nodeState[n] = "Published" => (~stagingExists[n] /\ stagedChunks[n] = {})

ReachWitnessNotFound ==
    ~(clientEncodeCount = 1
      /\ sawRootWave
      /\ sawRelayWave
      /\ faultsUsed = 0
      /\ \A n \in TargetNodes : (nodeState[n] = "Published"
                                 /\ publishedChunks[n] = Chunks
                                 /\ ~stagingExists[n]))
=============================================================================
