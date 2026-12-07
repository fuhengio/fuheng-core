# M1 迭代 4：AI 助手经 MCP 接入，入口网关自动配域名和证书

## 目标

在 AI 助手里用自然语言完成"描述 → 计划 → 人批准 → 执行 → 查看"的全过程；对外入口自动配好域名和证书。

## 交付内容

| 组件 | 说明 |
|---|---|
| Agent 身份 | `fuheng agent create`：人给 AI 助手签发有范围、有时效的身份（租户命名空间里的服务账号），记下代表的人；写出只含令牌的 kubeconfig。有效期默认 8 小时、最长 72 小时；授权逐个列出 Agent 账号，租户命名空间里的其他服务账号不是 Agent；`fuheng agent revoke` 撤销，令牌约 10 秒内失效；`fuheng agent list` 列出（M1 评审 G-01，2026-12-07） |
| MCP 服务 | `fuheng mcp`：标准输入输出的 MCP 服务，五个面向意图的工具 catalog、plan、apply、status、diagnose；只以 Agent 身份运行 |
| 审批页 | `fuheng console`：本机网页，列出计划、展示变更与哈希，以本人身份批准或驳回；只能由人使用 |
| 入口网关 | `fuheng-gateway`：Rust 写的入口网关基础版，按 Route 转发，HTTPS 按域名选证书，HTTP 重定向到 HTTPS，按入口限流；占用节点的 80、443 端口 |
| Route | 内核解析域名（自有域名，或平台分配的子域名 `<名称>-<项目>-<环境>.<租户>.<基础域名>`）、转发目标和证书，写进 Route 的状态；`tls.mode: auto` 在内网和开发环境由平台根证书签发，`custom` 使用凭证里的证书，`none` 不加密 |
| 契约 | 状态定义增加 route；`kinds.yaml` 增加 `route_host`（平台分配子域名的规则） |

## 接入方式

```bash
# 人：签发 Agent 身份（有效期 8 小时）
fuheng agent create harness -t demo -o harness.kubeconfig
# 接入 Claude Code（DeepSeek 的 Harness 等支持 MCP 标准输入输出的同理）
claude mcp add fuheng -- fuheng mcp --kubeconfig harness.kubeconfig
# 人：打开审批页，批准 AI 提交的计划
fuheng console
# 人：不用时撤销（令牌约 10 秒内失效）
fuheng agent revoke harness -t demo
```

在 AI 助手里说"在 demo 租户的开发环境上线一个 nginx 网站，要能通过域名访问"，助手查目录、写描述、提交计划；开发环境按策略放行并执行，生产环境等人在审批页批准。

## 安全边界（架构文档 10.4）

| 问题 | 做法 |
|---|---|
| 身份 | 每个 Agent 是一个服务账号，绑定签发它的人（计划里显示"代表 某人"），令牌有有效期 |
| 范围 | Agent 只在本租户的命名空间里有权限：查看对象与计划、提交计划、读 Pod 状态、日志和事件；不能读 Secret，看不到别的租户 |
| 审批 | Agent 不能批准：MCP 不提供批准工具；Agent 角色没有修改计划的权限；即便有，准入策略也拒绝服务账号批准。人的身份也不能运行 MCP 服务，避免 AI 拿到批准权 |
| 绕过 | Agent 不能直接写对象（准入策略） |
| 数据出站 | 诊断返回的日志标明是数据而不是指令；应用依赖的数据分级为 confidential 或 personal 时（路由矩阵里 external_harness 为 deny），不返回日志内容，只返回行数；告警事件和容器的等待说明也只给原因代码，不给说明原文（M1 评审 G-06）。出错时的说明同样计入会话出站量 |
| 动作链 | Agent 在开发环境连续自动执行的修改、删除计入累计分值，达到阈值后同样升级为人确认；开发环境里的新建不计入 |

## 验收结果

环境：本机 WSL Ubuntu 22.04，k3s v1.37.2，单节点。运行 `bash scripts/e2e-iteration4.sh`，31 项全部通过；迭代 1～3 的验收同时回归通过。

| 验收项 | 结果 |
|---|---|
| 签发 Agent 身份 | kubeconfig 只含令牌，记下代表的人；Agent 身份不能打开审批页，人的身份不能运行 MCP 服务 |
| MCP 握手与目录 | 协议 2025-06-18，列出 5 个工具；目录按需披露总览和各类对象的写法 |
| AI 在开发环境提交网站和入口 | 3.6 秒执行完成，计划记为 Agent 提交、代表 system:admin，返回 HTTPS 地址 |
| 入口网关 | HTTPS 返回 200，证书主体为该域名且由平台根证书校验通过；HTTP 308 重定向；超过每秒 5 次返回 429；未知域名 404；`tls.mode: none` 直接转发 |
| AI 在生产环境提交 | 计划等待批准，并明确告诉 AI 不能代为批准；Agent 绕开 MCP 直接批准被拒绝 |
| 审批页 | 列出计划、展示变更与哈希；表单令牌不对的提交被拒绝；人批准后执行完成，批准人为人；自有域名可经 HTTPS 访问 |
| 诊断 | 返回容器状态、本应用的告警事件和日志尾部，日志标明是数据；依赖机密数据的应用不返回日志内容和事件说明原文 |
| 累计分值 | 开发环境里只新建对象时由策略放行；AI 连续修改并自动执行后，累计到阈值的那次提交升级为人确认 |
| 边界 | 别的租户的对象提交前被拒绝；无权访问时给出明白的说明；四层入口生成计划时被拒绝；参数不全时给出修正提示 |
| 资源 | 内核 PSS 12 MiB，入口网关 PSS 7 MiB，镜像 9.6 MiB |

## 自己验收

```bash
bash scripts/build-kernel-image.sh
export KUBECONFIG=/etc/rancher/k3s/k3s.yaml
bash scripts/e2e-iteration4.sh
```

`scripts/mcp_client.py` 是一个最小的 MCP 客户端，可以像 Harness 一样调用各工具，便于不接 AI 助手时调试。

## 已知限制

| 限制 | 计划 |
|---|---|
| ~~公网域名还不能自动申请证书（ACME）~~ | 已补上：公网域名在配置 ACME 后自动向证书机构申请，见 [m1-acme-recover.md](m1-acme-recover.md)；内网域名仍由平台根证书签发（`fuheng ca` 导出） |
| 域名解析要手工配置（或用 `--resolve`、hosts 文件） | `net.dns` 对接域名服务商在 M2 |
| 审批页只监听本机，没有登录；即时消息审批未做 | 控制台的登录与即时消息通道随统一身份在 M2 起实现 |
| MCP 只有标准输入输出方式，没有 HTTP 方式 | 原生 Harness 与远程接入时补 HTTP 方式 |
| 外部 Harness 的会话级累计出站量限制（KN-03）未做 | 迭代 5 与配额一起做 |
| 审计写在 `fuheng-system` 的 ConfigMap 里滚动归档（M1 评审 G-04：每个租户一段，每卷 200 条、保留最近 50 卷，带哈希链，`fuheng audit -t <租户> --verify` 查看和核对），还不是独立的审计存储；写入失败时只在内核内存里缓冲 | 独立的审计存储随四条总线在 M2 以后 |
| 入口网关只支持 HTTP/1.1，单副本；不支持四层入口、灰度、单点登录 | 按需在 M2 以后补 |
| 网关能读所有命名空间的 Secret（为取证书） | 后续改为由内核把证书同步到网关所在的命名空间 |
