# Cairn — agent / Copilot constraints

**Read [AGENTS.md](../AGENTS.md) in the repository root first; it is the binding specification
for this project.**

Cairn implements the paper *A Programming Paradigm for Spatiotemporal Composability* directly.
Every change must respect its core ideas: context mediation; reversible effects (a load leaves
a trace, an unload returns to zero, LIFO, idempotent); declarative reactive coeffects (inject,
provider identity, dependents retire first); components equal in standing with no privileged
extension points; declarative Loader reconciliation with transactional hot replacement. Label
the emission boundary of paper §6.1 honestly as well (an external write cannot be retracted,
and DEMO must be distinguishable from LIVE).

Do not, for convenience, add global mutable state, a background thread that escapes a fiber's
lifetime, scattered cleanup hooks, a rebuild of the whole Entry list, Rust types passed across a
boundary, or a change to cairn-core's semantics. When a requirement conflicts with these
constraints, name the conflict, propose an alternative that complies, and wait for
confirmation — do not violate them silently.

Reference: [docs/ARCHITECTURE.md](../docs/ARCHITECTURE.md),
[docs/EXTENSIONS.md](../docs/EXTENSIONS.md).
