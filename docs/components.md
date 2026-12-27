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
changes both. Use one JSON selection for the components this change needs. Omit unaffected components.
Keep steps that need the same workspace in one recipe. For separate compile and link jobs, use [explicit artifact imports](distributed-builds.md).

```json
{
  "build_key": "shop-pr-42-revision-3",
  "components": [
    {"recipe":"web","cacheable":true,"cache_context":"node-24.11.1-locked-image-v3"},
    {"recipe":"api","cacheable":false}
  ]
}
```

Pass this object to the MCP tool `submit_build` or save it and run
`bella submit-build -C . --file selection.json`. Each row requires an
explicit boolean. The selection accepts up to 32 unique recipes. All rows
use one captured source tree, including uncommitted changes. Additional
capture roots use logical paths prefixed with their mount. Bella validates
all selected input paths before publishing any jobs. Check `stopped_at`
and `error` in the receipt. On a partial submission retry the identical
document and source, including after reconnecting. A changed source or selection
requires a new build key. The CLI also returns nonzero on a partial receipt.

For a priority build, add `"priority": "urgent"` beside `"build_key"` and
use a new build key. This overrides the priority on every selected recipe
for this submission. The project must allow urgent jobs. When a component
needs to run, Bella prefers the eligible worker with the most CPU available
now, then the most available RAM. Existing attempts keep their reservations.

Use a reproducible recipe and require the toolchain and platform named by
your context in the recipe or execution environment. Set `cacheable` to
`false` for live checks, publishing, changing services, unpinned toolchains or
dependencies, or commands whose desired effect is to run again. Ordinary CLI
submissions default to fresh execution. Pass `--cacheable true --cache-context
<identity>` to opt in. Source blobs are content-addressed in either mode.

The controller can return a prior successful job after cleanup when project,
authenticated principal, component snapshot, full resolved specification,
origin platform and external-input context match. Only opted-in producers
qualify. The latest terminal result must have succeeded and its original worker
must still be connected with the inventory recorded for that attempt. This
includes platform, worker version and advertised capabilities. A portable
recipe's cached result proves the original worker only. Select a platform
in the recipe for a required platform check. Bump the cache context to start
a new generation after an external input changes. A later failed fresh check of the same inputs and specification also invalidates an earlier green. A hit still captures
and hashes the source. Independent in-flight jobs keep their own IDs by default. Pure cacheable producers can opt into [shared execution](distributed-builds.md#sharing-caching-and-cancellation) with `share: true`.
Read the receipt's `submission` and job ID. A reused result keeps its
original execution time, artifacts and worker. A retry with the same
idempotency key returns the original receipt's job, including a failed job.
Independent components can run in parallel through ordinary fleet admission.

## Replacing work

Review active job IDs before submitting another version. Follow the old job
when it already verifies the intended inputs, platform and target. When a new
version is needed, keep its receipt first. Ask who needs the old revision,
including other sessions, PR checks and release consumers. Only after
confirming ownership and that the old result is obsolete, call `cancel_job`
with **the old ID**, `replacement_job_id` and `confirmed_no_consumers: true`. The controller checks the newer job, authenticated principal, session, project, recipe (or matching ad-hoc command signature), execution specification and origin platform before accepting cancellation. Plain MCP cancellation remains available to the submitting principal after a reconnect, for a CLI job, or when switching targets. Replacement requires the original recorded session. The administrative cancellation endpoint also permits a fleet administrator. Watch that job through cleanup and reservation release.
Other sessions and merge batches may still need the original result. Bella
does not infer supersession from submission order.

## Mergify and hosted CI

Mergify can assemble candidate PR batches and request checks for their
combined revision. The example runs those checks in GitHub Actions. Bella's component receipts cover separate fleet submissions. An opt-in
[Mergify configuration](../crates/bella-cli/assets/mergify.yml) uses this
repository's six hosted checks with a two-PR batch and an explicit label.
Print the bundled configuration with `bella mergify-config`. For a repository
opting in, install Mergify, enable Merge Protections, verify required reviews
and check names, and save the configuration as `.mergify.yml`. Assign
merge ownership to Mergify and disable competing native auto-merge for
these PRs. Apply the queue label only after outstanding holds are cleared. Validate the saved file with the Mergify CLI before enabling the queue. [Configuration validation](https://docs.mergify.com/cli/config/)
Keep checks on Mergify's draft batch PRs enabled. A component receipt carries
evidence about its inputs. A required GitHub check still belongs to the exact
candidate revision. Keep LAN credentials out of hosted PR workflows.

Measure qualified batches on historical PRs first. Count check minutes and
successful merges, including failed batches and split or replay costs. An
overlap between two PRs alone gives no measured saving. [Mergify queue rules](https://docs.mergify.com/merge-queue/rules/)
