# Porting notes (Go v1.3.6 -> Rust)

This branch holds the Rust build to Go **v1.3.6** (aabe6df), the last release with only the rolling 48-hour store. Anything visible through the API, the pages, the command line, the log or the data directory follows 1.3.6 as released, including its rough edges. The earlier port of Go main (1.5.15) stays on the `go-main` branch. This build is published as Patisflow and is frozen: no further updates.

Not in this build because they came after 1.3.6 (Go CHANGELOG 1.3.7 to 1.5.16): the one-device lock and `POST /api/cleanup/device`; `/api/v1/...`, `/api/openapi.json` and the API token files; History (`/api/history`, `-retention-days` 3 to 7, the r_hour table and hourly summaries); the disk guard; partial-period marking and null minutes; several web addresses in `-addr` and the numbered address prompt; the sFlow address prompt; `agent_address` in sources; empty lists as `[]`; the logo's ETag and dark filter; and the fixes that came with them, such as purge gates that stop a deleted device's in-flight data from landing.

Kept although 1.3.6 does it differently, because nothing outside sees it (say if you want these reverted too):
- files are replaced through randomly named temp files, not `NAME.tmp` / `NAME.new` (blocklist, TLS key and certificate);
- deletion refuses paths outside the data directory;
- a signed-in request does not re-run the password hash to check the user still exists;
- the store keeps a pool of 4 DuckDB connections, and the appender is opened per call.


Faithful port, module by module; behaviour is defined by the Go code and gated by vyos-sflow-verify.

| Go package | Rust module | State |
|---|---|---|
| internal/wire | src/wire.rs | done |
| internal/flow | src/flow.rs | done |
| internal/packet | src/packet.rs | done |
| internal/decode/sflow | src/decode.rs | done |
| internal/collector | src/collector.rs, src/blocklist.rs | done |
| internal/enrich | src/enrich.rs | done |
| internal/pipeline | src/pipeline.rs | done |
| internal/store | src/store/* | done: same DuckDB schema and file layout (traffic66.duckdb, raw/YYYY-MM-DD/*.parquet); data dirs move both ways (verified) |
| internal/auth, api, settings, tlscert, web, dnsres, netif | src/auth.rs, src/api/*, src/settings.rs, src/tlscert.rs, src/web.rs, src/http.rs, src/dnsres.rs, src/netif.rs | done |
| cmd/vyos-sflow (serve, passwd, version, help) | src/main.rs, src/goflag.rs | done; `tui` answers "the terminal UI is not part of this build" |
| tui | not ported (decided 2026-12-17) | .tui-token and .tui-url are still written, as Go does |
| sim (scripts/demo recorder only, not a command) | not ported (decided 2026-12-17) | |

Decisions
- DuckDB via duckdb-rs bundled, pinned to DuckDB 1.5.6 (`=1.10506.1`), the version the Go build links: approx_count_distinct estimates and the database file format then match exactly, so a data directory moves both ways. 2.0.1 gave different `distinct` estimates in /series.
- Times: SystemTime everywhere; Go JSON time format in src/timefmt.rs; log lines in Go's format (src/logx.rs) because tests read the log.
- Error text shaped like Go's (src/goerr.rs) where API or log carries it.

Verify status (vyos-sflow-verify `--target 1.3.6`, release build, reference Go v1.3.6)
- L1 black-box and behaviour 18/18 (6 skipped as after 1.3.6), L2 contract 13/13 (3 skipped), L3 differential (synthetic + malformed corpus), L4 malformed 12/12, L5 upgrade from Go 1.3.6 (data, answers, default retention), L7 security 10/10 (6 skipped): all pass.
- L6: no datagram loss at 2k/5k/10k pps on either side; memory lower than Go. The stored-totals comparison (R-005) varies from run to run on both sides (Go 1.3.6 gave 381180 and 381523 flows on identical input, this build 381180, 381315 and 380805), so it passes only when both runs land the same.
- A data directory written by this build opens in Go 1.5.14 and Go main with the same answers (L5 with this build as the old release).

Release build (scripts/release.sh)
- Static binary: `RUSTFLAGS="-C target-feature=+crt-static"` on x86_64-unknown-linux-gnu links glibc and libstdc++ in, like the Go release's `-static`. A dynamic build needed GLIBC_2.38, newer than Debian 12 / VyOS (2.36).
- Reverse DNS is a pure resolver (src/dnsptr.rs: /etc/hosts, then PTR to the resolv.conf servers, TCP on truncation), as Go's netgo build does, so nothing needs NSS at run time.
- Artifacts match the Go CI's, under the Patisflow name: `patisflow-VERSION-linux-amd64/` (binary, packaging/, docs/), the .tar.gz owned by 0/0, the .run self-installer, the CycloneDX SBOM, SHA256SUMS. packaging/ and scripts/build-self-installer.sh are the Go repo's with the names changed to patisflow (binary, /config/patisflow, the patisflow user and patisflow.service). The `VYOS_SFLOW_*` environment variables and the `vyso_sflow_data` folder keep their Go names, so settings and data move between the two and vyos-sflow-verify runs unchanged.
- README.md, LICENSE (AGPL-3.0-only), NOTICE, TRADEMARKS.md and THIRD_PARTY_NOTICES.md go into the archive. THIRD_PARTY_NOTICES.md is generated from `cargo metadata`; regenerate it if dependencies change.
