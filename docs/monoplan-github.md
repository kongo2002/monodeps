# monoplan on GitHub Actions

Example setup with CI on every pull request into the default branch and CD on
every merge, using one matrix per monoplan job and delta plans. `monoplan` is
expected on the `PATH` of the runner, e.g. from the release archive.

The same setup applies to Gitea Actions, see [Gitea](#gitea) for the few
differences.

## .monoplan.yaml

```yaml
jobs:
  ci:
  cd:
    # a service without the target must not fail the probe
    any_of: ['if grep -qs "^publish:" Makefile; then make -sn publish; fi']
  # probe-only, gates a step in `ci`
  e2e:
    any_of: ['grep -s "^e2e:" Makefile || true']
```

## .github/workflows/monoplan.yml

```yaml
name: monoplan
on:
  push:
    branches: [main]
  pull_request:
    branches: [main]

jobs:
  plan:
    runs-on: ubuntu-latest
    outputs:
      matrix: ${{ steps.plan.outputs.matrix }}
      state: ${{ steps.plan.outputs.state }}
    steps:
      - uses: actions/checkout@v4
        with:
          fetch-depth: 0
          # PR head instead of GitHub's synthetic merge commit
          ref: ${{ github.event.pull_request.head.sha || github.sha }}
      - if: github.event_name == 'pull_request'
        uses: actions/cache/restore@v4
        with:
          path: state.json
          key: monoplan-${{ github.head_ref }}-${{ github.run_id }}
          restore-keys: monoplan-${{ github.head_ref }}-
      - id: plan
        env:
          BEFORE: ${{ github.event.before }}
          BASE_REF: ${{ github.base_ref }}
        run: |
          if [ -n "$BASE_REF" ]; then
            monoplan plan --base "origin/$BASE_REF" --state state.json --write-state next.json > plan.json
            echo "state=$(cat next.json)" >> "$GITHUB_OUTPUT"
          elif git merge-base --is-ancestor "$BEFORE" HEAD 2>/dev/null; then
            monoplan plan --base "$BEFORE" > plan.json
          else
            monoplan plan --all > plan.json
          fi
          echo "matrix=$(monoplan render github --job ci --job cd plan.json)" >> "$GITHUB_OUTPUT"

  ci:
    name: ci (${{ matrix.SERVICE_PATH }})
    needs: plan
    # GitHub rejects empty matrices
    if: github.event_name == 'pull_request' && fromJSON(needs.plan.outputs.matrix).ci.include[0] != null
    strategy:
      matrix: ${{ fromJSON(needs.plan.outputs.matrix).ci }}
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
        with:
          ref: ${{ github.event.pull_request.head.sha }}
      - run: make -C "${{ matrix.SERVICE_PATH }}" test
      - if: matrix.MONOPLAN_JOB_E2E == 'true'
        run: make -C "${{ matrix.SERVICE_PATH }}" e2e

  cd:
    name: cd (${{ matrix.SERVICE_PATH }})
    needs: plan
    if: github.event_name == 'push' && fromJSON(needs.plan.outputs.matrix).cd.include[0] != null
    strategy:
      matrix: ${{ fromJSON(needs.plan.outputs.matrix).cd }}
    uses: ./.github/workflows/deploy.yml
    with:
      service: ${{ matrix.SERVICE_PATH }}

  # the required status check
  gate:
    needs: [plan, ci]
    if: always() && github.event_name == 'pull_request'
    runs-on: ubuntu-latest
    steps:
      - env:
          RESULTS: ${{ needs.plan.result }} ${{ needs.ci.result }}
        run: case "$RESULTS" in *failure*|*cancelled*) exit 1;; esac

  save-state:
    needs: [plan, gate]
    # no state if the branch is not rebased
    if: ${{ !cancelled() && needs.gate.result == 'success' && needs.plan.outputs.state != '' }}
    runs-on: ubuntu-latest
    steps:
      - env:
          STATE: ${{ needs.plan.outputs.state }}
        run: printf '%s' "$STATE" > state.json
      - uses: actions/cache/save@v4
        with:
          path: state.json
          key: monoplan-${{ github.head_ref }}-${{ github.run_id }}
```

## .github/workflows/deploy.yml

Chains the steps per service.

```yaml
name: deploy
on:
  workflow_call:
    inputs:
      service:
        type: string
        required: true

jobs:
  publish:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
      - run: make -C "${{ inputs.service }}" publish
  deploy-dev:
    needs: publish
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
      - run: make -C "${{ inputs.service }}" deploy ENV=dev
```

## Notes

- `plan` fails if any probe or metadata command fails for an affected
  service. To plan every service on changes to `.monoplan.yaml` or shared
  probe scripts, list them in `global_dependencies` of `.monodeps.yaml`.
  `monoplan verify` checks all services locally.
- Make `monoplan / gate (pull_request)` the only required status check; the
  matrix job names vary per plan. CD relies on it, nothing is tested on push.
- Enable "require branches to be up to date": a branch not rebased onto its
  base gets an empty plan, so `gate` passes without testing anything.
- "Require branches to be up to date" is checked before merging. Squash and
  rebase merges create a new commit on the base as it is at that moment, so
  concurrent merges can land a branch tested against an older base. GitHub
  has no fast-forward-only merge that would reject this; a merge queue closes
  that gap.
- `github.event.before` is all zeros on the first push of a branch and
  unreachable after a force-push, hence `plan --all` unless it is an ancestor
  of the new head.
- Cache keys are immutable, hence the run ID in the key and the prefix in
  `restore-keys`.
- Delta plans pay off with "require branches to be up to date" and squash or
  rebase merges: every merge requires an update of the branch, which only
  revalidates services affected by both the branch and the base changes since
  its last green run.
- Matrix values are strings; nested metadata is flattened as with
  `render gitlab`, e.g. `matrix.AGENTS_SIZE`.

## Gitea

Everything above applies to Gitea Actions as well. Differences:

- `needs.*.result` evaluates to `null`; keep listing `needs.<job>.result`
  explicitly as in `gate`.
- Gitea supports fast-forward-only merges. Together with "block merge if pull
  request is outdated" this closes the concurrent merge gap without a merge
  queue.
- `actions/cache` uses the cache server of the runner executing the job. With
  more than one runner, point all of them at one shared cache server, or the
  state is not found and every plan is a full plan.
