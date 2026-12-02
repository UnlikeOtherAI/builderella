"""Rewrite the build-host rules in an agent instruction file: every enrolled
machine is fair game through Bella, and agents declare a platform instead of
pinning a machine."""
import sys

REPLACEMENTS = [
    (
        "- These routing rules apply to earlier instructions that name a preferred build host. Select that host or platform through Bella. Do not run",
        "- Every machine enrolled in Bella is fair game for builds, including Minis. Do not pin a job to one machine (`--machine`, `placement`) unless the build genuinely needs that exact machine; declare the platform in the recipe's `hosts` (or `--platform`) and let Bella spread the work across every capable machine. Earlier instructions that name a preferred build host mean that platform, not that machine. Do not run",
    ),
    (
        "Maxis is the most powerful development machine and is the default host for development workloads. Ubuntu runs on umac.",
        "Maxis is the most powerful development machine. Build work goes through Bella, which places it on any capable enrolled machine. Ubuntu runs on umac.",
    ),
    (
        "- Maxis is the most powerful machine. Run portable compilation, builds, typechecks, test suites, dev servers, databases and other heavy development workloads on the Windows Maxis host (`ondre@Maxis.local`) by default. Minis (`ondre@Minis.local`, 96 GB RAM) is not a remote build worker; never send heavy jobs to it through SSH or another remote execution mechanism. If a build specifically requires Minis, have it enrolled and selected explicitly in Bella before running that build. Check Maxis host load before starting another heavy job. Use Ubuntu (`umac`, 16 GB, the least headroom) only for Linux/Android work that specifically requires it.",
        "- Builds, compilation, typechecks and test suites go through Bella, which spreads them across all enrolled machines (Maxis, Minis, Liberator, umac, dictator) by platform and free capacity; do not pin them to Maxis. Run long-lived dev servers and databases on Maxis by default. Never send heavy jobs to any machine over SSH. Ubuntu (`umac`, 16 GB) has the least headroom; Bella's reservations keep it safe.",
    ),
]

for path in sys.argv[1:]:
    text = open(path).read()
    for old, new in REPLACEMENTS:
        if text.count(old) != 1:
            raise SystemExit(f"{path}: expected one match for {old[:60]!r}, found {text.count(old)}")
        text = text.replace(old, new)
    open(path, "w").write(text)
    print("updated", path)
