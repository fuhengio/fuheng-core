// Copyright 2026 成都商盟互动科技有限公司
// SPDX-License-Identifier: Apache-2.0

//! 符衡命令行。连接当前 kubeconfig 指向的集群（与 kubectl 相同的查找顺序）。

mod agent;
mod auditlog;
mod backup;
mod console;
mod credential;
mod install;
mod mcp;
mod plans;
mod released;
mod show;

use std::{io::Read, path::PathBuf, process::ExitCode};

use anyhow::{Context, Result, anyhow, bail};
use clap::{Args, Parser, Subcommand};
use fuheng_api::{
    GROUP, KindInfo, VERSION, kinds, labels,
    naming::{project_namespace, tenant_namespace},
    plan::{DeleteRef, Plan},
};
use kube::{
    Client, ResourceExt,
    api::{Api, ApiResource, DynamicObject, GroupVersionKind, ListParams},
};
use serde::Deserialize;
use serde_json::Value;

use fuheng_api::describe::{self, Target};

#[derive(Parser)]
#[command(name = "fuheng", version, about = "符衡命令行：提交变更计划、批准、查看状态、安装内核")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// 提交描述文件，生成变更计划（可多个文件，每个文件可含多份描述，用 --- 分隔；- 表示标准输入）
    Apply {
        #[arg(short = 'f', long = "file", required = true)]
        files: Vec<PathBuf>,
        #[command(flatten)]
        follow: Follow,
    },
    /// 列出对象，如 fuheng get apps -t acme
    Get {
        /// 对象种类：种类名、复数、单数或简称，如 app、apps、fa
        kind: String,
        name: Option<String>,
        #[command(flatten)]
        scope: ScopeArgs,
    },
    /// 查看对象状态，如 fuheng status app web -t acme -p demo -e prod，或 fuheng status -f web.yaml --wait
    Status {
        kind: Option<String>,
        name: Option<String>,
        #[arg(short = 'f', long = "file")]
        files: Vec<PathBuf>,
        #[command(flatten)]
        scope: ScopeArgs,
        /// 等待直到就绪或失败
        #[arg(long)]
        wait: bool,
        #[arg(long, default_value_t = 300)]
        timeout: u64,
    },
    /// 删除描述文件里的对象，或按名称删除；同样经计划执行
    Delete {
        kind: Option<String>,
        name: Option<String>,
        #[arg(short = 'f', long = "file")]
        files: Vec<PathBuf>,
        #[command(flatten)]
        scope: ScopeArgs,
        #[command(flatten)]
        follow: Follow,
    },
    /// 计划：查看、批准、驳回、等待
    Plan {
        #[command(subcommand)]
        action: PlanCmd,
    },
    /// Agent：给接入的 AI 助手签发身份
    Agent {
        #[command(subcommand)]
        action: AgentCmd,
    },
    /// 查看审计记录（计划的提交、批准、执行，自动恢复，应急写入），--verify 核对哈希链
    Audit {
        #[arg(short = 't', long)]
        tenant: Option<String>,
        /// 查看平台级记录
        #[arg(long)]
        platform: bool,
        /// 显示最近多少条
        #[arg(long, default_value_t = 50)]
        limit: usize,
        /// 核对哈希链：发现记录被改动、删除或插入时以非零状态退出
        #[arg(long)]
        verify: bool,
    },
    /// 请求备份一个 Data（或用 --verify 验证某个备份），如 fuheng backup orders -t acme -p shop -e prod --wait
    Backup {
        name: String,
        /// 验证这个编号的备份能否恢复，而不是新做一次备份
        #[arg(long)]
        verify: Option<String>,
        #[command(flatten)]
        scope: ScopeArgs,
        #[arg(long)]
        wait: bool,
        #[arg(long, default_value_t = 1800)]
        timeout: u64,
    },
    /// 列出一个 Data 的备份
    Backups {
        name: String,
        #[command(flatten)]
        scope: ScopeArgs,
    },
    /// 列出租户全部已释放、保留了数据的实例（删除 Data 后留下的）
    Released {
        #[arg(short = 't', long)]
        tenant: String,
    },
    /// 以 Agent 身份运行 MCP 服务（标准输入输出），供 Claude Code、DeepSeek 的 Harness 等接入
    Mcp {
        /// Agent 的 kubeconfig（由 fuheng agent create 生成）；省略时用当前 kubeconfig
        #[arg(long)]
        kubeconfig: Option<PathBuf>,
        /// 审批页在用户浏览器里的地址：AI 把计划的确认链接发给用户，一点就打开那一项
        #[arg(long, default_value = "http://127.0.0.1:7788")]
        console_url: String,
    },
    /// 导出平台根证书（PEM）：开发环境的域名证书由它签发，浏览器或 curl 信任它之后即可访问
    Ca,
    /// 打开本机的审批页
    Console {
        #[arg(long, default_value_t = 7788)]
        port: u16,
    },
    /// 凭证：录入值
    Credential {
        #[command(subcommand)]
        action: CredentialCmd,
    },
    /// 把契约 CRD、内核和参考能力包安装到当前集群
    Install {
        /// 内核镜像
        #[arg(long, default_value = install::DEFAULT_IMAGE)]
        image: String,
        /// PostgreSQL 参考能力包的镜像
        #[arg(long, default_value = install::DEFAULT_PG_IMAGE)]
        pg_image: String,
        /// 缓存能力包的镜像（默认按 --kv-provider 选）
        #[arg(long)]
        kv_image: Option<String>,
        /// 新建缓存实例默认用哪个能力包：kv-hosted（Valkey）或 kv-garnet（Garnet）。
        /// 已有实例仍由创建它的能力包管理
        #[arg(long, default_value = "kv-hosted")]
        kv_provider: String,
        /// 入口网关的镜像
        #[arg(long, default_value = install::DEFAULT_GATEWAY_IMAGE)]
        gateway_image: String,
        /// 平台分配子域名用的基础域名，如 apps.example.com
        #[arg(long, default_value = "fuheng.local")]
        base_domain: String,
        /// 公网域名的自动证书：ACME 证书机构的目录地址，可写 letsencrypt、letsencrypt-staging 或完整地址；
        /// 写 off 关闭。不写时保持上次安装的设置。内部域名（如 .local）始终用平台证书
        #[arg(long)]
        acme_directory: Option<String>,
        /// 向证书机构登记的联系邮箱（可选）
        #[arg(long)]
        acme_email: Option<String>,
        /// 证书机构自己的根证书文件（PEM），只在使用不受公共信任的测试证书机构时需要
        #[arg(long)]
        acme_ca_file: Option<std::path::PathBuf>,
        /// 不安装参考能力包
        #[arg(long)]
        no_packages: bool,
        /// 只安装 CRD，不部署内核（内核在集群外运行时使用）
        #[arg(long)]
        crds_only: bool,
    },
}

/// 提交计划之后怎么做
#[derive(Args, Default)]
struct Follow {
    /// 计划需要人确认时，以当前身份直接批准（看过计划再用）
    #[arg(long)]
    approve: bool,
    /// 等计划执行完；失败时会自动回滚
    #[arg(long)]
    wait: bool,
    /// 等待的最长时间（秒）
    #[arg(long, default_value_t = 600)]
    timeout: u64,
    /// 变更原因，写进计划
    #[arg(long)]
    reason: Option<String>,
}

#[derive(Subcommand)]
enum PlanCmd {
    /// 列出计划
    List {
        #[arg(short = 't', long)]
        tenant: Option<String>,
    },
    /// 查看计划的变更、风险、审批与执行进度
    Show { id: String },
    /// 批准计划：以当前身份批准，绑定计划的哈希
    Approve {
        id: String,
        #[arg(long)]
        comment: Option<String>,
        /// 批准后等执行完
        #[arg(long)]
        wait: bool,
        #[arg(long, default_value_t = 600)]
        timeout: u64,
    },
    /// 驳回计划
    Reject {
        id: String,
        #[arg(long)]
        comment: Option<String>,
    },
    /// 等计划执行完
    Wait {
        id: String,
        #[arg(long, default_value_t = 600)]
        timeout: u64,
    },
}

#[derive(Subcommand)]
enum AgentCmd {
    /// 签发 Agent 身份，写出只给 AI 助手用的 kubeconfig
    Create {
        name: String,
        #[arg(short = 't', long)]
        tenant: String,
        /// 有效期（小时），最长 72 小时
        #[arg(long, default_value_t = 8)]
        hours: i64,
        /// 写到哪个文件
        #[arg(short = 'o', long, default_value = "fuheng-agent.kubeconfig")]
        output: PathBuf,
    },
    /// 撤销 Agent 身份：删除其账号，签发过的令牌随即失效（约 10 秒内）
    Revoke {
        name: String,
        #[arg(short = 't', long)]
        tenant: String,
    },
    /// 列出租户的 Agent 身份
    List {
        #[arg(short = 't', long)]
        tenant: String,
    },
}

#[derive(Subcommand)]
enum CredentialCmd {
    /// 录入凭证值：从标准输入逐行读"键=值"，值不会显示，也不会进入命令历史
    Set {
        name: String,
        /// 租户
        #[arg(short = 't', long)]
        tenant: String,
    },
}

#[derive(Args, Default)]
struct ScopeArgs {
    /// 租户
    #[arg(short = 't', long)]
    tenant: Option<String>,
    /// 项目
    #[arg(short = 'p', long)]
    project: Option<String>,
    /// 环境：dev、preview、prod
    #[arg(short = 'e', long)]
    env: Option<String>,
    /// 直接指定 K8s 命名空间
    #[arg(short = 'n', long, conflicts_with_all = ["tenant", "project", "env"])]
    namespace: Option<String>,
}

impl ScopeArgs {
    /// 返回 None 表示所有命名空间
    fn namespace_for(&self, kind: &KindInfo) -> Result<Option<String>> {
        if let Some(ns) = &self.namespace {
            return Ok(Some(ns.clone()));
        }
        let Some(tenant) = &self.tenant else {
            if self.project.is_some() || self.env.is_some() {
                bail!("指定项目或环境时必须同时指定租户（-t）");
            }
            return Ok(None);
        };
        Ok(Some(match (kind.scope, &self.project, &self.env) {
            (fuheng_api::Scope::Tenant, _, _) => tenant_namespace(tenant),
            (fuheng_api::Scope::Project, Some(p), Some(e)) => project_namespace(tenant, p, e),
            (fuheng_api::Scope::Project, _, _) => bail!("{} 归属到项目和环境，请同时指定 -p 和 -e", kind.kind),
        }))
    }
}

pub fn main() -> ExitCode {
    let cli = Cli::parse();
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("初始化运行时");
    match rt.block_on(run(cli)) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("错误：{e:#}");
            ExitCode::FAILURE
        }
    }
}

async fn client() -> Result<Client> {
    Client::try_default().await.context("连接集群失败，请检查 kubeconfig（KUBECONFIG 环境变量或 ~/.kube/config）")
}

fn api_resource(kind: &KindInfo) -> ApiResource {
    ApiResource::from_gvk_with_plural(&GroupVersionKind::gvk(GROUP, VERSION, kind.kind), kind.plural)
}

fn lookup(kind: &str) -> Result<&'static KindInfo> {
    kinds::lookup(kind).ok_or_else(|| {
        let names: Vec<_> = kinds::KINDS.iter().map(|k| k.singular).collect();
        anyhow!("未知的对象种类 {kind}，可用：{}", names.join("、"))
    })
}

/// 读取描述文件：(原始描述, 转换结果)
fn load_docs(files: &[PathBuf]) -> Result<Vec<(Value, Target)>> {
    let mut out = Vec::new();
    for f in files {
        let text = if f.as_os_str() == "-" {
            let mut s = String::new();
            std::io::stdin().read_to_string(&mut s)?;
            s
        } else {
            std::fs::read_to_string(f).with_context(|| format!("读取 {}", f.display()))?
        };
        for (i, de) in serde_yaml::Deserializer::from_str(&text).enumerate() {
            let doc = Value::deserialize(de).with_context(|| format!("{} 第 {} 份描述不是合法的 YAML", f.display(), i + 1))?;
            if doc.is_null() {
                continue;
            }
            let t = describe::to_target(&doc).with_context(|| format!("{} 第 {} 份描述", f.display(), i + 1))?;
            out.push((doc, t));
        }
    }
    if out.is_empty() {
        bail!("文件里没有描述");
    }
    Ok(out)
}

fn load_targets(files: &[PathBuf]) -> Result<Vec<Target>> {
    Ok(load_docs(files)?.into_iter().map(|(_, t)| t).collect())
}

fn label_of(t: &Target, key: &str) -> Option<String> {
    t.object["metadata"]["labels"][key].as_str().map(String::from)
}

/// 提交计划并按需批准、等待。返回码：0 成功，1 失败或被驳回，3 需要人确认而未批准
async fn submit_and_follow(client: &Client, reqs: Vec<plans::Request>, f: Follow, targets: &[Target]) -> Result<ExitCode> {
    let user = plans::whoami(client).await?;
    let (mut ok, mut waiting) = (true, false);
    for req in reqs {
        println!("提交计划：租户 {}{}，提交者 {user}", req.tenant, req.env.as_ref().map(|e| format!("，环境 {e}")).unwrap_or_default());
        let p = plans::submit(client, &user, req, f.reason.clone()).await?;
        let ns = p.namespace().unwrap_or_default();
        let p = plans::wait_computed(client, &ns, &p.name_any()).await?;
        plans::print_plan(&p);
        let st = p.status.clone().unwrap_or_default();
        match st.state() {
            "rejected" => {
                ok = false;
                continue;
            }
            "succeeded" => continue,
            "pending_approval" if f.approve => plans::decide(client, &p, &user, true, None).await?,
            "pending_approval" => {
                waiting = true;
                println!("计划需要人确认，查看后执行：fuheng plan approve {}", p.name_any());
                continue;
            }
            _ => {}
        }
        if f.wait {
            ok &= plans::wait_done(client, &p, f.timeout).await?;
        }
    }
    if f.wait && ok && !waiting {
        // 计划成功意味着各对象已通过执行后的核对；这里补充显示访问地址等信息
        let refs: Vec<_> = targets.iter().map(|t| (t.kind, t.namespace.clone(), t.name.clone())).collect();
        show::wait_refs(client, &refs, 10).await?;
    }
    Ok(if !ok {
        ExitCode::FAILURE
    } else if waiting && f.wait {
        ExitCode::from(3)
    } else {
        ExitCode::SUCCESS
    })
}

async fn run(cli: Cli) -> Result<ExitCode> {
    match cli.cmd {
        Cmd::Apply { files, follow } => {
            let docs = load_docs(&files)?;
            let client = client().await?;
            let mut desired = Vec::new();
            for (doc, t) in &docs {
                let tenant = label_of(t, labels::TENANT).ok_or_else(|| anyhow!("{} 是平台级对象，暂不支持经命令行提交", t.display()))?;
                desired.push((tenant, label_of(t, labels::ENV).filter(|_| t.kind.scope == fuheng_api::Scope::Project), doc.clone()));
            }
            let targets: Vec<Target> = docs.into_iter().map(|(_, t)| t).collect();
            submit_and_follow(&client, plans::group(desired, vec![]), follow, &targets).await
        }
        Cmd::Get { kind, name, scope } => {
            let kind = lookup(&kind)?;
            let client = client().await?;
            let ns = scope.namespace_for(kind)?;
            let ar = api_resource(kind);
            let api: Api<DynamicObject> = match &ns {
                Some(ns) => Api::namespaced_with(client, ns, &ar),
                None => Api::all_with(client, &ar),
            };
            let items = match name {
                Some(n) => vec![api.get(&n).await.with_context(|| format!("找不到 {} {n}", kind.kind))?],
                None => api.list(&ListParams::default()).await.context("列出对象失败")?.items,
            };
            show::print_table(kind, &items);
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Status { kind, name, files, scope, wait, timeout } => {
            let client = client().await?;
            let refs = resolve_refs(kind, name, &files, &scope)?;
            if wait {
                return Ok(if show::wait_refs(&client, &refs, timeout).await? { ExitCode::SUCCESS } else { ExitCode::FAILURE });
            }
            for (k, ns, n) in &refs {
                let api: Api<DynamicObject> = Api::namespaced_with(client.clone(), ns, &api_resource(k));
                let obj = api.get(n).await.with_context(|| format!("找不到 {} {n}（命名空间 {ns}）", k.kind))?;
                show::print_status(k, &obj);
            }
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Delete { kind, name, files, scope, follow } => {
            let client = client().await?;
            let mut dels = Vec::new();
            if !files.is_empty() {
                if kind.is_some() {
                    bail!("-f 与种类、名称不能同时使用");
                }
                for t in load_targets(&files)? {
                    let tenant =
                        label_of(&t, labels::TENANT).ok_or_else(|| anyhow!("{} 是平台级对象，暂不支持经命令行删除", t.display()))?;
                    let project_scoped = t.kind.scope == fuheng_api::Scope::Project;
                    let d = DeleteRef {
                        kind: t.kind.kind.into(),
                        name: t.name.clone(),
                        project: label_of(&t, labels::PROJECT).filter(|_| project_scoped),
                        env: label_of(&t, labels::ENV).filter(|_| project_scoped),
                    };
                    dels.push((tenant, d));
                }
            } else {
                let (Some(kind), Some(name)) = (kind, name) else {
                    bail!("请给出种类和名称（如 app web -t acme -p shop -e dev），或用 -f 指定描述文件");
                };
                let k = lookup(&kind)?;
                let tenant = scope.tenant.clone().ok_or_else(|| anyhow!("请用 -t 指定租户"))?;
                let project_scoped = k.scope == fuheng_api::Scope::Project;
                if project_scoped && (scope.project.is_none() || scope.env.is_none()) {
                    bail!("{} 归属到项目和环境，请同时指定 -p 和 -e", k.kind);
                }
                dels.push((tenant, DeleteRef { kind: k.kind.into(), name, project: scope.project.clone(), env: scope.env.clone() }));
            }
            submit_and_follow(&client, plans::group(vec![], dels), follow, &[]).await
        }
        Cmd::Plan { action } => {
            let client = client().await?;
            match action {
                PlanCmd::List { tenant } => {
                    let api: Api<Plan> = match &tenant {
                        Some(t) => Api::namespaced(client, &fuheng_api::naming::tenant_namespace(t)),
                        None => Api::all(client),
                    };
                    plans::print_list(&api.list(&ListParams::default()).await?.items);
                }
                PlanCmd::Show { id } => plans::print_plan(&plans::find(&client, &id).await?),
                PlanCmd::Approve { id, comment, wait, timeout } => {
                    let p = plans::find(&client, &id).await?;
                    plans::print_plan(&p);
                    let user = plans::whoami(&client).await?;
                    plans::decide(&client, &p, &user, true, comment).await?;
                    if wait && !plans::wait_done(&client, &p, timeout).await? {
                        return Ok(ExitCode::FAILURE);
                    }
                }
                PlanCmd::Reject { id, comment } => {
                    let p = plans::find(&client, &id).await?;
                    let user = plans::whoami(&client).await?;
                    plans::decide(&client, &p, &user, false, comment).await?;
                }
                PlanCmd::Wait { id, timeout } => {
                    let p = plans::find(&client, &id).await?;
                    if !plans::wait_done(&client, &p, timeout).await? {
                        return Ok(ExitCode::FAILURE);
                    }
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Agent { action: AgentCmd::Create { name, tenant, hours, output } } => {
            let client = client().await?;
            agent::create(&client, &name, &tenant, hours, &output).await?;
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Agent { action: AgentCmd::Revoke { name, tenant } } => {
            let client = client().await?;
            agent::revoke(&client, &name, &tenant).await?;
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Agent { action: AgentCmd::List { tenant } } => {
            let client = client().await?;
            agent::list(&client, &tenant).await?;
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Audit { tenant, platform, limit, verify } => {
            auditlog::check_args(&tenant, platform)?;
            let client = client().await?;
            let ok = auditlog::show(&client, tenant.as_deref(), limit, verify).await?;
            Ok(if ok { ExitCode::SUCCESS } else { ExitCode::FAILURE })
        }
        Cmd::Backup { name, verify, scope, wait, timeout } => {
            let client = client().await?;
            let ns = scope.namespace_for(lookup("data")?)?.context("需要用 -t/-p/-e 或 -n 指定 Data 所在位置")?;
            let ok = backup::request(&client, &ns, &name, verify.as_deref(), wait, timeout).await?;
            Ok(if ok { ExitCode::SUCCESS } else { ExitCode::FAILURE })
        }
        Cmd::Backups { name, scope } => {
            let client = client().await?;
            let ns = scope.namespace_for(lookup("data")?)?.context("需要用 -t/-p/-e 或 -n 指定 Data 所在位置")?;
            backup::list(&client, &ns, &name).await?;
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Released { tenant } => {
            let client = client().await?;
            released::list(&client, &tenant).await?;
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Mcp { kubeconfig, console_url } => {
            let client = match kubeconfig {
                Some(path) => {
                    let kc = kube::config::Kubeconfig::read_from(&path).with_context(|| format!("读取 {}", path.display()))?;
                    let cfg = kube::Config::from_custom_kubeconfig(kc, &kube::config::KubeConfigOptions::default()).await?;
                    Client::try_from(cfg)?
                }
                None => client().await?,
            };
            mcp::serve(client, &console_url).await?;
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Ca => {
            let client = client().await?;
            let s = Api::<k8s_openapi::api::core::v1::Secret>::namespaced(client, "fuheng-system")
                .get_opt("fuheng-ca")
                .await?
                .ok_or_else(|| anyhow!("平台根证书还没有生成：第一个启用 TLS 的入口就绪后才会生成"))?;
            let crt = s.data.and_then(|d| d.get("tls.crt").map(|b| String::from_utf8_lossy(&b.0).to_string())).unwrap_or_default();
            print!("{crt}");
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Console { port } => {
            let client = client().await?;
            console::serve(client, port).await?;
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Credential { action: CredentialCmd::Set { name, tenant } } => {
            let client = client().await?;
            credential::set(&client, &name, &tenant).await?;
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Install {
            image,
            pg_image,
            kv_image,
            kv_provider,
            gateway_image,
            base_domain,
            acme_directory,
            acme_email,
            acme_ca_file,
            no_packages,
            crds_only,
        } => {
            let client = client().await?;
            let acme = install::AcmeArgs {
                directory: acme_directory,
                email: acme_email,
                ca_cert: match acme_ca_file {
                    Some(p) => Some(std::fs::read_to_string(&p).with_context(|| format!("读取 {}", p.display()))?),
                    None => None,
                },
            };
            let images =
                install::Images { kernel: image, pg: pg_image, kv: kv_image, gateway: gateway_image, base_domain, kv_provider, acme };
            install::install(&client, &images, crds_only, no_packages).await?;
            Ok(ExitCode::SUCCESS)
        }
    }
}

/// 从文件或"种类 名称 + 范围参数"得到 (种类, 命名空间, 名称) 列表
fn resolve_refs(
    kind: Option<String>,
    name: Option<String>,
    files: &[PathBuf],
    scope: &ScopeArgs,
) -> Result<Vec<(&'static KindInfo, String, String)>> {
    if !files.is_empty() {
        if kind.is_some() {
            bail!("-f 与种类、名称不能同时使用");
        }
        return Ok(load_targets(files)?.into_iter().map(|t| (t.kind, t.namespace, t.name)).collect());
    }
    let (Some(kind), Some(name)) = (kind, name) else {
        bail!("请给出种类和名称（如 app web -t acme -p demo -e prod），或用 -f 指定描述文件");
    };
    let k = lookup(&kind)?;
    let ns = scope.namespace_for(k)?.ok_or_else(|| anyhow!("请用 -t/-p/-e 或 -n 指定对象所在的范围"))?;
    Ok(vec![(k, ns, name)])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scope_args() {
        let app = kinds::lookup("app").unwrap();
        let cred = kinds::lookup("credential").unwrap();
        let s = ScopeArgs { tenant: Some("acme".into()), project: Some("demo".into()), env: Some("prod".into()), namespace: None };
        assert_eq!(s.namespace_for(app).unwrap().as_deref(), Some("f-acme-demo-prod"));
        assert_eq!(s.namespace_for(cred).unwrap().as_deref(), Some("f-acme"));
        let only_tenant = ScopeArgs { tenant: Some("acme".into()), ..Default::default() };
        assert!(only_tenant.namespace_for(app).is_err());
        assert_eq!(ScopeArgs::default().namespace_for(app).unwrap(), None);
        let no_tenant = ScopeArgs { project: Some("x".into()), ..Default::default() };
        assert!(no_tenant.namespace_for(app).is_err());
    }

    #[test]
    fn cli_parses() {
        Cli::try_parse_from(["fuheng", "apply", "-f", "a.yaml", "--wait", "--approve"]).unwrap();
        Cli::try_parse_from(["fuheng", "plan", "approve", "plan-abc123456789", "--wait"]).unwrap();
        Cli::try_parse_from(["fuheng", "delete", "app", "web", "-t", "acme", "-p", "shop", "-e", "dev", "--approve"]).unwrap();
        Cli::try_parse_from(["fh", "get", "fa", "-t", "acme", "-p", "demo", "-e", "prod"]).unwrap();
        assert!(Cli::try_parse_from(["fuheng", "get", "fa", "-t", "acme", "-n", "x"]).is_err(), "-n 与 -t 互斥");
    }
}
