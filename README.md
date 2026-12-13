# monodeps

[![monodeps](https://github.com/kongo2002/monodeps/actions/workflows/build.yaml/badge.svg)][actions] [![Coverage Status](https://coveralls.io/repos/github/kongo2002/monodeps/badge.svg?branch=master)](https://coveralls.io/github/kongo2002/monodeps?branch=master)

monodeps is a tool to help with change detection in mono-repository setups in
order to determine which services or folders are candidate for build and publish
in CI/CD environments.

The program expects a list of changed/updated files on STDIN. These files are
the base for the change detection algorithm. The program output will be all
services/folders that have to be built, based on the respective `Depsfile` files
in each service folder.

For instance, you could pipe the git diff output to monodeps:

```console
git diff-tree --no-commit-id --name-only HEAD -r | monodeps
```


## Idea

The general idea of monodeps is to calculate direct and transitive dependencies
of services by both using `Depsfile` files that explicitly list dependencies and
also trying to auto-discover dependencies for a list of known programming
languages/frameworks. Of course, auto-discovery can only be considered "best
effort" but can ease and simplify the initial setup of a mono-repository
considerably.


### Auto discovery

One of the ideas of *monodeps* is to come with "batteries included" as much as
possible. For that purpose, auto discovery of service's dependencies is one of
the key components.

As of now, the following languages/frameworks are supported (to a varying degree
of "accuracy"):

 | Language     | Support    | Description                                                             |
 | ---          | ---        | ---                                                                     |
 | C#           | very good  | `csproj` files, transitive project references, directory configuration  |
 | Kustomize    | very good  | support for recursively referenced resources                            |
 | Justfile     | very good  | support for imports and submodules                                      |
 | Flutter/Dart | very good  | support for fonts, assets, workspaces, local dependencies and overrides |
 | Go           | good       | regex based, requires common prefix/namespace configuration             |
 | Protobuf     | good       | regex/prefix based support for imports                                  |
 | Buf          | good       | local inputs of `buf.gen*.yaml` templates generating into a service     |
 | Makefile     | basic      | support for includes (no variable expansion though)                     |
 | Rust         | basic      | path dependencies in `Cargo.toml` (including workspace dependencies)    |
 | Python       | basic      | `uv` path and workspace sources in `pyproject.toml`                     |
 | Javascript   | very basic | workspace support                                                       |

By default, *monodeps* runs the dependency discovery of every language/framework
whose relevant files (e.g. `*.csproj`, `pubspec.yaml`, `*.go`) are present in a
service directory. The discovered dependencies are added to the ones that are
explicitly listed in the `Depsfile`.

One exception is *buf*: a service depends on the local protobuf inputs of
every `buf.gen*.yaml` template whose plugin `out` directory lies within the
service, no matter where the template is located. Relative paths in a template
are resolved from the template's directory. A plugin's `types` restrict the
inputs to the proto files declaring the given packages or top-level types,
whereas `exclude_types` skip files declaring excluded ones only.

Unlike other auto-discovered files, neither these buf inputs nor C# project
references make the service depend on the whole service owning them. Instead,
the inputs of referenced C# projects (their directories, directory
configuration, protobuf and other items) are resolved transitively, e.g. a
service referencing the gRPC client project of another service is not rebuilt
when only that service's implementation changes.


### Service discovery

In order to know what directories are build units, *monodeps* will determine
which folders are potential "service roots". By default, every folder that
contains a `Depsfile` will be considered a "service".

Moreover you can toggle via `--makefile` and `--justfile` to also consider every
folder that contains either a `Makefile` or `justfile` as service roots
respectively. Of course, in that case you are solely relying on the
auto-discovery feature to determine dependencies.

If a folder contains multiple of these files, the `Depsfile` takes precedence.

Hidden files and directories are skipped, as well as everything excluded by
`.gitignore` (inside a git repository) or `.ignore` files.


## Installation

Go to the [releases page][releases], expand the list of assets and download a
ready-to-run binary.


## Usage

```console
monodeps [OPERATION] [OPTIONS]
```

 | Operation       | Description                                                |
 | ---             | ---                                                        |
 | `dependencies`  | services to build for the changed files on STDIN (default) |
 | `validate PATH` | dependencies of the service owning `PATH`                  |
 | `graph`         | service dependency graph in dot format                     |

Run `monodeps --help` for all options, e.g. `--output` or `--verbose` to show
what triggered each build.

Some dependencies (buf inputs and C# project references) cover inputs owned by
other services without depending on these services as a whole. `validate` marks
them with `~>` (`->` for whole services) and lists their owners under
`Services (inputs)`, `graph` shows them as dashed edges.


## Configuration

In terms of configuration there are two components: a global, optional
configuration file on a per-repository base and a `Depsfile` for each service
that is built and deployed in CI/CD.


### Depsfile

The `Depsfile` is expected in the root directory of a single service/deployment.
All components of the file are optional, meaning an empty file can work as well,
consequently fully depending on monodeps' auto-discovery capabilities. An
invalid file (e.g. unknown keys or languages, invalid regexes) fails the run.

```yaml
# Following you can list directories of other services or files this particular
# service is depending on. Whenever any of these files or directories are part
# of the changed input files, this service will be candidate for build and
# publish.
dependencies:
  # relative paths are considered from the location of the `Depsfile`:
  - ../../services/auth-service
  - ../../shared/postgres
  - ../../shared/pagination
  # absolute paths are considered from the repository root (or the `--target`
  # directory monodeps is being run in):
  - /Dockerfile
  # paths containing `*` or `?` are glob patterns, resolved the same way as
  # paths above (`**` matches any number of directories):
  - /services/**/*.proto
  # alternatively you can also specify a regex, matched against paths relative
  # to the repository root (or the `--target` directory), e.g. `shared/api.proto`:
  - regex: '\.proto$'

# Optionally you can restrict the auto-discovery of dependencies to the listed
# languages. Otherwise, all languages with relevant files present in the
# service directory are considered.
#
# Currently supported: go/golang, csharp/dotnet, dart/flutter, kustomize,
#                      js/javascript, proto, buf, just/justfile,
#                      make/makefile, python/uv, rust/cargo
languages:
  - go
```

A service is also rebuilt whenever a service it depends on is rebuilt,
transitively. A dependency refers to another service if it refers to a
directory, existing files do not count:
- a path to the service directory, a directory inside it or a directory
  containing it
- a glob or regex matching the service directory, one of its parent
  directories, or any directory below it that is not ignored via `.gitignore`
  or `.ignore` (hidden directories included)

E.g. `regex: services/.*\.proto` rebuilds the service on changed `.proto`
files only, not whenever one of the services containing them is rebuilt.


### Global configuration

The global configuration file, `.monodeps.yaml`, is by default expected in the
current working directory, regardless of `--target`. Use `--config` to point to
a different location. The file is optional, an invalid one (including unknown
keys) fails the run. It allows to configure a few additional aspects of
monodeps. Paths in it are resolved from the target directory:

```yaml
# You can specify a list of "global" dependencies that means a change to any of
# the listed files/directories will cause a build and publish of *every* service
# known to monodeps.
global_dependencies:
  - ./shared

# You can tweak the behavior of auto-discovered dependencies of particular
# languages.
auto_discovery:
  go:
    # You have to specify the valid prefixes of go modules that identify the
    # dependencies of other services/packages in this mono-repository.
    #
    # This setting is *required* for go auto-discovery of dependencies to work!
    package_prefixes:
      - dev.my.org/services

  dotnet:
    # Similarly, you can configure relevant namespace(s) that should be
    # considered relevant to this mono-repository.
    #
    # This setting is *optional*.
    package_namespaces:
      - MyOrganization.Services

  flutter:
    # In case you have pubspec.yaml files that are referencing packages from the
    # same repository, you can specify the repository name here. They will be
    # considered if the given string is a partial match in the `git.url` section
    # of the respective dependency.
    git_repositories:
      - github.com/kongo2002/monodeps.git
```


## monoplan

The release archive also contains `monoplan`, which plans CI pipeline jobs on
top of monodeps. It determines the changed files via git, resolves the affected
services and assigns jobs and metadata per service by running configured
commands in each service directory.

```console
monoplan plan --base origin/main > plan.json
```

 | Command           | Description                                                   |
 | ---               | ---                                                           |
 | `plan --base REF` | plan the services affected by `REF..HEAD`                     |
 | `plan --all`      | plan all discovered services                                  |
 | `verify [PATH..]` | check that every configured command succeeds for the services |
 | `render gitlab`   | render a plan as GitLab child pipeline                        |
 | `render github`   | render a plan as GitHub Actions matrices                      |

- If `HEAD` is not rebased onto `REF` the plan is empty. In a shallow clone
  lacking the history to tell, the run fails instead.
- `--services GLOB,..` restricts the plan to the matching affected services,
  e.g. `--services svc/foo,app/*` (relative to the target directory). A pattern
  matching no service fails.
- `--job NAME` (repeatable) probes and plans only the given jobs. Rendering
  any other job, or a template depending on one via `if`, fails.
- Neither can be combined with `--state`/`--write-state`.
- Unresolvable revisions fail; providing the git history is up to the caller.
- `--base` requires git 2.39 or newer.
- `.monoplan.yaml` (`--config`) and `.monodeps.yaml` are read from the target
  directory.

```yaml
# additional service roots besides `Depsfile` [justfile, makefile]
roots: [makefile]

# probe output lines matching any of these regexes are ignored
ignore: ["^echo", "^#"]

jobs:
  # without probes every affected service gets the job
  ci:
  # otherwise any probe printing a non-ignored line (stdout or stderr) does;
  # a service without the recipe must not fail the probe
  cd:
    any_of: ['if grep -qs "^deploy:" Makefile; then make -sn deploy; fi']

# command output is parsed as JSON and added to each planned service
metadata:
  # e.g. can be used to pass service specific agent/runner parameters
  agents: just ci-config

# limits for delta plans (optional, these are the defaults)
delta:
  max_chain: 5    # consecutive delta plans before a full plan
  max_age: 24h    # max age of the last full plan [s, m, h, d]
```

All commands run via `sh -c` inside the service directory. A command exiting
non-zero fails the run. The plan is written to STDOUT:

```json
{
  "mode": "full",
  "reason": "no previous state",
  "base": "<sha>",
  "head": "<sha>",
  "jobs": ["ci", "cd"],
  "services": [
    {"path": "./svc", "jobs": ["ci", "cd"], "metadata": {"agents": {"ci": "lg"}}}
  ]
}
```

### Delta plans

After a green pipeline, rebasing a branch onto a moved base usually does not
require rebuilding everything the branch touches. With a state file of the
last successful run, only services affected by both the branch and the base
changes since that run are planned:

```console
monoplan plan --base origin/main --state last.json --write-state next.json
```

- `--write-state` writes the state of this run; persist it (e.g. as cache) only
  once the whole pipeline succeeded.
- A missing `--state` file results in a full plan; an invalid one fails.
- The changes are compared via `git patch-id`, so a force-push of the same
  changes rebased onto a newer base still qualifies.
- A full plan is used instead if
  - `--full` is given
  - the branch changes differ from the previous run
  - the previous base is no ancestor of the current base
  - `delta.max_chain` or `delta.max_age` is exceeded
- A previous base missing from a complete clone was rewritten (e.g. by a
  force-push) and results in a full plan; in a shallow clone the run fails, as
  it may just not be fetched.

### GitLab child pipelines

`render gitlab [--job NAME].. [PLAN]` turns a plan (default: STDIN) into a
child pipeline. The actual job definitions stay in your hidden job templates;
`--job` restricts the output, e.g. to render CI and CD pipelines separately.

```yaml
# .monoplan.yaml
render:
  gitlab:
    include: .gitlab/monoplan.yml   # local include with stages and templates
    noop: .noop                     # optional template for an empty pipeline
    jobs:                           # optional, default: <job> -> [.<job>]
      cd:                           # chained via needs
        - {template: .publish, if: publish}
        - .deploy-dev
      publish: []                   # probe-only job, not rendered
```

```console
monoplan render gitlab --job cd plan.json > cd.yml
```

```yaml
include:
  - local: .gitlab/monoplan.yml
publish ./svc:
  extends: .publish
  variables:
    SERVICE_PATH: ./svc
    MONOPLAN_JOB_CI: "true"   # per probed job, regardless of --job
    MONOPLAN_JOB_CD: "true"
    AGENTS_CI: lg             # metadata, flattened and upper-cased
deploy-dev ./svc:
  extends: .deploy-dev
  needs: [{job: publish ./svc, optional: true}]
  variables: ...
```

- A template with `if: <job>` is skipped for services without that job
  planned, e.g. frontends without a publish step. `needs` then points to the
  previous rendered template; without one, to the last templates of the
  service's jobs rendered before (in the order of `jobs`, which has to match
  the stage order), or `[]`. That way failures of other services in earlier
  stages do not block it.
- Generated `needs` are `optional`, so templates may drop jobs via `rules`.
- Templates can use the variables, e.g. `tags: [$AGENTS_CI]`.
- `MONOPLAN_JOB_<NAME>` tells whether a job is planned for the service, even
  when it is not rendered via `--job`, e.g. to gate steps in `ci` on `cd`. It
  is missing for jobs the plan did not probe (`plan --job`).
- In merge request pipelines, child jobs without `rules` are dropped, so the
  templates need some, e.g. `rules: [{if: $CI_PIPELINE_SOURCE == "parent_pipeline"}]`.
- Array metadata values are passed as JSON strings.
- Without any job a `noop` job is rendered, as GitLab rejects empty
  pipelines. Without a `noop` template it runs in its own `noop` stage.

See [docs/monoplan-gitlab.md](docs/monoplan-gitlab.md) for a complete
pipeline including delta plans.

### GitHub Actions matrices

`render github [--job NAME].. [PLAN]` turns a plan into one matrix per job,
printed as a single JSON line, using the same variables as `render gitlab`.
Gitea Actions is compatible; follow this section and the linked workflow.

```json
{"cd":{"include":[]},"ci":{"include":[{"AGENTS_CI":"lg","MONOPLAN_JOB_CD":"false","MONOPLAN_JOB_CI":"true","SERVICE_PATH":"./svc"}]}}
```

```yaml
# plan job: echo "matrix=$(monoplan render github plan.json)" >> "$GITHUB_OUTPUT"
ci:
  name: ci (${{ matrix.SERVICE_PATH }})
  needs: plan
  # GitHub rejects empty matrices
  if: fromJSON(needs.plan.outputs.matrix).ci.include[0] != null
  strategy:
    matrix: ${{ fromJSON(needs.plan.outputs.matrix).ci }}
  steps:
    - run: make -C "${{ matrix.SERVICE_PATH }}" test
    # values are strings
    - if: matrix.MONOPLAN_JOB_CD == 'true'
      run: make -C "${{ matrix.SERVICE_PATH }}" image
```

- Every selected job is present, without services as `{"include": []}`.
- `MONOPLAN_JOB_<NAME>` skips steps based on the probes of another job; a
  probe-only job does not need a matrix of its own.
- More than 256 services per job fail, as that is the GitHub matrix limit.
- Matrix job names vary per plan, so require a single gate job as status
  check. It must run `always()`: a skipped required job counts as passed.
- List the results of `needs` explicitly; `needs.*.result` is not supported
  by every runner (e.g. Gitea).
- Persist the `--write-state` file in a job with
  `if: ${{ !cancelled() && needs.gate.result == 'success' }}`. Without a
  status function it is skipped as soon as any upstream job was skipped, e.g.
  an empty matrix.
- Chain multiple steps per service (e.g. publish, then deploy) by calling a
  reusable workflow from the matrix job.

See [docs/monoplan-github.md](docs/monoplan-github.md) for a complete
workflow including delta plans.


## Building

*monodeps* is written in Rust and can be built using the usual `cargo`
toolchain:

```console
cargo build --release
```


[actions]: https://github.com/kongo2002/monodeps/actions/
[releases]: https://github.com/kongo2002/monodeps/releases/
