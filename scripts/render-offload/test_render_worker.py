"""Tests for render-worker.py's resource policy and settled run index.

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


class WorkerTestCase(unittest.TestCase):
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


class ParticipationTest(WorkerTestCase):
    def setUp(self):
        super().setUp()
        self.setting = self.w.ALTERRA_DIR / "pool-participation.json"
        self.w.ALTERRA_DIR.mkdir(parents=True)
        self.cl = os.environ.get("CL_TEST_POOL_BINARY")

    def switch(self, enabled):
        if self.cl:
            return self.pool("participation", "on" if enabled else "off")
        with self.w.launch_gate():
            old = json.loads(self.setting.read_text()) if self.setting.exists() else {"generation": 0}
            self.w.write_json_atomic(self.setting, {"enabled": enabled, "generation": old["generation"] + 1})

    def pool(self, *args):
        result = subprocess.run([self.cl, "pool", *args], capture_output=True, text=True, timeout=15)
        self.assertEqual(result.returncode, 0, result.stderr)
        return json.loads(result.stdout)

    def spec(self, name, body, **extra):
        path = self.home / "cl-renders" / name / "spec.json"
        self.w.write_json_atomic(path, {
            "argv": [self.w.sys.executable, "-c", "from pathlib import Path; " + body],
            "run_id": name, "out_subdir": f"runs/{name}/out", "kind": "render",
            "min_free_mib": 0, "min_disk_mib": 0, "reserved_ram_mib": 0,
            "wait_lock": 12, "timeout_secs": 25, **extra,
        })
        return path

    def wait_for(self, path, statuses):
        deadline = time.monotonic() + 18
        state = {}
        while time.monotonic() < deadline:
            if path.exists():
                state = json.loads(path.read_text(encoding="utf-8"))
                if state["status"] in statuses:
                    return state
                if state["status"] in ("failed", "canceled", "timed_out", "done"):
                    break
            time.sleep(0.05)
        self.fail(f"expected {path} to reach {statuses}, got {state}")

    def submit_worker(self, spec):
        completed = subprocess.run([self.w.sys.executable, str(WORKER), "submit", str(spec)],
                                   capture_output=True, text=True, timeout=15)
        self.assertEqual(completed.returncode, 0, completed.stderr)

    @unittest.skipIf(os.name == "nt", "legacy controller uses Linux flock")
    def test_legacy_controller_skips_disabled_workers_including_remote_only_fallback(self):
        import runpy
        legacy = runpy.run_path(str(WORKER.with_name("render-offload")))
        self.switch(False)
        self.assertIsNone(legacy["local_generation"]())
        statuses = {name: dict(name=name, online=True, hosting=True, pool_enabled=False)
                    for name in ("room-pc", "ubuntu")}
        for target, kind in [("auto", "render"), ("auto", "compute"), ("room-pc", "compute")]:
            with self.assertRaises(SystemExit):
                legacy["pick_worker"](statuses, requested=target, kind=kind, min_free_mib=0, min_vram_mib=0)
        statuses["room-pc"]["pool_enabled"] = True
        self.assertEqual(legacy["pick_worker"](statuses, requested="auto", min_free_mib=0, min_vram_mib=0),
                         "room-pc")

    def test_idle_disable_survives_restart_and_blocks_old_clients_even_without_locks(self):
        self.assertEqual(self.w.pool_generation(), 0)
        spec = self.spec("next", "Path('unexpected').touch()", lock_mode="none", skip_job_lock=True)
        status = self.switch(False)
        if self.cl:
            self.assertFalse(status["enabled"] or status["finishing"])
        worker = self.new_process()
        for fn, args in [(worker.cmd_exec, (spec,)), (worker.cmd_submit, (spec, None)),
                         (worker.cmd_prepare_stage, ("another", "id"))]:
            with self.assertRaisesRegex(SystemExit, "Compute pool"):
                fn(*args)
        output = io.StringIO()
        with contextlib.redirect_stdout(output):
            worker.cmd_status()
        self.assertFalse(json.loads(output.getvalue())["pool_enabled"])
        self.assertFalse((spec.parent / "unexpected").exists())
        self.switch(True)
        self.assertIsNotNone(self.new_process().pool_generation())
        self.setting.write_text('{"enabled":true}')
        self.assertIsNone(worker.pool_generation())

    def test_disable_between_lane_and_spawn_then_reenable_does_not_resurrect_waiter(self):
        spec = self.spec("racing", "Path('unexpected').touch()", lock_mode="none")
        previous = spec.parent / "runs/racing/out/frame.png"
        previous.parent.mkdir(parents=True)
        previous.write_bytes(b"previous")
        def change(*args):
            self.switch(False)
            self.switch(True)
            return args[0], None
        with mock.patch.object(self.w, "inject_blender_gpu", side_effect=change), \
             mock.patch.object(self.w, "mac_job_budget", return_value=1024):
            with self.assertRaisesRegex(SystemExit, "Compute pool"):
                self.w.cmd_exec(spec, quiet_stdout=True)
        self.assertFalse((spec.parent / "unexpected").exists())
        self.assertEqual(json.loads((self.runs / "racing.json").read_text())["status"], "failed")
        self.assertEqual(previous.read_bytes(), b"previous")

    def test_mid_render_drains_and_publishes_result_without_starting_queued_job(self):
        current = self.spec("current", """import time
for _ in range(400):
    if Path('finish').exists(): break
    time.sleep(0.05)
Path(r'{out}/frame.png').write_bytes(b'finished frame')
""")
        next_job = self.spec("next", "Path('unexpected').touch()")
        self.submit_worker(current)
        try:
            self.wait_for(self.runs / "current.json", ["running"])
            self.submit_worker(next_job)
            self.wait_for(self.runs / "next.json", ["queued"])
            status = self.switch(False)
            if self.cl:
                self.assertTrue(status["finishing"])
                self.assertFalse(status["enabled"])
            self.wait_for(self.runs / "next.json", ["failed"])
            self.assertFalse((next_job.parent / "unexpected").exists())
        finally:
            (current.parent / "finish").touch()
        self.wait_for(self.runs / "current.json", ["done"])
        output = io.StringIO()
        with contextlib.redirect_stdout(output):
            self.new_process().cmd_job_status("current")
        result = json.loads(output.getvalue())
        self.assertEqual(result["exit_code"], 0)
        self.assertEqual((current.parent / result["out_rel"] / "frame.png").read_bytes(), b"finished frame")
        if self.cl:
            self.assertFalse(self.pool("participation")["finishing"])
        self.assertIsNone(self.new_process().pool_generation())

    def test_native_status_and_auto_map_respect_off_with_no_scheduler_config(self):
        if not self.cl:
            self.skipTest("cargo test supplies the native binary")
        os.environ.pop("CL_GUARD_STATE_DIR", None)
        self.switch(False)
        status = self.pool("status", "--json")
        self.assertFalse(status["local"]["pool_enabled"])
        self.assertTrue(status["local"]["guard"]["holding_new_jobs"])
        self.assertEqual(status["remotes"], [])
        for args in (["run", "--target", "auto"], ["map", "--items", "a,b", "--split"],
                     ["worker-exec"]):
            command = [self.cl, "pool", *args, "--", self.w.sys.executable, "-c", "pass"]
            rejected = subprocess.run(command, capture_output=True, timeout=15)
            self.assertNotEqual(rejected.returncode, 0)
            expected = b"no eligible workers" if args[0] == "map" else b"out of the compute pool"
            self.assertIn(expected, rejected.stderr.lower())
        self.switch(True)
        self.assertTrue(self.pool("status", "--json")["local"]["pool_enabled"])

    def test_native_submit_wait_collects_while_off_and_rejects_new_work(self):
        if not self.cl:
            self.skipTest("cargo test supplies the native binary")
        os.environ["CL_GUARD_FAKE_FREE_MIB"] = "16384"
        os.environ.pop("CL_GUARD_STATE_DIR", None)
        release = self.home / "release"
        body = """from pathlib import Path
import time, sys
for _ in range(400):
    if Path(sys.argv[1]).exists(): break
    time.sleep(0.05)
Path(sys.argv[2]).write_bytes(b'complete')
"""
        args = ["--target", "local", "--json", "--memory-limit-mib", "0", "--local-min-free-mib", "0",
                "--", self.w.sys.executable, "-c"]
        native = self.home / ".cache" / "computer-link" / "pool-runs"
        first = self.pool("submit", *args, body, str(release), "{out}/image.png")
        try:
            self.wait_for(native / (first["run_id"] + ".json"), ["running"])
            second = self.pool("submit", *args, "raise Exception('must not start')")
            self.wait_for(native / (second["run_id"] + ".json"), ["waiting"])
            self.assertTrue(self.switch(False)["finishing"])
            rejected = self.wait_for(native / (second["run_id"] + ".json"), ["failed"])
            self.assertIsNone(rejected["pid"])
            for mode in ("run", "submit"):
                failed = subprocess.run([self.cl, "pool", mode, *args, "pass"], capture_output=True, timeout=10)
                self.assertNotEqual(failed.returncode, 0)
                self.assertIn(b"out of the compute pool", failed.stderr)
        finally:
            release.touch()
        dest = self.home / "collected"
        result = self.pool("wait", first["run_id"], "--out", str(dest), "--json")
        self.assertEqual(result["status"], "done")
        self.assertEqual((dest / "image.png").read_bytes(), b"complete")
        self.assertFalse(self.pool("participation")["finishing"])
        self.switch(True)
        self.assertEqual(self.pool("run", *args, "pass")["exit_code"], 0)


class MacWorkerTest(WorkerTestCase):
    def test_reclaimable_cache_is_available_and_compressed_pages_are_used(self):
        stats = ("Anonymous pages: 100.\nPages purgeable: 20.\nPages wired down: 40.\n"
                 "Pages occupied by compressor: 8.\nFile-backed pages: 512.\n")
        with mock.patch.object(subprocess, "check_output", side_effect=[b"16777216", stats]), \
             mock.patch.object(os, "sysconf", create=True, return_value=16384):
            self.assertEqual(self.w.mac_memory_mib(), (16, 14))

    def test_mac_jobs_wait_for_headroom_respect_lower_limit_and_honor_cancel(self):
        cancel = self.home / "cancel"
        spec = {"reserved_ram_mib": 2048, "memory_limit_mib": 2200}
        deadline = time.monotonic() + 30
        with mock.patch.object(self.w, "memory_info_mib", side_effect=[(16384, 5000), (16384, 6144)]), \
             mock.patch.object(time, "sleep") as wait:
            self.assertEqual(self.w.mac_job_budget(spec, 4096, deadline, cancel), 2200)
            wait.assert_called_once()
        with mock.patch.object(self.w, "memory_info_mib", return_value=(16384, 5400)):
            self.assertEqual(self.w.mac_job_budget({"reserved_ram_mib": 2048}, 4096, deadline, cancel), 2328)
            with self.assertRaisesRegex(SystemExit, "Insufficient"):
                self.w.mac_job_budget({}, 4096, 0, cancel)
        cancel.touch()
        with self.assertRaises(KeyboardInterrupt):
            self.w.mac_job_budget({}, 4096, deadline, cancel)

    def test_mac_blender_threads_preserve_cli_and_script_arguments(self):
        args = ["blender", "-b", "x.blend", "--", "-t", "7"]
        with mock.patch.object(os, "cpu_count", return_value=8):
            cmd = self.w.mac_background_command(args, False, 2200)
        self.assertEqual(cmd[cmd.index("blender"):], ["blender", "--threads", "4", *args[1:]])
        explicit = ["blender", "-t", "2", "-b", "x.blend"]
        self.assertEqual(self.w.mac_background_command(explicit, False, 2200)[-len(explicit):], explicit)
        shell = self.w.mac_background_command("echo 'hello world'", True, 1024)
        self.assertEqual(shell[-3:], ["/bin/sh", "-c", "echo 'hello world'"])

    def test_mac_cpu_and_render_jobs_share_a_lock_and_other_systems_keep_their_lanes(self):
        with mock.patch.object(self.w.sys, "platform", "darwin"):
            self.assertEqual(self.w.choose_lock_path({"lock_mode": "cpu"}, "ffmpeg"),
                             self.w.choose_lock_path({}, "blender"))
        for system in ("linux", "win32"):
            with mock.patch.object(self.w.sys, "platform", system):
                self.assertNotEqual(self.w.choose_lock_path({"lock_mode": "cpu"}, "ffmpeg"),
                                    self.w.choose_lock_path({}, "blender"))


class SettledIndexTest(WorkerTestCase):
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
