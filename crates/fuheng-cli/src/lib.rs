// Copyright 2026 成都商盟互动科技有限公司
// SPDX-License-Identifier: Apache-2.0

//! 符衡命令行。连接当前 kubeconfig 指向的集群（与 kubectl 相同的查找顺序）。

mod credential;
mod describe;
mod install;
mod show;

use std::{io::Read, path::PathBuf, process::ExitCode};

use anyhow::{Context, Result, anyhow, bail};
use clap::{Args, Parser, Subcommand};
use fuheng_api::{
    CLI_MANAGER, GROUP, KindInfo, VERSION, kinds,
    naming::{project_namespace, tenant_namespace},
};
use k8s_openapi::api::core::v1::Namespace;
use kube::{
    Client,
    api::{Api, ApiResource, DeleteParams, DynamicObject, GroupVersionKind, ListParams, Patch, PatchParams, ValidationDirective},
};
use serde::Deserialize;
use serde_json::{Value, json};

use describe::Target;

#[derive(Parser)]
#[command(name = "fuheng", version, about = "符衡命令行：提交契约描述、查看状态、安装内核")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// 提交描述文件（可多个，每个文件可含多份描述，用 --- 分隔；- 表示标准输入）
    Apply {
        #[arg(short = 'f', long = "file", required = true)]
        files: Vec<PathBuf>,
        /// 提交后依次等待各对象就绪
        #[arg(long)]
        wait: bool,
        /// 等待的最长时间（秒）
        #[arg(long, default_value_t = 300)]
        timeout: u64,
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
    /// 删除描述文件里的对象，或按名称删除
    Delete {
        kind: Option<String>,
        name: Option<String>,
        #[arg(short = 'f', long = "file")]
        files: Vec<PathBuf>,
        #[command(flatten)]
        scope: ScopeArgs,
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
        /// 不安装参考能力包
        #[arg(long)]
        no_packages: bool,
        /// 只安装 CRD，不部署内核（内核在集群外运行时使用）
        #[arg(long)]
        crds_only: bool,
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

/// 读取描述文件，转换成待写入的资源
fn load_targets(files: &[PathBuf]) -> Result<Vec<Target>> {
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
            out.push(t);
        }
    }
    if out.is_empty() {
        bail!("文件里没有描述");
    }
    Ok(out)
}

/// 把 K8s 的报错整理成用户能看懂的话
fn explain(e: kube::Error, t: &Target) -> anyhow::Error {
    match &e {
        kube::Error::Api(s) if s.code == 404 && s.reason == "NotFound" && s.message.contains("the server could not find") => {
            anyhow!("集群里没有 {} 的定义，请先运行 fuheng install", t.kind.kind)
        }
        kube::Error::Api(s) => match undeclared_field(&s.message) {
            Some(field) => anyhow!("{} 被拒绝：描述里有契约未定义的字段 {field}，请检查拼写", t.display()),
            None => anyhow!("{} 被拒绝：{}", t.display(), s.message),
        },
        _ => anyhow!("{} 提交失败：{e}", t.display()),
    }
}

/// 从服务端应用的报错里取出未声明的字段路径，如 ".spec.replica: field not declared in schema"
fn undeclared_field(msg: &str) -> Option<String> {
    let fields: Vec<&str> = msg
        .split(['(', ')', ',', ';'])
        .filter_map(|part| part.trim().strip_suffix(": field not declared in schema"))
        .map(|f| f.rsplit(' ').next().unwrap_or(f))
        .collect();
    (!fields.is_empty()).then(|| fields.join("、"))
}

async fn ensure_namespace(client: &Client, t: &Target, done: &mut Vec<String>) -> Result<()> {
    if done.contains(&t.namespace) {
        return Ok(());
    }
    let nss: Api<Namespace> = Api::all(client.clone());
    let mut body = json!({ "apiVersion": "v1", "kind": "Namespace", "metadata": { "name": t.namespace } });
    if !t.namespace_labels.is_empty() {
        body["metadata"]["labels"] = json!(t.namespace_labels);
    }
    nss.patch(&t.namespace, &PatchParams::apply(CLI_MANAGER), &Patch::Apply(&body))
        .await
        .with_context(|| format!("创建命名空间 {} 失败", t.namespace))?;
    done.push(t.namespace.clone());
    Ok(())
}

async fn run(cli: Cli) -> Result<ExitCode> {
    match cli.cmd {
        Cmd::Apply { files, wait, timeout } => {
            let targets = load_targets(&files)?;
            let client = client().await?;
            let mut pp = PatchParams::apply(CLI_MANAGER);
            pp.field_validation = Some(ValidationDirective::Strict);
            let mut nss = Vec::new();
            for t in &targets {
                ensure_namespace(&client, t, &mut nss).await?;
                let api: Api<DynamicObject> = Api::namespaced_with(client.clone(), &t.namespace, &api_resource(t.kind));
                api.patch(&t.name, &pp, &Patch::Apply(&t.object)).await.map_err(|e| explain(e, t))?;
                println!("已提交 {}（命名空间 {}）", t.display(), t.namespace);
            }
            if wait {
                return wait_all(&client, &targets, timeout).await;
            }
            Ok(ExitCode::SUCCESS)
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
        Cmd::Delete { kind, name, files, scope } => {
            let client = client().await?;
            for (k, ns, n) in resolve_refs(kind, name, &files, &scope)? {
                let api: Api<DynamicObject> = Api::namespaced_with(client.clone(), &ns, &api_resource(k));
                match api.delete(&n, &DeleteParams::foreground()).await {
                    Ok(_) => println!("已删除 {} {n}（命名空间 {ns}），其下的工作负载随之清理", k.kind),
                    Err(kube::Error::Api(s)) if s.code == 404 => println!("{} {n} 不存在（命名空间 {ns}）", k.kind),
                    Err(e) => return Err(e).with_context(|| format!("删除 {} {n} 失败", k.kind)),
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Credential { action: CredentialCmd::Set { name, tenant } } => {
            let client = client().await?;
            credential::set(&client, &name, &tenant).await?;
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Install { image, pg_image, no_packages, crds_only } => {
            let client = client().await?;
            install::install(&client, &install::Images { kernel: image, pg: pg_image }, crds_only, no_packages).await?;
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

async fn wait_all(client: &Client, targets: &[Target], timeout: u64) -> Result<ExitCode> {
    let refs: Vec<_> = targets.iter().map(|t| (t.kind, t.namespace.clone(), t.name.clone())).collect();
    Ok(if show::wait_refs(client, &refs, timeout).await? { ExitCode::SUCCESS } else { ExitCode::FAILURE })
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
    fn undeclared_field_message() {
        let m = "failed to create typed patch object (f-acme-shop-dev/typo; fuheng.dev/v0, Kind=App): .spec.replica: field not declared in schema";
        assert_eq!(undeclared_field(m).as_deref(), Some(".spec.replica"));
        assert_eq!(undeclared_field("spec.replicas: Invalid value"), None);
    }

    #[test]
    fn cli_parses() {
        Cli::try_parse_from(["fuheng", "apply", "-f", "a.yaml", "--wait"]).unwrap();
        Cli::try_parse_from(["fh", "get", "fa", "-t", "acme", "-p", "demo", "-e", "prod"]).unwrap();
        assert!(Cli::try_parse_from(["fuheng", "get", "fa", "-t", "acme", "-n", "x"]).is_err(), "-n 与 -t 互斥");
    }
}
