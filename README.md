## utcs-deploy
A command-line tool that syncs a local directory to a UTCS Linux host, runs a bash script of your choosing there over SSH, and saves the output to a log file on your machine. Later deploys to the same host send only what changed.

## Architecture
A single Rust binary.
- `src/main.rs` — CLI arguments and orchestration.
- `src/host.rs` — selects the least-loaded host that is `up` on the UTCS unix lab status page. Every up host whose load is within 0.05 of the minimum stays in that tier. The last host for this user, local dir, and remote dir is reused when it is still in the tier. The chosen host (`<name>.cs.utexas.edu`) is recorded in `~/.utcs-deploy/last-host.tsv`.
- `src/remote.rs` — `mkdir -p` the remote directory, then `rsync -a -z -i --partial` the contents of `--local-dir` into `--remote-dir`. It then pipes your script into `ssh` to run in `--remote-dir`, writing its output to the log.
- `src/log.rs` — builds timestamped log file names.

## Usage
Prerequisites: Rust/`cargo`, `ssh`, and `rsync`.

```bash
cargo run -- <service-script> --user <utcs_username> --local-dir <path> --remote-dir <remote_path>
```

- `<service-script>` — path to the bash script to run on the remote host. It is piped over SSH, so it must be self-contained. See `service/service.sh.example`.
- `--user`, `-u` — your UTCS username.
- `--local-dir`, `-l` — local directory to sync.
- `--remote-dir`, `-r` — destination directory on the host.
- `--log-dir` — log directory (default `<local-dir>/logs`).
- `--prefix`, `-p` — log file prefix (default `deploy`).
- `--host` — use this host instead of the least-loaded host. This overrides automatic selection and is used as the SSH target. The value is still recorded, so the next run without `--host` can stay there.
- `--delete` — remove remote files that are not in the local dir. Off by default.
- `--changes` — print each path rsync changes. Off by default. The `updated N path(s)` summary is always printed.

### Automatic selection
With no `--host`, the tool keeps hosts that are `up` and picks among them:

- Lowest load tier: every up host whose load is within 0.05 of the minimum.
- If the last host for this username, local dir, and remote dir is still in that tier, it is reused.
- Otherwise the hosts in that tier with the fewest users are the candidates, and the choice among ties is random.

The short name, load, user count, and whether the host was reused are printed.

### Sync
rsync sends only changes. The first contact with a host sends the full tree; a later sync to that same host sends the difference. Pass `--changes` to print the itemized path list. When files changed, the tool prints `updated N path(s)`. When nothing changed, it prints `remote tree already matches`.

`--delete` is off by default, so the copy is an overlay: files removed locally are left on the host. With `--delete`, remote paths that are missing locally are removed, including files a previous service script created.

A log directory inside the local dir is excluded from the copy. The default is `<local-dir>/logs`. The current run's log file is created after the sync, so it is not part of this copy.

Output is saved to `<log-dir>/<prefix>-<timestamp>.log`.
