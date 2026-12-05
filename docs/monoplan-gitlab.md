# monoplan on GitLab CI

Example setup with CI on every merge request into the default branch and CD on
every merge, using child pipelines per monoplan job and delta plans.
`monoplan` is expected on the `PATH` of the runner, e.g. from the release
archive.

## .monoplan.yaml

```yaml
jobs:
  ci:
  cd:
    # a service without the target must not fail the probe
    any_of: ['if grep -q "^publish:" Makefile; then make -n publish; fi']
render:
  gitlab:
    include: .gitlab/monoplan.yml
    jobs:
      cd: [.publish, .deploy-dev]
```

## .gitlab/monoplan.yml

Templates for the child pipelines.

```yaml
stages: [ci, publish, deploy]

.ci:
  stage: ci
  # jobs without rules are dropped in merge request pipelines
  rules:
    - if: $CI_PIPELINE_SOURCE == "parent_pipeline"
  script: make -C "$SERVICE_PATH" test

.publish:
  stage: publish
  script: make -C "$SERVICE_PATH" publish

.deploy-dev:
  stage: deploy
  script: make -C "$SERVICE_PATH" deploy ENV=dev
```

## .gitlab-ci.yml

```yaml
workflow:
  rules:
    - if: $CI_PIPELINE_SOURCE == "merge_request_event" && $CI_MERGE_REQUEST_TARGET_BRANCH_NAME == $CI_DEFAULT_BRANCH
    - if: $CI_COMMIT_BRANCH == $CI_DEFAULT_BRANCH

stages: [plan, run, finish]

variables:
  GIT_DEPTH: 0

plan:
  stage: plan
  cache:
    key: monoplan-$CI_COMMIT_REF_SLUG
    paths: [.monoplan/]
    policy: pull
  script:
    - |
      if [ "$CI_PIPELINE_SOURCE" = merge_request_event ]; then
        git fetch origin "$CI_DEFAULT_BRANCH"
        monoplan verify
        monoplan plan --base "origin/$CI_DEFAULT_BRANCH" \
          --state .monoplan/state.json --write-state state.json > plan.json
        monoplan render gitlab --job ci plan.json > ci.yml
      else
        if [ "$CI_COMMIT_BEFORE_SHA" = 0000000000000000000000000000000000000000 ]; then
          monoplan plan --all > plan.json
        else
          monoplan plan --base "$CI_COMMIT_BEFORE_SHA" > plan.json
        fi
        monoplan render gitlab --job cd plan.json > cd.yml
      fi
  artifacts:
    paths: [plan.json, ci.yml, cd.yml, state.json]

ci:
  stage: run
  needs: [plan]
  rules:
    - if: $CI_PIPELINE_SOURCE == "merge_request_event"
  trigger:
    include: [{artifact: ci.yml, job: plan}]
    strategy: depend

cd:
  stage: run
  needs: [plan]
  rules:
    - if: $CI_COMMIT_BRANCH == $CI_DEFAULT_BRANCH
  trigger:
    include: [{artifact: cd.yml, job: plan}]
    strategy: depend

# runs only if the ci child pipeline succeeded
save-state:
  stage: finish
  needs: [plan, ci]
  rules:
    - if: $CI_PIPELINE_SOURCE == "merge_request_event"
  cache:
    key: monoplan-$CI_COMMIT_REF_SLUG
    paths: [.monoplan/]
    policy: pull-push
  script:
    # no state if the branch is not rebased
    - if [ -f state.json ]; then mkdir -p .monoplan && cp state.json .monoplan/; fi
```

## Notes

- `monoplan verify` runs every probe and metadata command of all services, so
  a broken configuration fails the merge request instead of a later CD run.
- CD relies on the merge request pipeline having passed; enable "pipelines
  must succeed" so nothing reaches the default branch untested.
- `CI_COMMIT_BEFORE_SHA` is all zeros on the very first push of the default
  branch, hence `plan --all`.
- Delta plans pay off with fast-forward or squash merges and "pipelines must
  succeed": every merge requires a rebase, which only revalidates services
  affected by both the branch and the base changes since its last green run.
- An empty plan renders a `noop` job, so the child pipelines are never empty.
