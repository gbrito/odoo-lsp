#!/bin/sh
# Builds a static x86_64-unknown-linux-musl odoo-lsp, which runs on any Linux regardless of its
# glibc, in an Alpine container (no musl toolchain needed on the host).
#
#   contrib/build-musl.sh [OUT_DIR]    (default: target/musl-out)
set -eu
cd "$(dirname "$0")/.."
out=${1:-target/musl-out}
mkdir -p "$out"
out=$(cd "$out" && pwd)
docker run --rm \
	-v "$PWD":/src:ro \
	-v odoo-lsp-musl-target:/target \
	-v odoo-lsp-musl-cargo:/usr/local/cargo/registry \
	-v "$out":/out \
	-w /src \
	rust:1-alpine sh -c "
		apk add --no-cache musl-dev git >/dev/null &&
		git config --global --add safe.directory /src &&
		CARGO_TARGET_DIR=/target cargo build --release --locked --bin odoo-lsp &&
		cp /target/release/odoo-lsp /out/ &&
		chown $(id -u):$(id -g) /out/odoo-lsp"
file "$out/odoo-lsp" 2>/dev/null || ls -l "$out/odoo-lsp"
