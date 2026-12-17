# Service management

The installer enables `patiflow.service`. The service runs as the unprivileged `patiflow` account and stores data under `/config/patiflow/data`.

## Common commands

```sh
sudo systemctl status patiflow.service
sudo systemctl stop patiflow.service
sudo systemctl start patiflow.service
sudo systemctl restart patiflow.service
```

After starting, check `http://127.0.0.1:8066/healthz` with the default HTTP configuration. Adapt the address and TLS options if you changed them. A systemd active state alone does not mean HTTP/database startup has finished.

## Startup readiness

`patiflow-ready.service` waits for the persistent environment file, executable and data directory before the collector starts. It waits at most 300 checks, with a systemd timeout of 310 seconds. Missing files cause a visible failure rather than an unlimited restart loop.

Inspect both services when startup fails:

```sh
sudo journalctl -b -u patiflow-ready.service -u patiflow.service --no-pager
sudo systemctl status patiflow-ready.service patiflow.service
```

Check mounted storage, paths and permissions. After repairing the cause:

```sh
sudo systemctl reset-failed patiflow-ready.service patiflow.service
sudo systemctl start patiflow.service
```

## Backup and removal

Stop the service before backing up configuration and the complete data directory. Uninstall with:

```sh
sudo bash /config/patiflow/packaging/uninstall.sh
```

Uninstall retains data, accounts and configuration. Recovery after a VyOS image upgrade is not supported. See [compatibility and validation](VALIDATION.md) for tested lifecycle scenarios.
