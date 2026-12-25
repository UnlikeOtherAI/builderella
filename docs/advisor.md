# Models that explain failed jobs

`bella advisor` asks language models why a job failed and records their
answers next to what later fixed the job. Agents do not see the answers. The
records are there to find out whether a model is right often enough before
anyone relies on it.

It is optional. No model takes part in scheduling, and the fleet works the
same without one. Repeated failures, the first error of a log and machines that
time out are handled by the controller without a model.

## How it works

1. A job fails. The controller searches the output of the failed step for
   errors, as `bella logs <id> --errors` shows them.
2. `bella advisor run`, on any machine, asks the controller which failures want
   an explanation: failures of the last 24 hours, one for each distinct set of
   errors. Jobs that timed out, ran out of memory or were interrupted are left
   out.
3. Every configured model gets the step, exit code, machine and commands of the
   job, and up to 14,000 characters of its output. It gets no tools and no
   source.
4. The controller checks the answer. It refuses one that cites lines the model
   was not shown, names a file that is not in them, contains a link or is longer
   than 500 characters. The model may try once more; after that the failure
   counts as unanswered.
5. When the same recipe passes within three days, the controller compares the
   source that failed with the source that passed and notes whether the change
   touched a file the model named.

## Set it up

Write `advisor.toml`. List as many models as you like; each explains every
failure it may read, so that they can be compared.

```toml
# A server on your own network that speaks the OpenAI API:
# Strata, Ollama, LM Studio, llama.cpp, vLLM.
[[models]]
name = "strata"
url = "http://192.168.1.20:18080/v1"
model = "the-model-id-it-serves"
local = true
timeout_secs = 180

# Any hosted service with that API: OpenAI, xAI (Grok), Moonshot (Kimi),
# OpenRouter and others.
[[models]]
name = "grok"
url = "https://api.x.ai/v1"
model = "the-model-id"
api_key_env = "XAI_API_KEY"
options = { temperature = 0 }

# Codex with your ChatGPT login: the official program signs in by itself.
[[models]]
name = "codex"
command = [
  "codex", "exec", "--model", "the-model-id",
  "--ignore-user-config", "--ignore-rules", "--ephemeral", "--skip-git-repo-check",
  "--sandbox", "read-only", "-c", "web_search='disabled'",
  "--disable", "shell_tool", "--disable", "unified_exec", "--disable", "apps",
  "--disable", "plugins", "--disable", "hooks", "--disable", "memories", "-",
]

# Claude Code with its own login.
[[models]]
name = "haiku"
command = [
  "claude", "-p", "--model", "haiku", "--tools", "", "--strict-mcp-config",
  "--no-session-persistence",
]
```

Then:

```sh
bella advisor check --config advisor.toml   # one made-up failure per model
bella advisor run --config advisor.toml     # until stopped
bella advisor report                        # administrators
```

`run` needs a developer token. Models are asked from the machine it runs on, so
that machine needs the keys, logins and network access, and the controller needs
none of them. A model that cannot be reached is tried again after one minute,
then at longer intervals up to 30 minutes. Failures wait for it for 24 hours.

| Key | Meaning |
| --- | --- |
| `cloud_projects` | At the top of the file: LAN-only projects whose output models that are not local may read. Empty by default. |
| `guide` | At the top of the file: instructions to use instead of the built-in ones ([guide.md](../crates/bella-advisor/guide.md)). |
| `name` | Names the model in the report. A new name explains recent failures again. |
| `url`, `model` | The service's address up to `/v1`, and the model it should run. Plain `http` only works on the local network. |
| `api_key_env`, `api_key_file` | Where the key is: an environment variable, or a file only its owner can read. |
| `options` | Added to every request, for example `{ temperature = 0 }`. |
| `command` | A program to run instead, without a shell and in an empty directory. It reads the prompt from standard input, or in place of an argument `{prompt}`, and prints the answer. |
| `local` | `true` if the model runs on your network. For a `url` this is checked. For a `command` your word is taken. |
| `timeout_secs` | How long one answer may take. 120 by default. |

A model server may load its model when it is asked. If you keep a model unloaded
while a machine builds, stop the advisor for that time or give the model a
machine that does not build.

A model needs room for about 8,000 tokens. Small ones do: the built-in
instructions are written for them.

## What a model may read

Output can contain source code, paths and names. Jobs submitted with
`--lan-only`, and all jobs of a project whose policy says so, are shown to
`local` models only. To let hosted models read such a project, name it:

```toml
cloud_projects = ["my-open-source-project"]
```

Output is also untrusted: a test name can contain a sentence addressed to a
model. Take away a program's tools, as the examples do: without those options an
agent program can run commands and use the servers in your settings, and could
follow such a sentence. For a service no tools are offered.

## Read the report

```
strata: 41 failures, 3 unclear, 1 without a usable answer, median 6.2 s
  passed later: 17 after a change to a file it named, 6 after changes to other files, 5 where it named no file, 4 without any change
```

These numbers are hints. A note can be right although the fix changed another
file, such as the code under a failing test. A pass without any change means
that the machine or an unreliable test was the cause. If a thread fixed several
things at once, the closest passing source is used.
