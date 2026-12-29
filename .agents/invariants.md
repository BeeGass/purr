# Global invariants

Contracts that apply across this repository. A local convenience does not override them. Area-specific traps live in `.agents/subsystems/`.

## Errors

- {{TODO: how static or input errors are represented, and how runtime failures are represented}}
- {{TODO: patterns that must not appear in library code, such as a silent fallback or an unguarded panic on a caller mistake}}

## State

- {{TODO: which collections or identifiers must stay ordered where output or hashes are observable}}
- {{TODO: which handles, allocations, or temp files must be released on every early return}}

## Boundaries

- {{TODO: required behavior on empty input, zero-length collections, and other edge values this project actually has}}
- {{TODO: digests, schemas, or generated files that must be updated when their sources change}}

## Plans

- A change closes its outcome and its obligations together.
- A claim listed in `leaves_open` is a later atom. It stays open after the change is accepted.
- `depends_on` is a hard prerequisite. Preferred order does not make an eligible change wait.
- `unknown` is a valid record when a fact has not been established.
