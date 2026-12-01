# Copyright 2026 成都商盟互动科技有限公司
# SPDX-License-Identifier: Apache-2.0
"""把一个静态链接的可执行文件打成单层镜像（docker-archive 格式），不需要 Docker 守护进程和基础镜像。

用法：python3 scripts/oci_image.py <可执行文件> <输出 tar> <镜像名:标签>
导入 k3s：k3s ctr -n k8s.io images import <输出 tar>
"""
from __future__ import annotations

import hashlib
import io
import json
import pathlib
import sys
import tarfile

# 固定时间戳，同样的输入得到同样的镜像
EPOCH = 0


def add_file(tar: tarfile.TarFile, name: str, data: bytes, mode: int = 0o644) -> None:
    info = tarfile.TarInfo(name)
    info.size = len(data)
    info.mode = mode
    info.mtime = EPOCH
    info.uid = info.gid = 0
    tar.addfile(info, io.BytesIO(data))


def add_dir(tar: tarfile.TarFile, name: str, mode: int = 0o755) -> None:
    info = tarfile.TarInfo(name)
    info.type = tarfile.DIRTYPE
    info.mode = mode
    info.mtime = EPOCH
    tar.addfile(info)


def main() -> int:
    binary, out, ref = pathlib.Path(sys.argv[1]), pathlib.Path(sys.argv[2]), sys.argv[3]
    exe = binary.name

    layer_buf = io.BytesIO()
    with tarfile.open(fileobj=layer_buf, mode="w", format=tarfile.PAX_FORMAT) as layer:
        add_file(layer, exe, binary.read_bytes(), 0o755)
        # 只读根文件系统下也给出 /tmp 目录，以及非 root 用户的名字
        add_dir(layer, "tmp", 0o1777)
        add_dir(layer, "etc")
        add_file(layer, "etc/passwd", b"root:x:0:0:root:/:/sbin/nologin\nnonroot:x:65532:65532:nonroot:/:/sbin/nologin\n")
        add_file(layer, "etc/group", b"root:x:0:\nnonroot:x:65532:\n")
    layer_bytes = layer_buf.getvalue()
    diff_id = "sha256:" + hashlib.sha256(layer_bytes).hexdigest()

    config = {
        "architecture": "amd64",
        "os": "linux",
        "created": "1970-01-01T00:00:00Z",
        "config": {"Entrypoint": [f"/{exe}"], "User": "65532:65532", "Env": ["PATH=/"],
                   "Labels": {"org.opencontainers.image.source": "https://github.com/fuhengio/fuheng-core",
                              "org.opencontainers.image.licenses": "Apache-2.0"}},
        "rootfs": {"type": "layers", "diff_ids": [diff_id]},
        "history": [{"created": "1970-01-01T00:00:00Z", "created_by": "scripts/oci_image.py"}],
    }
    config_bytes = json.dumps(config, separators=(",", ":"), sort_keys=True).encode()
    config_name = hashlib.sha256(config_bytes).hexdigest() + ".json"
    layer_name = diff_id.split(":")[1] + "/layer.tar"
    manifest = [{"Config": config_name, "RepoTags": [ref], "Layers": [layer_name]}]

    with tarfile.open(out, mode="w", format=tarfile.PAX_FORMAT) as img:
        add_file(img, config_name, config_bytes)
        add_file(img, layer_name, layer_bytes)
        add_file(img, "manifest.json", json.dumps(manifest).encode())
    print(f"{ref}  层 {len(layer_bytes) / 1048576:.1f} MiB  {diff_id[:19]}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
