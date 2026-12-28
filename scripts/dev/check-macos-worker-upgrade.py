#!/usr/bin/env python3
"""Check a staged bella executable's fleet access from a temporary LaunchAgent."""

import argparse
import os
from pathlib import Path
import plistlib
import re
import subprocess
import sys
import tempfile
import time
import uuid


def launchctl(*args):
    return subprocess.run(
        ["/bin/launchctl", *args], capture_output=True, timeout=10, check=False
    )


def read_probe_error(path):
    try:
        with path.open("rb") as output:
            size = output.seek(0, os.SEEK_END)
            output.seek(max(0, size - 4096))
            return output.read(4096).decode("utf-8", errors="replace").strip()
    except FileNotFoundError:
        return ""


def associated_bundle(binary):
    macos_dir = binary.parent
    contents = macos_dir.parent
    app = contents.parent
    if (macos_dir.name, contents.name, app.suffix) != ("MacOS", "Contents", ".app"):
        return None

    with (contents / "Info.plist").open("rb") as info:
        metadata = plistlib.load(info)
    bundle_id = metadata.get("CFBundleIdentifier")
    if (
        metadata.get("CFBundleExecutable") != binary.name
        or not isinstance(bundle_id, str)
        or not bundle_id
    ):
        raise ValueError("the app's Info.plist must identify this worker executable")
    return bundle_id


def check(binary, machine_id, credentials):
    if sys.platform != "darwin":
        raise ValueError("run this on the Mac where the worker LaunchAgent is installed")
    if not binary.is_file() or not os.access(binary, os.X_OK):
        raise ValueError("the staged executable is missing or cannot be executed")

    domain = f"gui/{os.getuid()}"
    label = f"org.builderella.upgrade-check.{uuid.uuid4().hex}"
    target = f"{domain}/{label}"
    binary = binary.resolve()
    args = [str(binary)]
    if credentials:
        args.extend(["--credentials", str(credentials.resolve())])
    args.extend(["machine", "show", machine_id])
    with tempfile.TemporaryDirectory() as directory:
        plist = Path(directory) / "probe.plist"
        stderr = Path(directory) / "probe.stderr"
        definition = {
            "Label": label,
            "ProgramArguments": args,
            "RunAtLoad": True,
            "StandardOutPath": os.devnull,
            "StandardErrorPath": str(stderr),
        }
        if bundle_id := associated_bundle(binary):
            definition["AssociatedBundleIdentifiers"] = [bundle_id]
        with plist.open("wb") as dest:
            plistlib.dump(definition, dest)
        try:
            if launchctl("bootstrap", domain, str(plist)).returncode:
                raise RuntimeError("could not load the probe in the worker's login session")
            deadline = time.monotonic() + 30
            while time.monotonic() < deadline:
                status = launchctl("print", target)
                if status.returncode:
                    raise RuntimeError("launchd could not report the probe's status")
                exit_code = re.search(rb"^\s*last exit code = (\d+)\s*$", status.stdout, re.M)
                if exit_code:
                    code = int(exit_code[1])
                    if code:
                        message = f"fleet lookup from the LaunchAgent exited with {code}"
                        detail = read_probe_error(stderr)
                        if detail:
                            message += f"\n{detail}"
                        raise RuntimeError(message)
                    return
                time.sleep(0.25)
            raise RuntimeError("fleet lookup from the LaunchAgent timed out")
        finally:
            if launchctl("bootout", target).returncode and not launchctl("print", target).returncode:
                raise RuntimeError("could not remove the temporary LaunchAgent")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path, help="staged bella executable at its final path")
    parser.add_argument("machine_id", help="worker's enrolled machine ID on the target fleet")
    parser.add_argument(
        "--credentials", type=Path, help="existing credentials for reading the fleet"
    )
    args = parser.parse_args()
    try:
        check(args.binary, args.machine_id, args.credentials)
    except subprocess.TimeoutExpired:
        parser.exit(1, "Upgrade check failed: launchctl timed out.\n")
    except (OSError, RuntimeError, ValueError, plistlib.InvalidFileException) as error:
        parser.exit(1, f"Upgrade check failed: {error}\n")
    print("Staged bella read the enrolled machine from the LaunchAgent.")


if __name__ == "__main__":
    main()
