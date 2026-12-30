/-!
# TLS 1.3 handshake binding, AEAD nonce injectivity, SPANK crash isolation, and X11 relay

Models and verifies four transport and execution isolation guarantees:

1. RFC 8446 TLS 1.3 server handshake state machine:
   - `downgrade_below_tls13_rejected`: any `ClientHello` lacking `0x0304` transitions
     strictly to `aborted` and can never reach `established`.
   - `established_implies_transcript_bound_finished`: reaching `established` implies client
     `Finished` MAC matched `expectedFinished(handshakeSecret, serverTranscript)`, and
     under MAC transcript injectivity both peers share the exact same transcript digest.
2. Per-record AEAD nonce construction (`BitVec 96`):
   - `seq_nonce_injective`: for any fixed 96-bit `iv`, distinct sequence numbers
     `seq1 ≠ seq2` below `2^64` produce distinct AEAD nonces (no nonce reuse).
3. Out-of-process SPANK hook execution isolation:
   - `spank_crash_or_timeout_preserves_daemon_invariant`: `ok`, `exitError`, `signaled`,
     and `timedOutKilled` all preserve `DaemonState.invariant` and exact daemon state, and
     `required = true` failure transitions to `abortedBeforeExec` with zero user tasks run.
4. Per-job X11 proxy-cookie isolation:
   - `x11_proxy_cookie_uid_and_token_isolation`: node X11 relay accepts iff
     `peerUid = ctx.ownerUid ∧ presentedCookie = ctx.proxyCookie`, and `upstreamRealCookie`
     never appears in `nodeDiskCookies`.
-/

namespace Purr.Tls13AndIsolation

/-! ## 1. RFC 8446 TLS 1.3 Server Handshake State Machine -/

/-- RFC 8446 TLS 1.3 wire version identifier (`0x0304`). -/
def tls13Version : Nat := 0x0304

/-- ClientHello fields inspected by the TLS 1.3 version negotiation check. -/
structure ClientHello where
  supportedVersions : List Nat
  clientRandom : Nat
  cipherSuites : List Nat
  deriving DecidableEq, Repr

/-- Client Finished wire message carrying only the computed MAC tag. -/
structure ClientFinished where
  mac : Nat
  deriving DecidableEq, Repr

/-- Server handshake state machine (`AwaitClientHello → SentServerFlight → Established | Aborted`). -/
inductive HandshakeState where
  | awaitClientHello
  | sentServerFlight (handshakeSecret : Nat) (serverTranscript : Nat)
  | established (handshakeSecret : Nat) (serverTranscript : Nat) (clientFinishedMac : Nat)
  | aborted (reason : String)
  deriving DecidableEq, Repr

/-- Events processed by the TLS 1.3 server state machine. -/
inductive HandshakeEvent where
  | recvClientHello (ch : ClientHello)
  | recvClientFinished (cf : ClientFinished)
  deriving DecidableEq, Repr

/-- Check membership of `v` in `vs` as a `Bool`. -/
def hasVersion (v : Nat) : List Nat → Bool
  | [] => false
  | x :: rest => (x == v) || hasVersion v rest

theorem hasVersion_iff_mem (v : Nat) (vs : List Nat) :
    hasVersion v vs = true ↔ v ∈ vs := by
  induction vs with
  | nil => simp [hasVersion]
  | cons x rest ih =>
    simp only [hasVersion, Bool.or_eq_true, beq_iff_eq, List.mem_cons, ih]
    exact Iff.intro
      (fun h => h.elim (fun heq => Or.inl heq.symm) Or.inr)
      (fun h => h.elim (fun heq => Or.inl heq.symm) Or.inr)

/-- Expected client `Finished` MAC parameterized by the HMAC function. -/
def expectedFinished (macFn : Nat → Nat → Nat) (handshakeSecret transcript : Nat) : Nat :=
  macFn handshakeSecret transcript

/-- Advance on `ClientHello`, rejecting any peer that does not advertise TLS 1.3 (`0x0304`). -/
def stepClientHello (hashFn : ClientHello → Nat) (deriveSecret : Nat → Nat)
    (st : HandshakeState) (ch : ClientHello) : HandshakeState :=
  match st with
  | .awaitClientHello =>
    if hasVersion tls13Version ch.supportedVersions then
      let tx := hashFn ch
      .sentServerFlight (deriveSecret tx) tx
    else
      .aborted "unsupported TLS version below 1.3"
  | _ => .aborted "unexpected ClientHello"

/-- Advance on `ClientFinished`, requiring exact match against `expectedFinished`. -/
def stepClientFinished (macFn : Nat → Nat → Nat)
    (st : HandshakeState) (cf : ClientFinished) : HandshakeState :=
  match st with
  | .sentServerFlight secret serverTx =>
    if cf.mac == expectedFinished macFn secret serverTx then
      .established secret serverTx cf.mac
    else
      .aborted "Finished MAC mismatch"
  | _ => .aborted "unexpected Finished"

/-- Single handshake transition step. -/
def stepHandshake (hashFn : ClientHello → Nat) (deriveSecret : Nat → Nat)
    (macFn : Nat → Nat → Nat) (st : HandshakeState) : HandshakeEvent → HandshakeState
  | .recvClientHello ch => stepClientHello hashFn deriveSecret st ch
  | .recvClientFinished cf => stepClientFinished macFn st cf

/-- Execute a finite sequence of handshake events. -/
def runHandshake (hashFn : ClientHello → Nat) (deriveSecret : Nat → Nat)
    (macFn : Nat → Nat → Nat) (st : HandshakeState) : List HandshakeEvent → HandshakeState
  | [] => st
  | ev :: rest => runHandshake hashFn deriveSecret macFn (stepHandshake hashFn deriveSecret macFn st ev) rest

private theorem aborted_is_absorbing (hashFn : ClientHello → Nat) (deriveSecret : Nat → Nat)
    (macFn : Nat → Nat → Nat) (reason : String) (evs : List HandshakeEvent) :
    ∃ r, runHandshake hashFn deriveSecret macFn (.aborted reason) evs = .aborted r := by
  induction evs generalizing reason with
  | nil => exact ⟨reason, rfl⟩
  | cons ev rest ih =>
    cases ev with
    | recvClientHello _ => exact ih "unexpected ClientHello"
    | recvClientFinished _ => exact ih "unexpected Finished"

/-- Any `ClientHello` lacking `0x0304` in `supportedVersions` transitions strictly to `aborted`
and can never reach `established` under any subsequent sequence of events. -/
theorem downgrade_below_tls13_rejected (hashFn : ClientHello → Nat) (deriveSecret : Nat → Nat)
    (macFn : Nat → Nat → Nat) (ch : ClientHello) (rest : List HandshakeEvent)
    (hno13 : tls13Version ∉ ch.supportedVersions) :
    stepClientHello hashFn deriveSecret .awaitClientHello ch =
      .aborted "unsupported TLS version below 1.3" ∧
      ∀ s tx m,
        runHandshake hashFn deriveSecret macFn .awaitClientHello
          (.recvClientHello ch :: rest) ≠ .established s tx m := by
  have hf : ¬ (hasVersion tls13Version ch.supportedVersions = true) :=
    fun h => hno13 ((hasVersion_iff_mem tls13Version ch.supportedVersions).mp h)
  have hstep : stepClientHello hashFn deriveSecret .awaitClientHello ch =
      .aborted "unsupported TLS version below 1.3" := by
    simp only [stepClientHello, ite_eq_right hf]
  refine ⟨hstep, ?_⟩
  intro s tx m hest
  change runHandshake hashFn deriveSecret macFn
    (stepClientHello hashFn deriveSecret .awaitClientHello ch) rest = .established s tx m at hest
  rw [hstep] at hest
  obtain ⟨r, hab⟩ := aborted_is_absorbing hashFn deriveSecret macFn
    "unsupported TLS version below 1.3" rest
  rw [hab] at hest
  cases hest

private theorem established_invariant_step (hashFn : ClientHello → Nat) (deriveSecret : Nat → Nat)
    (macFn : Nat → Nat → Nat) (st : HandshakeState) (ev : HandshakeEvent)
    (hinv : ∀ s tx m, st = .established s tx m → m = expectedFinished macFn s tx) :
    ∀ s tx m, stepHandshake hashFn deriveSecret macFn st ev = .established s tx m →
      m = expectedFinished macFn s tx := by
  intro s tx m hest
  cases ev with
  | recvClientHello ch =>
    cases st with
    | awaitClientHello =>
      simp only [stepHandshake, stepClientHello] at hest
      by_cases hv : hasVersion tls13Version ch.supportedVersions = true
      · rw [ite_eq_left hv] at hest; cases hest
      · rw [ite_eq_right hv] at hest; cases hest
    | sentServerFlight _ _ => cases hest
    | established _ _ _ => cases hest
    | aborted _ => cases hest
  | recvClientFinished cf =>
    cases st with
    | awaitClientHello => cases hest
    | aborted _ => cases hest
    | established _ _ _ => cases hest
    | sentServerFlight secret serverTx =>
      simp only [stepHandshake, stepClientFinished] at hest
      by_cases hmac : (cf.mac == expectedFinished macFn secret serverTx) = true
      · rw [ite_eq_left hmac] at hest
        cases hest
        exact eq_of_beq hmac
      · rw [ite_eq_right hmac] at hest
        cases hest

/-- Reaching `established` guarantees the client `Finished` MAC matched
`expectedFinished macFn secret serverTx`, and for any peer tag formed over `clientTx`,
transcript-binding injectivity of `macFn secret` forces `clientTx = serverTx`. -/
theorem established_implies_transcript_bound_finished
    (hashFn : ClientHello → Nat) (deriveSecret : Nat → Nat) (macFn : Nat → Nat → Nat)
    (evs : List HandshakeEvent) (secret serverTx clientMac clientTx : Nat)
    (hest : runHandshake hashFn deriveSecret macFn .awaitClientHello evs =
      .established secret serverTx clientMac)
    (hpeerTag : clientMac = expectedFinished macFn secret clientTx)
    (hmacInj : ∀ t1 t2, macFn secret t1 = macFn secret t2 → t1 = t2) :
    clientMac = expectedFinished macFn secret serverTx ∧ clientTx = serverTx := by
  have hall : ∀ (st : HandshakeState) (es : List HandshakeEvent),
      (∀ s tx m, st = .established s tx m → m = expectedFinished macFn s tx) →
      ∀ s tx m, runHandshake hashFn deriveSecret macFn st es = .established s tx m →
        m = expectedFinished macFn s tx := by
    intro st es
    induction es generalizing st with
    | nil => exact id
    | cons ev rest ih =>
      intro hinv
      exact ih (stepHandshake hashFn deriveSecret macFn st ev)
        (established_invariant_step hashFn deriveSecret macFn st ev hinv)
  have hmatch : clientMac = expectedFinished macFn secret serverTx :=
    hall .awaitClientHello evs (by intro _ _ _ h; cases h) secret serverTx clientMac hest
  have htx : clientTx = serverTx := hmacInj clientTx serverTx (by
    change expectedFinished macFn secret clientTx = expectedFinished macFn secret serverTx
    rw [← hpeerTag, hmatch])
  exact ⟨hmatch, htx⟩

-- Concrete downgrade and MAC-mismatch negative witnesses.
private example :
    let hashFn : ClientHello → Nat := fun ch => ch.clientRandom
    let derive : Nat → Nat := fun tx => tx + 17
    let macFn : Nat → Nat → Nat := fun s tx => s * 31 + tx
    let tls12 : ClientHello := { supportedVersions := [0x0303], clientRandom := 5, cipherSuites := [1] }
    let tls13 : ClientHello := { supportedVersions := [0x0303, 0x0304], clientRandom := 5, cipherSuites := [1] }
    stepClientHello hashFn derive .awaitClientHello tls12 =
      .aborted "unsupported TLS version below 1.3" ∧
      runHandshake hashFn derive macFn .awaitClientHello
        [.recvClientHello tls13, .recvClientFinished { mac := 0 }] =
        .aborted "Finished MAC mismatch" ∧
      runHandshake hashFn derive macFn .awaitClientHello
        [.recvClientHello tls13, .recvClientFinished { mac := macFn (derive 5) 5 }] =
        .established (derive 5) 5 (macFn (derive 5) 5) := by
  decide

/-! ## 2. Per-record AEAD Nonce Injectivity (RFC 8446 §5.3) -/

/-- Construct a 96-bit TLS 1.3 record AEAD nonce by XORing the static IV with the
zero-padded 64-bit record sequence number. -/
def makeNonce (iv : BitVec 96) (seq : Nat) : BitVec 96 :=
  iv ^^^ BitVec.ofNat 96 seq

/-- For any fixed 96-bit `iv`, distinct 64-bit record sequence numbers yield distinct AEAD
nonces (zero nonce reuse before sequence wrap). -/
theorem seq_nonce_injective (iv : BitVec 96) (seq1 seq2 : Nat)
    (h1 : seq1 < 2 ^ 64) (h2 : seq2 < 2 ^ 64)
    (hne : seq1 ≠ seq2) :
    makeNonce iv seq1 ≠ makeNonce iv seq2 := by
  intro heq
  unfold makeNonce at heq
  have hxor : iv ^^^ (iv ^^^ BitVec.ofNat 96 seq1) = iv ^^^ (iv ^^^ BitVec.ofNat 96 seq2) :=
    congrArg (iv ^^^ ·) heq
  have cancel : ∀ x : BitVec 96, iv ^^^ (iv ^^^ x) = x := fun x => by
    rw [← BitVec.xor_assoc, BitVec.xor_self, BitVec.zero_xor]
  rw [cancel, cancel] at hxor
  have hnat : (BitVec.ofNat 96 seq1).toNat = (BitVec.ofNat 96 seq2).toNat :=
    congrArg BitVec.toNat hxor
  simp only [BitVec.toNat_ofNat] at hnat
  have hpow : (2 : Nat) ^ 64 < 2 ^ 96 := by decide
  rw [Nat.mod_eq_of_lt (Nat.lt_trans h1 hpow),
      Nat.mod_eq_of_lt (Nat.lt_trans h2 hpow)] at hnat
  exact hne hnat

/-- Negative witness: without the `< 2^64` sequence cap, wrapping past `2^96` reuses nonce 0. -/
theorem refuted_nonce_without_seq_cap (iv : BitVec 96) :
    makeNonce iv 0 = makeNonce iv (2 ^ 96) := by
  have hz : BitVec.ofNat 96 (2 ^ 96) = BitVec.ofNat 96 0 := by
    apply BitVec.eq_of_toNat_eq
    simp only [BitVec.toNat_ofNat, Nat.mod_self, Nat.zero_mod]
  simp only [makeNonce, hz]

/-! ## 3. Out-of-process SPANK Hook Crash / Timeout Isolation -/

/-- Outcome observed by the node daemon waiting on an isolated SPANK child process. -/
inductive PluginOutcome where
  | ok
  | exitError (code : Nat)
  | signaled (sig : Nat)
  | timedOutKilled
  deriving DecidableEq, Repr

/-- Job launch gate controlled by SPANK hook completion. -/
inductive JobLaunchState where
  | readyToExec
  | abortedBeforeExec (reason : String)
  deriving DecidableEq, Repr

/-- Node daemon health and resource-accounting state. -/
structure DaemonState where
  healthy : Bool
  totalCapacity : Nat
  reservedCapacity : Nat
  runningTasks : Nat
  deriving DecidableEq, Repr

/-- Daemon health and resource-conservation invariant. -/
def DaemonState.invariant (d : DaemonState) : Prop :=
  d.healthy = true ∧ d.reservedCapacity ≤ d.totalCapacity

/-- Result of executing one SPANK plugin hook in a separate child process. -/
structure HookExecResult where
  daemon : DaemonState
  jobState : JobLaunchState
  deriving DecidableEq, Repr

/-- Execute a SPANK hook out-of-process: child failures never mutate daemon state, and
failures of `required = true` plugins abort the job before launching user tasks. -/
def runSpankHook (daemon : DaemonState) (required : Bool) (outcome : PluginOutcome) :
    HookExecResult :=
  match outcome with
  | .ok => { daemon := daemon, jobState := .readyToExec }
  | .exitError _ =>
    if required then
      { daemon := daemon, jobState := .abortedBeforeExec "required SPANK plugin exited nonzero" }
    else
      { daemon := daemon, jobState := .readyToExec }
  | .signaled _ =>
    if required then
      { daemon := daemon, jobState := .abortedBeforeExec "required SPANK plugin killed by signal" }
    else
      { daemon := daemon, jobState := .readyToExec }
  | .timedOutKilled =>
    if required then
      { daemon := daemon,
        jobState := .abortedBeforeExec "required SPANK plugin timed out and was killed" }
    else
      { daemon := daemon, jobState := .readyToExec }

/-- User-task exec gate: runs a task only when the preceding hook stage returned `readyToExec`. -/
def execUserTask (res : HookExecResult) : HookExecResult :=
  match res.jobState with
  | .readyToExec => { res with daemon := { res.daemon with runningTasks := res.daemon.runningTasks + 1 } }
  | .abortedBeforeExec _ => res

/-- Regardless of plugin outcome (`ok`, `exitError`, `signaled`, `timedOutKilled`),
daemon health and resource conservation are preserved unchanged; any failure of a
`required = true` plugin transitions to `abortedBeforeExec` without running user tasks. -/
theorem spank_crash_or_timeout_preserves_daemon_invariant
    (daemon : DaemonState) (required : Bool) (outcome : PluginOutcome)
    (hinv : daemon.invariant) :
    let res := runSpankHook daemon required outcome
    res.daemon.invariant ∧
      res.daemon = daemon ∧
      (required = true → outcome ≠ .ok →
        ∃ reason, res.jobState = .abortedBeforeExec reason ∧
          (execUserTask res).daemon.runningTasks = daemon.runningTasks) := by
  cases outcome with
  | ok =>
    exact ⟨hinv, rfl, fun _ hne => absurd rfl hne⟩
  | exitError _ =>
    cases required with
    | false => exact ⟨hinv, rfl, fun hr _ => by cases hr⟩
    | true => exact ⟨hinv, rfl, fun _ _ => ⟨_, rfl, rfl⟩⟩
  | signaled _ =>
    cases required with
    | false => exact ⟨hinv, rfl, fun hr _ => by cases hr⟩
    | true => exact ⟨hinv, rfl, fun _ _ => ⟨_, rfl, rfl⟩⟩
  | timedOutKilled =>
    cases required with
    | false => exact ⟨hinv, rfl, fun hr _ => by cases hr⟩
    | true => exact ⟨hinv, rfl, fun _ _ => ⟨_, rfl, rfl⟩⟩

-- Concrete SIGSEGV (11) and timeout witnesses.
private example :
    let d : DaemonState := { healthy := true, totalCapacity := 64, reservedCapacity := 16, runningTasks := 2 }
    let rSegv := runSpankHook d true (.signaled 11)
    let rOpt := runSpankHook d false (.signaled 11)
    rSegv.daemon = d ∧
      (execUserTask rSegv).daemon.runningTasks = 2 ∧
      rOpt.jobState = .readyToExec ∧
      (execUserTask rOpt).daemon.runningTasks = 3 := by
  decide

/-! ## 4. Per-job X11 Proxy-Cookie Isolation -/

/-- Node-side X11 proxy context for one job. `upstreamRealCookie` is never written to
`nodeDiskCookies`. -/
structure JobX11Context where
  jobId : Nat
  ownerUid : Nat
  proxyCookie : Nat
  upstreamRealCookie : Nat
  nodeDiskCookies : List Nat
  hNoRealOnDisk : upstreamRealCookie ∉ nodeDiskCookies
  deriving Repr

/-- Decision returned by the node X11 relay listener. -/
inductive X11RelayDecision where
  | accept
  | rejectUidMismatch
  | rejectCookieMismatch
  deriving DecidableEq, Repr

/-- Construct a node X11 context persisting only a fresh proxy cookie distinct from the
upstream real cookie. -/
def provisionJobX11 (jobId ownerUid proxyCookie upstreamRealCookie : Nat)
    (hFresh : proxyCookie ≠ upstreamRealCookie) : JobX11Context :=
  { jobId := jobId
    ownerUid := ownerUid
    proxyCookie := proxyCookie
    upstreamRealCookie := upstreamRealCookie
    nodeDiskCookies := [proxyCookie]
    hNoRealOnDisk := by
      intro hmem
      simp only [List.mem_cons, List.not_mem_nil, or_false] at hmem
      exact hFresh hmem.symm }

/-- Authenticate an incoming X11 relay connection by both peer UID and per-job proxy cookie. -/
def x11RelayCheck (ctx : JobX11Context) (peerUid presentedCookie : Nat) :
    X11RelayDecision :=
  if peerUid != ctx.ownerUid then
    .rejectUidMismatch
  else if presentedCookie != ctx.proxyCookie then
    .rejectCookieMismatch
  else
    .accept

/-- The node X11 relay accepts iff `peerUid = ctx.ownerUid ∧ presentedCookie = ctx.proxyCookie`,
and the node's on-disk cookie store never contains `ctx.upstreamRealCookie`. -/
theorem x11_proxy_cookie_uid_and_token_isolation
    (ctx : JobX11Context) (peerUid presentedCookie : Nat) :
    (x11RelayCheck ctx peerUid presentedCookie = .accept ↔
      peerUid = ctx.ownerUid ∧ presentedCookie = ctx.proxyCookie) ∧
      ctx.upstreamRealCookie ∉ ctx.nodeDiskCookies := by
  refine ⟨?_, ctx.hNoRealOnDisk⟩
  unfold x11RelayCheck
  by_cases hUid : peerUid = ctx.ownerUid
  · have hUidBne : (peerUid != ctx.ownerUid) = false := by
      rw [hUid]
      simp only [bne, beq_self_eq_true, Bool.not_true]
    rw [hUidBne]
    simp only [Bool.false_eq_true, ite_false]
    by_cases hTok : presentedCookie = ctx.proxyCookie
    · have hTokBne : (presentedCookie != ctx.proxyCookie) = false := by
        rw [hTok]
        simp only [bne, beq_self_eq_true, Bool.not_true]
      rw [hTokBne]
      simp only [Bool.false_eq_true, ite_false]
      exact Iff.intro (fun _ => ⟨hUid, hTok⟩) (fun _ => trivial)
    · have hTokBne : (presentedCookie != ctx.proxyCookie) = true := bne_iff_ne.mpr hTok
      rw [ite_eq_left hTokBne]
      exact Iff.intro (fun h => by cases h) (fun ⟨_, hEq⟩ => absurd hEq hTok)
  · have hUidBne : (peerUid != ctx.ownerUid) = true := bne_iff_ne.mpr hUid
    rw [ite_eq_left hUidBne]
    exact Iff.intro (fun h => by cases h) (fun ⟨hEq, _⟩ => absurd hEq hUid)

/-- Presenting the upstream real cookie directly to a provisioned node relay is rejected
even by the job owner. -/
theorem x11_relay_rejects_upstream_cookie
    (jobId ownerUid proxyCookie upstreamRealCookie : Nat)
    (hFresh : proxyCookie ≠ upstreamRealCookie) :
    let ctx := provisionJobX11 jobId ownerUid proxyCookie upstreamRealCookie hFresh
    x11RelayCheck ctx ownerUid upstreamRealCookie = .rejectCookieMismatch := by
  dsimp only [provisionJobX11, x11RelayCheck]
  have hUidBne : (ownerUid != ownerUid) = false := by
    simp only [bne, beq_self_eq_true, Bool.not_true]
  have hTokBne : (upstreamRealCookie != proxyCookie) = true := bne_iff_ne.mpr (Ne.symm hFresh)
  rw [ite_eq_right (by rw [hUidBne]; decide), ite_eq_left hTokBne]

-- Concrete UID/cookie isolation witness.
private example :
    let ctx := provisionJobX11 77 1000 0xABCD 0xDEAD (by decide)
    x11RelayCheck ctx 1000 0xABCD = .accept ∧
      x11RelayCheck ctx 1001 0xABCD = .rejectUidMismatch ∧
      x11RelayCheck ctx 1000 0xDEAD = .rejectCookieMismatch := by
  decide

end Purr.Tls13AndIsolation
