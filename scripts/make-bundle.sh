#!/usr/bin/env bash
# Copyright 2026 成都商盟互动科技有限公司
# SPDX-License-Identifier: Apache-2.0
#
# 把 build-kernel-image.sh 的产物打成安装包：命令行 + 全部镜像 + 安装脚本。
# 用法：bash scripts/make-bundle.sh  →  dist/fuheng-<版本>-linux-amd64.tar.gz
set -euo pipefail
cd "$(dirname "$0")/.."
VERSION=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
OUT="dist/fuheng-$VERSION-linux-amd64.tar.gz"
STAGE=$(mktemp -d)
trap 'rm -rf "$STAGE"' EXIT
mkdir -p "$STAGE/images"
for f in fuheng-kernel pg-hosted kv-hosted kv-garnet fuheng-gateway guestbook; do
  [ -f "dist/$f-image.tar" ] || { echo "缺少 dist/$f-image.tar，请先运行 scripts/build-kernel-image.sh"; exit 1; }
  cp "dist/$f-image.tar" "$STAGE/images/"
done
cp dist/fuheng "$STAGE/"
cp scripts/install.sh "$STAGE/"
echo "$VERSION（$(git rev-parse --short HEAD 2>/dev/null || echo 未提交)）" > "$STAGE/VERSION"
tar -czf "$OUT" -C "$STAGE" .
echo "安装包：$OUT（$(du -h "$OUT" | cut -f1)）"
