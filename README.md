# Builderella

<img src="assets/builderella-sticker.png" width="220" alt="Builderella, a ballerina en pointe in a pink tutu, wearing a hard hat and carrying a claw hammer on her tool belt.">

Builderella spreads development builds and test runs across the computers
you already own. A coding agent (or you) submits a snapshot of a working
tree, uncommitted edits included, plus a recipe. Builderella picks a
machine that has the right OS and tools, reserves the CPU, memory and disk
the job needs, runs it, sends back logs and artifacts, and frees the
reservation once the machine proves the work is gone.

It is one program, `bella`. You drive it from the command line or, from a
coding agent, through its MCP server. Both use the same API.

- [Why it exists](#why-it-exists)
- [It is not CI](#it-is-not-ci)
- [Made for the machines you already have](#made-for-the-machines-you-already-have)
- [How it works](#how-it-works)
- [Get started](#get-started)
- [Provision a new build machine](#provision-a-new-build-machine)
- [Dependencies are your job](#dependencies-are-your-job)
- [Recipes by example](#recipes-by-example)
- [Using it from a coding agent](#using-it-from-a-coding-agent)
- [Split one change across machines and operating systems](#split-one-change-across-machines-and-operating-systems)
- [Watching, reports and stopping jobs](#watching-reports-and-stopping-jobs)
- [Documentation](#documentation)

## Why it exists

Running five or ten coding agents at once is normal now, and so is each of
them spawning subagents. Every one of them wants to compile and run tests,
often at the same moment, and by default they all do it on the machine you
are sitting at. The CPU stays pinned at 100%. A build that takes two
minutes on its own takes fifteen. Agents time out waiting for each other's
builds, and the machine you are typing on stops responding.

The bottleneck in that workflow is local compute, before anything is
committed. Builderella puts the rest of your hardware to work on it: the
agents keep writing code on your workstation, and the builds and tests go to
whichever machine has room, in parallel, without overloading any of them.
When the fleet is full, jobs wait in a queue rather than all landing on one
CPU.

## It is not CI

Builderella and CI solve different problems. Keep your CI.

| | CI (GitHub Actions, Buildkite, Jenkins, …) | Builderella |
| --- | --- | --- |
| Starts when | A commit is pushed, a PR opens, a merge is queued | An agent or developer needs a build, mid-task |
| Builds | A commit | The working tree on disk, uncommitted edits included |
| Answers | "Can this merge?" | "Does what I just wrote compile and pass?" |
| Who waits | Reviewers and the merge queue | The agent that is writing the code |
| Runs on | Hosted or dedicated runners | The machines you already own |
| Protects | The main branch | Your workstation, and the people using the other machines |

Builderella does not post statuses to pull requests or gate merges. It
speeds up the development loop that comes before them.

It is also not a distributed compiler such as distcc, sccache-dist or Bazel
remote execution. Those spread one build system's compiler calls across
machines. Builderella schedules whole jobs (`cargo test`,
`npm run build`, `xcodebuild`, a Gradle build) from any build system,
and an agent can split work into independent tasks when it knows where the
seams are ([distributed builds](docs/distributed-builds.md)).

## Made for the machines you already have

The old Intel Mac mini on a shelf, last generation's gaming PC, a laptop
with a cracked screen, the Linux box under the desk: if it can run your
toolchain, it can take builds.

- **One binary.** No Docker, no database server, no message broker, no
  Kubernetes. The minimum Rust version is 1.89, so `bella` still builds and
  runs on macOS 12 on Intel.
- **No inbound ports.** Workers connect out to the controller over HTTPS.
  You need no VPN and no port forwarding.
- **Mixed operating systems and CPUs.** macOS, Windows and Linux, on x86-64
  or ARM, in one fleet. A job goes only to machines that have the platform
  and tools it declares. A Windows PC can also run a Linux worker in WSL.
- **Small machines still help.** Each job reserves what it needs, so a
  4-core box with 8 GiB takes lint and unit-test jobs while a 32-core
  machine compiles. Urgent jobs go to the machine with the most free CPU.
- **Shared machines stay usable.** A workstation keeps a foreground reserve
  that fleet work never takes, and whoever sits at it can pause the worker
  or let it use more for a while.
- **Flaky hardware is expected.** A worker records what it runs in a local
  journal and recovers after a crash or reboot. A job that touches nothing
  outside its workspace can be retried automatically (`max_attempts`) when
  its machine disappears. Capacity is freed only after cleanup is confirmed.

Two limits matter for older hardware. A job runs on one machine from start
to finish, and memory is never pooled across machines, so each job needs a
machine with enough RAM for it. Every machine also keeps 50 GiB free on its
work volume by default and takes no new work below that. Lower it for a
small disk with `bella machine policy <machine> --disk-floor 20GiB`.

## How it works

`bella` has three roles:

- **controller**: one per fleet. It holds the queue, the scheduler, the
  content-addressed object store and the dashboard, and keeps its state in
  SQLite.
- **worker**: one per build machine. It keeps one outgoing WebSocket to the
  controller, runs each attempt in a containment scope, and reports its
  hardware, its installed tools and its load.
- **client**: the command line (`bella submit`, `bella wait`, …) and a
  local MCP server (`bella mcp`) for Claude Code, Codex and other agents.
  Both talk to the controller's HTTPS REST and server-sent-events API, so a
  job submitted from one can be followed from the other or from the
  dashboard.

Traffic is HTTPS with a self-signed fleet certificate. Clients and workers
pin its fingerprint when they pair, so no public certificate authority is
needed.

A job's life:

1. **Capture.** The client snapshots the working tree as it is on disk:
   tracked files and untracked files git does not ignore, uncommitted edits
   included. Files that look like secrets (`.env`, `*.pem`, `*.key`, …) are
   left out. Only objects the controller does not already have are
   uploaded.
2. **Place.** The scheduler matches the recipe's platforms and required
   tools against each worker's inventory, checks free capacity and the
   machine's protection policy, and reserves the job's peak CPU, memory and
   disk on one machine. A job that fits nowhere waits, with a reason per
   machine.
3. **Run.** The worker materializes the snapshot in a fresh workspace and
   runs the recipe's steps: builds, background services with readiness
   checks, tests, then cleanup. Logs stream back live.
4. **Release.** Artifacts and test reports are collected. The reservation is
   freed only after the worker proves every process from the attempt is
   gone.

Containment per host:

| Host | Containment | Notes |
| --- | --- | --- |
| Linux | cgroup v2, hard limits | Needs a delegated cgroup: run the worker as the systemd unit `bella worker service install` writes (`Delegate=yes`). |
| Windows | Job Objects, hard limits | Install the worker as a Windows service, so it restarts in the same session and finds its job objects again. |
| macOS | process groups, advisory | macOS has no cgroup equivalent. The worker watches usage and evicts work that exceeds its reservation, and every view labels the limits advisory. |

The dashboard is served by the controller at its public URL.

![Dashboard overview: machines online, running and queued jobs, and items that need attention](docs/images/dashboard/overview-1280.webp)

![Machines page: each machine's status, free CPU and memory, jobs and conditions such as low disk or battery power](docs/images/dashboard/machines-1280.webp)

*Both screenshots use the dashboard's sample data.*

## Status

v0.1. The controller, worker, command line, MCP server and dashboard work
end to end, the end-to-end tests run on Linux, macOS and Windows, and
Builderella builds and tests itself on a small mixed fleet of macOS, Windows
and Linux (including WSL) machines.

Not done yet: signed release binaries, container or VM executors, device
and GUI runners, pooled database services and real cloud providers.
[docs/architecture.md](docs/architecture.md) §9 lists everything v0.1 leaves
out.

## Get started

You need one **controller** (an always-on machine every other machine can
reach on TCP 7420), one or more **workers**, and the **client** on each
machine where you or your agents write code. One machine can play all
three roles.

### 1. Build `bella`

There are no prebuilt releases yet. Build it with Rust 1.89 or newer. The
controller's binary should also embed the dashboard, which needs Node.js
22.12 or newer:

```sh
git clone https://github.com/UnlikeOtherAI/builderella.git
cd builderella
(cd dashboard && npm ci && npm run build)   # controller only
cargo build --release --locked -p bella-cli
# target/release/bella (bella.exe on Windows)
```

Without `dashboard/dist`, the controller serves a page saying the dashboard
was not built in. Once a fleet is running it can build `bella` for its
other machines: this repository's [`builderella.toml`](builderella.toml)
has `release-linux`, `release-windows` and macOS release recipes.

```sh
bella submit release-linux --wait
bella artifacts <job-id> --download ./bella-linux
```

### 2. Start the controller

```sh
bella controller run --data-dir /var/lib/builderella \
  --listen 0.0.0.0:7420 --public-url https://controller.example:7420 \
  --san controller.example
```

On first start it prints the certificate fingerprint and the administrator
token, once. The token is also kept in the data directory, readable by its
owner only. Log in with it on the same host:

```sh
bella login --local --data-dir /var/lib/builderella \
  --controller-url https://controller.example:7420
```

To keep the controller running across reboots, install it as a service with
the same flags (`--print` shows the definition first):

```sh
bella controller service install --data-dir /var/lib/builderella \
  --public-url https://controller.example:7420 --san controller.example
```

Open `https://controller.example:7420` for the dashboard and sign in with a
token. The browser has to accept the self-signed certificate once: compare
the SHA-256 fingerprint it shows with the one the controller printed.

### 3. Add build machines

See [Provision a new build machine](#provision-a-new-build-machine).

### 4. Connect a developer machine and its agents

An administrator mints a token for each developer:

```sh
bella token create --role developer --name alice
```

On the developer's machine:

```sh
bella login https://controller.example:7420 --fingerprint <fingerprint> --token-stdin
cd my-project                    # has a builderella.toml
bella setup-agent claude -C .    # or: bella setup-agent codex -C .
bella submit test --wait --follow
```

`bella setup-agent` registers the MCP server with Claude Code or Codex.
[Using it from a coding agent](#using-it-from-a-coding-agent) has the
details and the manual setup.

## Provision a new build machine

Each build machine needs three things: the `bella` binary for its OS and
CPU, the toolchains for the projects it will build, and a single-use pairing
code from the controller.

**1. Prepare the machine.**

- Choose the account the worker runs as. Jobs run as that account and use
  its toolchains, and it must own the worker's data directory.
- Install the compilers, SDKs and runtimes your projects need, as that
  account. Builderella installs nothing; see
  [Dependencies are your job](#dependencies-are-your-job).
- Keep it awake. Turn off sleep on a dedicated builder: a machine that
  sleeps loses the attempt it was running.
- Check it can reach the controller on TCP 7420. It needs no inbound port.
- Stop any other build scheduler or CI runner on it. Two schedulers on one
  machine plan with the same CPU and memory and overbook it.

**2. Install `bella`** at a stable absolute path, such as
`/usr/local/bin/bella` or `C:\Program Files\Builderella\bella.exe`. The
service runs the binary by that path; to upgrade, replace the file in place.

**3. Create a pairing code** on the controller host, as an administrator:

```sh
bella controller pair --profile dedicated-builder
# bella://controller.example:7420/#<fingerprint>.<code>
```

The code is single use and expires after ten minutes. Pass it over a
channel you trust, such as your own terminal or an SSH session. The profile
says what the machine is for and how much of it fleet work may use:

| Profile | Use it for | Kept back for the machine's own user | Other defaults |
| --- | --- | --- | --- |
| `dedicated-builder` | A machine nobody works on | 10% CPU, 10% memory (at least 2 GiB) | No attempt limit |
| `protected-workstation` (default) | A machine someone uses every day | 20% CPU, 20% memory (at least 4 GiB) | One attempt at a time, low priority |
| `portable-builder` | A laptop | 20% CPU, 20% memory (at least 4 GiB) | Two attempts, low priority, only on AC power above 50% battery |
| `infrastructure-only` | The controller host, a NAS | Everything | Takes no builds |

Change it later with `bella machine policy <machine> --profile …`.

**4. Enroll and self-test**, on the new machine, as the worker's account:

```sh
bella worker enroll 'bella://controller.example:7420/#…' --data-dir <dir> --name old-mini
bella worker self-test --data-dir <dir>
```

Enrolling probes the hardware and installed tools, runs the containment
self-test, and exchanges the pairing code for the machine's own identity.
`self-test` runs one small command the way a job step runs and prints the
commissioning report.

**5. Install the worker as a service**, so it starts at boot and restarts
after a crash. Add `--print` to see the definition first.

| Host | Commands | Points to know |
| --- | --- | --- |
| Linux | `sudo bella worker service install --data-dir /var/lib/bella-worker --account builder` | Writes a systemd unit with `Delegate=yes`, which hard limits need. A per-user unit (`--user`) starts at boot only with `loginctl enable-linger`. Logs go to the journal. |
| macOS | `bella worker service install --data-dir ~/.bella-worker --user` | A LaunchAgent for the logged-in user, so it uses that user's toolchains. It needs a graphical login session: a headless Mac needs automatic login. Select Xcode with `xcode-select` and accept its licence before enrolling. |
| Windows | `bella worker service install --data-dir C:\bella-worker --account .\builder` | Run from an elevated prompt. It asks for the account's password on the terminal. Grant the account "Log on as a service" (Local Security Policy → User Rights Assignment); `install` does not. Workspaces go under `C:\bw` to stay clear of the path length limit. |

**6. Check it joined.**

```sh
bella fleet                    # the new machine, its state and free capacity
bella machine show old-mini    # hardware, policy and disk floor
bella plan --platform any --require -- git --version
```

`bella plan` asks the controller which machines could run a job and why the
others could not, without uploading anything.

### A Linux worker on a Windows PC (WSL 2)

A Windows machine can run a second worker, for Linux jobs, inside WSL 2:

1. Enable systemd in the distribution (`[boot]` `systemd=true` in
   `/etc/wsl.conf`), then install `bella` and your Linux toolchains there.
2. Enroll and install it like any Linux worker. A per-user unit with
   `loginctl enable-linger` works.
3. Stop Windows from shutting the distribution down when no terminal is
   attached, which kills running jobs: raise WSL's idle timeouts in
   `.wslconfig`, and keep a process running in the distribution, for
   example with a scheduled task that runs
   `wsl -d Ubuntu --exec /bin/sleep infinity` at startup.
4. Tell the controller both workers share one machine's hardware, so they
   are not both given its full CPU and memory:

   ```sh
   bella machine policy <wsl-worker> --physical-host <windows-machine-id>
   ```

### Upgrading a worker

Drain it (`bella worker drain --data-dir <dir>` locally, or
`bella machine drain <machine>` as an administrator), wait until it runs
nothing, stop the service, replace the binary, and start it again. All
machines in a fleet must speak the same protocol version.
[docs/operations.md](docs/operations.md#upgrades) has the full procedure,
including a check for macOS workers.

## Dependencies are your job

Builderella schedules work. It does not install, upgrade or select
toolchains on any machine. Each worker runs your commands with the tools
already installed there, under the worker's account. You are responsible
for:

- installing the compilers, SDKs, runtimes and system libraries each
  project needs, on every worker that should build it, in versions the
  project accepts;
- keeping them compatible where outputs are combined, for example when one
  machine links object files compiled on two others;
- one-time setup such as accepting the Xcode or Android SDK licences;
- making the tools reachable by the service. A service does not read your
  shell profile, and steps start with a minimal environment rather than the
  worker's. If a tool lives in a user directory such as `~/.cargo/bin`, put
  it on `PATH` in the recipe, as this repository's own recipes do.

What Builderella does to help:

- Each worker probes for common tools when it enrolls and every ten
  minutes after: `git`, `git-lfs`, `tar`, `rust`, `cargo`, `rustfmt`,
  `clippy`, `cargo-nextest`, `sccache`, `node`, `npm`, `pnpm`, `yarn`,
  `bun`, `python`, `go`, `jdk`, `gradle`, `kotlin`, `swift`, `xcode`, iOS
  simulators, `msvc`, `dotnet`, `cmake`, `ninja`, `make`, `clang`, `gcc`,
  `docker`, `android-sdk`, a Playwright Chromium and a GUI session. A tool
  you install later is picked up within ten minutes and can then admit
  waiting jobs.
- A recipe declares what it needs (`requires = ["node>=22.12", "npm"]`),
  and the job goes only to machines that have it.
- While a job waits, its submission receipt and `list_job_reports` name the
  otherwise eligible workers that lack a required tool.
- When a step fails, `get_job` and `bella job <id>` can point at a missing
  worker tool, a missing project dependency or a native library problem,
  and name the worker to check.

Project dependencies (npm packages, crates, Python packages) are a
different matter. Each job starts in a fresh workspace, so install them
from your lockfile inside the job, as you would on a clean CI runner.

## Recipes by example

Recipes live in `builderella.toml` at the project root. Each one says what
to run, where it may run and how much of a machine it needs.
[docs/recipes.md](docs/recipes.md) is the full reference. Every example
below is a complete file, checked by the test suite.

### A first recipe

```toml
[project]
name = "my-app"

[recipes.test]
hosts = ["linux", "macos"]
requires = ["rust>=1.85"]
cpu = 4
memory = "8GiB"
timeout = "20m"
run = "cargo test"
```

Without `hosts`, a job runs only on machines with the same OS and CPU
architecture as the one that submitted it. Declare every platform the
recipe works on, so the scheduler has more machines to choose from:

```sh
bella submit test --wait --follow
```

### A portable web build

```toml
[project]
name = "web-app"

[recipes.web]
hosts = ["any"]
requires = ["node>=22.12", "npm"]
cpu = 2
memory = "4GiB"
steps = [
  { name = "install", run = "npm ci" },
  { name = "build", needs = ["install"], run = "npm run build" },
]
artifacts = ["dist/**"]
```

A Node build runs the same on macOS, Linux and Windows, so `hosts = ["any"]`
lets every worker with Node 22.12 or newer take it.

### Tests against a real database

```toml
[project]
name = "my-api"

[recipes.e2e]
description = "End-to-end tests against a real database"
hosts = ["linux"]
requires = ["rust>=1.85"]
timeout = "30m"
test_reports = ["target/junit.xml"]

[[recipes.e2e.steps]]
name = "build"
run = "cargo build --locked"
cpu = 8
memory = "6GiB"

[[recipes.e2e.steps]]
name = "db"
kind = "service"
run = ["postgres", "-D", "data"]
cpu = 1
memory = "1GiB"
ports = [5432]
ready = { tcp = 5432, timeout = "30s" }

[[recipes.e2e.steps]]
name = "tests"
kind = "test"
run = "cargo test --test e2e"
needs = ["build", "db"]
cpu = 4
memory = "6GiB"
```

Services run in the background until the other steps finish. The job
reserves what can be in use at once: the database plus the largest other
step, 9 CPUs and 7 GiB here. Add an `[recipes.<name>.environment]` table to
keep services running after the job, as a dev server you can connect to.

### Tools called by a specific name

```toml
[project]
name = "python-app"

[recipes.test]
hosts = ["any"]
cpu = 1
memory = "256MiB"
requires = [{ name = "python", version = ">=3", attributes = { command = "python" } }]
run = ["python", "-m", "unittest", "discover"]
```

A worker that has only `python3` reports the missing `python` command, and
the job goes elsewhere. Use `command = "python3"` when the step calls that
name; `requires = ["python3"]` is shorthand for it.

For browser tests on a preinstalled Playwright Chromium headless shell, add
the browser revision your project pins, such as `"playwright-chromium=1255"`,
to `requires`. Workers check that the executable can load and report a
missing Linux shared library when the loader names it.

### Long, quiet steps

```toml
[project]
name = "game"

[defaults]
no_output_timeout = "15m"

[recipes.package]
hosts = ["windows"]
cpu = 8
memory = "16GiB"
timeout = "2h"

[[recipes.package.steps]]
name = "cook"
run = ["cmd.exe", "/d", "/c", "cook.cmd"]
no_output_timeout = "45m"

[[recipes.package.steps]]
name = "smoke"
kind = "test"
run = ["cmd.exe", "/d", "/c", "smoke.cmd"]
```

A `task` or `test` step that prints nothing and uses almost no CPU (under
2% of one core) for 10 minutes is stopped, and its log says how to change
the limit. A busy compiler that prints nothing does not trip it. Set
`no_output_timeout` in `[defaults]`, on a recipe or on a step, or override
it for one job with `bella submit --no-output-timeout 30m` or the MCP
argument `no_output_timeout_secs`. `"none"`, `"off"` or `"0s"` turns it off.

### Urgent jobs

```sh
bella submit --priority urgent web
```

An urgent job goes to the front of the queue and to the eligible worker with
the most CPU available now, then the most free RAM. The project must allow
urgent jobs (`bella project set <name> --allow-urgent true`).

### One-off commands

You do not need a recipe for a quick check. A command after `--` runs
without a shell:

```sh
bella plan --platform any --require -- node --version
bella submit --platform any --require --cpu 2 --memory 4GiB -- npm test
```

A bare command runs on machines like the one that submitted it, unless
`--platform … --require` says otherwise (pass `--platform any --require` for
portable commands). For recipes, omit `--platform` so the recipe's `hosts`
applies across all compatible machines; only restrict to a single platform or
`--machine <name>` when there is no other option, as a pinned job waits while
other machines sit idle.

## Using it from a coding agent

`bella mcp` is a local [Model Context Protocol](https://modelcontextprotocol.io)
server. The agent starts it as a subprocess; it captures the agent's working
tree on that machine and talks to the controller with the credentials
`bella login` saved.

```sh
bella setup-agent claude -C .    # Claude Code, local project scope
bella setup-agent codex -C .     # Codex, current user profile
```

Or register it by hand:

```sh
claude mcp add --transport stdio bella -- \
  /absolute/path/to/bella mcp --root /absolute/path/to/project
codex mcp add bella -- /absolute/path/to/bella mcp --root /absolute/path/to/project
```

The server gives the agent sixteen tools:

| Tools | For |
| --- | --- |
| `plan_job`, `submit_job` | Dry-run or submit one recipe or command. `submit_job` returns the job id at once. |
| `wait_job`, `read_logs`, `get_job`, `get_artifacts` | Follow a job, page through its log, read its outcome and failing step, download outputs. |
| `plan_build`, `submit_build`, `build_status` | Check, submit and follow several components or tasks from one capture. |
| `explain_queue`, `list_fleet`, `list_job_reports` | Why a job waits, what each machine has free, and active findings. |
| `cancel_job` | Stop a job. Nothing else cancels one. |
| `get_environment`, `renew_environment`, `finish_environment` | Services kept running after a job. |

The agent's loop is `submit_job` → `wait_job` (repeat until it stops timing
out) → `read_logs` or `get_job` on failure → `get_artifacts`. Closing the
server, a `wait_job` timeout or the agent giving up cancels nothing. Log
text comes back marked as untrusted build output, and the server never
reads or writes outside its `--root` directories. Agents cannot change
machine policy, budgets or enrollment.

To make agents use the fleet rather than building locally, say so in their
instructions (`CLAUDE.md`, `AGENTS.md`):

```markdown
## Builds and tests

Run builds, tests and other heavy commands through the `bella` MCP server
(`submit_job`, then `wait_job` and `read_logs`), not on this machine.
Leave `platform` and `machine` unset unless there is no other option — let the
recipe's `hosts` distribute work across every compatible OS (or pass
`platform: "any", require: true` for portable bare commands). If a job fails
for infrastructure reasons, report it; do not fall back to an unbounded local
build.
```

[docs/agents.md](docs/agents.md) covers every tool's arguments, Codex's
tool timeout, other MCP clients and the protocol versions supported.

## Split one change across machines and operating systems

An agent often knows its change touches several independent parts. It can
submit them together from one capture, and Bella runs each part on a
machine that fits it, in parallel.

### Components on different operating systems

Give each component a recipe with its own platforms, tools and `inputs`.
`inputs` lists the files and directories the component depends on, and only
those reach the worker:

```toml
[project]
name = "notes"

[recipes.ios]
hosts = ["macos"]
requires = ["xcode>=16"]
inputs = ["ios", "shared"]
cpu = 4
memory = "8GiB"
run = "xcodebuild -project ios/Notes.xcodeproj -scheme Notes -destination 'generic/platform=iOS Simulator' build"

[recipes.api]
hosts = ["linux"]
requires = ["node>=22", "npm"]
inputs = ["api", "shared", "package.json", "package-lock.json"]
cpu = 2
memory = "4GiB"
steps = [
  { name = "install", run = "npm ci" },
  { name = "test", kind = "test", needs = ["install"], run = "npm test --workspace api" },
]

[recipes.desktop]
hosts = ["windows"]
requires = ["dotnet"]
inputs = ["desktop", "shared"]
cpu = 4
memory = "8GiB"
run = ["dotnet", "build", "desktop/Notes.sln"]
```

Then select the components the change affects:

```json
{
  "build_key": "notes-sync-fix-1",
  "components": [
    {"recipe": "ios", "cacheable": false},
    {"recipe": "api", "cacheable": false},
    {"recipe": "desktop", "cacheable": false}
  ]
}
```

An agent passes this object to `plan_build` and `submit_build`; from a
terminal, save it as `selection.json`:

```sh
bella doctor -C . --file selection.json        # per-component placement check
bella submit-build -C . --file selection.json  # one capture, one job per component
```

The iOS build goes to a Mac with Xcode, the API tests to a Linux worker and
the desktop build to Windows, all at once. A change under `shared` affects
all three; a change under `api` needs only `api`. `plan_job` shows each
component's inputs and where they overlap. Reproducible components can opt
into reusing an earlier green result with `"cacheable": true` and a
`cache_context` naming their pinned external inputs.
[docs/components.md](docs/components.md) covers result reuse, urgent
selections and replacing an older job safely.

### Compile on several machines, link on another

For one build, an agent can describe independent tasks and the files each
one passes on. Two workers compile, a third links:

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

```sh
bella doctor -C . --file build.json
bella submit-build -C . --file build.json
bella wait <link-job-id>
bella artifacts <link-job-id> --download ./results
```

The link waits until both compiles have succeeded and cleaned up, and holds
no resources while it waits. You are responsible for compatible compilers
and object formats on every machine involved.

### Test shards

A task can be split into shards for Node's test runner, Playwright or
nextest. Bella adds the shard flags and names the tasks `web-1-of-4`,
`web-2-of-4`, …:

```json
{
  "build_key": "web-tests-1",
  "tasks": [
    {
      "name": "web", "command": ["node", "scripts/run-playwright.mjs"],
      "requires": ["node>=22", "pnpm"], "hosts": ["any"],
      "runner": "playwright", "shards": 4, "cpu": 2, "memory": "4GiB", "cacheable": false
    }
  ]
}
```

Follow every job in a group with `build_status` (MCP) or `bella wait`.
[docs/distributed-builds.md](docs/distributed-builds.md) covers compilation
databases, sccache, shared producers and failure hints.

## Watching, reports and stopping jobs

```sh
bella jobs                     # active jobs
bella job <id>                 # phase, outcome, failing step, machine
bella logs <id> --follow
bella explain <id>             # why a job is waiting, per machine
bella queue                    # queue order and each project's fair share
bella fleet                    # machines, flags, reservations
bella reports                  # active findings (also list_job_reports)
```

Reports list:

- **Missing dependencies**: while a job is queued, otherwise eligible
  workers that lack a required tool. After placement, `get_job` keeps the
  last placement assessment.
- **Quiet attempts**: no output two minutes after a confirmed child start,
  or ten minutes since the last output or step transition. Queue time and
  runner heartbeats do not count as activity, and a truncated log stream
  cannot prove silence.
- **Resource use**: a fresh measurement reached 90% of the reserved CPU or
  memory. A compiler can legitimately use its whole CPU budget.

Read a job's output before stopping it. Then `bella cancel <id>` (or
`cancel_job`), and `bella wait <id>` (or `wait_job`) to see it reach its
final state and release its reservation. An unreachable worker keeps its
reservation until it reconnects and proves cleanup.

The person at a workstation can act locally, with or without the
controller:

```sh
bella worker pause --data-dir <dir>       # take no new work; running work continues
bella worker resume --data-dir <dir>
bella worker drain --data-dir <dir>       # take no new work and run empty
bella worker boost --data-dir <dir> --for 30m   # let fleet work use more for a while
```

## Documentation

| Document | What it covers |
| --- | --- |
| [docs/cli.md](docs/cli.md) | Every command, its flags, exit codes and where files live. |
| [docs/operations.md](docs/operations.md) | Running a fleet: services, ports, certificates, backups, upgrades, troubleshooting. |
| [docs/recipes.md](docs/recipes.md) | The `builderella.toml` format, every key. |
| [docs/agents.md](docs/agents.md) | Connecting Claude Code, Codex and other MCP clients; every tool. |
| [docs/components.md](docs/components.md) | Submitting several components from one capture, result reuse, replacing jobs, Mergify. |
| [docs/distributed-builds.md](docs/distributed-builds.md) | Agent-defined compile, link and test-shard tasks, sharing and failure hints. |
| [docs/advisor.md](docs/advisor.md) | Optional language models that explain failed jobs, and how to compare them. |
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

Builderella develops on itself: [`builderella.toml`](builderella.toml) has
recipes for each check, so `bella submit check-distribution --wait --follow`
runs the full Rust workspace on whichever worker has room. Release-mode
benchmarks for the controller, worker and CLI are in
`crates/*/examples/perf*_bench.rs`.

## License

MIT. See [LICENSE](LICENSE).
