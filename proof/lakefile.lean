import Lake
open Lake DSL

package purrProofs where
  version := v!"0.2.0"
  fixedToolchain := true
  leanOptions := #[
    ⟨`autoImplicit, false⟩
  ]

-- Zero external Lake packages and zero Mathlib dependency.
@[default_target]
lean_lib PurrProofs where
  srcDir := "."
  globs := #[.submodules `PurrProofs]
  moreLeanArgs := #["-DwarningAsError=true"]

/-- Reads scheduling problems from standard input and writes the model's decisions. -/
@[default_target]
lean_exe conform where
  root := `Conform.Main
  moreLeanArgs := #["-DwarningAsError=true"]
