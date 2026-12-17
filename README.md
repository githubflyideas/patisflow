<p align="center">
  <img src="assets/static/logo.svg" alt="Patisflow logo" width="240">
</p>

# Patisflow

**A Rust port of vyos-sflow 1.3.6: local sFlow collection and traffic analysis for VyOS and Linux.**

> [!IMPORTANT]
> **Patisflow is an experimental build. It is not recommended for production use.**
> It passes the vyos-sflow 1.3.6 test suite, but it has not been run on real routers for any length of time.
>
> **Patisflow is frozen at vyos-sflow 1.3.6 behaviour. It receives no updates and takes no feature requests.**
> Issues asking for new features will be closed. For the maintained version, with newer features and fixes, use **[vyos-sflow](https://github.com/githubflyideas/vyos-sflow)**.

Patisflow receives sFlow v5 from your router, keeps the latest 48 hours in an embedded DuckDB™ database, and shows bandwidth, interface counters, top talkers and recent flow records in your browser. It is a single static Linux amd64 binary.

| | |
| --- | --- |
| Web | Bandwidth, interface traffic from the device's own counters, client/server rankings and flow records; five themes; 15 interface languages |
| History | The latest 48 hours, rolling |
| Build | Static Linux amd64 binary, including VyOS (Debian 12 based) |
| Not included | The terminal UI, the simulator and everything vyos-sflow added after 1.3.6 (longer history, API tokens, `/api/v1`, and so on) |

## Get started in 3 steps

### 1. Enable traffic sampling

Connect to the router over SSH. Replace `eth0` with the interface you want to monitor and `ROUTER_IP` with that interface's IPv4 address (`ip -4 addr show dev eth0`). Skip this step if sFlow already sends to `127.0.0.1:6343`.

```sh
configure
set system sflow interface eth0
set system sflow agent-address ROUTER_IP
set system sflow sampling-rate 1000
set system sflow polling 30
set system sflow server 127.0.0.1 port 6343
commit
save
exit
```

### 2. Download and run

In a writable directory on the router:

```sh
curl -fLO https://github.com/githubflyideas/patisflow/releases/latest/download/patisflow-1.3.6-linux-amd64.tar.gz &&
curl -fLO https://github.com/githubflyideas/patisflow/releases/latest/download/SHA256SUMS &&
sha256sum --ignore-missing -c SHA256SUMS &&
tar -xzf patisflow-1.3.6-linux-amd64.tar.gz &&
cd patisflow-1.3.6-linux-amd64 &&
./patisflow serve
```

At the Web address prompt, type this router's private LAN IP (for example `192.168.1.1`) to open the dashboard from your network. Press **Enter** to keep it on this machine only (`127.0.0.1`). Without a terminal there is no prompt and the Web UI stays on `127.0.0.1`.

### 3. Open the dashboard

Open `http://ROUTER_IP:8066`. If you kept `127.0.0.1`, first run `ssh -N -L 8066:127.0.0.1:8066 SSH_USER@ROUTER_IP` on your computer and open `http://127.0.0.1:8066`. Sign in with **`admin` / `tryvyossflow66`** and change the password.

Press `Ctrl+C` to stop; run `./patisflow serve` from the same directory to continue. Accounts and history are kept in `./vyso_sflow_data`. The folder name, and the `VYOS_SFLOW_*` environment variables, are the same as vyos-sflow's on purpose, so a data directory and settings move between the two.

> [!WARNING]
> sFlow UDP `6343` listens on all interfaces; when the exporter is this router, use `-listen 127.0.0.1:6343` or restrict UDP with your firewall. Change the default password before exposing the Web UI. HTTP is unencrypted; TLS is optional, see [docs](assets/docs/VYOS.md).

## Install as a service

The `.run` file is an offline installer for Linux amd64 with systemd. It installs to `/config/patisflow` and runs `patisflow.service` as the unprivileged `patisflow` user:

```sh
curl -fLO https://github.com/githubflyideas/patisflow/releases/latest/download/patisflow-1.3.6-linux-amd64.run &&
curl -fLO https://github.com/githubflyideas/patisflow/releases/latest/download/SHA256SUMS &&
sha256sum --ignore-missing -c SHA256SUMS &&
sudo bash patisflow-1.3.6-linux-amd64.run
```

Configuration, TLS and uninstalling: [assets/docs/VYOS.md](assets/docs/VYOS.md). User manual: [assets/docs/MANUAL.md](assets/docs/MANUAL.md).

### Coming from vyos-sflow

Patisflow installs next to vyos-sflow rather than over it (`/config/patisflow`, `patisflow.service`). Both use TCP `8066` and UDP `6343` by default, so stop one before starting the other. To keep history, stop both services and copy `/config/vyos-sflow/data` to `/config/patisflow/data`, owned by the `patisflow` user. A data directory written by Patisflow also opens in newer vyos-sflow releases (tested with 1.5.14).

## Building

```sh
bash scripts/release.sh
```

needs Rust 1.97.0 and `cargo install cargo-cyclonedx --version 0.5.10 --locked`. It builds the static binary and `dist/` with the `.tar.gz`, `.run`, CycloneDX SBOM and `SHA256SUMS`. Publishing a GitHub Release runs the same script and attaches the files. How the port maps to the Go code: [docs/PORTING.md](docs/PORTING.md).

## License and trademarks

Patisflow is licensed under the **[GNU Affero General Public License v3.0 only](LICENSE)**. If you run a modified version as a network service, the AGPL requires you to offer its source to its users. See [NOTICE](NOTICE).

The license does not grant trademark rights. The name "Patisflow" and the Patisflow logo are reserved; a fork that you distribute must use a different name. See [TRADEMARKS.md](TRADEMARKS.md). Third-party licenses are listed in [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).

VyOS is a trademark of its respective owner. DuckDB is a trademark of the DuckDB Foundation. Patisflow is not affiliated with, sponsored by or endorsed by any of them.
