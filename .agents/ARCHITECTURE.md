# Architecture

Dependency direction for this repository. Implementation detail that only one area needs belongs in `.agents/subsystems/`.

## Direction

```text
{{TODO: layer hierarchy, for example core -> domain -> adapters -> app}}
```

Arrows mean "may depend on". A reverse import is a boundary break.

## Duties

- **{{TODO: layer name}}.** {{TODO: what it owns, and which layers it must not import}}
- **{{TODO: layer name}}.** {{TODO: what it owns, and which layers it must not import}}

## Compiled artifacts and live inputs

{{TODO: what a reusable compiled or prepared artifact contains, and what stays per invocation so a later call does not have to rebuild the artifact}}
