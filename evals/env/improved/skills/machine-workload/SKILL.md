---
name: machine-workload
description: Check host capacity and serialize memory-intensive builds, renders, game captures and encodes across concurrent agents.
---

# Machine workload

For a status request, inspect only. Identify the machine doing the work, running threads, active jobs and owners. On Linux use the bundled [helper](scripts/workload.py) from the output filesystem. Set `runner` to its absolute path.

```sh
python3 "$runner" status
ps -eo pid,ppid,comm,rss,%cpu --sort=-rss | head -16
```

Check available RAM, free space on the actual output and temporary filesystems, load relative to core count, CPU/memory/I/O pressure and GPU utilization and free VRAM. A missing counter is unknown. Check cgroup limits when constrained. Compare two observations if deciding whether a stall is sustained. On other hosts use native resource monitors and the project scheduler. A local lock cannot coordinate another machine.

## Starting a heavy job

1. Check which tool already acquires a lock. On this Linux workstation share `~/.local/share/Alterra/heavy.lock` across projects. Honor a common absolute `ASSET_GALLERY_LOCK` override only when all participants use it. Never invent a second filename. The legacy hidden filename is a hard link on this machine. If status shows `split_lock` or two names refer to different inodes, pause heavy launches and reconcile with the owner. Never delete an active lock.
2. A self-locking build or gallery converter should run directly. Never wrap it or call a second lock-taking tool inside a locked command. Separate rendering from gallery registration. For an unlocked foreground job, estimate peak RAM plus desktop headroom from comparable runs. Estimate scratch space too. Example for a job needing 5 GiB available and 2 GiB disk:

   ```sh
   python3 "$runner" run --min-free-mib 5120 --min-disk-mib 2048 --wait 60 -- blender --background --python-exit-code 1 --python "$build"
   ```

3. The runner serializes cooperating jobs, checks RAM and disk again after acquisition and passes through the command's exit code. Keep the command in the foreground with inherited descriptors open. Do not use it for daemons. If busy, work on lighter tasks or report the blocker. With high I/O pressure defer encodes and large copies. Reduce samples, resolution or parallelism first.
4. Never enable swap, change system settings, clear shared scratch, or kill someone else's process without specific authorization. Stop only your own temporary jobs when done. Report peak observations, what completed, which work remains queued and whether the machine recovered.
