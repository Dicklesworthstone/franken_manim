# ADR-0033 — Admit explicit project font-family substitutions

**Status:** Accepted (application of D-08's declared-input policy)
**Date:** 2026-12-07
**Related bead:** fm-mywm (automatic fallback policy and corpus evidence remain open)
**Amends:** none; clarifies the explicit-input path under §11.1 and D-08.

## Context

Existing scene source requests families such as Consolas and Roboto that the
bundled catalog does not supply. A project may intentionally accept a bundled
replacement without changing every Text, markup, local map or Code request.
Implicit host discovery would make that choice depend on the executing
machine.

## Decision

Accept a bounded, explicit map from unavailable authored family names to
directly loaded families. Real loaded names and genuine aliases always win.
The map defaults to empty; undeclared misses remain named errors. Targets
cannot be other fallback rules. Validate the entire map before publishing it.

Use the shared native FontBook resolver across authoring paths. Store actual
resolved family identity in shaped glyphs, and never apply author-name rules
again when resolving an existing glyph ID. Scoped restoration changes only
rules, preserving font registrations and immutable layout snapshots.

Native typed configuration includes the map in effective C4 identity. Python
configuration-file scopes install rules before source import and restore them
on success or failure. Existing certified configuration-file restrictions
remain in place.

## Consequences

Projects can explicitly choose available replacement faces while retaining
their scene source. No default family, host-scanning behavior, dependency,
font coverage or certification gate changes. The automatic substitution
choices and replay acceptance in fm-mywm are not resolved by this feature.
Plan §11.1 and BN-05 state this same boundary.
