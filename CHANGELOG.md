# Changelog

## [Unreleased]

### Fixed

- Reject duplicate physical projections for a single logical field.
- Remove unused private SQL helpers and format the affected compiler and CLI sources.
- Use only canonical schema fields in the large-query benchmark smoke check.
- Validate protocol check parameters before applying default target behavior.
- Relocate semantic diagnostics for custom render entry points to source spans.
- Apply local endpoint defaults to IPv6 loopback DSNs.
- Preserve wildcard projections in `project *` and `distinct *` without adding an alias.
- Add an explicit `--param-string name=value` override and reject non-finite numeric parameters.
- Promote numeric arithmetic metadata consistently across mixed operand types.
- Keep shell statements buffered until a semicolon outside strings and comments.

- Render ClickHouse grouping clauses with their expressions instead of positional ordinals.
- Render DuckDB percentile aggregates with the value argument before the quantile.

- Fix PostgreSQL `not matches` rendering to use the native negated regex operator once.

- Infer `strlen` results as integers so they support numeric expressions.

- Derive advertised protocol targets from the canonical target definitions.
- Give unaliased nonstandard aggregates function-specific output names to avoid collisions.
- Validate the DuckDB schema configuration mapping before accessing its properties.
- Expose serialization failures from Rust client query-value construction.


- Replace existing columns when rendering extend stages.
- Infer AVG output metadata from the target and input type.
- Preserve argument types in `first` and `last` aggregate output schemas.

## [0.5.1] - 2026-08-27
### Fixed

- Return a JSON success envelope from `lql check --json`.
- Make CLI help/version flags succeed and align the container default command.


### Changed

- Synchronize crate versions and release metadata across compiler, client, and manifests.

## [0.5.0] - 2026-08-27

### Added

- Add PostgreSQL compilation with numbered parameters.
- Add named Collector-managed database connection selection to the Rust client and CLI.

## [0.4.3] - 2026-08-26

### Fixed

- Use the LOZA `lz_` credential prefix for public DSN capability validation in the Rust Collector client.

## [0.4.2]

- See the repository history for the previous compiler and client release.
