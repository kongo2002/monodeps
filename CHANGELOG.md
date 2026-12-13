# Changelog


## 2.3.0 - 2026-12-13

- improvement: fail on unknown keys, unknown languages, invalid regexes and
  wrong types in `Depsfile` and `.monodeps.yaml`
- improvement: match `regex` dependencies against paths relative to the target
  directory instead of absolute paths
- improvement: match peer dependencies by service contents, paths and
  globs/regexes referring to a service directory, a directory inside it or a
  directory containing it refer to that service, file references do not
- improvement: resolve C# project references transitively including their
  protobuf and other items, referenced projects no longer make a service depend
  on the whole service owning them
- improvement: match Go and protobuf imports on path boundaries only
- improvement: support `-include`/`sinclude` and trailing comments in Makefiles
- improvement: support lists of `uv` sources in Python
- improvement: accept both quote styles in justfiles and protobuf, support
  `public`/`weak` protobuf imports
- improvement: an unparsable analyzer input file only loses its own
  dependencies
- improvement: `monoplan` fixes and hardening
  - fall back to a full plan if the previous base was rewritten
  - fail plans in shallow clones without history
  - require git 2.39 for `--base`
  - whitespace-only changes no longer reuse a previous delta state
  - fail rendering of jobs that were not probed
  - GitLab: mark generated `needs` as optional, await earlier jobs of a
    service after skipped templates or templates dropped via `rules`
- internal: update dependencies


## 2.2.1 - 2026-12-07

- feature: add `monoplan` support for conditional templates in GitLab


## 2.2.0 - 2026-12-06

- feature: add `monoplan` binary for CI job planning, shipped in the release
  archive alongside `monodeps`
  - `monoplan plan` assigns jobs via probes and collects per-service
    metadata
  - "delta plans" via `--state`/`--write-state`, only replanning services
    affected by branch and base changes
  - `monoplan render gitlab/github` generates child pipeline YAML/GitHub/Gitea
    action matrices
  - `monoplan verify` checks all configured probe and metadata commands
  - add GitLab and GitHub/Gitea example pipelines for `monoplan`
- improvement: fail on an invalid `.monodeps.yaml` in the working directory
  instead of silently ignoring it
- improvement: include file path and error causes in error output
- internal: split into library and binary crate


## 2.1.0 - 2026-11-30

- feature: add basic [buf](https://buf.build/) support
- improvement: more robust globbing support
- improvement: extend kustomize file reference support
- improvement: support basic MSBuild properties in .NET
- improvement: more consistent `--verbose` output


## 2.0.0 - 2026-11-29

- breaking: remove `Buildfile.yaml` support
- feature: respect `.gitignore` files
- improvement: massively reduce file system operations
- improvement: `validate` has the exact same flow as regular analysis
- improvement: stop Go analysis after first declaration
- internal: update Github workflows - integrate changelog in release
- internal: update dependencies


## 1.8.1 - 2026-07-27

- improvement: flutter git dependencies (introduced in 1.7.0) are more strict
  now, only considering non-tagged dependencies


## 1.8.0 - 2026-07-23

- feature: basic Rust support via `Cargo.toml`
- feature: basic Python support via `uv`
- improvement: more lenient handling of cyclic dependencies in kustomize
  resources
- improvement: fix `**` glob behavior
- internal: upgrade dependencies


## 1.7.0 - 2026-05-25

- feature: support for git dependencies in flutter (configured via
  `.monodeps.yaml`)
- feature: initial support for `graph` command to output a dependency digraph in
  [DOT format](https://graphviz.org/doc/info/lang.html)


## 1.6.0 - 2026-01-11

- feature: support specifying dependencies from repository root
- feature: support regex dependencies
- feature: support for `analysis_options.yaml` in flutter
- feature: support for `global.json` in .NET


## 1.5.0 - 2025-12-11

- feature: very basic `Makefile` support
- feature: support `--all` flag
- internal: increase test coverage


## 1.4.0 - 2025-12-01

- feature: support dependency overrides, font and asset references in flutter
- feature: support submodules (i.e. `mod`) in justfiles
- internal: upgrade dependencies


## 1.3.0 - 2025-11-18

- feature: add justfile support
- improvement: support directory configuration files in .NET (e.g.
  `Directory.Build.props`)
- improvement: more accurate peer dependency resolving
- improvement: reduce filesystem operations during service discovery
- internal: upgrade dependencies


## 1.2.1 - 2025-11-11

- improvement: handle multiple service root files in the same directory


## 1.2.0 - 2025-11-10

- feature: add basic protobuf support
- feature: add basic node support
- improvement: add YAML output (`-o yaml`)
- improvement: add relative path output (`--relative`)


## 1.1.0 - 2025-11-02

- feature: add flutter support
- feature: add kustomize support
- feature: add `validate` operation
- improvement: basic validation of `Depsfile`
- improvement: various performance tweaks
- internal: extend test coverage
- internal: upgrade dependencies


## 1.0.0 - 2025-07-26

- initial release
