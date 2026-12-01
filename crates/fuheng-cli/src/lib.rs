// Copyright 2026 成都商盟互动科技有限公司
// SPDX-License-Identifier: Apache-2.0

//! 符衡命令行。连接当前 kubeconfig 指向的集群（与 kubectl 相同的查找顺序）。

mod describe;
mod install;

use std::{collections::BTreeMap, io::Read, path::PathBuf, process::ExitCode, time::Duration};

use anyhow::{Context, Result, anyhow, bail};
use clap::{Args, Parser, Subcommand};
use fuheng_api::{
    AppPhase, AppStatus, CLI_MANAGER, GROUP, KindInfo, VERSION, kinds,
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
        /// 提交后等待 App 就绪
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
    /// 把契约 CRD 和内核安装到当前集群
    Install {
        /// 内核镜像
        #[arg(long, default_value = install::DEFAULT_IMAGE)]
        image: String,
        /// 只安装 CRD，不部署内核（内核在集群外运行时使用）
        #[arg(long)]
        crds_only: bool,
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
            print_table(kind, &items);
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Status { kind, name, files, scope, wait, timeout } => {
            let client = client().await?;
            let refs = resolve_refs(kind, name, &files, &scope)?;
            if wait {
                let targets: Vec<(&'static KindInfo, String, String)> = refs;
                return wait_refs(&client, &targets, timeout).await;
            }
            for (k, ns, n) in &refs {
                let api: Api<DynamicObject> = Api::namespaced_with(client.clone(), ns, &api_resource(k));
                let obj = api.get(n).await.with_context(|| format!("找不到 {} {n}（命名空间 {ns}）", k.kind))?;
                print_status(k, &obj);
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
        Cmd::Install { image, crds_only } => {
            let client = client().await?;
            install::install(&client, &image, crds_only).await?;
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

fn app_status(obj: &DynamicObject) -> Option<AppStatus> {
    obj.data.get("status").and_then(|s| serde_json::from_value(s.clone()).ok())
}

fn print_table(kind: &KindInfo, items: &[DynamicObject]) {
    if items.is_empty() {
        println!("没有 {} 对象", kind.kind);
        return;
    }
    let rows: Vec<[String; 5]> = items
        .iter()
        .map(|o| {
            let st = app_status(o);
            [
                o.metadata.namespace.clone().unwrap_or_default(),
                o.metadata.name.clone().unwrap_or_default(),
                st.as_ref().map(|s| s.phase.to_string()).unwrap_or_else(|| "-".into()),
                st.as_ref().map(|s| format!("{}/{}", s.ready_replicas, s.desired_replicas)).unwrap_or_else(|| "-".into()),
                st.and_then(|s| s.message).unwrap_or_default(),
            ]
        })
        .collect();
    let head = ["命名空间", "名称", "阶段", "就绪", "说明"];
    let width = |i: usize| rows.iter().map(|r| display_width(&r[i])).chain([display_width(head[i])]).max().unwrap_or(0);
    let w: Vec<usize> = (0..4).map(width).collect();
    let line = |cols: [&str; 5]| {
        let mut s = String::new();
        for (i, c) in cols.iter().enumerate() {
            s.push_str(c);
            if i < 4 {
                s.push_str(&" ".repeat(w[i] - display_width(c) + 2));
            }
        }
        println!("{}", s.trim_end());
    };
    line(head);
    for r in &rows {
        line([&r[0], &r[1], &r[2], &r[3], &r[4]]);
    }
}

/// 终端显示宽度：中日韩字符占两格
fn display_width(s: &str) -> usize {
    s.chars().map(|c| if (c as u32) >= 0x1100 { 2 } else { 1 }).sum()
}

fn print_status(kind: &KindInfo, obj: &DynamicObject) {
    let ns = obj.metadata.namespace.clone().unwrap_or_default();
    let name = obj.metadata.name.clone().unwrap_or_default();
    println!("{} {name}（命名空间 {ns}）", kind.kind);
    match app_status(obj) {
        None => println!("  尚无状态：内核还没有处理它，或内核尚未支持此类对象"),
        Some(st) => {
            println!("  阶段：{}", st.phase);
            println!("  就绪：{}/{}", st.ready_replicas, st.desired_replicas);
            if let Some(m) = &st.message {
                println!("  说明：{m}");
            }
            for e in &st.endpoints {
                println!("  访问地址：{e}");
            }
            let generation = obj.metadata.generation;
            if st.observed_generation.is_some() && st.observed_generation != generation {
                println!("  注意：内核尚未处理最新一次提交");
            }
        }
    }
}

async fn wait_all(client: &Client, targets: &[Target], timeout: u64) -> Result<ExitCode> {
    let refs: Vec<_> = targets.iter().filter(|t| t.kind.kind == "App").map(|t| (t.kind, t.namespace.clone(), t.name.clone())).collect();
    if refs.is_empty() {
        println!("没有需要等待的 App");
        return Ok(ExitCode::SUCCESS);
    }
    wait_refs(client, &refs, timeout).await
}

/// 等待 App 进入 Running 或终止阶段，阶段变化时打印
async fn wait_refs(client: &Client, refs: &[(&'static KindInfo, String, String)], timeout: u64) -> Result<ExitCode> {
    let start = std::time::Instant::now();
    let mut last: BTreeMap<String, String> = BTreeMap::new();
    let mut ok = true;
    for (k, ns, n) in refs {
        if k.kind != "App" {
            println!("{} {n}：内核尚未协调此类对象，跳过等待", k.kind);
            continue;
        }
        let api: Api<DynamicObject> = Api::namespaced_with(client.clone(), ns, &api_resource(k));
        let key = format!("{ns}/{n}");
        loop {
            let obj = api.get(n).await.with_context(|| format!("找不到 App {n}（命名空间 {ns}）"))?;
            let fresh = app_status(&obj).filter(|s| s.observed_generation.is_some() && s.observed_generation == obj.metadata.generation);
            let line = match &fresh {
                Some(s) => format!(
                    "{} {}/{}{}",
                    s.phase,
                    s.ready_replicas,
                    s.desired_replicas,
                    s.message.as_ref().map(|m| format!(" {m}")).unwrap_or_default()
                ),
                None => "等待内核处理".into(),
            };
            if last.get(&key) != Some(&line) {
                println!("[{:>5.1}s] App {n}：{line}", start.elapsed().as_secs_f32());
                last.insert(key.clone(), line);
            }
            match fresh.map(|s| s.phase) {
                Some(AppPhase::Running) => {
                    if let Some(s) = app_status(&obj) {
                        for e in s.endpoints {
                            println!("        访问地址：{e}");
                        }
                    }
                    break;
                }
                Some(p) if p.is_terminal() => {
                    ok = false;
                    break;
                }
                _ => {}
            }
            if start.elapsed() > Duration::from_secs(timeout) {
                println!("等待超时（{timeout} 秒）：App {n}");
                ok = false;
                break;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }
    Ok(if ok { ExitCode::SUCCESS } else { ExitCode::FAILURE })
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
    fn cjk_width() {
        assert_eq!(display_width("阶段"), 4);
        assert_eq!(display_width("Running"), 7);
    }

    #[test]
    fn cli_parses() {
        Cli::try_parse_from(["fuheng", "apply", "-f", "a.yaml", "--wait"]).unwrap();
        Cli::try_parse_from(["fh", "get", "fa", "-t", "acme", "-p", "demo", "-e", "prod"]).unwrap();
        assert!(Cli::try_parse_from(["fuheng", "get", "fa", "-t", "acme", "-n", "x"]).is_err(), "-n 与 -t 互斥");
    }
}
