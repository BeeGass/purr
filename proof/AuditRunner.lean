import Lean
import Conform.Main
import PurrProofs.Vec
import PurrProofs.Skyline
import PurrProofs.Node
import PurrProofs.Place
import PurrProofs.PlaceLaws
import PurrProofs.Shape
import PurrProofs.Sched
import PurrProofs.Ledger
import PurrProofs.Lending
import PurrProofs.Checkpoint
import PurrProofs.Preemption
import PurrProofs.Journal
import PurrProofs.ReadBarrier
import PurrProofs.Timeline
import PurrProofs.Budget
import PurrProofs.Credits
import PurrProofs.Pairing
import PurrProofs.UnifiedConfig
import PurrProofs.StructuredResult
import PurrProofs.Federation
import PurrProofs.SiteSummary
import PurrProofs.Provenance
import PurrProofs.UsageAccounting
import PurrProofs.Sizing
import PurrProofs.RankShell
import PurrProofs.BatchNodes
import PurrProofs.Accrual
import PurrProofs.AccountingBounds
import PurrProofs.DeviceAffinity
import PurrProofs.Selectors
import PurrProofs.Reorder
import PurrProofs.Flexible
import PurrProofs.Undo
import PurrProofs.Soak
import PurrProofs.Equipment
import PurrProofs.Reboot
import PurrProofs.MigLayout
import PurrProofs.Tenant
import PurrProofs.Phases
import PurrProofs.Policy
import PurrProofs.GpuMode
import PurrProofs.Sockets
import PurrProofs.Specialization
import PurrProofs.Uniform
import PurrProofs.Heterogeneous
import PurrProofs.Membership
import PurrProofs.Relocation
import PurrProofs.Fanout
import PurrProofs.CancelRelay
import PurrProofs.Pressure
import PurrProofs.Receipts
import PurrProofs.Domains
import PurrProofs.Balance
import PurrProofs.Stragglers
import PurrProofs.Invariant
import PurrProofs.Pass
import PurrProofs.Order
import PurrProofs.Shortcuts
import PurrProofs.Starvation
import PurrProofs.SweepLease
import PurrProofs.WarmPool
import PurrProofs.GpuScrub
import PurrProofs.Hospitality
import PurrProofs.Reservations
import PurrProofs.HaFailover
import PurrProofs.ReadReplicaOpt
import PurrProofs.WireAndQueueOpt
import PurrProofs.EcosystemOpt
import PurrProofs.ColumnarQueueOpt
import PurrProofs.NocowGroupCommit
import PurrProofs.Tls13AndIsolation
import PurrProofs.Lz4AndTreeBcast
import PurrProofs.HetJobResizeAndResv
import PurrProofs.MtlsX11AndDaemonHa
import PurrProofs.PipelinedTreeBcastOpt
import PurrProofs.DAsyncWalAndEventHaOpt
import PurrProofs.QuorumScan
import PurrProofs.CommitModes
import PurrProofs.FrontFiles
import PurrProofs.SharedGpuAndFastBootOpt

/-!
# Audit

Run with `lake env lean AuditRunner.lean` after `lake build`. It fails if

* a `.lean` file of the model or the program is not imported above,
* anything depends on an axiom other than `propext`, `Classical.choice` and `Quot.sound`
  (`sorry` is one), or an axiom is declared,
* a module changes what the compiler does (`extern`, `export`, `init`, `csimp`,
  `implemented_by`) or holds unsafe code other than what `partial def` generates,
* there is no theorem to audit.
-/

open Lean Meta Elab Command

private def folders : List (String × Name) := [("PurrProofs", `PurrProofs), ("Conform", `Conform)]

private def isOurs (name : Name) : Bool :=
  folders.any fun f => f.2.isPrefixOf name

/-- The axioms that `root` rests on, remembering what was found on the way. -/
private partial def axiomsOf (env : Environment) (memo : IO.Ref (NameMap NameSet)) (root : Name)
    (visiting : NameSet) : IO NameSet := do
  if let some known := (← memo.get).find? root then
    return known
  if visiting.contains root then
    return {}
  let some info := env.find? root | return {}
  let found ← match info with
    | .axiomInfo _ => pure (({} : NameSet).insert root)
    | _ => do
      let mut all : NameSet := {}
      for used in info.getUsedConstantsAsSet do
        for ax in ← axiomsOf env memo used (visiting.insert root) do
          all := all.insert ax
      pure all
  memo.modify (·.insert root found)
  return found

run_cmd do
  let env ← getEnv
  let here := (System.FilePath.mk (← getFileName)).parent.getD "."
  for (folder, root) in folders do
    let dir := here / folder
    unless ← dir.pathExists do
      throwError "no folder {dir}"
    for file in ← dir.walkDir do
      if file.extension == some "lean" then
        let below := (file.withExtension "").components.drop dir.components.length
        let name := below.foldl Name.mkStr root
        unless env.header.moduleNames.contains name do
          throwError "module on disk is not imported: {name} ({file})"
  let forbidden : List Name :=
    [``externAttr, ``exportAttr, ``regularInitAttr, ``builtinInitAttr, ``Compiler.CSimp.ext]
  for (name, data) in env.header.moduleNames.zip env.header.moduleData do
    if isOurs name then
      for (ext, entries) in data.entries do
        if forbidden.contains ext && !entries.isEmpty then
          throwError "module {name} uses {ext}"
  let allowed : List Name := [``propext, ``Classical.choice, ``Quot.sound]
  let memo ← IO.mkRef ({} : NameMap NameSet)
  let mut theorems := 0
  let mut declarations := 0
  for (name, info) in env.constants.toList do
    let some index := env.getModuleIdxFor? name | continue
    let module := env.header.moduleNames[index.toNat]!
    unless isOurs module do continue
    declarations := declarations + 1
    -- `partial def f` is an opaque `f` run by the unsafe `f._unsafe_rec`.
    let ofPartial := match Compiler.isUnsafeRecName? name with
      | some f => match env.find? f with
        | some (.opaqueInfo _) => true
        | some _ => false
        | none => false
      | none => false
    let structural := (Compiler.isUnsafeRecName? name).isSome && !ofPartial
    if structural then
      let some target := Compiler.isUnsafeRecName? name | continue
      unless ← liftTermElabM (isRecursiveDefinition target) do
        throwError "unsafe code that no definition accounts for: {name} ({module})"
    else if info.isUnsafe && !ofPartial then
      -- What an inductive type gets for its constructor index.
      unless name.components.getLast? == some `_impl &&
          name.getPrefix.components.getLast? == some `ctorIdx do
        throwError "unsafe constant {name} ({module})"
    if let some impl := Compiler.implementedByAttr.getParam? env name then
      unless name.components.getLast? == some `ctorIdx && impl == name.str "_impl" do
        unless impl == Compiler.mkUnsafeRecName name do
          throwError "{name} ({module}) is implemented by {impl}"
    if info matches .axiomInfo _ then
      throwError "axiom declared: {name} ({module})"
    if info matches .thmInfo _ then
      theorems := theorems + 1
    unless info.isUnsafe do
      for ax in ← axiomsOf env memo name {} do
        unless allowed.contains ax do
          throwError "{name} ({module}) depends on {ax}"
  if theorems == 0 then
    throwError "no theorems audited"
  logInfo m!"audit: {theorems} theorems, {declarations} declarations, axioms within propext, \
    Classical.choice and Quot.sound"
