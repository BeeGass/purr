import PurrProofs.Skyline
import PurrProofs.Node

/-!
# Placement

Model of the placement half of `crates/core/src/sched/place.rs`: `place`, `best_node`,
`best_set`, `choose`, `earliest`, `earliest_node` and `earliest_set`. Each function
follows the Rust one; `proof/PurrProofs/PlaceLaws.lean` states what they compute.

Not modelled: the scratch buffer `low`, which only saves allocations.
-/

namespace Purr

/-- One node as a placement sees it: `n.sky()` is the planned skyline if there is one. -/
structure Seen where
  node : Node
  usable : Bool
  sky : Sky
  deriving Repr, Inhabited

abbrev View := List Seen

/-- The nodes chosen for a job and what it takes on each. -/
abbrev Places := List (Nat × Demand)

/-- `single_candidates`. -/
def Shape.singleCandidates (sh : Shape) : List Nat :=
  if sh.required.isEmpty then sh.candidates else sh.required

/-- Strict lexicographic order of the `(weight, free cores)` score. -/
def less2 (a b : Nat × Nat) : Bool := decide (a.1 < b.1) || (a.1 == b.1 && decide (a.2 < b.2))

/-- Strict lexicographic order of the `(start, weight, free cores)` score. -/
def less3 (a b : Nat × Nat × Nat) : Bool := decide (a.1 < b.1) || (a.1 == b.1 && less2 a.2 b.2)

/-- One turn of the loop of `best_node`. -/
def bestNodeStep (v : View) (sh : Shape) (a b : Nat) (best : Option ((Nat × Nat) × Nat)) (i : Nat) :
    Option ((Nat × Nat) × Nat) :=
  match v[i]? with
  | none => best
  | some n =>
    if !n.usable then best
    else
      let low := n.sky.windowMin a b
      if n.node.fits sh sh.tasks low then
        let score := (n.node.weight, amt low CORES)
        match best with
        | none => some (score, i)
        | some (s, _) => if less2 score s then some (score, i) else best
      else best

/-- `best_node`: the lightest node with the fewest free cores among those that fit. -/
def bestNode (v : View) (sh : Shape) (a b : Nat) : Option (Nat × Demand) :=
  match sh.singleCandidates.foldl (bestNodeStep v sh a b) none with
  | none => none
  | some (_, i) =>
    v[i]?.map fun n => (i, n.node.demand sh sh.tasks (n.sky.windowMin a b))

/-- How many tasks each usable candidate could take during `[a, b)`, if that is enough. -/
def rooms (v : View) (sh : Shape) (a b : Nat) : List (Nat × Nat) :=
  sh.candidates.filterMap fun i => v[i]?.bind fun n =>
    if n.usable then
      let t := n.node.maxTasks sh (min sh.nodeTasks sh.tasks) (n.sky.windowMin a b)
      if sh.floor ≤ t then some (i, t) else none
    else none

/-- The sort key of `choose`: required first, then lighter, then more room, then index. -/
def chooseKey (v : View) (sh : Shape) (byRoom : Bool) (p : Nat × Nat) : Nat × Nat × Nat × Nat :=
  (if sh.required.contains p.1 then 0 else 1,
    if byRoom then 0 else (v[p.1]?.map (·.node.weight)).getD 0,
    U32 - p.2, p.1)

def keyLe (a b : Nat × Nat × Nat × Nat) : Bool :=
  decide (a.1 < b.1) || (a.1 == b.1 &&
    (decide (a.2.1 < b.2.1) || (a.2.1 == b.2.1 &&
      (decide (a.2.2.1 < b.2.2.1) || (a.2.2.1 == b.2.2.1 && decide (a.2.2.2 ≤ b.2.2.2))))))

/-- The greedy loop of `choose`: how many nodes to take from the front. -/
def takeEnough (minN maxN need : Nat) : List (Nat × Nat) → Nat → Nat → Option Nat
  | [], taken, total => if minN ≤ taken ∧ need ≤ total then some taken else none
  | (_, t) :: rest, taken, total =>
    if minN ≤ taken ∧ need ≤ total then some taken
    else if taken = maxN then none
    else takeEnough minN maxN need rest (taken + 1) (total + t)

/-- `pick` in `choose`. -/
def pick (v : View) (sh : Shape) (byRoom : Bool) (room : List (Nat × Nat)) :
    Option (List (Nat × Nat)) :=
  let order := room.mergeSort fun x y => keyLe (chooseKey v sh byRoom x) (chooseKey v sh byRoom y)
  (takeEnough sh.minNodes sh.maxNodes sh.tasks order 0 0).map order.take

/-- One round of dealing: each node with room left takes one task. -/
def dealRound : List (Nat × Nat) → List Nat → Nat → List Nat × Nat
  | (_, room) :: rs, g :: gs, left =>
    if 0 < left ∧ g < room then
      let p := dealRound rs gs (left - 1)
      ((g + 1) :: p.1, p.2)
    else
      let p := dealRound rs gs left
      (g :: p.1, p.2)
  | _, gs, left => (gs, left)

/-- Rounds until every task is placed. `fuel` bounds the number of rounds. -/
def deal (chosen : List (Nat × Nat)) : Nat → List Nat → Nat → Option (List Nat)
  | 0, given, left => if left = 0 then some given else none
  | fuel + 1, given, left =>
    if left = 0 then some given
    else
      let p := dealRound chosen given left
      if p.2 = left then none else deal chosen fuel p.1 p.2

/-- `choose`: which nodes, and how many tasks on each. -/
def choose (v : View) (sh : Shape) (room : List (Nat × Nat)) : Option (List (Nat × Nat)) :=
  if (room.filter fun p => sh.required.contains p.1).length < sh.required.length then none
  else
    match (pick v sh false room).or (pick v sh true room) with
    | none => none
    | some chosen =>
      let chosen := chosen.mergeSort fun a b => decide (a.1 ≤ b.1)
      match deal chosen sh.tasks (List.replicate chosen.length 0) sh.tasks with
      | none => none
      | some given => some ((chosen.zip given).map fun p => (p.1.1, p.2))

/-- `best_set`. -/
def bestSet (v : View) (sh : Shape) (a b : Nat) : Option Places :=
  (choose v sh (rooms v sh a b)).map fun chosen =>
    chosen.filterMap fun p =>
      v[p.1]?.map fun n => (p.1, n.node.demand sh p.2 (n.sky.windowMin a b))

/-- `place`: nodes on which the shape fits during all of `[a, b)`. -/
def place (v : View) (sh : Shape) (a b : Nat) : Option Places :=
  if sh.isSingle then (bestNode v sh a b).map ([·]) else bestSet v sh a b

/-- One turn of the loop of `earliest_node`. -/
def earliestNodeStep (v : View) (sh : Shape) (now : Nat)
    (best : Option ((Nat × Nat × Nat) × Nat)) (i : Nat) : Option ((Nat × Nat × Nat) × Nat) :=
  match v[i]? with
  | none => best
  | some n =>
    if !n.usable then best
    else
      match n.sky.earliest now sh.limit (n.node.fits sh sh.tasks) with
      | none => best
      | some (start, low) =>
        let score := (start, n.node.weight, amt low CORES)
        match best with
        | none => some (score, i)
        | some (s, _) => if less3 score s then some (score, i) else best

/-- `earliest_node`. -/
def earliestNode (v : View) (sh : Shape) (now : Nat) : Option (Nat × Places) :=
  match sh.singleCandidates.foldl (earliestNodeStep v sh now) none with
  | none => none
  | some (score, i) =>
    v[i]?.map fun n =>
      (score.1, [(i, n.node.demand sh sh.tasks (n.sky.windowMin score.1 (plus score.1 sh.limit)))])

/-- When each usable candidate could first take one task. -/
def opens (v : View) (sh : Shape) (t : Nat) : List Nat :=
  sh.candidates.filterMap fun i => v[i]?.bind fun n =>
    if n.usable then (n.sky.earliest t sh.limit (n.node.fits sh 1)).map Prod.fst else none

/-- The first instant after `t` at which some usable candidate changes. -/
def nextOpening (v : View) (sh : Shape) (t : Nat) : Option Nat :=
  (sh.candidates.filterMap fun i => v[i]?.bind fun n =>
    if n.usable then n.sky.nextChange t else none).min?

/-- The loop of `earliest_set`. `fuel` bounds the number of turns. -/
def earliestSetGo (v : View) (sh : Shape) : Nat → Nat → Option (Nat × Places)
  | 0, _ => none
  | fuel + 1, t =>
    let o := (opens v sh t).mergeSort fun a b => decide (a ≤ b)
    let nth := max sh.minNodes 1 - 1
    if o.length ≤ nth then none
    else
      let t := max t (o.getD nth 0)
      match bestSet v sh t (plus t sh.limit) with
      | some places => some (t, places)
      | none =>
        match nextOpening v sh t with
        | none => none
        | some next => earliestSetGo v sh fuel next

/-- Every instant at which some node changes. -/
def boundaries (v : View) : List Nat := v.flatMap fun n => n.sky.origin :: n.sky.rest.map Prod.fst

/-- `earliest_set`. -/
def earliestSet (v : View) (sh : Shape) (now : Nat) : Option (Nat × Places) :=
  earliestSetGo v sh ((boundaries v).length + 1) now

/-- `earliest`: the earliest start from `now` on, and where. -/
def earliest (v : View) (sh : Shape) (now : Nat) : Option (Nat × Places) :=
  if sh.isSingle then earliestNode v sh now else earliestSet v sh now

end Purr
