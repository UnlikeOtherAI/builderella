# Running a fleet

This page is for whoever looks after the controller and the build machines.
[cli.md](cli.md) has the commands themselves; this page says how to put them
together and what to watch for.

## Layout and network

- **Machines own their dependencies.** Each enrolled machine is responsible for
  installing and maintaining the toolchains, SDKs, and runtimes (Rust, Node,
  Docker, Xcode, Android SDK, etc.) needed by the workloads you want it to run.
  Builderella installs nothing on workers; check the **Compatibility** page in
  the dashboard to see which machines are missing a tool or too small for
  active jobs.
- **One controller per fleet.** It listens on TCP 7420 by default
  (`--listen`). Clients and workers connect to it; it never connects to
  them. Allow inbound 7420 on the controller host from the machines that use
  it, and nothing else.
- **Workers need no inbound port.** Each keeps one outgoing WebSocket to the
  controller. Services that a job starts listen on loopback on the worker,
  and environment endpoints are reported as loopback addresses.
- **Run one scheduler per machine.** If another build scheduler or CI runner
  also uses a machine, both will plan with the same CPU and memory and
  overbook it. Stop the other one before a bella worker starts there.

## Certificate and pairing

The controller generates its fleet certificate on first start in
`<data-dir>/tls` and prints its SHA-256 fingerprint. Clients and workers pin
that fingerprint when they log in or enroll, and refuse to talk to a server
that presents any other certificate (exit code 5, "the certificate
fingerprint changed").

- Keep `tls/` with the rest of the data directory. If it is lost, the new
  certificate has a new fingerprint, and every client must log in again and
  every worker must be enrolled again with a fresh data directory.
- `--san` names the certificate is issued for are only used when the
  certificate is first generated.
- The pinned check ignores the certificate's validity dates, so it does not
  expire under you.
- A pairing code is single use and valid for ten minutes by default
  (`bella controller pair --ttl`). Hand the `bella://…` string over a channel
  you trust. `/enroll` is rate limited per source address and fleet-wide.

## Tokens and roles

`bella token create --role viewer|developer|admin --name <name>` prints a new
token once. The controller stores only its hash.

| Role | May |
| --- | --- |
| viewer | read jobs, logs, artifacts, the fleet and the queue |
| developer | also submit, cancel, and renew or finish environments |
| admin | also mint tokens and pairing codes, change machine and project policy, retire machines |

Machine tokens are minted at enrollment and only open the worker socket,
the object routes and snapshot downloads.

## Installing as services

Install the controller and each worker as a service so they start with the
machine and restart after a crash. `--print` shows the definition first.

```sh
bella controller service install --data-dir /var/lib/builderella \
  --public-url https://controller.example:7420 --san controller.example --print
bella worker service install --data-dir /var/lib/bella-worker --account builder --print
```

| Host | What gets installed | Points to know |
| --- | --- | --- |
| Linux | a systemd system unit (a user unit with `--user`) | The worker unit has `Delegate=yes`, which the cgroup v2 adapter needs. A system worker must name its `--account`. A user unit starts at boot only with lingering enabled (`loginctl enable-linger`). Logs go to the journal. |
| macOS | a LaunchAgent for the worker (always `--user`); a LaunchAgent or, as root, a LaunchDaemon for the controller | The worker runs as the logged-in user so it can use that user's toolchains, and needs a graphical login session to load. Logs go to `<data-dir>/logs`. |
| Windows | a Windows service | The controller defaults to LocalSystem. The worker runs as the `--account` you name; an ordinary account needs its password (asked for on the terminal) and the "Log on as a service" right, which `install` does not grant. Logs go to `<data-dir>\logs\bella-YYYY-MM-DD.log`. |

Notes that apply everywhere:

- The service runs the `bella` binary by the absolute path it had at install
  time. Replace the binary in place to upgrade.
- The worker's account must own its data directory, its work root and the
  toolchains jobs use.
- A stop gives the process 160 seconds: the cleanup timeout plus the
  terminate grace plus a margin. Running attempts are stopped, cleaned up and
  released before the worker exits. Windows allows much less at system
  shutdown; whatever is left is finished by the worker's recovery when it
  next starts.
- `bella` raises its soft open-file limit to the hard limit when it runs as
  controller or worker (launchd's default is 256). If the hard limit itself is
  low, raise it in the service definition.

## Protecting the people who use the machines

Every machine has a profile, chosen when the pairing code is made
(`bella controller pair --profile …`) and changeable later with
`bella machine policy`. The profile sets the foreground reserve that fleet
work never takes:

| Profile | CPU kept back | Memory kept back | Other defaults |
| --- | --- | --- | --- |
| `protected-workstation` (default) | 20% | 20%, at least 4 GiB | one attempt at a time, low priority |
| `portable-builder` | 20% | 20%, at least 4 GiB | two attempts, low priority, only on AC power and above 50% battery |
| `dedicated-builder` | 10% | 10%, at least 2 GiB | no attempt limit |
| `infrastructure-only` | | | accepts no builds |

Every profile also keeps 50 GiB free on the work volume and takes no new work while there is less. Change it per machine with `bella machine policy <machine> --disk-floor 80GiB`, add a share of the volume with `--disk-floor-percent`, or edit it under Settings in the dashboard.

These are starting values, not measurements; check them on the machine. The
person at a workstation can also act locally, with or without the
controller: `bella worker pause`, `resume`, `drain`, `undrain` and
`boost --for 30m`.

A machine that runs short of memory or disk takes no new work and pauses jobs,
those that use more than they reserved first, until it has recovered. One job
always goes on. Nothing is stopped, and the log and `bella job` say which job
is paused. Linux and Windows also cap each job in the kernel at what the
machine gives to all jobs together. macOS has no such cap.

## Dedicating machines to specific workloads

By default every enrolled build machine takes any compatible job, including
portable recipes (`hosts = ["any"]`). To keep a machine exclusively for
specific work — for example keeping a Mac free for macOS and iOS builds, or
reserving an Ubuntu box for Android builds — set dedication rules on its
policy:

```sh
bella machine policy dictator \
  --dedicate platform:macos \
  --dedicate target:ios \
  --dedicate target:macos \
  --dedicate capability:xcode \
  --dedicate capability:ios-simulator \
  --dedicate capability:swift
```

A dedicated machine accepts a job only when it matches at least one rule, or
is explicitly pinned to that machine with `--machine`:

| Rule | Matches jobs that… |
| --- | --- |
| `platform:<os[-arch]>` | Explicitly require that platform (every declared `hosts` entry matches it, `test_runtime` matches it, or `--platform … --require` matches it). Portable (`hosts = ["any"]`), multi-OS (`["linux", "macos"]`), and unflagged bare commands do not match. |
| `target:<name>` | Declare a matching `target` (such as `ios`, `macos`, `android`, or an exact triple like `aarch64-apple-ios`). |
| `capability:<name>` | Declare a matching tool in `requires` (such as `xcode`, `ios-simulator`, `swift`, `android-sdk`). |
| `pool:<name>` | Explicitly request `--pool <name>`. |
| `pinned` | Explicitly request `--machine <this machine>`. |

Use `--clear-dedication` (or clear the field in Settings on the dashboard) to
return a machine to general-purpose scheduling. You can also restrict a machine
to specific projects with `--allow-project <name>` (`--allow-all-projects` to
undo).

### Soft workload priority (`--prefer`)

When a specialist machine (such as a Mac) should prioritize its native
workloads whenever any are queued, while still accepting portable overflow when
idle, use `--prefer` instead of hard `--dedicate`. You can switch from hard
dedication to soft priority atomically in one command:

```sh
bella machine policy dictator \
  --clear-dedication \
  --prefer platform:macos \
  --prefer target:ios \
  --prefer target:macos \
  --prefer capability:xcode \
  --prefer capability:ios-simulator \
  --prefer capability:swift
```

`--prefer` accepts `platform:<os[-arch]>`, `target:<name>`,
`capability:<name>`, and `pool:<name>` (it rejects `pinned`). Semantics:

- **Priority at the next admission opportunity, without preemption.** Running
  overflow jobs finish normally.
- **No idle lockout.** A preferring machine is only held for preferred work
  when at least one queued preferred job is actually eligible on that machine
  (healthy capabilities, no rejection cooldown or timeout avoidance, passes
  project concurrency and environment limits, and fits the machine's ceiling).
  If no eligible preferred job needs the machine — or once waiting preferred
  jobs are placed elsewhere or leave spare capacity — overflow runs
  immediately in the same scheduling pass.
- **Documented fairness exception.** Continuous eligible preferred demand on a
  preferring machine intentionally starves non-preferred portable overflow on
  that specific host (overflow uses other hosts or waits for preferred demand
  to drain). Preferred work overrides a portable overflow job's starvation hold
  on its preferring host.

Use `--clear-preferences` to remove soft workload preferences.

## Reserving capacity for external workloads

When you need a whole machine or part of a machine's CPU/RAM for workloads
running outside Builderella (interactive local dev, Docker containers, fuzzing,
or DeepTest sessions), create a time-bounded external reservation rather than
changing the machine's permanent policy:

```sh
# Hold half of Maxis for 2 hours (default duration):
bella reserve create maxis --percent 50 --reason "DeepTest2 session"

# Hold an entire machine exclusively for 4 hours (running builds finish cleanly):
bella reserve create server1 --whole --for 4h --reason "local fuzzing"

# Hold an exact slice (8 CPUs, 32 GiB RAM) until released (admin only):
bella reserve create maxis --cpu 8 --memory 32GiB --indefinite --reason "dev stack"

# Inspect, extend, or release:
bella reserve list
bella reserve renew rsv_… --for 2h
bella reserve release rsv_…
```

- **Running builds are never interrupted:** existing jobs finish normally while
  new offers respect the reduced capacity (or skip an exclusively reserved host).
- **Zero double-counting:** Builderella subtracts active external reservations
  from the machine's static managed ceiling before intersecting with the
  worker's live protection budget, so idle reservations hold headroom while
  active external workloads inside their reserved slice are not counted twice.
- **Temporary by design:** external reservations never cause queued jobs to be
  permanently rejected as `never_runnable`; queued jobs report
  `external_reservation` and dispatch automatically on expiry or release.
- **Baseline reserve shorthand:** for a permanent baseline reserve on a host,
  use `bella machine policy <machine> --reserve-percent <N>` (sets both
  `foreground_cpu_percent` and `foreground_memory_percent`).

## Alerts

The controller can push its [warnings](cli.md#warnings) to a webhook, so a
job no machine can run, or a machine that has gone quiet, reaches someone
without anyone asking the queue.

```sh
bella controller run … \
  --alert-webhook https://alerts.example.com/hooks/bella \
  --alert-secret-file /etc/bella/alert-secret
```

Every `--alert-interval` (default `1m`) the controller works out which
conditions hold:

| `condition` | Holds while |
| --- | --- |
| `never_runnable/<job id>` | No enrolled machine can ever run the queued job as submitted (automatically rejected after 5 minutes). |
| `no_machine_online/<job id>` | Every machine that could run the queued job is out of contact. |
| `machine_offline/<machine id>` | The machine has been out of contact longer than `--warn-offline-after` (skipped for portable, cloud, and `--standby true` machines). |
| `worker_version_drift/<machine id>` | A connected worker reports a different build version than the controller. |
| `queued_too_long` | One or more jobs have waited longer than `--warn-queued-after`; `warning.jobs` lists them. |

A condition that starts holding is sent once as `alert.raised`, and once as
`alert.cleared` when it stops (the job ran, was cancelled, or the machine came
back). A change in wording alone, such as a growing age, sends nothing. Each
delivery is a JSON `POST`:

```json
{
  "event": "alert.raised",
  "delivery_id": "cmd_…",
  "condition": "never_runnable/job_…",
  "fleet_id": "flt_…",
  "controller": "https://192.168.1.182:7420",
  "at": 1800000000000,
  "warning": {"scope": "job", "code": "never_runnable", "message": "…", "fix": "…", "jobs": ["job_…"], "since": 1799990000000},
  "job": {"id": "job_…", "project": "nessie", "recipe": "test", "created_at": 1799990000000, "dashboard": "https://192.168.1.182:7420/#/jobs/job_…"}
}
```

`job` is present for job conditions only. Headers:

| Header | Value |
| --- | --- |
| `X-Bella-Event` | `alert.raised` or `alert.cleared` |
| `X-Bella-Delivery` | The `delivery_id`; the same on every retry of a delivery. |
| `X-Bella-Timestamp` | Unix seconds when this attempt was sent. A retry carries its own time and signature; `at` in the body stays when the change was noticed. |
| `X-Bella-Signature` | `sha256=` and the hex HMAC-SHA256 of `<timestamp>.<raw body>` keyed with the secret file's contents (surrounding whitespace trimmed). Sent only with `--alert-secret-file`. |

To verify a delivery, compute the HMAC over the timestamp header, a `.` and
the raw request body, compare it with the signature in constant time, and
reject timestamps far from your clock.

Any 2xx answer counts as delivered. A 4xx answer other than 408 and 429
refuses that delivery for good: it is logged and dropped, and the next one
is sent. Any other answer, or none within 10 seconds, leaves the delivery
and everything queued behind it to be retried at the next check, in order;
up to 1,000 wait, the oldest dropped beyond that. A receiver that rejects a
wrong signature with 401 therefore loses those alerts: correct the secret
and restart the controller, which raises the conditions still holding
again.

Which conditions were raised is kept in memory: after a controller restart
the conditions that still hold are raised again with the same `condition`,
so a receiver should treat a repeated `alert.raised` for an open condition
as a repeat. HTTPS receivers are checked against the operating system's
trust store; plain `http://` is accepted for a receiver on the local
network.

## Messages to agent threads

A job submitted from a T3 Code thread belongs to that thread. When the thread
has ended its turn, Bella sends it a message if one of its jobs needs attention,
so the agent can fix it:

| `rule` | Sent when |
| --- | --- |
| `job_failed` | A job failed, hit a limit, was cut off or was rejected, nobody in the thread has read the result for 30 s, and the thread has not submitted the same work again. |
| `stuck` | No machine can ever run a queued job (after 2 min), those that could are out of contact (10 min), or it has waited longer than `--warn-queued-after`. |
| `piling_up` | Three or more runs of the same work on the same machines are unfinished, the oldest for 5 min. |
| `not_clearing` | A job was cancelled 10 min ago and still runs, its cleanup could not be verified, its machine has been out of contact for 10 min, it has neither printed anything nor used CPU for 10 min, it has printed nothing for 30 min, its environment has been up for an hour, or it has kept two or more CPUs or 4 GiB for an hour and used less than a tenth of its CPUs. |
| `over_limit` | A running job uses 10% more memory or disk than it asked for, or is past its time limit. It goes on. Once a day for the same work. |

One message carries everything that waits for the thread. It names jobs, steps
and line numbers but quotes no build output, says that the user did not type it,
and asks the agent to do nothing the user has not asked for. It never
interrupts: a thread that is working, waits for an answer, was stopped or is
snoozed is asked again every two minutes, and what has been solved by then is
left out. A thread that is archived or settled gets nothing. Work that fails
three times in a day without passing is not reported again; the third message
asks the agent to stop and tell the user. A thread gets at most ten messages a
day.

For this a worker must run on the machine that runs T3 Code, as a user who may
run its `t3` command (on `PATH`, in `~/.t3/bin` or `~/.local/bin`); the machine then
shows the `t3` capability. `bella messages` lists every message and why one
still waits. `bella controller run --no-thread-messages` sends none and keeps
the list.

A job that joined another session's identical run is reported to the session
that submitted the run.

## Backups and restore

Everything the controller knows is in its data directory: `ledger.sqlite`
(with its `-wal` file), `objects/`, `tls/` and `admin-token`.

- Back up with the controller stopped, copying the whole directory. A copy
  taken while it runs can catch the database between its main file and its
  write-ahead log.
- Restoring an older backup is not a tested procedure in v0.1. Workers do
  reconcile what they hold when they reconnect, but jobs and objects created
  after the backup are lost.
- A worker's data directory holds its identity (`machine-token`) and its
  recovery journal. Losing it means enrolling the machine again.

## Upgrades

All machines in a fleet must speak the same protocol version. The controller
refuses a worker with another version and reports the reason.

For a macOS worker, check the staged executable from the worker's login
session before draining it. A binary can reach the LAN from Terminal and
lose access when launched as a LaunchAgent. With CLI read access to the
fleet, run the following as the worker's account. Set `machine_id` to the
enrolled ID from `bella worker status`.

```sh
python3 scripts/dev/check-macos-worker-upgrade.py /absolute/path/to/staged/bella "$machine_id"
```

This starts a temporary LaunchAgent that asks the controller for that machine.
Use `--credentials <file>` if the read credentials are outside the account's
default location. If the fleet lookup exits with an error, the check prints
the staged CLI's diagnostic. Keep the current service running and verify access
to the controller from that login session before retrying the upgrade.

1. **Live rolling worker upgrade (no drain required):** Workers run steps inside
   detached pure-stdlib step shims (`KillMode=process` + `DelegateSubgroup=supervisor`
   on systemd, `AbandonProcessGroup=true` on launchd, keeper-backed named Job
   Objects on Windows). Stop the worker service, retain its previous executable,
   and start the replacement. The stopping worker detaches cleanly without
   killing active builds, and the restarted worker re-adopts every live
   containment scope, resumes tailing step logs without gaps, and reconciles
   with the controller.
   (If upgrading from an older pre-shim worker release or when you explicitly
   want an empty host first, run `bella worker drain --wait --data-dir …` before
   stopping and `bella worker undrain --data-dir …` after confirming the machine
   reconnected in `bella fleet`.)
2. Confirm in `bella fleet` that the same machine has reconnected with fresh
   telemetry. If it fails to reconnect, restore the previous executable and
   verify the connection. When a newer worker upgrades the local journal schema,
   it first writes a consistent `<journal>.v<old>.bak` copy beside
   `journal.sqlite` so a rollback to the previous binary can restore that backup
   cleanly.
3. For the controller: stop it, replace the binary, start it. Workers
   reconnect, and nothing is offered to a worker until it has reconciled.

Workers recheck tool capabilities every ten minutes and send changes to the
controller. A tool installed on the running worker's PATH, or one that
recovers from a transient startup probe failure, can then admit waiting jobs.
Changing the service's PATH requires restarting the worker with the new environment.

## Troubleshooting

| Symptom | Cause and fix |
| --- | --- |
| "the certificate fingerprint changed" | The controller presents a different certificate. Find out why before you pair again with the new fingerprint. |
| A Linux worker reports containment unavailable | The worker's cgroup is not delegated. Run it as the installed systemd unit (`Delegate=yes`) or in a container with a private cgroup namespace. |
| A Windows job fails on a long path | The Windows path limit applies below the work root. Keep `--work-root` short (the default is `C:\bw`). |
| A Windows step that runs a `.bat` or `.cmd` file is refused | Run it through an explicit shell: `["cmd.exe", "/d", "/c", "build.cmd release"]`. |
| A file the build needs is missing on the worker | Ignored and secret-looking files (`.env`, `*.pem`, `*.key`, …) are left out of snapshots. List what the build needs in `include_ignored` or `allow_secrets` in `builderella.toml` ([recipes.md](recipes.md)). |
| A job waits with a reason | `bella explain <job>` says why it is not placed, per machine. |
| The dashboard does not open in a browser | The fleet certificate is self-signed, so the browser has to be told to accept it once. Compare the SHA-256 fingerprint the browser shows with the one the controller printed before you do. Some embedded browsers refuse self-signed certificates altogether. |
| A workstation never gets work | Check `bella fleet` for flags such as `disk_low`: a machine keeps 50 GiB free on its work volume by default and takes no new work below that. Free space, or change the floor with `bella machine policy <machine> --disk-floor`. |
| SQLite "unable to open database file" or connection resets under load on macOS | The open-file limit. `bella` raises its soft limit; check the hard limit of the service. |
