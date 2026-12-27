# render-offload and its worker

Two Python scripts that run heavy jobs on a second computer over Computer Link.

| File | Runs on | Installed as |
| --- | --- | --- |
| `render-offload` | the computer you work on | `~/.local/bin/render-offload` |
| `render-worker.py` | the worker (Windows or Linux) | `~/.local/bin/render-worker.py` on the worker; the copy to deploy is kept in `~/.local/share/render-offload/` |

`cl pool` and the `pool_*` MCP tools use the same worker, so both must be the
version in this folder.

## Install or update

```sh
scripts/render-offload/install.sh            # this computer only
render-offload deploy-worker                 # then the worker
```

`install.sh` keeps the previous local worker as `render-worker.py.bak`.
`deploy-worker` refuses while the worker has running or queued jobs (`--force`
overrides), keeps the copy it replaces as `render-worker.py.bak` on the worker,
and `render-offload deploy-worker --rollback` puts that copy back.

Machine names, addresses and paths are not in these scripts. They come from
`~/.config/render-offload/workers.json` and, optionally, the environment
variables `RENDER_OFFLOAD_MOUNT` (shared drive mount point) and
`RENDER_OFFLOAD_RUBICON_DIR` (Rubicon checkout).

Test the worker with `python3 scripts/render-offload/test_render_worker.py`
(`py -3` on Windows). It uses a temporary home folder. `cargo test` runs it too.

How jobs, folders and run records work is described in
[`docs/design.md`](../../docs/design.md) under "Compute pool jobs".
