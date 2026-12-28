import importlib.util
from pathlib import Path
import plistlib
import subprocess
import tempfile
import unittest
from unittest.mock import patch


SCRIPT = Path(__file__).with_name("check-macos-worker-upgrade.py")
SPEC = importlib.util.spec_from_file_location("macos_worker_upgrade", SCRIPT)
upgrade = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(upgrade)


class UpgradeCheckTests(unittest.TestCase):
    def run_probe(self, exit_code, diagnostic, bundle_id=None):
        calls = []

        def launchctl(command, *args):
            calls.append(command)
            stdout = b""
            if command == "bootstrap":
                with Path(args[-1]).open("rb") as plist:
                    definition = plistlib.load(plist)
                if bundle_id:
                    self.assertEqual(definition["AssociatedBundleIdentifiers"], [bundle_id])
                else:
                    self.assertNotIn("AssociatedBundleIdentifiers", definition)
                if diagnostic is not None:
                    Path(definition["StandardErrorPath"]).write_bytes(diagnostic)
            if command == "print":
                stdout = f"last exit code = {exit_code}\n".encode()
            return subprocess.CompletedProcess(command, 0, stdout, b"")

        with (
            tempfile.TemporaryDirectory() as directory,
            patch.object(upgrade.sys, "platform", "darwin"),
            patch.object(upgrade.os, "getuid", new=lambda: 501, create=True),
            patch.object(upgrade.os, "access", return_value=True),
            patch.object(upgrade, "launchctl", side_effect=launchctl),
        ):
            directory = Path(directory)
            if bundle_id:
                contents = directory / "Builderella Worker.app" / "Contents"
                directory = contents / "MacOS"
                directory.mkdir(parents=True)
                (contents / "Info.plist").write_bytes(
                    plistlib.dumps({
                        "CFBundleIdentifier": bundle_id,
                        "CFBundleExecutable": "bella",
                    })
                )
            binary = directory / "bella"
            binary.touch()
            try:
                upgrade.check(binary, "mch_test", None)
            finally:
                self.assertEqual(calls, ["bootstrap", "print", "bootout"])

    def test_failed_probe_reports_bounded_cli_diagnostic(self):
        diagnostic = b"older output\n" + b"x" * 4096 + b"\nbella: No route to host\n"
        with self.assertRaises(RuntimeError) as result:
            self.run_probe(5, diagnostic)

        message = str(result.exception)
        self.assertIn("fleet lookup from the LaunchAgent exited with 5", message)
        self.assertTrue(message.endswith("bella: No route to host"))
        self.assertNotIn("older output", message)

    def test_failed_probe_without_stderr_keeps_exit_code(self):
        with self.assertRaisesRegex(RuntimeError, r"exited with 5$"):
            self.run_probe(5, None)

    def test_probe_associates_the_bundle_for_a_bundled_worker(self):
        self.run_probe(0, None, bundle_id="org.unlikeotherai.builderella.worker")

    def test_successful_probe_does_not_report_stderr(self):
        self.run_probe(0, b"warning from the staged CLI")


if __name__ == "__main__":
    unittest.main()
