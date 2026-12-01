# 符衡内核 Fuheng Core

符衡（Fuheng）的开源内核：内核控制器、节点代理、统一接入层、入口网关基础版、命令行，以及四个参考能力包。契约规范见 [fuheng-contract](https://github.com/fuhengio/fuheng-contract)。

## 现状

M1 开发中。迭代 1 已完成：写一份 App 描述，用命令行提交，内核把它跑起来。验收过程和结果见 [docs/m1-iteration1.md](docs/m1-iteration1.md)。M0 技术摸底的结论见 [spikes/README.md](spikes/README.md)。

迭代 1 支持的范围：镜像来源的 App、端口、健康检查、副本数、资源、环境变量、优雅退出。描述合法但内核尚不支持的写法（从代码仓库构建、凭证引用、启动依赖等）会进入 `Unsupported` 阶段并列出缺少什么，不会假装成功。

## 目录

| 路径 | 内容 |
|---|---|
| [crates/fuheng-api](crates/fuheng-api) | 契约对象的 Rust 类型、对象注册表、命名空间规则 |
| [crates/fuheng-kernel](crates/fuheng-kernel) | 内核控制器：把 App 协调成 Deployment 和 Service，并回写状态 |
| [crates/fuheng-cli](crates/fuheng-cli) | 命令行 `fuheng`，简写 `fh` |
| [contract/](contract/) | 所依赖的契约版本：CRD 与对象注册表，用 `scripts/sync-contract.sh` 从契约仓库同步 |
| [deploy/kernel.yaml](deploy/kernel.yaml) | 内核在集群内的部署清单，由 `fuheng install` 使用 |
| [examples/iteration1/](examples/iteration1/) | 迭代 1 的验收用例 |
| [scripts/](scripts/) | 构建镜像、同步契约、端到端验收 |
| [spikes/](spikes/) | M0 技术摸底的代码与结论，不参与构建 |

## 快速上手

需要一个 K8s 集群（开发时用 k3s）和 Linux 上的 Rust 工具链。

```bash
rustup target add x86_64-unknown-linux-musl && sudo apt install musl-tools
bash scripts/build-kernel-image.sh      # 构建内核与命令行，内核镜像导入本机 k3s
dist/fuheng install                     # 安装契约 CRD 和内核
dist/fuheng apply -f examples/iteration1/web.yaml --wait
dist/fuheng get apps
```

命令行的常用写法：

| 命令 | 作用 |
|---|---|
| `fuheng apply -f <文件> [--wait]` | 提交描述；`--wait` 等到就绪或失败 |
| `fuheng get <种类> [-t 租户 -p 项目 -e 环境]` | 列出对象；种类可写 `app`、`apps` 或简称 `fa` |
| `fuheng status app <名称> -t … -p … -e …` | 查看阶段、就绪副本、访问地址和说明 |
| `fuheng delete -f <文件>` | 删除对象，其下的工作负载随之清理 |

对象按契约的规则放进命名空间 `f-<租户>-<项目>-<环境>`，提交时使用严格字段校验：写错的字段名直接拒绝，不会被静默丢弃。

## 开发

```bash
cargo fmt --all && cargo clippy --workspace --all-targets -- -D warnings && cargo test --workspace
bash scripts/e2e-iteration1.sh          # 端到端验收，需要测试集群
```

## 许可证

Apache License 2.0，见 [LICENSE](LICENSE)。「符衡」与「Fuheng」名称和图标的使用规则见 [TRADEMARK.md](TRADEMARK.md)。
