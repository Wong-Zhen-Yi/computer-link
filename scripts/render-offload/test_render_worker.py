"""Tests for render-worker.py's index of runs that are no longer queued.

Run with `python3 scripts/render-offload/test_render_worker.py` (`py -3` on Windows).
The home folder is a temporary one, so real run records are never touched.
"""

import contextlib
import importlib.util
import io
import json
import os
import subprocess
import tempfile
import time
import unittest
from pathlib import Path
from unittest import mock

WORKER = Path(__file__).with_name("render-worker.py")


class SettledIndexTest(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.home = Path(tmp.name).resolve()
        env = mock.patch.dict(os.environ, {"HOME": tmp.name, "USERPROFILE": tmp.name})
        env.start()
        self.addCleanup(env.stop)
        os.environ.pop("ASSET_GALLERY_LOCK", None)
        self.w = self.new_process()
        self.runs = self.w.STATE_ROOT
        self.runs.mkdir(parents=True)

    def new_process(self):
        """A fresh module, which starts with nothing in memory like a new worker process."""
        spec = importlib.util.spec_from_file_location("render_worker", WORKER)
        module = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(module)
        self.assertTrue(module.STATE_ROOT.resolve().is_relative_to(self.home))
        self.assertTrue(module.ACTIVE_JOBS_DIR.resolve().is_relative_to(self.home))
        return module

    def write(self, run_id, status, *, pid=0, age=3600, **extra):
        path = self.runs / f"{run_id}.json"
        record = {"run_id": run_id, "job": "j", "status": status, "worker_pid": pid, "queued_ms": 1}
        self.w.write_json_atomic(path, record | extra)
        if age:
            then = time.time() - age
            os.utime(path, (then, then))
        return path

    def finish(self, count):
        for i in range(count):
            self.write(f"old-{i}", "done")

    def scan(self, module):
        """The queued run ids and how many records were opened to find them."""
        opened = []
        real = Path.read_text

        def read_text(path, *args, **kwargs):
            if path.suffix == ".json":
                opened.append(path.name)
            return real(path, *args, **kwargs)

        with mock.patch.object(Path, "read_text", read_text):
            ids = [q["run_id"] for q in module.read_queued_jobs()]
        return ids, len(opened)

    def output(self, command, *args):
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            command(*args)
        return json.loads(out.getvalue())

    def test_finished_records_are_opened_once_across_processes(self):
        self.finish(40)
        before = {p.name: (p.read_bytes(), p.stat().st_mtime_ns) for p in self.runs.glob("*.json")}
        self.write("waiting", "queued", pid=os.getpid(), age=0)
        self.assertEqual(self.scan(self.w), (["waiting"], 41))
        self.assertEqual(self.scan(self.w), (["waiting"], 1))
        self.assertEqual(self.scan(self.new_process()), (["waiting"], 1))
        after = {p.name: (p.read_bytes(), p.stat().st_mtime_ns) for p in self.runs.glob("old-*.json")}
        self.assertEqual(before, after)

    def test_run_queued_again_under_the_same_id_wins_over_the_index(self):
        self.finish(20)
        size = self.write("again", "done", pid=os.getpid(), pad="xx").stat().st_size
        self.scan(self.w)
        self.assertIn("again.json", self.w.load_settled_index())
        self.write("again", "queued", pid=os.getpid(), age=0)
        self.assertEqual(self.scan(self.w), (["again"], 1))
        self.assertEqual(self.scan(self.new_process()), (["again"], 1))

        # The same size is not enough to match either.
        same = self.write("again", "queued", pid=os.getpid(), age=0, pad="")
        self.assertEqual(same.stat().st_size, size)
        self.assertEqual(self.scan(self.new_process()), (["again"], 1))

    def test_index_that_is_missing_or_damaged_only_costs_a_rescan(self):
        self.finish(20)
        self.write("waiting", "queued", pid=os.getpid(), age=0)
        self.scan(self.w)
        good = self.w.SETTLED_INDEX.read_bytes()
        for bad in (None, b"", b"\0" * 64, b"\xff\xfe", good[:-9], b"[]", b"null", b'{"old-0.json":1,"waiting.json":[]}'):
            with self.subTest(bad=bad):
                if bad is None:
                    self.w.SETTLED_INDEX.unlink()
                else:
                    self.w.SETTLED_INDEX.write_bytes(bad)
                self.assertEqual(self.scan(self.new_process()), (["waiting"], 21))
                self.assertEqual(self.scan(self.new_process()), (["waiting"], 1))

    def test_index_that_cannot_be_replaced_changes_nothing_else(self):
        self.finish(20)
        self.write("waiting", "queued", pid=os.getpid(), age=0)
        with mock.patch.object(Path, "replace", side_effect=PermissionError):
            self.assertEqual(self.scan(self.w), (["waiting"], 21))
        self.assertEqual(self.scan(self.w), (["waiting"], 1))
        self.assertEqual([p.name for p in self.runs.iterdir() if p.suffix != ".json"], [])

    def test_record_written_moments_ago_is_not_trusted_to_stay_finished(self):
        self.write("fresh", "done", age=0)
        self.assertEqual(self.scan(self.w), ([], 1))
        self.assertEqual(self.scan(self.w), ([], 1))

    def test_crashed_workers_are_still_detected(self):
        gone = subprocess.Popen([self.w.sys.executable, "-c", ""])
        gone.wait()
        self.finish(20)
        self.write("crashed-queued", "queued", pid=gone.pid)
        self.write("crashed-running", "running", pid=gone.pid)
        for module in (self.w, self.new_process()):
            with mock.patch.object(module, "is_pid_alive", side_effect=lambda pid: pid != gone.pid):
                self.assertEqual(self.scan(module)[0], [])
                for run_id in ("crashed-queued", "crashed-running"):
                    self.assertEqual(self.output(module.cmd_job_status, run_id)["status"], "lost")
        self.assertNotIn("crashed-queued.json", self.w.load_settled_index())

    def test_jobs_cancel_and_prune_work_beside_the_index(self):
        self.finish(20)
        self.write("waiting", "queued", pid=os.getpid(), age=0)
        self.scan(self.w)
        w = self.new_process()
        self.assertEqual(len(self.output(w.cmd_jobs, 100)["recent"]), 21)
        self.assertEqual(self.output(w.cmd_cancel, "waiting")["canceled"], ["waiting"])
        self.assertTrue((w.ACTIVE_JOBS_DIR / "waiting.cancel").exists())
        for i in range(20):
            os.utime(self.runs / f"old-{i}.json", (1, 1))
        self.output(w.cmd_prune, 24.0, False, False)
        self.assertEqual([p.name for p in self.runs.glob("*.json")], ["waiting.json"])
        self.assertEqual(self.scan(w), (["waiting"], 1))
        self.assertEqual(self.scan(self.new_process()), (["waiting"], 1))


if __name__ == "__main__":
    unittest.main()
