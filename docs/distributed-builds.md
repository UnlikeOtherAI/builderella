# Distributing work from an agent

Give Bella the independent commands and the files each one needs. The agent
chooses where the build can split. Bella picks eligible workers, reserves
each task separately and delivers the requested files to the next task.
Two tasks can share a worker if it has room.

## Compile two files and link them

Save the following as `build.json` alongside `main.c` and `answer.c`. This
example assumes both files are self-contained and every eligible Linux
builder produces compatible x86-64 objects. Include any headers, generated
sources, flags and toolchain requirements your own build needs.

```json
{
  "build_key": "demo-source-v1",
  "tasks": [
    {
      "name": "main",
      "command": ["gcc", "-c", "main.c", "-o", "main.o"],
      "hosts": ["linux-x86_64"], "requires": ["gcc>=11"],
      "inputs": ["main.c"], "artifacts": ["main.o"],
      "cpu": 1, "memory": "512MiB", "cacheable": false
    },
    {
      "name": "answer",
      "command": ["gcc", "-c", "answer.c", "-o", "answer.o"],
      "hosts": ["linux-x86_64"], "requires": ["gcc>=11"],
      "inputs": ["answer.c"], "artifacts": ["answer.o"],
      "cpu": 1, "memory": "512MiB", "cacheable": false
    },
    {
      "name": "link",
      "command": ["gcc", "main.o", "answer.o", "-o", "program"],
      "hosts": ["linux-x86_64"], "requires": ["gcc>=11"],
      "imports": [
        {"from": "main", "path": "main.o"},
        {"from": "answer", "path": "answer.o"}
      ],
      "artifacts": ["program"],
      "cpu": 1, "memory": "1GiB", "cacheable": false
    }
  ]
}
```

Pass this object directly to `plan_build`, then `submit_build` over MCP.
The CLI takes the same document.

```sh
bella doctor -C . --file build.json
bella submit-build -C . --file build.json
bella wait <link-job-id>
bella artifacts <link-job-id> --download ./results
```

The plan checks worker requirements and controller support without taking
a snapshot or reserving resources. Submission checks the actual inputs.
Use the repository's canonical project name. Set top-level `project` when
there is no `builderella.toml`. Supply either `tasks` or named
[components](components.md) per request.

Inspect `stopped_at` and `error` before treating the receipt as complete.
After a partial submission, retry with identical source, selection and key.
Keep the selection outside the captured tree when changing only its key.
Pass all returned job IDs in `job_ids` to `build_status`. It reports on
exactly those IDs. Check `settled`, `successful` and individual outcomes.
Use `get_job` for details and `get_artifacts` to download the executable.

## Choosing boundaries

* One task runs an argument vector in a new workspace. Each starts with
  one CPU and 1 GiB of memory unless overridden. Set `cpu`, `memory`,
  `disk`, `tokens` and `timeout` as needed. `BELLA_JOBS` carries a parallelism
  hint. Use the tool's worker options when it ignores that variable.
* Tasks are LAN-only. Omitted `hosts` keeps the origin platform. Declare
  `["any"]` only for portable work. Set `target` separately when needed.
  Bella infers common direct tool names. Declare versions and additional
  tools used inside scripts in `requires`. The caller is responsible for
  compatible compilers, SDKs, libraries and object formats across tasks.
* One capture includes dirty changes. Literal `inputs` select files or
  directories. Omitting them includes the whole capture. Outputs used
  as imports must be declared as exact paths. A path must be absent from
  the consumer's captured inputs. Each consumer can import up to 256
  regular files, mounted at those paths without execute permission.
* The controller waits for successful cleanup before adding an artifact
  to a derived snapshot. A blocked link holds no resources. A failed
  producer, absent file or conflicting path rejects the consumer before
  execution. Other independent work continues. The controller can finish
  the graph after the agent disconnects.
* Task names use lowercase letters, digits, dashes and underscores, up to
  64 characters. Use at most 128 tasks after expansion. Cycles and duplicate
  names are rejected. A prerequisite inherits the highest priority among
  dependants. An explicit build priority overrides individual priorities.
  Project priority policy still applies.
* Keep processes that share mutable state or a running service in one
  [recipe](recipes.md). An opaque compiler invocation stays on one worker.

## Reuse the tools that already know how to split work

For a [Clang compilation database](https://clang.llvm.org/docs/JSONCompilationDatabase.html),
an agent can use each independent entry's `arguments` as a starting point.
Resolve its working directory, translate local absolute paths to workspace
paths and include generated inputs. Review commands before submitting them.
Never split a shell-quoted `command` string on spaces.

For independent tests, add any of these tasks to a selection. Each
workspace must have its own locked dependencies, test data and browser or
runner. A wrapper that prepares dependencies must forward the shard flags.

```json
[
  {
    "name": "unit", "command": ["node", "--test"], "hosts": ["any"],
    "runner": "node", "shards": 2, "cpu": 1, "memory": "1GiB", "cacheable": false
  },
  {
    "name": "web", "command": ["node", "scripts/run-playwright.mjs"],
    "requires": ["node>=22", "pnpm"], "hosts": ["any"],
    "runner": "playwright", "shards": 4, "cpu": 2, "memory": "4GiB", "cacheable": false
  },
  {
    "name": "rust", "command": ["cargo", "nextest", "run", "--locked"],
    "runner": "nextest", "shards": 3, "cpu": 2, "memory": "4GiB", "cacheable": false
  }
]
```

For `node --test`, Bella inserts [Node's `--test-shard=i/n`](https://nodejs.org/api/cli.html#--test-shard)
before any file arguments. This adapter targets Node 20.5 or later and
preserves stricter project requirements.

Bella appends [Playwright's `--shard=i/n`](https://playwright.dev/docs/test-sharding)
or [nextest's `--partition hash:i/n`](https://nexte.st/docs/ci-features/partitioning/).
Task names become `web-1-of-4`, `web-2-of-4` and so on. Keep test discovery
and tool versions consistent across shards. Choose the shard count based
on the cost of starting each workspace.

An installed `sccache` can wrap a compiler, for example
`["sccache", "gcc", "-c", "main.c", "-o", "main.o"]`.
Bella asks for both capabilities. Use only caches approved for the project.
The [sccache distributed scheduler](https://github.com/mozilla/sccache/blob/main/docs/DistributedQuickstart.md)
has separate capacity management. Bella neither starts it nor accounts
for machines it uses. Keep remote compilation disabled on Bella workers
unless its capacity is separately reserved.

## Sharing, caching and cancellation

Default to `"cacheable": false`. Reproducible producers can use
`"cacheable": true` with a non-secret `cache_context` identifying pinned
external inputs. A dependency preparation task can publish a verified,
immutable bundle for multiple consumers. Each consumer gets a private
copy. Keep mutable build trees private and check archive contents before
extracting. Consumers with imports always run fresh.

Add `"share": true` on pure, cacheable producers to allow identical active
requests from the same project and principal to use one job. Every
subscriber supplies a distinct build key. A receipt may report
`joined_running`, `reused_success`, `replayed_request` or `created`.

Detach with `cancel_job` using `job_id` and `build_key`, or
`bella cancel <job-id> --build-key <key>`. Other subscribers and queued
consumers keep the producer alive. When nobody needs it, cancellation
uses the ordinary cleanup process. Check the actual job state before
assuming capacity is available.

## When a job fails

Check `failure_help` on `get_job`, `wait_job` or `build_status`, or run
`bella job <id>`. Bella looks for specific signatures in the first errors
and the last 8 KiB of the failed step on the current attempt. Advice
identifies the worker.

| Finding | What to check |
| --- | --- |
| `worker_tool` | Check the worker service account's PATH and tool version. Install the approved tool there if absent and refresh inventory. Add the capability to future requests. |
| `workspace_dependency` | Check source paths and install locked packages in each isolated workspace. |
| `native_dependency` | Check captured headers, generated code, library paths and the target SDK before changing the worker. |
| `dependency_access` | Check approved read-only access to the pinned dependency on that worker. |
| `source_snapshot` | A command needs Git history, which a snapshot does not contain. Pass the commit in the job's env. |
| `memory`, `disk_space` | Raise the recipe's `memory` or `disk`, or the tool's own limit. |

The original outcome and exit code remain available. A hint is evidence
to investigate. Bella never executes suggested commands from build output,
changes machine packages or retries a build because of a hint.

`failure_errors` says how many different errors the step printed and on
which line the first one is. `bella logs <id> --errors` or `read_logs`
with `errors: true` shows them.

`failure_history` compares the failure with other runs of the same recipe
(or of the same command, for a job without a recipe) in the last two
weeks. An earlier run counts when it had every error this one has;
numbers, identifiers and temporary paths are ignored. Its `message` names
the earlier jobs and says whether the source has changed since, whether
the failure followed the work to other machines, and whether the same
source passed on another one. The controller keeps hashes of the errors
for this, not their text.

## Rollout and placement

A client can submit independent tasks to a controller advertising
`component_builds_v1`. Imports, sharing and physical host configuration
require `distributed_builds_v1`. Upgrade the controller first, then clients.
Refresh workers to advertise the new rustfmt, Clippy, sccache and nextest probes. A direct `cargo fmt` or `cargo clippy` task requires the corresponding component. Add `rustfmt` and `clippy` to named recipes that use them once the workers advertise them.

For a guest that draws from a host's hardware, an administrator can run
`bella machine policy <guest> --physical-host <host-machine-id>`. Verify the
physical pairing first. Host and guests retain their own budgets and share
the host ceiling. Pausing or draining the physical host also blocks guest
admission. Use `--physical-host standalone` only after the guest is idle
and no longer shares the hardware.

Planning samples up to 128 recent completed jobs for the project and
recipe. Only comparable specifications and origins count. After eight
measured peaks the memory suggestion uses the maximum, switching to P95
at 40 samples, with 25% extra headroom. A known exhausted limit is a lower
bound. Recommendations never edit reservations. When each eligible worker
has at least three comparable successes with its current inventory, elapsed
time from offer through release can break placement ties for non-urgent
work. Sparse history keeps the existing ordering.
