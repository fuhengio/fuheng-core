#!/usr/bin/env bash
# Copyright 2026 成都商盟互动科技有限公司
# SPDX-License-Identifier: Apache-2.0
#
# 在 Linux 上构建内核、参考能力包、入口网关与示例应用的镜像并导入本机 k3s；同时构建命令行。
# 前提：rustup target add x86_64-unknown-linux-musl；apt install musl-tools
# 用法：bash scripts/build-kernel-image.sh [--no-import]
set -euo pipefail
cd "$(dirname "$0")/.."
TARGET=x86_64-unknown-linux-musl
# 工作区在 Windows 盘上时，把编译产物放到 Linux 文件系统里，快得多
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$HOME/.cache/fuheng-target}"
VERSION=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)

cargo build --release --locked --target "$TARGET" -p fuheng-kernel -p fuheng-cli -p pg-hosted -p kv-hosted -p kv-garnet -p fuheng-gateway -p guestbook
BIN="$CARGO_TARGET_DIR/$TARGET/release"
mkdir -p dist
cp "$BIN/fuheng-kernel" "$BIN/pg-hosted" "$BIN/kv-hosted" "$BIN/kv-garnet" "$BIN/fuheng-gateway" "$BIN/guestbook" "$BIN/fuheng" "$BIN/fh" dist/
ls -l dist/ | awk 'NR>1 {printf "  %-14s %6.1f MiB\n", $9, $5/1048576}'

for pair in "fuheng-kernel:kernel" "pg-hosted:pg-hosted" "kv-hosted:kv-hosted" "kv-garnet:kv-garnet" "fuheng-gateway:gateway" "guestbook:guestbook"; do
  bin=${pair%%:*}; repo=${pair##*:}
  python3 scripts/oci_image.py "dist/$bin" "dist/$bin-image.tar" "fuheng/$repo:$VERSION"
  if [ "${1:-}" != "--no-import" ]; then
    k3s ctr -n k8s.io images import "dist/$bin-image.tar" >/dev/null 2>&1
    echo "已导入 k3s：docker.io/fuheng/$repo:$VERSION"
  fi
done
