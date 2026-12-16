# Porting notes (Go 5266768 -> Rust)

Faithful port, module by module; behaviour is defined by the Go code and gated by vyos-sflow-verify.

| Go package | Rust module | State |
|---|---|---|
| internal/wire | src/wire.rs | done |
| internal/flow | src/flow.rs | done |
| internal/packet | src/packet.rs | done |
| internal/decode/sflow | src/decode.rs | done |
| internal/collector | src/collector.rs, src/blocklist.rs | done (not yet compiled against tests) |
| internal/enrich | src/enrich.rs | done |
| internal/pipeline | src/pipeline.rs | next |
| internal/store | src/store/* | next: same DuckDB schema and file layout (traffic66.duckdb, raw/YYYY-MM-DD/*.parquet) so data dirs move both ways |
| internal/auth, api, settings, tlscert, web | later | |
| tui, sim | last | |

Decisions
- DuckDB via duckdb-rs bundled (DuckDB 2.0.1; Go has 1.5.6). Newer reads older files.
- Times: SystemTime everywhere; Go JSON time format in src/timefmt.rs; log lines in Go's format (src/logx.rs) because tests read the log.
- Error text shaped like Go's (src/goerr.rs) where API or log carries it.
