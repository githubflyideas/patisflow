# Porting notes (Go 5266768 -> Rust)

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

Verify status (vyos-sflow-verify, release build, against Go main 057f951)
- L1 black-box and behaviour, L2 contract 15/15, L3 differential (synthetic + malformed corpus), L4 malformed 12/12, L5 upgrade from 1.5.14 (data, answers, retention matrix), L6 resources 5/5, L7 security 15/15: all pass.
- Also checked: a data directory written by this build opens in Go main with the same answers.
- Not run here: real router captures, browser/installed-service/VyOS VM lifecycle, G-025 expiry (needs a disposable root host).

Release build (scripts/release.sh)
- Static binary: `RUSTFLAGS="-C target-feature=+crt-static"` on x86_64-unknown-linux-gnu links glibc and libstdc++ in, like the Go release's `-static`. A dynamic build needed GLIBC_2.38, newer than Debian 12 / VyOS (2.36).
- Reverse DNS is a pure resolver (src/dnsptr.rs: /etc/hosts, then PTR to the resolv.conf servers, TCP on truncation), as Go's netgo build does, so nothing needs NSS at run time.
- Artifacts match the Go CI's: `vyos-sflow-VERSION-linux-amd64/` (binary, packaging/, docs/), the .tar.gz owned by 0/0, the .run self-installer, SHA256SUMS. packaging/ and scripts/build-self-installer.sh are the Go repo's, unchanged.
- README, LICENSE and notices are copied when the repository has them; it has none yet (licence for the public release not decided).
