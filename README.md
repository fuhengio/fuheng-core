# 符衡内核 Fuheng Core

符衡（Fuheng）的开源内核：内核控制器、节点代理、统一接入层、入口网关基础版、命令行，以及四个参考能力包。契约规范见 [fuheng-contract](https://github.com/fuhengio/fuheng-contract)。

## 现状

**v0.1.0-rc.2（预发布版，2026-12-15）**：M1 的开发内容已全部完成，M1 的验证还没有全部完成（H1 未测；H3 在本版判为通过）。各项假设的验证状态、已知限制和与契约的偏离见 [CHANGELOG.md](CHANGELOG.md)。仍建议只用于测试数据：备份只存在单节点的本地卷上。

M1 分五个迭代和两项补充：

- 迭代 1：写一份 App 描述，用命令行提交，内核把它跑起来。见 [docs/m1-iteration1.md](docs/m1-iteration1.md)。
- 迭代 2：PostgreSQL 参考能力包按契约接入，App 声明依赖后自动连上，凭证走 Credential。见 [docs/m1-iteration2.md](docs/m1-iteration2.md)。
- 迭代 3：任何变更先出计划，批准后才执行，失败自动回滚；AI 助手绕不过计划，也不能替人批准。见 [docs/m1-iteration3.md](docs/m1-iteration3.md)。
- 迭代 4：AI 助手经 MCP 接入，在对话里完成提交计划到查看结果的全过程；入口网关自动配域名和证书。见 [docs/m1-iteration4.md](docs/m1-iteration4.md)。
- 迭代 5：多租户的网络隔离与配额，缓存能力包，示例留言板，一条命令安装。见 [docs/m1-iteration5.md](docs/m1-iteration5.md)。
- 补充：换一个缓存实现（Garnet），内核不改、应用无感（H2）。见 [docs/m1-h2.md](docs/m1-h2.md)。
- 补充：公网域名自动申请证书（ACME），规则层自愈（重启卡住的副本、补回被改少的副本数，有频率上限，超限转人工）。见 [docs/m1-acme-recover.md](docs/m1-acme-recover.md)。

M0 技术摸底的结论见 [spikes/README.md](spikes/README.md)。

目前支持：镜像来源的 App（端口、健康检查、副本数、资源、环境变量、优雅退出）、PostgreSQL 数据对象（共用或独立实例）、兼容 Redis 协议的缓存（Valkey 或 Garnet，每个 Data 独立实例）、生成型和录入型凭证、App 对 Data 和 App 的依赖。描述合法但尚不支持的写法（从代码仓库构建、备份、多副本数据库等）会进入 `Unsupported` 阶段并列出缺少什么，不会假装成功。

## 目录

| 路径 | 内容 |
|---|---|
| [crates/fuheng-api](crates/fuheng-api) | 契约对象的 Rust 类型、对象注册表、命名空间规则 |
| [crates/fuheng-proto](crates/fuheng-proto) | 契约生命周期接口的 gRPC 代码，内核与提供者共用 |
| [crates/fuheng-kernel](crates/fuheng-kernel) | 内核控制器：协调 App、Data、Credential，回写状态 |
| [crates/fuheng-cli](crates/fuheng-cli) | 命令行 `fuheng`（简写 `fh`）：提交计划、审批页、MCP 服务、Agent 身份 |
| [crates/fuheng-gateway](crates/fuheng-gateway) | 入口网关基础版：按 Route 转发，按域名选证书，限流 |
| [crates/fuheng-provider-kit](crates/fuheng-provider-kit) | 能力包共用的生命周期服务框架：调用方认证、操作记录、幂等 |
| [packages/pg-hosted](packages/pg-hosted) | PostgreSQL 托管级参考能力包 |
| [packages/kv-hosted](packages/kv-hosted)、[packages/kv-garnet](packages/kv-garnet) | 缓存托管级参考能力包（Valkey、Garnet），兼容 Redis 协议 |
| [samples/guestbook](samples/guestbook) | 示例留言板，H1 测试与迭代 5 验收用 |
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
| `fuheng released -t <租户>` | 列出删除 Data 后保留了数据的全部实例（按实例编号登记）；重建同名、同模型、同协议、同实例类型的 Data 时接回最近释放的那个 |
| `fuheng backup <Data> -t … -p … -e … [--wait]` | 请求全量备份（PostgreSQL、缓存）：内核在对象健康时执行，每个对象每小时最多 2 次；成功后记入 Data 状态的 `backups`。`--verify <备份编号>` 改为验证这个备份能否恢复 |
| `fuheng backups <Data> -t … -p … -e …` | 列出 Data 的备份与最近一次恢复。恢复：在 Data 描述里写 `restore: { backup: <备份编号> }` 再 `fuheng apply`，归入 `data.restore`，经计划、人确认后执行；新建的 Data 写它即恢复到新实例 |
| `fuheng audit -t <租户> [--verify]` | 查看审计记录：计划的提交、批准、驳回、执行结果，自动恢复，集群管理员的应急写入；`--verify` 核对哈希链 |
| `fuheng credential set <名称> -t <租户>` | 从标准输入逐行录入凭证值（键=值） |
| `fuheng agent create <名称> -t <租户>` | 给 AI 助手签发 Agent 身份，写出它专用的 kubeconfig |
| `fuheng mcp --kubeconfig <文件> [--console-url <审批页地址>]` | 以 Agent 身份运行 MCP 服务，供 Claude Code、DeepSeek 的 Harness 等接入。需人确认的计划，AI 会把直达这一项的确认链接发给用户（审批页地址默认 http://127.0.0.1:7788） |
| `fuheng console` | 打开本机审批页：终端里打印一次性登录链接，用浏览器打开后才能查看和批准 |
| `fuheng ca` | 导出平台根证书，内网和开发环境的域名证书由它签发 |
| `fuheng install --acme-directory letsencrypt --acme-email <邮箱>` | 公网域名的证书自动向 Let's Encrypt 申请（域名解析到本机、80 端口可从公网访问） |

命令行不直接写对象：每次提交都由内核生成计划（变更、风险、审批方式、回滚方式），开发环境按策略自动放行，生产环境需人确认，批准绑定计划的哈希。对象按契约的规则放进命名空间 `f-<租户>-<项目>-<环境>`；生成计划时做严格字段校验，写错的字段名直接拒绝。

**AI 助手的运行要求。** 审批边界的前提是 AI 助手拿不到人的身份：
- AI 助手（Claude Code、DeepSeek 的 Harness 等）必须以**单独的系统用户**运行，只能读到 `fuheng agent create` 写出的那份凭据；
- 它读不到管理员的 kubeconfig（如 `/etc/rancher/k3s/k3s.yaml`、`~/.kube/config`），也看不到运行审批页的终端。安装脚本把 k3s 的管理员 kubeconfig 设为只有 root 可读（0600），`fuheng` 的管理命令请以 root 或 sudo 运行；不要把它复制到普通用户可读的位置。

否则它可以用人的身份直接批准计划，平台无法区分。

## 开发

```bash
cargo fmt --all && cargo clippy --workspace --all-targets -- -D warnings && cargo test --workspace
bash scripts/e2e-all.sh "1 2 3 4"   # 端到端验收，需要测试集群
```

## 许可证

Apache License 2.0，见 [LICENSE](LICENSE)。「符衡」与「Fuheng」名称和图标的使用规则见 [TRADEMARK.md](TRADEMARK.md)。
