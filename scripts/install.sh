#!/usr/bin/env bash
# Copyright 2026 成都商盟互动科技有限公司
# SPDX-License-Identifier: Apache-2.0
#
# 符衡单机一条命令安装（微型档 2 核 4GB 起，Ubuntu 22.04 / 24.04 / 26.04）。
#
#   sudo bash install.sh --bundle fuheng-<版本>-linux-amd64.tar.gz [--base-domain apps.example.com]
#                        [--acme letsencrypt --acme-email ops@your-company.example]
#
# --acme 给了之后，公网域名（基础域名下的子域名和自有域名）的证书自动向 Let's Encrypt 申请
# （HTTP-01 验证，域名要先解析到本机、80 端口能从公网访问）；内网域名仍由平台根证书签发。
# 可写 letsencrypt、letsencrypt-staging（测试用，证书不受浏览器信任）、ACME 目录地址，或 off 关闭。
#
# 做的事：检查系统 → 装 k3s（不装自带的 Traefik，80、443 留给符衡的入口网关）→ 导入符衡镜像 →
# 装命令行 → 部署内核、参考能力包、入口网关 → 预拉数据库与缓存镜像 → 打印用时和下一步。
# 可重复执行：已装好的部分会跳过或原地更新。
#
# 环境变量：
#   K3S_VERSION        k3s 版本，默认与开发、CI 一致
#   INSTALL_K3S_MIRROR 设为 cn 时从国内镜像站下载 k3s
#   SKIP_PREPULL=1     不预拉数据库与缓存镜像（离线环境自行导入）
#   FUHENG_ALLOW_CGROUP_V1=1  允许在 cgroup v1 上运行（只用于开发环境，如 WSL）
set -euo pipefail

K3S_VERSION="${K3S_VERSION:-v1.37.2+k3s1}"
BUNDLE=""
BASE_DOMAIN="fuheng.local"
ACME_ARGS=()
START=$(date +%s)

say()  { echo "[$(( $(date +%s) - START ))s] $*"; }
die()  { echo "安装失败：$*" >&2; exit 1; }

while [ $# -gt 0 ]; do
  case "$1" in
    --bundle) BUNDLE="$2"; shift 2 ;;
    --base-domain) BASE_DOMAIN="$2"; shift 2 ;;
    --acme) ACME_ARGS+=(--acme-directory "$2"); shift 2 ;;
    --acme-email) ACME_ARGS+=(--acme-email "$2"); shift 2 ;;
    -h|--help) sed -n '3,22p' "$0"; exit 0 ;;
    *) die "不认识的参数 $1（用 --help 查看用法）" ;;
  esac
done

# ---------- 1. 检查系统 ----------
[ "$(id -u)" = 0 ] || die "需要 root 权限：请用 sudo 运行"
[ "$(uname -s)" = Linux ] || die "只支持 Linux"
case "$(uname -m)" in x86_64|amd64) ;; *) die "当前只提供 x86_64 的安装包" ;; esac
. /etc/os-release 2>/dev/null || true
case "${ID:-}" in
  ubuntu|debian) ;;
  *) echo "提示：未在 ${PRETTY_NAME:-该系统} 上验证过，继续安装" ;;
esac
CPUS=$(nproc)
MEM_MB=$(awk '/MemTotal/ {printf "%d", $2/1024}' /proc/meminfo)
say "系统：${PRETTY_NAME:-Linux}，${CPUS} 核，内存 ${MEM_MB} MB"
# 云主机报告的可用内存约为标称的 88%：4GB 约 3.6GB，8GB 约 7.2GB
if [ "$CPUS" -lt 2 ] || [ "$MEM_MB" -lt 3400 ]; then
  die "至少需要 2 核、4GB 内存（微型档），当前 ${CPUS} 核、${MEM_MB} MB"
fi
TIER=微型; [ "$CPUS" -ge 4 ] && [ "$MEM_MB" -ge 7000 ] && TIER=小型
say "规格档位：$TIER"
for p in 80 443; do
  if ss -ltnH "sport = :$p" 2>/dev/null | grep -q . && ! pgrep -x fuheng-gateway >/dev/null; then
    die "端口 $p 已被占用（入口网关需要 80 和 443），请先停掉占用它的程序"
  fi
done

[ -n "$BUNDLE" ] || die "请用 --bundle 指定安装包（fuheng-<版本>-linux-amd64.tar.gz）"
[ -f "$BUNDLE" ] || die "找不到安装包 $BUNDLE"
WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT
tar -xzf "$BUNDLE" -C "$WORK"
[ -x "$WORK/fuheng" ] || die "安装包里没有 fuheng 命令行"
say "安装包：$(cat "$WORK/VERSION" 2>/dev/null || echo 未知版本)"

# ---------- 2. 安装 k3s ----------
# cgroup v1 已被上游废弃，k3s 的 kubelet 默认拒绝运行（M0 S1）：先检查，给出切换方法
if [ "$(stat -fc %T /sys/fs/cgroup 2>/dev/null)" != cgroup2fs ]; then
  if [ "${FUHENG_ALLOW_CGROUP_V1:-}" = 1 ]; then
    echo "提示：系统使用 cgroup v1，按 FUHENG_ALLOW_CGROUP_V1=1 继续（只用于开发环境）"
  else
    die "系统使用 cgroup v1，不受支持。请切换到 cgroup v2：在内核启动参数里加 systemd.unified_cgroup_hierarchy=1 后重启（Ubuntu 22.04 起默认就是 v2）"
  fi
fi
# 符衡的 k3s 设置写在单独的配置片段里，不改动已有的 /etc/rancher/k3s/config.yaml。
# 管理员 kubeconfig 只给 root 读：AI 助手以单独的系统用户运行，读到它就能以人的身份批准计划
# 给系统和平台（k3s 自身）预留资源：业务压满时 k3s、sshd 等不被挤占（H5），按档位取值
if [ "$TIER" = 微型 ]; then SYS_RES="cpu=100m,memory=256Mi"; KUBE_RES="cpu=200m,memory=512Mi"
else SYS_RES="cpu=200m,memory=512Mi"; KUBE_RES="cpu=400m,memory=1Gi"; fi
mkdir -p /etc/rancher/k3s/config.yaml.d
DROPIN=/etc/rancher/k3s/config.yaml.d/50-fuheng.yaml
CONF=$(cat <<YAML
# 由符衡安装脚本生成（档位：$TIER）。不要手工修改，重新运行安装脚本会覆盖
write-kubeconfig-mode: "600"
disable+: [traefik]
kubelet-arg+:
  - "system-reserved=$SYS_RES"
  - "kube-reserved=$KUBE_RES"
  - "eviction-hard=memory.available<100Mi,nodefs.available<5%"
YAML
)
if [ "${FUHENG_ALLOW_CGROUP_V1:-}" = 1 ]; then CONF="$CONF
  - \"fail-cgroupv1=false\""; fi
CONF_CHANGED=0
if [ "$(cat "$DROPIN" 2>/dev/null)" != "$CONF" ]; then
  echo "$CONF" > "$DROPIN"; CONF_CHANGED=1
fi
say "节点预留：系统 $SYS_RES，平台 $KUBE_RES（$DROPIN）"
if command -v k3s >/dev/null && k3s --version | grep -q "${K3S_VERSION%%+*}"; then
  say "k3s ${K3S_VERSION} 已安装"
  if [ "$CONF_CHANGED" = 1 ]; then systemctl restart k3s; say "k3s 配置有变化，已重启"; fi
else
  say "安装 k3s ${K3S_VERSION}"
  URL=https://get.k3s.io
  [ "${INSTALL_K3S_MIRROR:-}" = cn ] && URL=https://rancher-mirror.rancher.cn/k3s/k3s-install.sh
  # 先下载到文件、确认完整再执行：网络不稳时直接管道给 sh 会执行半截脚本（云上测量时遇到过）
  for attempt in 1 2 3; do
    if curl -sfL --retry 3 --max-time 120 "$URL" -o "$WORK/k3s-install.sh" && sh -n "$WORK/k3s-install.sh" 2>/dev/null        && [ "$(grep -v '^[[:space:]]*$' "$WORK/k3s-install.sh" | tail -1)" = "}" ]; then
      break
    fi
    [ "$attempt" = 3 ] && die "下载 k3s 安装脚本失败（$URL），请检查网络；国内可设 INSTALL_K3S_MIRROR=cn"
    say "k3s 安装脚本下载不完整，第 $attempt 次重试"; sleep 5
  done
  INSTALL_K3S_VERSION="$K3S_VERSION" sh "$WORK/k3s-install.sh" >/dev/null || die "k3s 安装失败：journalctl -u k3s 查看原因"
fi
export KUBECONFIG=/etc/rancher/k3s/k3s.yaml
# 旧版本安装时写成了 644；k3s 只在启动时按配置改权限，这里直接收紧
chmod 600 "$KUBECONFIG" 2>/dev/null || true
# 节点注册之前 kubectl wait 会因"找不到资源"立即失败，先等节点出现
for _ in $(seq 1 90); do k3s kubectl get node -o name 2>/dev/null | grep -q node && break; sleep 2; done
k3s kubectl wait --for=condition=Ready node --all --timeout=180s >/dev/null || die "k3s 节点没有就绪：journalctl -u k3s 查看原因"
say "k3s 就绪"

# ---------- 3. 导入镜像、装命令行 ----------
for img in "$WORK"/images/*.tar; do
  k3s ctr -n k8s.io images import "$img" >/dev/null 2>&1 || die "导入镜像 $(basename "$img") 失败"
done
say "已导入 $(ls "$WORK"/images/*.tar | wc -l) 个镜像"
install -m 0755 "$WORK/fuheng" /usr/local/bin/fuheng
ln -sf /usr/local/bin/fuheng /usr/local/bin/fh
say "命令行：/usr/local/bin/fuheng（简写 fh）"

# ---------- 4. 部署符衡 ----------
fuheng install --base-domain "$BASE_DOMAIN" "${ACME_ARGS[@]}" >"$WORK/install.log" 2>&1 || { cat "$WORK/install.log"; die "部署失败"; }
say "内核、参考能力包、入口网关已部署（基础域名 $BASE_DOMAIN）"

# ---------- 5. 预拉数据库与缓存镜像，第一次建库时不用等下载 ----------
if [ "${SKIP_PREPULL:-}" != 1 ]; then
  for img in $(k3s kubectl -n fuheng-system get deploy pg-hosted kv-hosted kv-garnet --ignore-not-found -o jsonpath='{range .items[*]}{.spec.template.spec.containers[0].env[?(@.name=="PG_IMAGE")].value}{.spec.template.spec.containers[0].env[?(@.name=="KV_IMAGE")].value} {end}'); do
    k3s ctr -n k8s.io images pull "$img" >/dev/null 2>&1 && say "已预拉 $img" || say "预拉 $img 失败（第一次建库时再下载）"
  done
fi

ELAPSED=$(( $(date +%s) - START ))
echo
echo "符衡安装完成，用时 $((ELAPSED / 60)) 分 $((ELAPSED % 60)) 秒。"
echo
echo "下一步（以 root 运行，或用 sudo；管理员 kubeconfig 只有 root 能读）："
echo "  1. 给 AI 助手签发身份：  fuheng agent create harness -t <租户> -o harness.kubeconfig"
echo "  2. 接入 Claude Code：    claude mcp add fuheng -- fuheng mcp --kubeconfig harness.kubeconfig"
echo "  3. 打开审批页：          fuheng console   （用浏览器打开终端里显示的一次性登录链接）"
echo "     注意：AI 助手要以单独的系统用户运行，读不到管理员的 kubeconfig 和运行审批页的终端"
if [ ${#ACME_ARGS[@]} -gt 0 ]; then
  echo "  4. 公网域名的证书自动向证书机构申请，域名解析到本机即可用 https://<应用>.<租户>.$BASE_DOMAIN 访问"
  echo "     内网域名的证书仍由平台根证书签发：fuheng ca > fuheng-ca.pem"
else
  echo "  4. 浏览器信任平台根证书：fuheng ca > fuheng-ca.pem，导入后可直接访问 https://<应用>.<租户>.$BASE_DOMAIN"
fi
