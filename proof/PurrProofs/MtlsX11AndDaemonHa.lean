/-!
# TLS 1.3 mTLS dual-transcript binding, multiplexed X11 relay, and daemon HA failover

Models and verifies three live cluster security and durability boundaries:

1. TLS 1.3 `mTLS` dual-transcript binding (`acceptMtls`):
   - `mtls_accept_implies_full_binding`: acceptance binds TLS 1.3 cipher suite,
     `ServerCertVerify`, trusted client CA chain, `ClientCertVerify`, and full-transcript
     `Finished` MAC.
   - `mtls_rejects_untrusted_ca`, `mtls_rejects_bad_client_verify`, `mtls_rejects_legacy_suite`.
   - `mtls_client_identity_non_equivocation`: signature/transcript binding rules out
     swapping client identities.
   - `mtls_cipher_downgrade_detected`: replaying a `Finished` tag computed for one suite
     (`AES-128-GCM-SHA256` vs `AES-256-GCM-SHA384`) under another is rejected.

2. Multiplexed step-protocol X11 channel table (`routeX11Data`, `acceptX11Setup`, `teardownStepX11`):
   - `x11_cross_channel_isolation`: routing bytes to channel `ch` leaves every `ch' ≠ ch` unchanged.
   - `x11_setup_iff_uid_and_cookie`: setup succeeds iff `uid = ownerUid`, constant-time cookie
     matches `proxyCookie`, and channel ID is unused.
   - `x11_xauthority_no_real_cookie` and `x11_xauthority_zero_real_bytes`: compute-node
     `Xauthority` excludes the upstream real cookie.
   - `x11_teardown_closes_all`: step exit closes every channel (`openChannels = []`).

3. Live `purr-daemon` HA and CLI `Controller::connect` causal failover:
   - `failover_causal_ryw_monotonic`: selecting endpoints with `commitSeq ≥ minSeq` enforces
     strict Read-Your-Writes monotonicity.
   - `promotion_preserves_committed_jobs`: standby promotion requires strictly newer epoch
     and `standbySeq ≥ committedSeq`.
   - `wal_rotation_preserves_all_committed_frames`: pre-zeroed `FS_NOCOW_FL` WAL segment
     rotation preserves every previously committed frame in exact order.
-/

namespace Purr.MtlsX11AndDaemonHa

/-! ## Shared helpers -/

/-- Decidable `Nat` membership test. -/
def memNat (x : Nat) : List Nat → Bool
  | [] => false
  | y :: rest => (x == y) || memNat x rest

theorem memNat_iff_mem (x : Nat) (xs : List Nat) :
    memNat x xs = true ↔ x ∈ xs := by
  induction xs with
  | nil => simp only [memNat, Bool.false_eq_true, List.not_mem_nil]
  | cons y rest ih =>
    simp only [memNat, Bool.or_eq_true, beq_iff_eq, List.mem_cons, ih]

/-- Structural byte-list equality check mirroring constant-time cookie comparison. -/
def ctEqBytes : List Nat → List Nat → Bool
  | [], [] => true
  | x :: xs, y :: ys => (x == y) && ctEqBytes xs ys
  | _, _ => false

/-- `ctEqBytes` returns `true` iff both byte lists are equal. -/
theorem ctEqBytes_iff_eq (a b : List Nat) :
    ctEqBytes a b = true ↔ a = b := by
  induction a generalizing b with
  | nil =>
    cases b with
    | nil => simp only [ctEqBytes]
    | cons _ _ =>
      simp only [ctEqBytes]
      constructor
      · intro h; cases h
      · intro h; cases h
  | cons x xs ih =>
    cases b with
    | nil =>
      simp only [ctEqBytes]
      constructor
      · intro h; cases h
      · intro h; cases h
    | cons y ys =>
      simp only [ctEqBytes, Bool.and_eq_true, beq_iff_eq, ih, List.cons.injEq]

/-! ## 1. TLS 1.3 `mTLS` dual-transcript binding and cipher-suite downgrade detection -/

/-- Cipher suites considered during TLS 1.3 `mTLS` negotiation. -/
inductive CipherSuite where
  | aes128GcmSha256
  | aes256GcmSha384
  | legacyTls12Cbc
  deriving DecidableEq, Repr

/-- Only TLS 1.3 AEAD suites are accepted. -/
def isTls13Suite : CipherSuite → Bool
  | .aes128GcmSha256 => true
  | .aes256GcmSha384 => true
  | .legacyTls12Cbc => false

/-- Transcript elements bound into `ServerCertVerify`, `ClientCertVerify`, and `Finished`. -/
structure MtlsTranscript where
  suite : CipherSuite
  clientHello : Nat
  serverFlight : Nat
  clientCert : Nat
  deriving DecidableEq, Repr

/-- Messages inspected by the `mTLS` server verifier. -/
structure MtlsHandshake where
  tx : MtlsTranscript
  serverCertVerify : Nat
  clientCertChain : List Nat
  clientCertVerify : Nat
  finishedMac : Nat
  deriving DecidableEq, Repr

/-- Outcome of verifying an `mTLS` handshake. -/
inductive MtlsDecision where
  | accepted (clientId : Nat) (suite : CipherSuite)
  | rejectSuite
  | rejectServerVerify
  | rejectUntrustedCa
  | rejectClientVerify
  | rejectFinishedMac
  deriving DecidableEq, Repr

/-- Cryptographic primitives parameterizing the `mTLS` verification decision. -/
structure MtlsCrypto where
  serverTxHash : CipherSuite → Nat → Nat → Nat
  clientTxHash : CipherSuite → Nat → Nat → Nat → Nat
  verifyServerSig : Nat → Nat → Bool
  verifyClientSig : Nat → Nat → Nat → Bool
  finishedTag : CipherSuite → Nat → Nat → Nat → Nat

/-- Dual-transcript `mTLS` handshake admission check. -/
def acceptMtls (crypto : MtlsCrypto) (trustedCa : Nat) (h : MtlsHandshake) : MtlsDecision :=
  if !isTls13Suite h.tx.suite then
    .rejectSuite
  else if !crypto.verifyServerSig (crypto.serverTxHash h.tx.suite h.tx.clientHello h.tx.serverFlight)
      h.serverCertVerify then
    .rejectServerVerify
  else if !memNat trustedCa h.clientCertChain then
    .rejectUntrustedCa
  else if !crypto.verifyClientSig h.tx.clientCert
      (crypto.clientTxHash h.tx.suite h.tx.clientHello h.tx.serverFlight h.tx.clientCert)
      h.clientCertVerify then
    .rejectClientVerify
  else if h.finishedMac !=
      crypto.finishedTag h.tx.suite h.tx.clientHello h.tx.serverFlight h.tx.clientCert then
    .rejectFinishedMac
  else
    .accepted h.tx.clientCert h.tx.suite

/-- Accepting an `mTLS` handshake establishes TLS 1.3 suite, valid `ServerCertVerify`, trusted
client CA chain, valid `ClientCertVerify`, and matching full-transcript `Finished` MAC. -/
theorem mtls_accept_implies_full_binding (crypto : MtlsCrypto) (trustedCa : Nat)
    (h : MtlsHandshake) (cid : Nat) (suite : CipherSuite)
    (hok : acceptMtls crypto trustedCa h = .accepted cid suite) :
    cid = h.tx.clientCert ∧
      suite = h.tx.suite ∧
      isTls13Suite suite = true ∧
      crypto.verifyServerSig
        (crypto.serverTxHash h.tx.suite h.tx.clientHello h.tx.serverFlight)
        h.serverCertVerify = true ∧
      trustedCa ∈ h.clientCertChain ∧
      crypto.verifyClientSig h.tx.clientCert
        (crypto.clientTxHash h.tx.suite h.tx.clientHello h.tx.serverFlight h.tx.clientCert)
        h.clientCertVerify = true ∧
      h.finishedMac =
        crypto.finishedTag h.tx.suite h.tx.clientHello h.tx.serverFlight h.tx.clientCert := by
  unfold acceptMtls at hok
  by_cases hsu : isTls13Suite h.tx.suite = true
  · rw [hsu] at hok
    simp only [Bool.not_true, Bool.false_eq_true, ite_false] at hok
    by_cases hsv : crypto.verifyServerSig
        (crypto.serverTxHash h.tx.suite h.tx.clientHello h.tx.serverFlight)
        h.serverCertVerify = true
    · rw [hsv] at hok
      simp only [Bool.not_true, Bool.false_eq_true, ite_false] at hok
      by_cases hca : memNat trustedCa h.clientCertChain = true
      · rw [hca] at hok
        simp only [Bool.not_true, Bool.false_eq_true, ite_false] at hok
        by_cases hcv : crypto.verifyClientSig h.tx.clientCert
            (crypto.clientTxHash h.tx.suite h.tx.clientHello h.tx.serverFlight h.tx.clientCert)
            h.clientCertVerify = true
        · rw [hcv] at hok
          simp only [Bool.not_true, Bool.false_eq_true, ite_false] at hok
          by_cases hfin : (h.finishedMac !=
              crypto.finishedTag h.tx.suite h.tx.clientHello h.tx.serverFlight h.tx.clientCert) =
              true
          · rw [ite_eq_left hfin] at hok
            cases hok
          · rw [ite_eq_right hfin] at hok
            have heq := MtlsDecision.accepted.inj hok
            have hcid : h.tx.clientCert = cid := heq.1
            have hsuite : h.tx.suite = suite := heq.2
            have hmac : h.finishedMac =
                crypto.finishedTag h.tx.suite h.tx.clientHello h.tx.serverFlight h.tx.clientCert := by
              by_cases he : h.finishedMac =
                  crypto.finishedTag h.tx.suite h.tx.clientHello h.tx.serverFlight h.tx.clientCert
              · exact he
              · exact absurd (bne_iff_ne.mpr he) hfin
            exact ⟨hcid.symm, hsuite.symm, hsuite ▸ hsu, hsv,
              (memNat_iff_mem trustedCa h.clientCertChain).mp hca, hcv, hmac⟩
        · have hcvf := Bool.eq_false_iff.mpr hcv
          rw [hcvf] at hok
          simp only [Bool.not_false, ↓reduceIte] at hok
          cases hok
      · have hcaf := Bool.eq_false_iff.mpr hca
        rw [hcaf] at hok
        simp only [Bool.not_false, ↓reduceIte] at hok
        cases hok
    · have hsvf := Bool.eq_false_iff.mpr hsv
      rw [hsvf] at hok
      simp only [Bool.not_false, ↓reduceIte] at hok
      cases hok
  · have hsuf := Bool.eq_false_iff.mpr hsu
    rw [hsuf] at hok
    simp only [Bool.not_false, ↓reduceIte] at hok
    cases hok

/-- Legacy non-TLS-1.3 cipher suites are always rejected immediately. -/
theorem mtls_rejects_legacy_suite (crypto : MtlsCrypto) (trustedCa : Nat) (h : MtlsHandshake)
    (hleg : h.tx.suite = .legacyTls12Cbc) :
    acceptMtls crypto trustedCa h = .rejectSuite := by
  unfold acceptMtls
  rw [hleg]
  rfl

/-- Client certificate chains lacking `trustedCa` can never be accepted. -/
theorem mtls_rejects_untrusted_ca (crypto : MtlsCrypto) (trustedCa : Nat) (h : MtlsHandshake)
    (hnoCa : trustedCa ∉ h.clientCertChain) :
    ∀ cid suite, acceptMtls crypto trustedCa h ≠ .accepted cid suite := by
  intro cid suite hok
  have hmem := (mtls_accept_implies_full_binding crypto trustedCa h cid suite hok).2.2.2.2.1
  exact hnoCa hmem

/-- Failed `ClientCertVerify` can never be accepted. -/
theorem mtls_rejects_bad_client_verify (crypto : MtlsCrypto) (trustedCa : Nat) (h : MtlsHandshake)
    (hbad : crypto.verifyClientSig h.tx.clientCert
      (crypto.clientTxHash h.tx.suite h.tx.clientHello h.tx.serverFlight h.tx.clientCert)
      h.clientCertVerify = false) :
    ∀ cid suite, acceptMtls crypto trustedCa h ≠ .accepted cid suite := by
  intro cid suite hok
  have hcv := (mtls_accept_implies_full_binding crypto trustedCa h cid suite hok).2.2.2.2.2.1
  rw [hbad] at hcv
  cases hcv

/-- Failed `ServerCertVerify` can never be accepted. -/
theorem mtls_rejects_bad_server_verify (crypto : MtlsCrypto) (trustedCa : Nat) (h : MtlsHandshake)
    (hbad : crypto.verifyServerSig
      (crypto.serverTxHash h.tx.suite h.tx.clientHello h.tx.serverFlight)
      h.serverCertVerify = false) :
    ∀ cid suite, acceptMtls crypto trustedCa h ≠ .accepted cid suite := by
  intro cid suite hok
  have hsv := (mtls_accept_implies_full_binding crypto trustedCa h cid suite hok).2.2.2.1
  rw [hbad] at hsv
  cases hsv

/-- Client-identity non-equivocation: under binding `ClientCertVerify`, two accepted handshakes
sharing the same signature and `clientTxHash` must authenticate the exact same client identity. -/
theorem mtls_client_identity_non_equivocation (crypto : MtlsCrypto) (trustedCa : Nat)
    (h1 h2 : MtlsHandshake) (cid1 cid2 : Nat) (s1 s2 : CipherSuite)
    (hok1 : acceptMtls crypto trustedCa h1 = .accepted cid1 s1)
    (hok2 : acceptMtls crypto trustedCa h2 = .accepted cid2 s2)
    (hsig : h1.clientCertVerify = h2.clientCertVerify)
    (hbind : ∀ c1 c2 tx1 tx2 sig,
      crypto.verifyClientSig c1 tx1 sig = true →
      crypto.verifyClientSig c2 tx2 sig = true →
      c1 = c2 ∧ tx1 = tx2) :
    cid1 = cid2 := by
  obtain ⟨hc1, _, _, _, _, hv1, _⟩ := mtls_accept_implies_full_binding crypto trustedCa h1 cid1 s1 hok1
  obtain ⟨hc2, _, _, _, _, hv2, _⟩ := mtls_accept_implies_full_binding crypto trustedCa h2 cid2 s2 hok2
  rw [hsig] at hv1
  exact hc1.trans ((hbind h1.tx.clientCert h2.tx.clientCert _ _ h2.clientCertVerify hv1 hv2).1.trans hc2.symm)

/-- Cipher-suite downgrade detection: if `finishedTag` distinguishes suites, replaying a
`Finished` MAC produced for `s1` under a different TLS 1.3 suite `s2` is always rejected. -/
theorem mtls_cipher_downgrade_detected (crypto : MtlsCrypto) (trustedCa : Nat)
    (h : MtlsHandshake) (sOrig : CipherSuite)
    (hdiff : sOrig ≠ h.tx.suite)
    (hsuiteTag : ∀ s1 s2 ch sf cc,
      crypto.finishedTag s1 ch sf cc = crypto.finishedTag s2 ch sf cc → s1 = s2)
    (hreplay : h.finishedMac =
      crypto.finishedTag sOrig h.tx.clientHello h.tx.serverFlight h.tx.clientCert) :
    ∀ cid suite, acceptMtls crypto trustedCa h ≠ .accepted cid suite := by
  intro cid suite hok
  have hfin := (mtls_accept_implies_full_binding crypto trustedCa h cid suite hok).2.2.2.2.2.2
  rw [hreplay] at hfin
  exact hdiff (hsuiteTag sOrig h.tx.suite h.tx.clientHello h.tx.serverFlight h.tx.clientCert hfin)

/-! ## 2. Multiplexed step-protocol X11 channel table and proxy-cookie firewall -/

/-- State of one multiplexed X11 channel inside a step session. -/
structure X11Channel where
  chanId : Nat
  ownerUid : Nat
  data : List Nat
  openFlag : Bool
  deriving DecidableEq, Repr

/-- Table of multiplexed X11 channels for one step. -/
abbrev X11Table := List X11Channel

/-- Look up channel state by ID. -/
def findChan (tbl : X11Table) (ch : Nat) : Option X11Channel :=
  tbl.find? (fun c => c.chanId == ch)

/-- Append payload bytes to open channel `ch`, leaving every other channel untouched. -/
def routeX11Data (tbl : X11Table) (ch : Nat) (bytes : List Nat) : X11Table :=
  tbl.map (fun c => if c.chanId == ch && c.openFlag then { c with data := c.data ++ bytes } else c)

/-- Authorize and open a new X11 channel only on matching UID, constant-time proxy cookie,
and unused channel ID. -/
def acceptX11Setup (tbl : X11Table) (ownerUid uid : Nat)
    (proxyCookie presented : List Nat) (newChanId : Nat) : Option X11Table :=
  if uid == ownerUid && ctEqBytes presented proxyCookie &&
      !(tbl.any (fun c => c.chanId == newChanId)) then
    some ({ chanId := newChanId, ownerUid := ownerUid, data := [], openFlag := true } :: tbl)
  else
    none

/-- Compute-node `Xauthority` stores only the fresh per-job proxy cookie. -/
def computeXauthority (proxyCookie : List Nat) : List Nat :=
  proxyCookie

/-- Close all channels at step exit. -/
def teardownStepX11 (tbl : X11Table) : X11Table :=
  tbl.map (fun c => { c with openFlag := false })

/-- Extract IDs of all channels still marked open. -/
def openChannels : X11Table → List Nat
  | [] => []
  | c :: rest => if c.openFlag then c.chanId :: openChannels rest else openChannels rest

/-- Cross-channel payload isolation: routing bytes to `ch` leaves every `ch' ≠ ch` unchanged. -/
theorem x11_cross_channel_isolation (tbl : X11Table) (ch ch' : Nat) (bytes : List Nat)
    (hne : ch' ≠ ch) :
    findChan (routeX11Data tbl ch bytes) ch' = findChan tbl ch' := by
  induction tbl with
  | nil => rfl
  | cons c rest ih =>
    unfold routeX11Data findChan at ih ⊢
    simp only [List.map_cons, List.find?_cons]
    by_cases hmatch : (c.chanId == ch') = true
    · have hcId : c.chanId = ch' := eq_of_beq hmatch
      have hneCh : (c.chanId == ch) = false := beq_false_of_ne (by rw [hcId]; exact hne)
      have hcond : (c.chanId == ch && c.openFlag) = false := by
        rw [hneCh, Bool.false_and]
      rw [hcond]
      simp only [Bool.false_eq_true, ite_false]
      rw [hmatch]
    · have hmf : (c.chanId == ch') = false := Bool.eq_false_iff.mpr hmatch
      by_cases hcond : (c.chanId == ch && c.openFlag) = true
      · rw [ite_eq_left hcond]
        dsimp only
        rw [hmf]
        simp only
        exact ih
      · rw [ite_eq_right hcond, hmf]
        simp only
        exact ih

/-- Routing data to an open channel appends `bytes` exactly to that channel's buffer. -/
theorem x11_route_open_appends_exact (tbl : X11Table) (ch : Nat) (bytes : List Nat)
    (c : X11Channel) (hfind : findChan tbl ch = some c) (hopen : c.openFlag = true) :
    findChan (routeX11Data tbl ch bytes) ch = some { c with data := c.data ++ bytes } := by
  induction tbl with
  | nil => simp [findChan] at hfind
  | cons head rest ih =>
    unfold routeX11Data findChan at ih ⊢
    unfold findChan at hfind
    simp only [List.map_cons, List.find?_cons] at hfind ⊢
    by_cases hmatch : (head.chanId == ch) = true
    · rw [hmatch] at hfind
      simp only at hfind
      have hhead : head = c := Option.some.inj hfind
      subst hhead
      have hcond : (head.chanId == ch && head.openFlag) = true := by
        rw [hmatch, hopen, Bool.and_self]
      rw [ite_eq_left hcond]
      dsimp only
      rw [hmatch]
    · have hmf : (head.chanId == ch) = false := Bool.eq_false_iff.mpr hmatch
      rw [hmf] at hfind
      simp only at hfind
      have hcond : (head.chanId == ch && head.openFlag) = false := by
        rw [hmf, Bool.false_and]
      rw [hcond]
      simp only [Bool.false_eq_true, ite_false]
      rw [hmf]
      simp only
      exact ih hfind

/-- Routing data to a closed channel leaves that channel untouched. -/
theorem x11_route_closed_noop (tbl : X11Table) (ch : Nat) (bytes : List Nat)
    (c : X11Channel) (hfind : findChan tbl ch = some c) (hclosed : c.openFlag = false) :
    findChan (routeX11Data tbl ch bytes) ch = some c := by
  induction tbl with
  | nil => simp [findChan] at hfind
  | cons head rest ih =>
    unfold routeX11Data findChan at ih ⊢
    unfold findChan at hfind
    simp only [List.map_cons, List.find?_cons] at hfind ⊢
    by_cases hmatch : (head.chanId == ch) = true
    · rw [hmatch] at hfind
      simp only at hfind
      have hhead : head = c := Option.some.inj hfind
      subst hhead
      have hcond : (head.chanId == ch && head.openFlag) = false := by
        rw [hmatch, hclosed, Bool.and_false]
      rw [hcond]
      simp only [Bool.false_eq_true, ite_false]
      rw [hmatch]
    · have hmf : (head.chanId == ch) = false := Bool.eq_false_iff.mpr hmatch
      rw [hmf] at hfind
      simp only at hfind
      have hcond : (head.chanId == ch && head.openFlag) = false := by
        rw [hmf, Bool.false_and]
      rw [hcond]
      simp only [Bool.false_eq_true, ite_false]
      rw [hmf]
      simp only
      exact ih hfind

private theorem any_chan_eq_false_iff (tbl : X11Table) (cid : Nat) :
    tbl.any (fun c => c.chanId == cid) = false ↔ ∀ c ∈ tbl, c.chanId ≠ cid := by
  induction tbl with
  | nil =>
    simp only [List.any_nil, List.not_mem_nil, false_implies, implies_true]
  | cons head rest ih =>
    simp only [List.any_cons, Bool.or_eq_false_iff, beq_eq_false_iff_ne, ih, List.mem_cons]
    constructor
    · rintro ⟨hh, hrest⟩ c hc
      cases hc with
      | inl heq => subst heq; exact hh
      | inr htail => exact hrest c htail
    · intro hall
      exact ⟨hall head (Or.inl rfl), fun c hc => hall c (Or.inr hc)⟩

/-- `acceptX11Setup` opens a channel iff UID matches owner, cookie matches, and ID is unused. -/
theorem x11_setup_iff_uid_and_cookie (tbl : X11Table) (ownerUid uid : Nat)
    (proxyCookie presented : List Nat) (newChanId : Nat) :
    (∃ tbl', acceptX11Setup tbl ownerUid uid proxyCookie presented newChanId = some tbl') ↔
      uid = ownerUid ∧ presented = proxyCookie ∧ ∀ c ∈ tbl, c.chanId ≠ newChanId := by
  unfold acceptX11Setup
  by_cases hcond :
      (uid == ownerUid && ctEqBytes presented proxyCookie &&
        !(tbl.any (fun c => c.chanId == newChanId))) = true
  · rw [ite_eq_left hcond]
    simp only [Bool.and_eq_true, beq_iff_eq, ctEqBytes_iff_eq] at hcond
    have hany : tbl.any (fun c => c.chanId == newChanId) = false := by
      cases hb : tbl.any (fun c => c.chanId == newChanId) with
      | false => rfl
      | true => rw [hb] at hcond; cases hcond.2
    exact Iff.intro
      (fun _ => ⟨hcond.1.1, hcond.1.2, (any_chan_eq_false_iff tbl newChanId).mp hany⟩)
      (fun _ => ⟨_, rfl⟩)
  · rw [ite_eq_right hcond]
    constructor
    · rintro ⟨_, h⟩
      cases h
    · intro hok
      apply absurd _ hcond
      have hany : tbl.any (fun c => c.chanId == newChanId) = false :=
        (any_chan_eq_false_iff tbl newChanId).mpr hok.2.2
      simp only [Bool.and_eq_true, beq_iff_eq, ctEqBytes_iff_eq]
      exact ⟨⟨hok.1, hok.2.1⟩, by rw [hany]; rfl⟩

/-- Mismatched peer UID is always rejected by `acceptX11Setup`. -/
theorem x11_setup_rejects_wrong_uid (tbl : X11Table) (ownerUid uid : Nat)
    (proxyCookie presented : List Nat) (newChanId : Nat) (hne : uid ≠ ownerUid) :
    acceptX11Setup tbl ownerUid uid proxyCookie presented newChanId = none := by
  cases h : acceptX11Setup tbl ownerUid uid proxyCookie presented newChanId with
  | none => rfl
  | some tbl' =>
    have hok := (x11_setup_iff_uid_and_cookie tbl ownerUid uid proxyCookie presented newChanId).mp
      ⟨tbl', h⟩
    exact absurd hok.1 hne

/-- Mismatched proxy cookie is always rejected by `acceptX11Setup`. -/
theorem x11_setup_rejects_wrong_cookie (tbl : X11Table) (ownerUid uid : Nat)
    (proxyCookie presented : List Nat) (newChanId : Nat) (hne : presented ≠ proxyCookie) :
    acceptX11Setup tbl ownerUid uid proxyCookie presented newChanId = none := by
  cases h : acceptX11Setup tbl ownerUid uid proxyCookie presented newChanId with
  | none => rfl
  | some tbl' =>
    have hok := (x11_setup_iff_uid_and_cookie tbl ownerUid uid proxyCookie presented newChanId).mp
      ⟨tbl', h⟩
    exact absurd hok.2.1 hne

/-- Compute-node `Xauthority` never holds the upstream real cookie when `proxyCookie ≠ realCookie`. -/
theorem x11_xauthority_no_real_cookie (proxyCookie realCookie : List Nat)
    (hfresh : proxyCookie ≠ realCookie) :
    realCookie ∉ [computeXauthority proxyCookie] := by
  intro hmem
  simp only [computeXauthority, List.mem_cons, List.not_mem_nil, or_false] at hmem
  exact hfresh hmem.symm

/-- When proxy and real cookies are byte-disjoint, zero bytes of `realCookie` enter `Xauthority`. -/
theorem x11_xauthority_zero_real_bytes (proxyCookie realCookie : List Nat)
    (hdisj : ∀ b ∈ realCookie, b ∉ proxyCookie) :
    ∀ b ∈ computeXauthority proxyCookie, b ∉ realCookie := by
  intro b hb hreal
  exact hdisj b hreal hb

/-- Step-exit teardown closes every multiplexed channel and empties `openChannels`. -/
theorem x11_teardown_closes_all (tbl : X11Table) :
    openChannels (teardownStepX11 tbl) = [] ∧
      ∀ c ∈ teardownStepX11 tbl, c.openFlag = false := by
  induction tbl with
  | nil =>
    exact ⟨rfl, fun _ hc => by cases hc⟩
  | cons head rest ih =>
    simp only [teardownStepX11, List.map_cons, openChannels, Bool.false_eq_true, ite_false]
    refine ⟨ih.1, ?_⟩
    intro c hc
    cases List.mem_cons.mp hc with
    | inl heq => subst heq; rfl
    | inr htail => exact ih.2 c htail

/-- Step-exit teardown is idempotent. -/
theorem x11_teardown_idempotent (tbl : X11Table) :
    teardownStepX11 (teardownStepX11 tbl) = teardownStepX11 tbl := by
  induction tbl with
  | nil => rfl
  | cons head rest ih =>
    simp only [teardownStepX11, List.map_cons] at ih ⊢
    exact congrArg (List.cons { head with openFlag := false }) ih

/-! ## 3. Live `purr-daemon` HA failover (`minSeq` barrier) and WAL segment rotation -/

/-- Controller endpoint candidate considered during CLI failover. -/
structure Endpoint where
  epId : Nat
  healthy : Bool
  commitSeq : Nat
  deriving DecidableEq, Repr

/-- Choose the first healthy endpoint satisfying the causal `minSeq` barrier. -/
def selectFailoverEndpoint (minSeq : Nat) : List Endpoint → Option Endpoint
  | [] => none
  | ep :: rest =>
    if ep.healthy && decide (minSeq ≤ ep.commitSeq) then some ep
    else selectFailoverEndpoint minSeq rest

/-- Live HA daemon durability state including pre-zeroed `FS_NOCOW_FL` WAL segments. -/
structure ClusterHaState where
  primaryId : Nat
  epoch : Nat
  committedSeq : Nat
  lastAckedWriteSeq : Nat
  walSegments : List (List Nat)
  activeSeg : List Nat
  deriving DecidableEq, Repr

/-- Promote a standby only for a strictly newer epoch and `standbySeq ≥ committedSeq`. -/
def promoteStandby (st : ClusterHaState) (newPrimaryId newEpoch standbySeq : Nat) :
    Option ClusterHaState :=
  if st.epoch < newEpoch && st.committedSeq ≤ standbySeq then
    some { st with primaryId := newPrimaryId, epoch := newEpoch }
  else
    none

/-- Rotate the active WAL segment into the sealed list and start a fresh pre-zeroed active segment. -/
def rotateWalSegment (st : ClusterHaState) : ClusterHaState :=
  { st with
    walSegments := st.walSegments ++ [st.activeSeg]
    activeSeg := [] }

/-- Append a newly committed frame to the active WAL segment. -/
def appendWalFrame (st : ClusterHaState) (frame : Nat) : ClusterHaState :=
  { st with activeSeg := st.activeSeg ++ [frame] }

/-- Ordered sequence of all committed frames across sealed segments and active segment. -/
def committedFrames (st : ClusterHaState) : List Nat :=
  st.walSegments.foldr (· ++ ·) [] ++ st.activeSeg

/-- Repeatedly rotate the active WAL segment `k` times. -/
def rotateNTimes : Nat → ClusterHaState → ClusterHaState
  | 0, st => st
  | k + 1, st => rotateNTimes k (rotateWalSegment st)

private theorem foldr_append_singleton (segs : List (List Nat)) (last : List Nat) :
    (segs ++ [last]).foldr (· ++ ·) [] = segs.foldr (· ++ ·) [] ++ last := by
  induction segs with
  | nil =>
    simp only [List.nil_append, List.foldr_cons, List.foldr_nil, List.append_nil]
  | cons s rest ih =>
    simp only [List.cons_append, List.foldr_cons, ih, List.append_assoc]

/-- Strict Read-Your-Writes monotonicity across CLI failover endpoints. -/
theorem failover_causal_ryw_monotonic (lastWriteSeq : Nat) (eps : List Endpoint) (ep : Endpoint)
    (hsel : selectFailoverEndpoint lastWriteSeq eps = some ep) :
    ep ∈ eps ∧ ep.healthy = true ∧ lastWriteSeq ≤ ep.commitSeq := by
  induction eps with
  | nil => simp [selectFailoverEndpoint] at hsel
  | cons head rest ih =>
    unfold selectFailoverEndpoint at hsel
    by_cases hok : (head.healthy && decide (lastWriteSeq ≤ head.commitSeq)) = true
    · rw [ite_eq_left hok] at hsel
      have heq := Option.some.inj hsel
      subst heq
      simp only [Bool.and_eq_true, decide_eq_true_eq] at hok
      exact ⟨List.mem_cons_self, hok.1, hok.2⟩
    · rw [ite_eq_right hok] at hsel
      obtain ⟨hmem, hhealthy, hseq⟩ := ih hsel
      exact ⟨List.mem_cons_of_mem head hmem, hhealthy, hseq⟩

/-- Failover skips any stale standby whose `commitSeq < minSeq`. -/
theorem failover_skips_stale_standby (minSeq : Nat) (ep : Endpoint) (rest : List Endpoint)
    (hstale : ep.commitSeq < minSeq) :
    selectFailoverEndpoint minSeq (ep :: rest) = selectFailoverEndpoint minSeq rest := by
  have hbad : (ep.healthy && decide (minSeq ≤ ep.commitSeq)) = false := by
    have hd : decide (minSeq ≤ ep.commitSeq) = false := decide_eq_false (by omega)
    rw [hd, Bool.and_false]
  change (if (ep.healthy && decide (minSeq ≤ ep.commitSeq)) = true then some ep
    else selectFailoverEndpoint minSeq rest) = selectFailoverEndpoint minSeq rest
  rw [hbad]
  simp only [Bool.false_eq_true, ite_false]

/-- Failover skips any unhealthy endpoint regardless of sequence number. -/
theorem failover_skips_unhealthy_endpoint (minSeq : Nat) (ep : Endpoint) (rest : List Endpoint)
    (hdown : ep.healthy = false) :
    selectFailoverEndpoint minSeq (ep :: rest) = selectFailoverEndpoint minSeq rest := by
  have hbad : (ep.healthy && decide (minSeq ≤ ep.commitSeq)) = false := by
    rw [hdown, Bool.false_and]
  change (if (ep.healthy && decide (minSeq ≤ ep.commitSeq)) = true then some ep
    else selectFailoverEndpoint minSeq rest) = selectFailoverEndpoint minSeq rest
  rw [hbad]
  simp only [Bool.false_eq_true, ite_false]

/-- Failover returns `none` iff every endpoint is unhealthy or lags behind `minSeq`. -/
theorem failover_none_when_all_stale_or_down (minSeq : Nat) (eps : List Endpoint) :
    selectFailoverEndpoint minSeq eps = none ↔
      ∀ ep ∈ eps, ep.healthy = false ∨ ep.commitSeq < minSeq := by
  induction eps with
  | nil =>
    simp only [selectFailoverEndpoint, List.not_mem_nil, false_implies, implies_true]
  | cons ep rest ih =>
    unfold selectFailoverEndpoint
    by_cases hok : (ep.healthy && decide (minSeq ≤ ep.commitSeq)) = true
    · rw [ite_eq_left hok]
      simp only [Bool.and_eq_true, decide_eq_true_eq] at hok
      constructor
      · intro h; cases h
      · intro hall
        cases hall ep List.mem_cons_self with
        | inl hfalse => rw [hok.1] at hfalse; cases hfalse
        | inr hlt => omega
    · rw [ite_eq_right hok, ih]
      have hbad : ep.healthy = false ∨ ep.commitSeq < minSeq := by
        cases hh : ep.healthy with
        | false => exact Or.inl rfl
        | true =>
          right
          by_cases hle : minSeq ≤ ep.commitSeq
          · have ht : (ep.healthy && decide (minSeq ≤ ep.commitSeq)) = true := by
              rw [hh, decide_eq_true hle, Bool.and_self]
            exact absurd ht hok
          · omega
      constructor
      · intro hrest x hx
        cases List.mem_cons.mp hx with
        | inl heq => subst heq; exact hbad
        | inr htail => exact hrest x htail
      · intro hall x hx
        exact hall x (List.mem_cons_of_mem ep hx)

/-- Promotion preserves every previously committed and acknowledged job while advancing epoch. -/
theorem promotion_preserves_committed_jobs (st st' : ClusterHaState)
    (newPrimaryId newEpoch standbySeq : Nat)
    (hacked : st.lastAckedWriteSeq ≤ st.committedSeq)
    (hprom : promoteStandby st newPrimaryId newEpoch standbySeq = some st') :
    st.epoch < st'.epoch ∧
      st'.committedSeq = st.committedSeq ∧
      st'.lastAckedWriteSeq = st.lastAckedWriteSeq ∧
      st.lastAckedWriteSeq ≤ st'.committedSeq ∧
      st'.lastAckedWriteSeq ≤ standbySeq := by
  unfold promoteStandby at hprom
  by_cases hcond : (decide (st.epoch < newEpoch) && decide (st.committedSeq ≤ standbySeq)) = true
  · rw [ite_eq_left hcond] at hprom
    have heq := (Option.some.inj hprom).symm
    subst heq
    simp only [Bool.and_eq_true, decide_eq_true_eq] at hcond
    exact ⟨hcond.1, rfl, rfl, hacked, Nat.le_trans hacked hcond.2⟩
  · rw [ite_eq_right hcond] at hprom
    cases hprom

/-- Stale standbys (`standbySeq < committedSeq`) cannot be promoted. -/
theorem promotion_rejects_stale_standby (st : ClusterHaState)
    (newPrimaryId newEpoch standbySeq : Nat) (hstale : standbySeq < st.committedSeq) :
    promoteStandby st newPrimaryId newEpoch standbySeq = none := by
  unfold promoteStandby
  have hbad :
      ¬ ((decide (st.epoch < newEpoch) && decide (st.committedSeq ≤ standbySeq)) = true) := by
    intro h
    simp only [Bool.and_eq_true, decide_eq_true_eq] at h
    omega
  rw [ite_eq_right hbad]

/-- Promotion requires a strictly increasing epoch. -/
theorem promotion_rejects_non_increasing_epoch (st : ClusterHaState)
    (newPrimaryId newEpoch standbySeq : Nat) (hbadEp : newEpoch ≤ st.epoch) :
    promoteStandby st newPrimaryId newEpoch standbySeq = none := by
  unfold promoteStandby
  have hbad :
      ¬ ((decide (st.epoch < newEpoch) && decide (st.committedSeq ≤ standbySeq)) = true) := by
    intro h
    simp only [Bool.and_eq_true, decide_eq_true_eq] at h
    omega
  rw [ite_eq_right hbad]

/-- Rotating a pre-zeroed `FS_NOCOW_FL` WAL segment preserves every committed frame in order. -/
theorem wal_rotation_preserves_all_committed_frames (st : ClusterHaState) :
    committedFrames (rotateWalSegment st) = committedFrames st := by
  unfold committedFrames rotateWalSegment
  dsimp only
  rw [foldr_append_singleton, List.append_nil]

/-- Appending a new frame after segment rotation extends the exact committed-frame sequence. -/
theorem wal_rotation_append_preserves_prefix (st : ClusterHaState) (frame : Nat) :
    committedFrames (appendWalFrame (rotateWalSegment st) frame) =
      committedFrames st ++ [frame] := by
  unfold committedFrames appendWalFrame rotateWalSegment
  dsimp only
  rw [foldr_append_singleton, List.nil_append]

/-- Any finite number of WAL segment rotations preserves all committed frames identically. -/
theorem wal_multi_rotation_preserves_frames (k : Nat) (st : ClusterHaState) :
    committedFrames (rotateNTimes k st) = committedFrames st := by
  induction k generalizing st with
  | zero => rfl
  | succ n ih =>
    unfold rotateNTimes
    rw [ih (rotateWalSegment st), wal_rotation_preserves_all_committed_frames]

-- Concrete mTLS downgrade, X11 isolation, causal failover, and WAL rotation witnesses.
private example :
    let ep1 : Endpoint := { epId := 1, healthy := false, commitSeq := 5 }
    let ep2 : Endpoint := { epId := 2, healthy := true, commitSeq := 3 }
    let ep3 : Endpoint := { epId := 3, healthy := true, commitSeq := 5 }
    let tbl : X11Table :=
      [{ chanId := 1, ownerUid := 1000, data := [7], openFlag := true },
       { chanId := 2, ownerUid := 1000, data := [9], openFlag := true }]
    selectFailoverEndpoint 4 [ep1, ep2, ep3] = some ep3 ∧
      findChan (routeX11Data tbl 1 [8]) 2 = some { chanId := 2, ownerUid := 1000, data := [9], openFlag := true } ∧
      openChannels (teardownStepX11 tbl) = [] ∧
      committedFrames (appendWalFrame (rotateWalSegment
        { primaryId := 1, epoch := 1, committedSeq := 2, lastAckedWriteSeq := 2,
          walSegments := [[1]], activeSeg := [2] }) 3) = [1, 2, 3] := by
  decide

end Purr.MtlsX11AndDaemonHa
