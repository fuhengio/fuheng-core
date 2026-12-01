# M1 迭代 2：参考能力包接入，App 依赖 PostgreSQL 并自动连上

## 目标

参考能力包按契约的生命周期接口接入；App 在 `dependsOn` 里声明一个 PostgreSQL 后，不写任何连接配置就能连上；凭证走 Credential，值不出现在任何描述和工作负载定义里。

## 交付内容

| 组件 | 说明 |
|---|---|
| 契约 | Data 增加 `credential`（指定访问账号，省略时平台生成）；`registry/kinds.yaml` 增加 `dependency_env`（依赖注入的环境变量）；新增 `schemas/status.schema.yaml` 与枚举 `object_phase`，CRD 的 status 按此生成 |
| `fuheng-proto` | 由契约 `lifecycle.proto` 生成的 gRPC 代码，内核与提供者共用；构建时用随包分发的 protoc，构建机不必另装 |
| 参考能力包 `pg-hosted` | PostgreSQL 托管级提供者，实现 Describe、Install、Configure、Start、Stop、Uninstall、Health、GetOperation；其余方法按 L9 明确返回不支持 |
| 内核 | 新增 Credential、Data 两个控制器；App 控制器等依赖就绪后注入连接信息和凭证；凭证或数据对象变化时立即重新协调依赖方 |
| 命令行 | `install` 同时部署参考能力包；`credential set` 从标准输入录入凭证值；`get`、`status`、`apply --wait` 支持 Data 和 Credential |

## 关键设计

**能力包怎么接进来。** 参考能力包是一个独立的 gRPC 服务，部署在 `fuheng-system`。内核从登记表 ConfigMap `fuheng-providers` 按"能力.协议"找到它（如 `data.relational.postgres`），然后只通过契约的生命周期接口调用它。换一个实现只需改登记表里的地址，内核代码不变，这是 H2 要验证的前提。应用市场上线后，登记表由 Provider 对象取代。

**数据对象的生命周期。** 内核为每个 Data 分配全局唯一的实例编号（`d-` 加对象 UID），依次调用 Install、Start，再定期 Health。幂等键格式为 `noplan/<实例编号>/<目标>/<方法名>`，目标由描述的版本和凭证版本组成。删除时调用 `Uninstall(keep_data=true)`：库和数据卷保留，账号禁止登录。真正删除数据要人确认，留给迭代 3 的计划流程。

**共用与独立。** `instance: shared`（默认）时，每个租户共用一个 PostgreSQL 集群，放在租户命名空间，每个 Data 是其中一个库，只对自己的账号开放。`instance: dedicated` 或指定了 `engine` 时，每个 Data 一个集群，放在项目命名空间。

**连接信息怎么到应用。** App 依赖 Data 后，内核注入 `FUHENG_<名称>_HOST`、`PORT`、`DATABASE`、`USERNAME`、`PASSWORD`、`URL` 六个变量，这些变量排在应用自己的 env 之前。老应用需要自己的格式时，可以用 `$(变量名)` 拼接，如 `jdbc:postgresql://$(FUHENG_ORDERS_DB_HOST):$(FUHENG_ORDERS_DB_PORT)/$(FUHENG_ORDERS_DB_DATABASE)`。所有值都写进 App 名下的 Secret，工作负载只以引用方式读取。值的摘要写在 Pod 模板上，凭证轮换时应用自动滚动更新。

**密钥库。** MVP 的密钥库是带 `fuheng.dev/keystore` 标签的 K8s Secret。用户声明的 Credential 放在租户命名空间。生成型（`generate: true`）由内核生成；录入型用 `fuheng credential set` 从标准输入录入，值不经命令行参数，不进入命令历史。提供者只通过 SecretMount 引用取值（契约 L8）。

## 验收结果

环境：本机 WSL Ubuntu 22.04，k3s v1.37.2，单节点，PostgreSQL 镜像已在本地。运行 `bash scripts/e2e-iteration2.sh`，32 项全部通过；迭代 1 的验收同时回归通过（22 项）。

| 验收项 | 结果 |
|---|---|
| 提交 Data 和依赖它的 App 到两者都就绪 | 19.0 秒，含首次创建租户共用集群 |
| 应用连上数据库 | 只用注入的 `FUHENG_ORDERS_DB_URL` 建表并写入；自己拼接的 `JDBC_URL` 正确展开 |
| 口令不出现在 Deployment 定义里 | 是，只以 Secret 引用注入 |
| 指定账号 + 独立实例 + credentialRef | 18.9 秒全部就绪，应用以凭证里的账号连上 |
| 共用集群里的库互相隔离 | 口令正确也连不进别的库：permission denied for database |
| 凭证轮换（版本号加一） | 口令重新生成，数据库账号更新，应用 1.7 秒内滚动更新并以新口令连上 |
| 录入型凭证 | 未录入时为 Pending 并提示命令；键名不对拒绝录入；录入后变为 Running；生成型凭证不能手工录入 |
| 没有能力包的协议（mysql）、多副本、备份 | Unsupported，原因一次列全 |
| 删除 Data | 能力包释放实例；库保留，账号禁止登录；同集群其他库不受影响 |
| 能力包重启 | 操作记录在 ConfigMap 里，重启后再次协调成功，未重建 |
| 资源 | 内核 PSS 10 MiB，能力包 PSS 7 MiB，共用 PostgreSQL 集群空闲约 48 MiB |

## 自己验收

```bash
bash scripts/build-kernel-image.sh
export KUBECONFIG=/etc/rancher/k3s/k3s.yaml
bash scripts/e2e-iteration2.sh
```

`examples/iteration2/` 下每个文件开头写明了用途和预期结果。

## 已知限制

| 限制 | 计划 |
|---|---|
| 变更不走计划和审批，删除数据的动作暂不开放 | 迭代 3 |
| 只有 PostgreSQL；缓存、对象存储的参考能力包未做 | 缓存在 M1 后续迭代，对象存储在 M2 |
| 托管级只提供单副本，不做备份和初始化脚本 | 备份在 M2 随 Jeepay 接入实现；高可用属于完整级 |
| 密钥库是 K8s Secret，未做静态加密和短期凭证 | 架构文档要求的独立密钥库与短期凭证在 M4 |
| 库名由实例编号生成（如 `db_35d1150a6174`），不能自定 | 老系统迁移需要固定库名时，在 M2 给 Data 增加库名字段 |
| 跨命名空间访问数据库没有网络策略约束 | 迭代 5 做租户网络隔离 |
| 能力包的操作超时（L6）、取消（CancelOperation）未实现 | 迭代 3 与计划流程一起实现 |
| 内核单副本、无选主 | 后续里程碑 |
