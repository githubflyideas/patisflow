#!/usr/bin/env bash
# Build the release artifacts the Go CI builds, from this tree:
#   dist/vyos-sflow-VERSION-linux-amd64/          static binary, packaging/, docs/
#   dist/vyos-sflow-VERSION-linux-amd64.tar.gz    owned by 0/0
#   dist/vyos-sflow-VERSION-linux-amd64.run       self-installer around the archive
#   dist/vyos-sflow-VERSION-linux-amd64.cdx.json  CycloneDX SBOM (cargo-cyclonedx)
#   dist/SHA256SUMS
# The binary is linked statically (glibc and libstdc++ included) so it runs on
# VyOS and other Debian 12 systems whatever their library versions.
set -euo pipefail
cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.."
command -v cargo-cyclonedx >/dev/null || { echo 'cargo-cyclonedx is needed for the SBOM: cargo install cargo-cyclonedx --version 0.5.10 --locked' >&2; exit 1; }
version=$(sed -n 's/^pub const VERSION: &str = "\(.*\)";/\1/p' src/main.rs)
[[ -n $version ]] || { echo 'VERSION not found in src/main.rs' >&2; exit 1; }
target=x86_64-unknown-linux-gnu
root=vyos-sflow-$version-linux-amd64
RUSTFLAGS="-C target-feature=+crt-static" cargo build --release --locked --target "$target"
bin=target/$target/release/vyos-sflow
file -b "$bin" | grep -q "static" || { echo "$bin is not static" >&2; file "$bin" >&2; exit 1; }
rm -rf dist && mkdir -p "dist/$root/docs"
install -m 0755 "$bin" "dist/$root/vyos-sflow"
strip "dist/$root/vyos-sflow"
cp -r packaging "dist/$root/"
cp assets/docs/MANUAL.md assets/docs/openapi.json assets/docs/VYOS.md assets/docs/SERVICE-LIFECYCLE.md "dist/$root/docs/"
# product notices, once this repository carries them
for f in README.md README.*.md SECURITY.md LICENSE NOTICE TRADEMARKS.md THIRD_PARTY_NOTICES.md; do
    for g in $f; do [[ -f $g ]] && cp "$g" "dist/$root/"; done
done
"dist/$root/vyos-sflow" version
tar -C dist --owner=0 --group=0 --numeric-owner -czf "dist/$root.tar.gz" "$root"
bash scripts/build-self-installer.sh --archive "dist/$root.tar.gz" --output "dist/$root.run"
bash "dist/$root.run" --check
cargo cyclonedx --format json --target "$target" --no-build-deps --override-filename "$root.cdx"
mv "$root.cdx.json" "dist/$root.cdx.json"
(cd dist && sha256sum "$root.tar.gz" "$root.run" "$root.cdx.json" > SHA256SUMS)
echo "dist/$root.tar.gz dist/$root.run dist/$root.cdx.json dist/SHA256SUMS"
