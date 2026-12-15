# Builderella

<img src="assets/builderella-sticker.png" width="220" alt="Builderella, a ballerina en pointe in a pink tutu, wearing a hard hat and carrying a claw hammer on her tool belt.">

Builderella turns the computers you already have into one build-and-test
pool for coding agents and the people who work with them. An agent (or you)
submits a snapshot of a working tree, uncommitted edits included, and a
recipe. The fleet picks a machine that can run it, reserves the CPU, memory
and disk the job needs, runs build, services, tests and cleanup, and frees
the reservation only after the machine proves the work is gone.

It is one program, `bella`, with three roles:

- **controller**: one per fleet. It holds the queue, the scheduler, the
  object store and the dashboard, and keeps its state in SQLite.
- **worker**: one per build machine. It connects out to the controller (no
  inbound port), runs each attempt in a containment scope, and protects the
  machine's own user: a workstation keeps a foreground reserve that fleet
  work never takes.
- **client**: the command line and a local MCP server (`bella mcp`) for
  Claude Code, Codex and other agents.

Traffic between them is HTTPS with a self-signed fleet certificate that
clients and workers pin by fingerprint when they pair.

## Status

v0.1. The controller, worker, command line and MCP server work end to end on
loopback, and the end-to-end tests run on Linux, macOS and Windows. Not yet
done: a long-running trial across real machines, signed release binaries,
container or VM executors, device and GUI runners, pooled database services
and real cloud providers. `docs/architecture.md` §9 lists what v0.1 leaves
out.

| Host | Containment | Notes |
| --- | --- | --- |
| Linux | cgroup v2, hard limits | Needs a delegated cgroup: run the worker as a systemd unit with `Delegate=yes` (`bella worker service install` writes one). |
| Windows | Job Objects, hard limits | Install the worker as a Windows service (`bella worker service install`): it then always restarts in the same session and finds its job objects again. |
| macOS | process groups, advisory | macOS has no cgroup equivalent. Limits are watched and enforced by eviction, and every view labels them advisory. |

The minimum supported Rust version is 1.89, so macOS 12 on Intel can build
and run it.

## Build

```sh
# Optional: build the dashboard so it is embedded in the controller.
(cd dashboard && npm ci && npm run build)

cargo build --release -p bella-cli
# The binary is target/release/bella (bella.exe on Windows).
```

Without `dashboard/dist`, the controller serves a page that says the
dashboard was not built into the binary.

## Use

[docs/cli.md](docs/cli.md) has a quickstart: a controller on one host, a
worker on another, and a developer submitting a job. In short:

```sh
# controller host
bella controller run --data-dir /var/lib/builderella \
  --public-url https://controller.example:7420 --san controller.example
bella login --local --data-dir /var/lib/builderella
bella controller pair --profile dedicated-builder      # prints bella://…

# build machine
bella worker enroll 'bella://controller.example:7420/#…' --data-dir ~/.bella-worker
bella worker run --data-dir ~/.bella-worker

# developer machine, in a project with a builderella.toml
bella submit test --wait --follow
```

## Placement and job reports

For a portable web build, declare the tools it uses and let Bella choose among macOS, Linux and Windows workers. This recipe runs each command in the project directory.

```toml
[recipes.web]
hosts = ["any"]
requires = ["node>=22.12", "npm"]
steps = [
  { name = "install", run = "npm ci" },
  { name = "build", needs = ["install"], run = "npm run build" },
]
```

For a time-sensitive build, run `bella submit --priority urgent web` in a project that allows urgent jobs. Bella gives it the highest queue priority and picks the eligible worker with the most available CPU, then RAM. If the largest worker cannot take the job, another eligible worker can start it. For a component build, set `"priority": "urgent"` in the selection file.

The submission receipt names otherwise eligible workers missing a declared dependency. Bella keeps the same job ID and looks for a worker that satisfies the requirements. When every suitable worker is busy or missing a tool, the job waits. Use `explain_queue` for its current placement or read the warnings again with `get_job`. An iOS archive with `hosts = ["macos"]` and `requires = ["xcode"]` waits for a capable Mac. Other operating systems generate no dependency warning for that archive.

If a step runs `python`, declare `{ name = "python", version = ">=3", attributes = { command = "python" } }` in `requires`. A worker with only `python3` will report the missing command, and Bella can place the job elsewhere. Use `command = "python3"` when the step calls that name.

For browser tests that use a preinstalled Playwright Chromium headless shell, add `"playwright-chromium=1255"` to `requires`, using the browser revision your project pins. Workers check whether that executable can load and report a missing Linux shared library when the loader identifies it. Install project dependencies from the lockfile inside the job as usual.

Agents can call **`list_job_reports`** or read **`bella --json reports`** for active findings. The report includes:

- **Missing dependencies.** While a job is queued, the report lists otherwise eligible workers missing a required tool. After placement, `get_job` retains the last placement assessment.
- **Quiet attempts.** Two minutes from a confirmed child start without received output, or ten minutes since the last observed child output or step transition. Queue time and runner heartbeats do not advance these clocks. Stale telemetry is identified separately, and a truncated stream cannot establish silence.
- **Resource use.** A fresh worker measurement reached 90% of reserved CPU or memory. Older workers without timestamped samples show usage as unknown. A compiler can legitimately use its full CPU budget.

Inspect the job ID with `get_job` and review its output before deciding to stop it. To stop that job, call `cancel_job` with its ID, or run `bella cancel <job-id>`. Follow it with `wait_job` or `bella wait <job-id>` to verify the terminal outcome and released reservation. An unreachable worker keeps its reservation until it reconnects and proves cleanup.

## Distribute a build from an agent

Give `plan_build` and `submit_build` a list of tasks with commands, compatible
hosts, required tools and resource budgets. Two workers can compile separate
source files and a third job can link their object files once cleanup is
confirmed. Use `build_status` to follow the group. When a dependency fails,
`get_job` can identify the worker and suggest what to check.

The [compile and link example](docs/distributed-builds.md) also covers
runner-native test shards, reusable results and opt-in sharing between agents.

## Documentation

| Document | What it covers |
| --- | --- |
| [docs/cli.md](docs/cli.md) | Every command, its flags, exit codes and where files live. |
| [docs/operations.md](docs/operations.md) | Running a fleet: services, ports, backups, upgrades, troubleshooting. |
| [docs/recipes.md](docs/recipes.md) | The `builderella.toml` format. |
| [docs/agents.md](docs/agents.md) | Connecting Claude Code, Codex and other MCP clients. |
| [docs/architecture.md](docs/architecture.md) | Design decisions and the contract each crate is built against. |
| [docs/acceptance.md](docs/acceptance.md) | Every acceptance scenario and the tests that cover it. |
| [docs/cloud.md](docs/cloud.md) | The cloud capacity model (not wired into v0.1). |

## Development

The rules for contributors and coding agents are in [AGENTS.md](AGENTS.md).
CI runs:

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
(cd dashboard && npm ci && npm run typecheck && npm test -- --run && npm run build)
```

plus `cargo check --workspace --all-targets` on Rust 1.89.

Agents can plan independent build components, see their shared inputs, and
choose whether a check needs fresh execution. The guide includes example MCP
requests and an optional Mergify queue configuration. [Scheduling components](docs/components.md)

## License

MIT. See [LICENSE](LICENSE).
