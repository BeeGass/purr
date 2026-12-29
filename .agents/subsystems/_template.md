# Area name

Paths: {{TODO: directories this guide covers}}

## Owns

{{TODO: the behavior this area is allowed to define}}

## Validation owner

Say which layer establishes each invariant. `unknown` is allowed until you have found the owner.

- Prepare / compile: {{TODO: static checks this layer owns, or unknown}}
- Execute: {{TODO: invocation-specific checks this layer owns, or unknown}}
- Do not repeat another layer's check here.

## Leaves to neighbors

{{TODO: behavior that lives in a neighboring guide, with that guide's filename}}

## Traps

- {{TODO: a mistake that compiles or passes a narrow test and still breaks a contract}}

## Check

- Guide: {{TODO: cheap command while editing, or unknown}}
- Accept: {{TODO: command that can falsify this area's outcome, or unknown}}
