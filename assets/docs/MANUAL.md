# vyos-sflow operator manual

## First use

Follow the three steps in the repository README: configure your exporter, extract and run the executable, and open the dashboard. Sign in with the initial account and change its password before using analytics.

## Read your traffic

- **Overview:** the top indicators describe all traffic in the selected range. The chart can show all traffic, inbound or outbound. Direction is relative to the exporter/interface shown beside the chart, selected as the busiest interface in that range; it is not automatically the WAN interface and may change with the range. Below it, the exporter card (the agent address in the sFlow header) and the interface table: each interface's speed, utilisation and traffic in and out as the device itself counts them, busiest first, with whether the samples match.
- **TOP:** the main talkers show the top 33 clients and top 33 servers side by side, or a table by host, application or protocol. Client/server roles are inferred, not necessarily the packet source and destination. Both lists describe the same traffic from different perspectives: do not add their totals. The all-traffic total includes entries outside the displayed ranking.
- **History:** traffic by port service, stacked like the overview. With `-retention-days` set from 3 to 7 (default 2; `VYOS_SFLOW_RETENTION_DAYS` in an installed service's `service.env`), there are tabs from 2 days ago back to that many days: each opens that calendar day, on the browser's clock, as twelve two-hour stretches, ranked as on the TOP page: hosts as the two lists of who sent and fetched the most and who served the most, 33 each; application or protocol as its table. Today and yesterday are on the TOP page, which keeps 15 minutes up to 48 hours. The rankings are built from hourly totals, so no filter applies. With the default 2 days there is no ranking, as the range bar already covers it. The chart shows the last 120 days, one point an hour; where the chart is narrower than the hours, each point is the busiest hour of its group, and the tooltip says so. An hour with nothing recorded is left blank. Neither follows the range bar or any filter.
- **Flow records:** the newest records first, 100 to a page (use Previous/Next), over at most 24 hours, optionally for one host. The page shows its effective time window even when the global selection is 48 hours. Traffic and packet counts are estimates; the multiplier is the exporter's declared sampling rate, raised only for samples the agent itself reports dropping (see *How the numbers are counted*).
- **Collection status:** received samples, the accepted UDP source address, reception diagnostics and interface reconciliation: each interface's own counters against what the samples add up to. A direction far below 100% is usually not sampled on the device; enable sFlow counter polling for this table.

Select a time range: 15m, 30m, 1h, 2h, 4h, 6h, 8h, 12h, 18h, 1d or 2d. The default is one hour. Traffic values are estimates derived from samples, not exact interface counters. Port/application labels describe service ports rather than deep packet inspection. Choose your preferred interface language from the language selector, and one of five themes, from light to dark, with the five round buttons next to the page title: each button is a theme, and a click (or the arrow keys) switches to it.

## Receiving samples

The default UDP listener is `0.0.0.0:6343`. Configure the exporter to send sFlow v5 to this machine; on the same VyOS router use `127.0.0.1:6343`. No setup is needed to choose the sender: sFlow is taken from **one UDP source address**, the first address that sends it, and kept in `sflow-device.txt` in the data directory, so a restart keeps it. On the router itself that is `127.0.0.1`. Datagrams from any other UDP source address are dropped on arrival and counted; the Collection status page shows the accepted UDP source and the count. To use another sender (the router moved to a new address, or vyos-sflow now serves a different one), open **Data cleanup** and choose **Accept another UDP source**: the next UDP source that sends takes the place, and stored data is kept. The place is never freed on its own, however long the source stays silent; instead, when it has been silent for over an hour while datagrams from other sources are being turned away, the pages warn about it, with how long it has been silent and how much was turned away, so a replaced router does not leave collection silently dead. This accepted UDP source address can differ from the agent/exporter address inside the sFlow header, which is what the Overview, Sources and stored-data lists show. A UDP source address can be forged by anyone who can reach the port, so restrict UDP access to the sender as well.

## Temporary terminal view

Run `./vyos-sflow tui` over SSH for a one-command session. It looks for a running service first: the address a service writes into its data directory at start (`./vyso_sflow_data`, or `VYOS_SFLOW_DATA`) when that address answers, else `127.0.0.1:8066`. Options `-data` or `-url` always connect to an existing service on this machine, with the token the service keeps in its data directory; the terminal view does not sign in from other machines (use the web page there). If no local service is running, it starts a temporary collector, stores session data in a private temporary directory and connects the TUI through a loopback-only API. It still receives sFlow on UDP `0.0.0.0:6343`; configure sampling as described in the README and restrict UDP access to trusted devices.

Press `q` or `Ctrl+C` to exit. The session's collector stops and its temporary data is removed; this does not clear existing persistent history or accounts. If TUI connected to an already running service, that service continues running after you quit. To attach to a service on a different address, use `./vyos-sflow tui -url http://127.0.0.1:PORT`; the token still comes from the data directory (`-data` if it is not the default), so this only works on the machine the service runs on. A temporary session listens for sFlow on `0.0.0.0:6343` unless `-listen` says otherwise.

Use `serve` or an installed service for continuous collection and rolling history between viewing sessions.

## Clear history

Administrators can clear all historical flow records and summaries through the cleanup control. Confirm both prompts. This also clears the latest records and the 120-day hourly totals. Accounts, configuration and the accepted device's place remain intact. Back up first: this operation cannot be undone by the application.

## Data and accounts

For the README foreground command, history and accounts are in `./vyso_sflow_data` relative to the directory where you launch the process. Keep that directory when restarting or replacing the executable. An installed service uses `/config/vyos-sflow/data` by default. Flow records are kept 48 hours; the hourly rankings behind the History page are kept 2 days by default, or longer with `-retention-days` (3 to 7). The service removes what has expired once an hour. When the file system holding the data has less than a tenth free (counted as at least 1 GB and at most 5 GB), the oldest flow records are removed early, never the last hour, and the collection status shows in red how far records now go back: how much they take depends on the traffic and on the router's sampling rate. The hourly rankings are not touched by this. They are bounded in size: each hour names at most a fixed number of hosts and applications, and anything past that is counted in an `__other__` row, so totals stay exact; the status API reports how many rows have folded this way as `summary_folded`. Only when free space is critically low (a sixteenth of the file system, counted as at least 4 MB and at most 64 MB) are the oldest rankings removed, and then the oldest of the 125 days of hourly totals, never the last day. One total per hour and port service is kept for 125 days, for the 120-day chart. Stop the service before backing up the entire directory, including account files and Parquet data. Keep backups private.

## API

Everything the pages show is a JSON API under `/api/v1` on the same address as the web UI. The older `/api` spelling of each route is kept working as an alias; new scripts should use `/api/v1`. There is no setting for it: on first start the service writes two API tokens into the data directory, readable only by the service's user:

- `api-token` — read-write. It may read everything and call the administrator data calls (cleanup, freeing the accepted device's place), but it is not a signed-in user: it cannot manage accounts or passwords.
- `api-token-readonly` — read-only, for handing to a monitoring system. It may only read (`GET`); a changing call is answered `403` with error code `read_only`, and the administrator calls are closed to it, reading included.

Send a token as `Authorization: Bearer <token>`:

```sh
curl -H "Authorization: Bearer $(cat ./vyso_sflow_data/api-token-readonly)" \
  http://127.0.0.1:8066/api/v1/status
```

The tokens survive restarts. To rotate one, replace the file's contents with your own secret and restart; to disable a tier, empty its file — an empty file is not refilled. `GET /api/v1/me` says which tier a token is (`token`: `read_write` or `read_only`). Errors are `{"error": code, "message": text}` with a stable code; a wrong method is answered `405` with an `Allow` header. The full description is served at `/api/v1/openapi.json` (sign-in or a token required) and ships as `docs/openapi.json`. Until the default password is changed, tokens are refused like everyone else except for `/api/v1/me` and `/api/v1/status`. Treat the read-write token like the administrator password: anyone who has it can delete the stored history. Over plain HTTP a token travels unencrypted, so keep the API on a private network or use TLS.

## Audit trail

Signing in and out, failed sign-ins and lock-outs (five failures from one address lock it out for a minute), password changes and resets, accounts created and deleted, and deleted data each write one line to the service log, starting with `audit:` and naming the account it concerns, who did it (`by`: `local` for the terminal view and read-write API token, `api-read-only` for the read-only token) and the address it came from. Passwords never appear in it. For an installed service:

```sh
sudo journalctl -u vyos-sflow.service --no-pager | grep audit:
```

The journal keeps these lines as long as the system's journal settings keep its logs; keep them longer by forwarding the journal to your log server.

The installer refuses nonempty existing data directories. Follow the installation guide for upgrades; never delete a data directory merely to get past a warning. Existing accounts are not reset. Restart after changing a password with the command-line tool to revoke existing sessions.

## Troubleshooting

Healthy HTTP alone does not prove samples are arriving. Check Sources, exporter destination and firewall rules when charts remain empty. For direct execution, inspect output in the running terminal. For an installed service, check status and logs:

```sh
sudo systemctl status vyos-sflow.service
sudo journalctl -u vyos-sflow.service -n 50 --no-pager
```

For direct execution the Web UI listens on `127.0.0.1:8066` unless an address is chosen at the prompt (the LAN address listed first, Enter keeps loopback, or type an IP address) or with `-addr` (comma-separated for several); the sFlow UDP listener uses all interfaces. If the page does not open from your network, check the VyOS firewall: allow TCP 8066 (web) and UDP 6343 (sFlow) to the router itself. The installed service uses the addresses in its `service.env` (all interfaces in the shipped template). Restrict management access to a private network; HTTP is unencrypted and TLS is optional. Over TLS the dashboard asks browsers to keep using HTTPS for a year (HSTS); a browser ignores that while it has not accepted the certificate. See the installation guide for configuration and the validation document for compatibility limits.

## How the numbers are counted

- **Sampling.** Each sampled packet counts as the declared sampling rate's worth of packets and bytes: a sample declaring 1:100 counts as 100. The sample pool and the sample and datagram sequence numbers are not used to infer a different rate. The only adjustment is for samples the agent itself reports dropping, described next.
- **Lost exports.** Gaps in datagram sequence numbers are reported as possible loss on the Collection status page, but they never change the multiplier: traffic lost on the way is not compensated. Samples the agent itself reports dropping are compensated prospectively: after at least 30 seconds and 30 received samples in a measurement window, the multiplier is raised by the reported dropped share. If that would make it more than four times the declared rate, it is treated as a counter reset and the declared rate is used instead. Samples counted before a measurement are not corrected afterwards.
- **Duplicates.** A datagram repeated straight after itself (same sequence number and pool) is dropped. A copy that arrives later, after other datagrams, is counted again: sFlow carries nothing that would tell a replay from new data.
- **Sampling rate 0.** The sample is dropped and contributes no traffic; it is not counted as 1:1 and does not count as `implausible`. It is still included in the Sources record count, which counts samples received. Such an agent is misconfigured.
- **Impossible values.** A raw-header frame longer than 524,288 bytes is not decoded as traffic and does not count as `implausible`. A record whose multiplier is above 1 in 16,777,216, or whose counted bytes or packets would exceed 64 TiB, is refused and counted in the log and in the status data as `implausible`.
- **Recent minutes.** Data for a minute keeps arriving for about a minute after it; until then the minute is shown as received so far. *Bandwidth (5-min avg)* is the average over the last five complete minutes, so it reads 0 for the first minutes after start.
- **Minutes with no data.** A minute in which nothing was recorded — the device silent, the collector down, the data deleted — is left as a gap in the chart, not drawn as zero traffic: no data is not the same as no traffic. Totals and rankings over a period that has such minutes are marked *partial data*.

## Name lookups

The rankings and the flow records show each address with its reverse DNS (PTR) name, internal addresses included. The names are asked of the resolver this machine is configured to use, the same one its other programs use, at most 50 a second, and an answer is kept for ten minutes; an address without a PTR record is shown as it is. Private addresses are asked about too, so a resolver outside your network would learn which internal addresses were looked up; point the system at an internal resolver if that matters. The terminal view shows addresses only.

## Deleting one exporter's data

**Data cleanup** lists exporter addresses with stored traffic. The exporter address is the agent address in the sFlow header; it is not the accepted UDP source address. Deleting one removes its flow records, its minute and hourly summaries and its 120-day hourly totals, for an exporter whose traffic should not count (forged or broken exports, or a test sender). Its reception diagnostics are forgotten too. Data that arrives while the deletion runs is discarded with the rest; if the exporter keeps sending afterwards, that new data is stored again. Deleting data does not change the accepted UDP source address, does not free its place and does not block the sender: use **Accept another UDP source** to change which UDP source is taken from. With one UDP source accepted, another exporter's data is stored only if it arrived before an upgrade to a version with this rule, or while its UDP source had the place. If a sender keeps sending, you can also block its UDP source address: stop the service, add that source address on a line of its own to `blocked.txt` in the data directory, and start the service again; its datagrams are then dropped on arrival. If the accepted UDP source itself is blocked, nothing is received and the Collection status page says so. (The running service writes counts back into that file, so an edit made while it runs is lost.) A flow that another exporter also reported keeps counting through that exporter's copy. Summaries written before they were kept per exporter are rebuilt from the flow records that remain; aggregate history older than the flow records cannot be separated by exporter, so a long range overlapping it may be refused, and the 120-day chart leaves a gap there, rather than showing totals that still hold the deleted exporter.
