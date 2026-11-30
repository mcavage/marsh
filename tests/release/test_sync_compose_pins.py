#!/usr/bin/env python3
"""Tests for scripts/sync-compose-pins.mjs against local release fixtures."""
import http.server
import pathlib
import re
import shutil
import subprocess
import tempfile
import threading
import unittest

ROOT = pathlib.Path(__file__).resolve().parents[2]
SCRIPT = ROOT / "scripts/sync-compose-pins.mjs"
PIN_FILES = (
    "packaging/svc-engine/Dockerfile",
    "packaging/image-base/docker-compose.sh",
    "kits/marsh-docker-cli/marsh-docker-cli.dockerfile",
    "kits/marsh-docker-cli/marsh-docker-cli.yaml",
    "kits/README.md",
    "crates/marsh-services/src/restore.rs",
    "tests/release/compose-release-digests.txt",
)


class _Handler(http.server.BaseHTTPRequestHandler):
    routes = {}

    def do_GET(self):  # noqa: N802
        body = self.routes.get(self.path)
        if body is None:
            self.send_response(404)
            self.end_headers()
            return
        payload = body.encode("utf-8")
        self.send_response(200)
        self.send_header("Content-Type", "text/plain")
        self.send_header("Content-Length", str(len(payload)))
        self.end_headers()
        self.wfile.write(payload)

    def log_message(self, format, *args):  # noqa: A002
        pass


class SyncComposePinsTests(unittest.TestCase):
    def stage_tree(self):
        tmp = pathlib.Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, tmp)
        for rel in PIN_FILES:
            dst = tmp / rel
            dst.parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(ROOT / rel, dst)
        return tmp

    def serve(self, routes):
        handler = type("Handler", (_Handler,), {"routes": routes})
        server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), handler)
        self.addCleanup(server.shutdown)
        self.addCleanup(server.server_close)
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        return f"http://127.0.0.1:{server.server_address[1]}"

    def test_same_upstream_version_with_new_deb_revision_is_a_noop(self):
        tree = self.stage_tree()
        engine = tree / "packaging/svc-engine/Dockerfile"
        engine.write_text(re.sub(r"docker-compose-plugin=(\S+)-\d+", r"docker-compose-plugin=\1-99", engine.read_text()))
        before = {rel: (tree / rel).read_text() for rel in PIN_FILES}
        # Point at a closed/nonexistent URL to prove no network fetch runs.
        res = subprocess.run(
            ["node", str(SCRIPT), "--root", str(tree), "--base-url", "http://127.0.0.1:1"],
            capture_output=True, text=True, timeout=30,
        )
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertEqual({rel: (tree / rel).read_text() for rel in PIN_FILES}, before)

    def test_new_upstream_version_updates_every_copy_and_appends_digests(self):
        tree = self.stage_tree()
        engine = tree / "packaging/svc-engine/Dockerfile"
        engine.write_text(re.sub(r"docker-compose-plugin=\S+", "docker-compose-plugin=9.9.9-0", engine.read_text()))
        arm_sha = "a" * 64
        amd_sha = "b" * 64
        base_url = self.serve({
            "/v9.9.9/docker-compose-linux-aarch64.sha256": f"{arm_sha} *docker-compose-linux-aarch64\n",
            "/v9.9.9/docker-compose-linux-x86_64.sha256": f"{amd_sha} *docker-compose-linux-x86_64\n",
        })
        res = subprocess.run(
            ["node", str(SCRIPT), "--root", str(tree), "--base-url", base_url],
            capture_output=True, text=True, timeout=30,
        )
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertIn("COMPOSE_VERSION=9.9.9", (tree / "packaging/image-base/docker-compose.sh").read_text())
        self.assertIn(f"sha={arm_sha}", (tree / "packaging/image-base/docker-compose.sh").read_text())
        self.assertIn(f"sha={amd_sha}", (tree / "packaging/image-base/docker-compose.sh").read_text())
        dockerfile = (tree / "kits/marsh-docker-cli/marsh-docker-cli.dockerfile").read_text()
        self.assertIn("ARG COMPOSE_VERSION=9.9.9", dockerfile)
        self.assertIn(f"compose_sha={arm_sha}", dockerfile)
        self.assertIn(f"compose_sha={amd_sha}", dockerfile)
        self.assertIn("docker-compose-plugin@9.9.9", (tree / "kits/marsh-docker-cli/marsh-docker-cli.yaml").read_text())
        self.assertIn("v9.9.9)", (tree / "kits/README.md").read_text())
        self.assertIn('COMPOSE_FALLBACK_VERSION: &str = "9.9.9"', (tree / "crates/marsh-services/src/restore.rs").read_text())
        digests = (tree / "tests/release/compose-release-digests.txt").read_text()
        self.assertIn(f"9.9.9 aarch64 {arm_sha}", digests)
        self.assertIn(f"9.9.9 x86_64 {amd_sha}", digests)
        # Re-running is idempotent and needs no network fetch.
        again = subprocess.run(
            ["node", str(SCRIPT), "--root", str(tree), "--base-url", "http://127.0.0.1:1"],
            capture_output=True, text=True, timeout=30,
        )
        self.assertEqual(again.returncode, 0, again.stderr)

    def test_missing_upstream_release_leaves_files_untouched(self):
        tree = self.stage_tree()
        engine = tree / "packaging/svc-engine/Dockerfile"
        engine.write_text(re.sub(r"docker-compose-plugin=\S+", "docker-compose-plugin=9.9.9-0", engine.read_text()))
        before = {rel: (tree / rel).read_text() for rel in PIN_FILES}
        base_url = self.serve({})
        res = subprocess.run(
            ["node", str(SCRIPT), "--root", str(tree), "--base-url", base_url],
            capture_output=True, text=True, timeout=30,
        )
        self.assertNotEqual(res.returncode, 0)
        self.assertEqual({rel: (tree / rel).read_text() for rel in PIN_FILES}, before)


if __name__ == "__main__":
    unittest.main()
