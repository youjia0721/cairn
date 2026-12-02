# Binding conventions for this project

Before making any change in this repository, **read [AGENTS.md](./AGENTS.md) first** and follow
every constraint in it.

Its core requirement: the ideas of *A Programming Paradigm for Spatiotemporal Composability*
are not to be violated — in particular context mediation, "a load leaves a trace, an unload
returns to zero", declarative dependencies that reconnect by provider identity, components
that are equal in standing with no privileged extension points, declarative reconciliation
with transactional hot replacement, and honest labelling of irreversible boundaries such as
emissions.

When convenience conflicts with those constraints, AGENTS.md wins. When a requirement cannot
comply, name the conflict and ask for confirmation — do not route around it silently, and do
not describe a compromise as "implemented as the paper says".

Authoritative material: [docs/ARCHITECTURE.md](./docs/ARCHITECTURE.md),
[docs/EXTENSIONS.md](./docs/EXTENSIONS.md), and the module documentation in
`crates/cairn-core/src/lib.rs`.
