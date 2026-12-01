# 符衡内核 Fuheng Core

符衡（Fuheng）的开源内核：内核控制器、节点代理、统一接入层、入口网关基础版、命令行，以及四个参考能力包。契约规范见 [fuheng-contract](https://github.com/fuhengio/fuheng-contract)。

## 现状

M1 开发中。已完成三个迭代：

- 迭代 1：写一份 App 描述，用命令行提交，内核把它跑起来。见 [docs/m1-iteration1.md](docs/m1-iteration1.md)。
- 迭代 2：PostgreSQL 参考能力包按契约接入，App 声明依赖后自动连上，凭证走 Credential。见 [docs/m1-iteration2.md](docs/m1-iteration2.md)。
- 迭代 3：任何变更先出计划，批准后才执行，失败自动回滚；AI 助手绕不过计划，也不能替人批准。见 [docs/m1-iteration3.md](docs/m1-iteration3.md)。

M0 技术摸底的结论见 [spikes/README.md](spikes/README.md)。

目前支持：镜像来源的 App（端口、健康检查、副本数、资源、环境变量、优雅退出）、PostgreSQL 数据对象（共用或独立实例）、生成型和录入型凭证、App 对 Data 和 App 的依赖。描述合法但尚不支持的写法（从代码仓库构建、备份、多副本数据库等）会进入 `Unsupported` 阶段并列出缺少什么，不会假装成功。

## 目录

| 路径 | 内容 |
|---|---|
| [crates/fuheng-api](crates/fuheng-api) | 契约对象的 Rust 类型、对象注册表、命名空间规则 |
| [crates/fuheng-proto](crates/fuheng-proto) | 契约生命周期接口的 gRPC 代码，内核与提供者共用 |
| [crates/fuheng-kernel](crates/fuheng-kernel) | 内核控制器：协调 App、Data、Credential，回写状态 |
| [crates/fuheng-cli](crates/fuheng-cli) | 命令行 `fuheng`，简写 `fh` |
| [packages/pg-hosted](packages/pg-hosted) | PostgreSQL 托管级参考能力包 |
| [contract/](contract/) | 所依赖的契约版本：CRD、对象注册表、生命周期接口，用 `scripts/sync-contract.sh` 从契约仓库同步 |
| [deploy/](deploy/) | 内核与参考能力包的部署清单，由 `fuheng install` 使用 |
| [examples/](examples/) | 各迭代的验收用例 |
| [scripts/](scripts/) | 构建镜像、同步契约、端到端验收 |
| [spikes/](spikes/) | M0 技术摸底的代码与结论，不参与构建 |

## 快速上手

需要一个 K8s 集群（开发时用 k3s）和 Linux 上的 Rust 工具链。

```bash
rustup target add x86_64-unknown-linux-musl && sudo apt install musl-tools
bash scripts/build-kernel-image.sh      # 构建内核、参考能力包与命令行，镜像导入本机 k3s
dist/fuheng install                     # 安装契约 CRD、内核和参考能力包
dist/fuheng apply -f examples/iteration2/orders.yaml --approve --wait
dist/fuheng get apps
```

命令行的常用写法：

| 命令 | 作用 |
|---|---|
| `fuheng apply -f <文件> [--approve] [--wait]` | 提交描述，生成变更计划；需人确认时 `--approve` 以本人身份批准，`--wait` 等执行完 |
| `fuheng plan list / show / approve / reject <计划>` | 查看、批准或驳回计划 |
| `fuheng get <种类> [-t 租户 -p 项目 -e 环境]` | 列出对象；种类可写 `app`、`apps` 或简称 `fa` |
| `fuheng status app <名称> -t … -p … -e …` | 查看阶段、就绪副本、访问地址和说明 |
| `fuheng delete -f <文件>` | 经计划删除对象，其下的工作负载随之清理；删除 Data 时保留数据 |
| `fuheng credential set <名称> -t <租户>` | 从标准输入逐行录入凭证值（键=值） |

命令行不直接写对象：每次提交都由内核生成计划（变更、风险、审批方式、回滚方式），开发环境按策略自动放行，生产环境需人确认，批准绑定计划的哈希。对象按契约的规则放进命名空间 `f-<租户>-<项目>-<环境>`；生成计划时做严格字段校验，写错的字段名直接拒绝。

## 开发

```bash
cargo fmt --all && cargo clippy --workspace --all-targets -- -D warnings && cargo test --workspace
for i in 1 2 3; do bash scripts/e2e-iteration$i.sh; done   # 端到端验收，需要测试集群
```

## 许可证

Apache License 2.0，见 [LICENSE](LICENSE)。「符衡」与「Fuheng」名称和图标的使用规则见 [TRADEMARK.md](TRADEMARK.md)。
