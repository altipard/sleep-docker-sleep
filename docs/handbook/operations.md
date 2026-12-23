# Operations

## Commands at a glance

| Command | Purpose |
|---|---|
| `sds run [--headless] [--bind ADDR] [--insecure]` | Start the daemon. With a dashboard in a terminal; without a TTY or with `--headless` logs only. Non-loopback binds require a token or explicit `--insecure`. |
| `sds status [--json] [--events]` | All groups with state, containers, last request, time left until sleep or, with [`busy_check`](configuration.md#busy-check), what keeps the group busy. |
| `sds top` (alias `attach`) | Attach the terminal dashboard to the running daemon; `q` detaches, the daemon keeps running. `--demo` plays simulated groups instead (no daemon, no Docker). |
| `sds wake <group> [--wait]` | Start a group; with `--wait` the command blocks until ready (non-zero exit code on failure). |
| `sds sleep <group>` | Stop a group immediately. The next request wakes it again. Ignored with a warning event while the group starts or while requests wait for it to wake; `sds hold` always applies. |
| `sds hold <group>` | Stop a group and keep it stopped: neither requests nor `sds wake` start it. |
| `sds release <group>` | Lift a hold. The group stays asleep until the next request. |
| `sds check [--json]` | Validate configuration, Docker access and groups without a daemon. Exit code 1 on warnings. |
| `sds init [--path] [--force] [--stdout]` | Write a commented `sds.toml`. |
| `sds integrate <nginx\|caddy\|traefik> <group> …` | Print a proxy snippet. |
| `sds service show\|install\|uninstall` | Show, install or print removal commands for the systemd/launchd unit. |
| `sds config [--path]` | Show the effective configuration or the path in use. |
| `sds update [--check] [--tag VERSION] [--force]` | Replace the binary with the latest (or a given) GitHub release; restart the service afterwards. |

`status`, `wake`, `sleep`, `hold` and `release` talk to the running daemon. They read `admin.bind` and
`admin.token` from `sds.toml`; override with `--url` / `--token` or the environment
variables `SDS_URL` / `SDS_TOKEN`.

## Terminal dashboard

`sds run` in an interactive session shows a table of the groups (state, containers up, last
request, a countdown bar until the group sleeps or the load that keeps it busy) and, for the selected group, a panel with
its containers, warnings, last error, recent events and a per-second request sparkline. The
panel sits next to the table in terminals 110 columns wide or more and below it otherwise;
the log pane of all groups is shown from 30 rows up. The sparkline is computed by the
dashboard from the request counter, so it starts empty when the dashboard opens and shows
about the last minute. Keys: `↑`/`↓` select, `w` wake, `s` sleep, `h` hold/release, `x` detach, `q` stop the daemon (asks
for a second `q`, because sleeping groups cannot wake without the daemon). Containers are
never touched by quitting.

`x` leaves the dashboard but keeps the daemon running in the same process, now logging to
stderr like `--headless`; `sds top` from another shell reattaches, Ctrl-C stops it.

The daemon normally runs in the background as a service. `sds top` (or `sds attach`) opens
the same dashboard against the running daemon through the admin API, from any shell on
the host (or remotely with `--url` and `--token`). The log pane then shows the daemon's
event history; `q` only detaches. One daemon per host serves every Compose project on it;
there is no need to run `sds run` per project.

`sds top --demo` runs the same dashboard against simulated groups (a blog, a shop, a failing
legacy app, a busy transcoder, ...) with compressed timeouts, without a daemon, Docker or network. The header
shows a `DEMO` badge and `w`, `s` and `h` act on the simulation only. The simulation is
deterministic, which makes it suitable for screenshots and terminal recordings.

## Web overview

At `http://<admin.bind>/` (default `http://127.0.0.1:9900/`) there is a page with the same
information, live via server-sent events:

- The summary shows how many groups are asleep, what the running ones use and roughly how
  much memory sleep has freed: the last measurement before each group went to sleep, so an
  estimate. Groups not measured since `sds` started count as unknown.
- Every group has its state (`awake`, `awake: busy (web: 34% CPU)`,
  `awake: 2 requests open`, `asleep`, `held`, `starting`, `stopping`, `failed` with the
  error), CPU and memory, the last request, the time until it sleeps and buttons for wake,
  sleep and hold/release. `after load check` instead of a time means that the idle time is
  over and [`busy_check`](configuration.md#busy-check) waits for a measurement without load.
- The filter finds groups by group or container name; the state `attention` selects groups
  with an error, a warning or an unhealthy container.
- Clicking a row shows the containers with their usage, the requests since the page was
  opened, the latest events, the counters, the forward-auth URL and the effective settings.
- **Copy labels** copies the settings as Compose labels: `sds.enable`, `sds.group` and only
  the values that differ from the [defaults](configuration.md#defaults-and-group-settings)
  of this daemon. The others are listed in grey. A daemon that does not report its defaults
  gets all values copied. Without HTTPS or `localhost` a browser may refuse the clipboard;
  the labels are then selected for copying with the keyboard.

The page changes no settings. The same data is in `sds status --json` and the
[API](api.md#get-apiv1status). The header links to the API documentation at `/docs`.

If a token is set, the page asks for it once per browser tab and stores it only in
`sessionStorage`. Swagger UI is served locally without third-party scripts. Only expose
the admin UI beyond the host behind a reverse proxy with TLS.

## Group states

| State | Meaning |
|---|---|
| `stopped` | All members stopped. The next request wakes the group. |
| `starting` | `docker start` is running or the health check is not green yet. Requests are held or see the waiting page. |
| `running` | All members running, traffic flows. `sleeps in` shows the remaining time; a busy group has none and shows the reason instead (`busy: web: 34% CPU`). |
| `stopping` | `docker stop` is running. A request in this phase leads to a restart right afterwards. |
| `failed` | The last start failed (reason in `notes`/`last_error`). For 10 s requests are answered with 503 immediately, then the next request triggers a new attempt; `sds wake` and the dashboard retry at once. Containers that came up but never became healthy keep the group `failed` and are stopped after `idle_timeout`. |

## Keeping a group down

`sds sleep` and `docker compose stop` only put a group to sleep; the next request wakes it.
For maintenance (migrations, backups, debugging) put it on hold instead:

```bash
sds hold shop      # stops the group, status shows "stopped (held)"
sds release shop   # back to normal; the next request wakes it
```

While on hold, requests get `503` with an "On hold" page (`X-SDS-State: held`), native TCP
connections are closed, and `sds wake` / `POST …/wake` answer `409`. A start in progress
when the hold arrives is stopped as soon as it has finished. Starting containers by hand
(`docker compose up -d`) still works: `sds` tracks them as usual and stops them after
`idle_timeout`.

The hold survives `docker compose down` / `up` of the group, but not a restart of `sds`
itself.

External interventions are detected: `docker compose stop` leads to `stopped`,
`docker compose up -d` to `running` with a fresh idle timer. The event log records them as
`external`.

## Logs

- systemd: `journalctl -u sds -f`
- launchd: `/var/log/sds.log`
- container: `docker logs -f sds`

With `log.json = true` the output is JSON lines. Every relevant event (discovered, waking,
running, sleeping, stopped, start_failed, held, released, warning, external) appears with the group name.
Verbosity via `log.filter` or `SDS_LOG=debug`.

## Monitoring

- `GET /healthz` answers `ok` as long as the daemon runs (for uptime checks, load balancers).
- `sds status --json` or `GET /api/v1/status` return all groups machine-readable, e.g. for
  a Prometheus exporter or a dashboard across hosts.
- `sds check` as a deployment pipeline step fails on warnings (exit code 1).

## What happens when the daemon stops

`sds` neither stops nor starts containers on shutdown. Running groups keep running until
`sds` runs again and their `idle_timeout` elapses anew from the restart; sleeping groups
are not woken without `sds` (nginx forwards via fail-open to the stopped port and returns
502, Caddy/Traefik return 502/500). Therefore run the service with automatic restart; the
bundled units do that.

## Security

- The Docker socket equals root. Run `sds` only as a trusted user.
- Leave `admin.bind` on `127.0.0.1` wherever possible. Otherwise set `admin.token` and do
  not publish the port. Startup refuses a non-loopback bind without a token unless
  `--insecure` explicitly documents a trusted private-network setup.
- The waiting page reveals only the group name and a generic state, no container ids or
  Docker error details. With a token it is usable only through the proxy.

## Backup

`sds` keeps no persistent state. Only `sds.toml` needs to be backed up.
