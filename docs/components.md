# Scheduling components

Give each independently useful build or test a named recipe in the project's
`builderella.toml`. Choose literal project-relative files or directories for
its input boundary. Include shared packages, lockfiles, compiler configuration
and generator sources that affect the result. Bella sends only the selected
entries to the worker. An undeclared file is absent there. A missing declared
input stops submission. A recipe without an input boundary receives the
whole captured workspace.

```toml
[project]
name = "shop"

[recipes.web]
hosts = ["any"]
inputs = ["web", "shared", "package-lock.json", "package.json"]
run = "node web/check.mjs"

[recipes.api]
hosts = ["any"]
inputs = ["api", "shared", "package-lock.json", "package.json"]
run = "node api/check.mjs"
```

Call `plan_job` for the components that could be affected. The plan names their
inputs, overlaps with other declared boundaries, and active jobs with the same
recipe. A change under `web` changes the web snapshot. A change under `shared`
changes both. Schedule each independent component with its own JSON request.
Keep steps that consume one another's generated files together in a single recipe.

```json
{"recipe":"web","cacheable":true,"cache_context":"node-24.11.1-linux-x64-image-2026-12-03"}
```

Use a reproducible recipe and require the toolchain and platform named by
your context in the recipe or execution environment. Set `cacheable` to
`false` for live checks, publishing, changing services, unpinned toolchains or
dependencies, or commands whose desired effect is to run again. Ordinary CLI
submissions default to fresh execution. Pass `--cacheable true --cache-context
<identity>` to opt in. Source blobs are content-addressed in either mode.

The controller can return a prior successful job after cleanup when project,
authenticated principal, component snapshot, full resolved specification,
origin platform and external-input context match. Only opted-in producers
qualify. Read the receipt's `submission` and job ID. A reused result keeps its
original execution time, artifacts and worker. A retry with the same
idempotency key returns the original receipt's job, including a failed job.
Independent components can run in parallel through ordinary fleet admission.

## Replacing work

Review active job IDs before submitting another version. Follow the old job
when it already verifies the intended inputs, platform and target. When a new
version is needed, keep its receipt first. Ask who needs the old revision,
including other sessions, PR checks and release consumers. Only after
confirming ownership and that the old result is obsolete, call `cancel_job`
with **the old ID**. Watch that job through cleanup and reservation release.
Other sessions and merge batches may still need the original result. Bella
does not infer supersession from submission order.

## Mergify and hosted CI

Mergify can assemble candidate PR batches and request checks for their
combined revision. Builderella schedules the component work. An opt-in
[Mergify configuration](../examples/merge-queue/mergify.yml) uses this
repository's six hosted checks with a two-PR batch and an explicit label.
Install the GitHub App on the chosen repository and copy the example to
`.mergify.yml` after verifying required check names, reviews and merge holds.
Keep checks on Mergify's draft batch PRs enabled. A component receipt carries
evidence about its inputs. A required GitHub check still belongs to the exact
candidate revision. Keep LAN credentials out of hosted PR workflows.

Measure qualified batches on historical PRs first. Count check minutes and
successful merges, including failed batches and split or replay costs. An
overlap between two PRs alone gives no measured saving. [Mergify queue rules](https://docs.mergify.com/merge-queue/rules/)
