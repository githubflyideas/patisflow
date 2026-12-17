# Optional installation and configuration

Start with the README's direct-execution steps. `./vyos-sflow serve` creates `./vyso_sflow_data` in the current directory. Run from the same directory to keep accounts and history. The interactive Web address prompt lists the LAN address first, then `127.0.0.1` and `0.0.0.0` (all interfaces); Enter keeps loopback only, and typing an IP address manually also works. It does not change the sFlow listener. If the page does not open, check the VyOS firewall: allow TCP 8066 (web) and UDP 6343 (sFlow) to the router itself. Without a terminal there is no prompt and the Web UI listens on `127.0.0.1:8066`.

**Compatibility:** up to 1.2.5, Enter and noninteractive starts bound the Web UI to all interfaces (`0.0.0.0:8066`). Scripts or wrappers that relied on that must now pass `-addr 0.0.0.0:8066` (or a private IP) or set `VYOS_SFLOW_ADDR`. Installed services are unaffected: their `service.env` sets `VYOS_SFLOW_ADDR` explicitly. The sFlow default `0.0.0.0:6343` is unchanged.

## Install for automatic startup

Use the optional offline installer on Linux amd64 with systemd, Bash, curl, administrator access and standard file/account utilities:

```sh
curl -fLO https://github.com/githubflyideas/vyos-sflow/releases/download/v1.5.15/vyos-sflow-1.5.15-linux-amd64.run &&
curl -fLO https://github.com/githubflyideas/vyos-sflow/releases/download/v1.5.15/SHA256SUMS &&
sha256sum --ignore-missing -c SHA256SUMS &&
sudo bash vyos-sflow-1.5.15-linux-amd64.run
```

Confirm with `y`. The installer enables the service and checks readiness. It does not configure native sampling or firewall rules. On a separate Linux host, configure the router to send sFlow to that host's address, UDP `6343`.

The simple wizard refuses nonempty existing data directories or custom configuration. It never resets accounts or clears history. Review an existing installation and back it up before upgrading.

## Run with Docker

The official container image at `ghcr.io/githubflyideas/vyos-sflow` runs the collector with the Web UI on `0.0.0.0:8066` and sFlow on UDP `6343` inside the container:

```sh
# HOST_IP: an address of this host (its LAN address; 127.0.0.1 keeps a port to this machine only).
# Never publish these ports on a public address.
docker run -d --name vyos-sflow \
  -p HOST_IP:8066:8066 -p HOST_IP:6343:6343/udp \
  -v vyos-sflow-data:/data \
  -e VYOS_SFLOW_PASSWORD='choose-a-password' \
  ghcr.io/githubflyideas/vyos-sflow:1.5.15
```

That keeps flow records 48 hours and hourly rankings 2 days, the default. For day-by-day rankings, add one more line before the image name, for example `-e VYOS_SFLOW_RETENTION_DAYS=7 \` (any of 3 to 7), and the rest of the command stays the same; the History page then ranks each two hours of the days from 2 days ago back to the number you set. Only 2 to 7 are accepted. Going to more days keeps everything; going to fewer days needs `-e VYOS_SFLOW_ACCEPT_48H_RETENTION=true` as well, because rankings older than 2 days are then deleted (back up the volume first). To change a running container, remove it with `docker rm -f vyos-sflow` and run the new command with the same volume.

Replace `HOST_IP` with the address of this host that your browser and your router reach (`127.0.0.1` keeps a port to this machine only). Docker publishes a port on every interface of the host unless you give it an address, and it can do so around host firewall tools such as ufw, so a port written without an address may be open to the Internet. 

The named volume holds the data directory (`/data` in the container): accounts and the embedded DuckDB history. There is no separate database server to install or run. `VYOS_SFLOW_PASSWORD` sets the initial `admin` password on a fresh volume only and needs at least 12 characters; existing volumes keep their accounts. Point your router's sFlow at the host's UDP 6343; the first device that sends is the only one accepted. The other `VYOS_SFLOW_*` variables work as container environment variables, and flags appended after the image name override the built-in `serve` defaults.

## Paths and settings

| Mode | Data directory |
| --- | --- |
| Direct execution | `./vyso_sflow_data` relative to the launch directory |
| Installed service | `/config/vyos-sflow/data` |

For direct use, override paths/listeners with `-data`, `-addr` and `-listen`. An explicit `-addr` or `-listen` (or its environment variable) suppresses the matching address prompt (Web address, sFlow address); noninteractive startup never waits for input.

Flow records are kept 48 hours always. The hourly rankings behind the History page are kept 2 days by default, or 3 to 7 days with `-retention-days 7` (for example) for direct use, `VYOS_SFLOW_RETENTION_DAYS=7` in the service environment file shown below (change the 2 on that line, then restart the service), or `-e VYOS_SFLOW_RETENTION_DAYS=7` for the container. They are small, one row per hour, and the disk guard only trims flow records. Only 2 to 7 are accepted.

For the installed service, edit `/config/vyos-sflow/service.env`:

```ini
VYOS_SFLOW_ADDR=0.0.0.0:8066
VYOS_SFLOW_LISTEN=0.0.0.0:6343
VYOS_SFLOW_DATA=/config/vyos-sflow/data
VYOS_SFLOW_DB_THREADS=1
VYOS_SFLOW_RETENTION_DAYS=2
```

`VYOS_SFLOW_RETENTION_DAYS` is 2 by default; set it to 3 to 7 for day-by-day History rankings.

This is a systemd EnvironmentFile, not a shell script. Restart after editing:

```sh
sudo systemctl restart vyos-sflow.service
```

## Private access and TLS

The shipped service template binds both listeners to all interfaces; direct execution keeps the Web UI on loopback unless you choose an address, and at an interactive start it also asks for the sFlow address (Enter keeps this machine only). Bind to private addresses or restrict access with a firewall. Any reachable sender can submit sFlow; header identity is not authentication.

For HTTPS, set `VYOS_SFLOW_TLS_CERT` and `VYOS_SFLOW_TLS_KEY` together to valid files readable by the service account. Alternatively, tunnel the Web port from your computer:

```sh
ssh -N -L 8066:127.0.0.1:8066 SSH_USER@ROUTER_IP
```

Then open `http://127.0.0.1:8066`. Adapt addresses for custom listener settings.

Behind a reverse proxy, pass the browser's host name on: with nginx, `proxy_set_header Host $host;` (or `proxy_set_header X-Forwarded-Host $host;`). Changes such as passwords and users are refused when the request's origin does not match the host the service sees.

## Existing installations and backups

Stop the process/service before backing up the complete data directory and service configuration. Keep account files and Parquet history together and keep backups private.

For an existing installation, extract the new complete tar package and run from its directory:

```sh
sudo systemctl stop vyos-sflow.service
# Back up the actual data directory and service.env before proceeding.
sudo bash packaging/install.sh --binary ./vyos-sflow
sudo systemctl start vyos-sflow.service
```

Existing accounts and configuration remain intact. Legacy sender-selection environment variables are ignored; restrict network access using listener addresses and firewall policy. Historical stream metadata is retained, not rewritten to label old records as new data.

A database without a recorded retention policy, or with one longer than the days now set (2 by default, up to 7 with `retention-days`), needs explicit `VYOS_SFLOW_ACCEPT_48H_RETENTION=true` (the name is kept) before older flow records or hourly rankings may expire; one recorded shorter moves up to the days set without it, as nothing is deleted. A database that ran on 1.4.1 or 1.5.0 with 5 days of flow records needs that consent once, even with `VYOS_SFLOW_RETENTION_DAYS=7`, because flow records now stay 48 hours and the older ones expire; without `-retention-days` it also cuts the rankings back to 2 days. Review and back up before enabling it; this is not permission to clear all history. Never delete data merely to bypass an upgrade warning.

Binary replacement does not roll back database changes. Recovery after a VyOS image upgrade is not supported; plan OS changes separately.

Since 1.2.10 the password file records who the administrator is. Going back to 1.2.9 or older uses the old rule again (a user named `admin`, else the first user), which can make another user the administrator until you upgrade again.

## Resources and troubleshooting

The installed service runs as the unprivileged `vyos-sflow` account. Initial systemd limits are `MemoryHigh=768M` and `MemoryMax=1G`, not measured memory requirements or throughput guarantees. Leave resources for routing and monitor disk use.

```sh
sudo systemctl status vyos-sflow.service
sudo journalctl -u vyos-sflow.service -n 50 --no-pager
curl --fail http://127.0.0.1:8066/healthz
```

Adapt the health URL for custom listeners/HTTPS. Healthy HTTP does not prove samples are arriving: check Sources, exporter destination and firewall rules. For direct execution, read the terminal output.

Uninstall with `sudo bash /config/vyos-sflow/packaging/uninstall.sh`. Data, accounts and configuration are retained; native sampling and firewall settings are unchanged.

See [service management](SERVICE-LIFECYCLE.md) and [compatibility](VALIDATION.md).
