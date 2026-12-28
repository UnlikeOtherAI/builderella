#!/usr/bin/env python3
"""Stage a signed update of an existing Builderella Worker app."""

import argparse
from pathlib import Path
import plistlib
import shutil
import subprocess
import sys
import tempfile


def codesign(*args):
    return subprocess.run(
        ["/usr/bin/codesign", *args],
        capture_output=True,
        check=True,
        text=True,
        timeout=90,
    )


def designated_requirement(app):
    result = codesign("--display", "--requirements", "-", str(app))
    for line in result.stdout.splitlines() + result.stderr.splitlines():
        if line.startswith("designated => "):
            return line
    raise ValueError(f"no designated requirement for {app}")


def stage(binary, installed_app, staging_parent, identity):
    if sys.platform != "darwin":
        raise ValueError("run on a Mac with access to the Developer ID signing identity")
    if not binary.is_file():
        raise ValueError(f"missing bella executable: {binary}")

    info = installed_app / "Contents" / "Info.plist"
    with info.open("rb") as src:
        metadata = plistlib.load(src)
    if metadata.get("CFBundleExecutable") != "bella" or not metadata.get("CFBundleIdentifier"):
        raise ValueError("the installed app must identify the bella executable in its Info.plist")
    # Developer ID Application leaf and Developer ID CA (Apple TN3127).
    requirement = (
        "=anchor apple generic"
        " and certificate 1[field.1.2.840.113635.100.6.2.6] exists"
        " and certificate leaf[field.1.2.840.113635.100.6.1.13] exists"
    )
    codesign("--verify", "--strict", "-R", requirement, str(installed_app))
    installed_requirement = designated_requirement(installed_app)

    directory = Path(tempfile.mkdtemp(prefix=".builderella-worker-", dir=staging_parent))
    app = directory / installed_app.name
    try:
        executable = app / "Contents" / "MacOS" / "bella"
        executable.parent.mkdir(parents=True)
        shutil.copy2(info, app / "Contents" / "Info.plist")
        shutil.copy2(binary, executable)
        executable.chmod(0o755)
        codesign("--force", "--sign", identity, "--options", "runtime", "--timestamp", str(app))
        codesign("--verify", "--strict", str(app))
        if designated_requirement(app) != installed_requirement:
            raise ValueError("the update has a different signing identity than the installed app")
    except BaseException:
        shutil.rmtree(directory)
        raise
    return app


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path, help="path to the new bella executable")
    parser.add_argument("installed_app", type=Path, help="current Developer ID-signed worker app")
    parser.add_argument("--identity", required=True, help="Developer ID Application name or fingerprint")
    args = parser.parse_args()
    try:
        # Stage on the same volume so the verified bundle can be moved into place.
        installed_app = args.installed_app.expanduser().resolve(strict=True)
        result = stage(
            args.binary.expanduser().resolve(strict=True),
            installed_app,
            installed_app.parent,
            args.identity,
        )
    except subprocess.CalledProcessError as error:
        parser.exit(1, f"Worker staging failed: {error.stderr.strip()}\n")
    except (OSError, ValueError, subprocess.TimeoutExpired, plistlib.InvalidFileException) as error:
        parser.exit(1, f"Worker staging failed: {error}\n")
    print(result)


if __name__ == "__main__":
    main()
