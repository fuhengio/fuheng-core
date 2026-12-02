// Copyright 2026 成都商盟互动科技有限公司
// SPDX-License-Identifier: Apache-2.0

//! 按租户公平分配网关（H5）。
//!
//! 网关的瓶颈是 CPU（TLS 加解密、转发），并发数卡不住。这里按"速率"自适应分配：
//! - 每 250 毫秒统计一次：各租户的请求速率，以及各租户转发到后端的耗时（每个租户各有基线）。
//! - 站在用量不超过平均份额的租户（"安静的"）一边判断：它们之中有谁的耗时明显高于自己的基线，
//!   就说明机器已经吃紧、而且伤到了别人，这时速率超过平均份额的租户被限速，每次降到当前速率的七成；
//!   不吃紧时逐步放开，直到取消限速。被压的租户自己变慢不算：那是它自己的事。
//! - 被限速租户的请求在网关排队，平滑放行；等太久返回 503。排队时这条连接上不再读新的请求，
//!   被压的租户的 TLS 开销随之下降。
//! - 只有一个租户在用时不限速：没有别人需要保护。
//! - 每个租户都有保底速率（默认每秒 50 次）：不超过保底的租户从不被限速，限速也不会低于保底。
//! - 只看本周期有请求的租户：停下来的租户耗时清空，不参与份额和吃紧的判断
//!   （否则刚停压的租户残留的高耗时会被当成"安静租户变慢"，误把真正安静的租户限速，2026-12-02 云上测量时发现）

use std::{
    collections::HashMap,
    sync::Mutex,
    time::{Duration, Instant},
};

#[derive(Clone, Debug)]
pub struct Config {
    /// 统计与调整的周期
    pub tick: Duration,
    /// 平均耗时超过基线的倍数，且超出的绝对值超过 min_excess，算作吃紧
    pub factor: f64,
    pub min_excess: Duration,
    /// 被限速的请求最多排队多久
    pub max_wait: Duration,
    /// 每个租户的保底速率（次/秒）：不超过它的租户不被限速，限速也不低于它
    pub min_rate: f64,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            tick: Duration::from_millis(250),
            factor: 1.5,
            min_excess: Duration::from_millis(2),
            max_wait: Duration::from_secs(2),
            min_rate: 50.0,
        }
    }
}

impl Config {
    pub fn from_env() -> Config {
        let num = |k: &str| std::env::var(k).ok().and_then(|v| v.parse::<f64>().ok());
        let d = Config::default();
        Config {
            factor: num("FAIR_LATENCY_FACTOR").unwrap_or(d.factor),
            max_wait: num("FAIR_MAX_WAIT_MS").map(|v| Duration::from_millis(v as u64)).unwrap_or(d.max_wait),
            min_rate: num("FAIR_MIN_RATE").unwrap_or(d.min_rate),
            ..d
        }
    }
}

#[derive(Default, Debug)]
struct Tenant {
    /// 本周期放行的请求数、到达的请求数（含排队、被拒的）
    count: u64,
    arrived: u64,
    /// 最近的放行速率与需求速率（次/秒，平滑过）
    rate: f64,
    demand: f64,
    /// 限速（次/秒）；None 表示不限
    limit: Option<f64>,
    tokens: f64,
    refilled: Option<Instant>,
    /// 本周期转发耗时之和与次数；平滑后的耗时与基线（秒）
    lat_sum: f64,
    lat_n: u64,
    lat: Option<f64>,
    /// 基线：遇到更低的立即跟上，平时缓慢上浮，适应后端本身变慢
    baseline: Option<f64>,
}

#[derive(Debug)]
struct State {
    tenants: HashMap<String, Tenant>,
    last_tick: Instant,
}

pub struct Fairness {
    cfg: Config,
    st: Mutex<State>,
}

/// 一次调整的结果，便于记日志和测试
#[derive(Debug, Default, PartialEq)]
pub struct Tick {
    pub saturated: bool,
    pub limited: Vec<(String, f64)>,
}

impl Fairness {
    pub fn new(cfg: Config) -> Fairness {
        Fairness { cfg, st: Mutex::new(State { tenants: HashMap::new(), last_tick: Instant::now() }) }
    }

    pub fn config(&self) -> &Config {
        &self.cfg
    }

    /// 尝试放行一个请求：Ok(()) 放行；Err(等待时长) 需要等这么久再试。
    /// first 表示这个请求第一次尝试（用于统计需求）
    pub fn try_admit(&self, tenant: &str, now: Instant, first: bool) -> Result<(), Duration> {
        let mut st = self.st.lock().expect("公平分配状态");
        let t = st.tenants.entry(tenant.to_string()).or_default();
        if first {
            t.arrived += 1;
        }
        if let Some(limit) = t.limit {
            let last = t.refilled.unwrap_or(now);
            // 令牌最多攒 0.1 秒的量，避免放开时突发
            t.tokens = (t.tokens + now.saturating_duration_since(last).as_secs_f64() * limit).min((limit * 0.1).max(1.0));
            t.refilled = Some(now);
            if t.tokens < 1.0 {
                return Err(Duration::from_secs_f64((1.0 - t.tokens) / limit));
            }
            t.tokens -= 1.0;
        }
        t.count += 1;
        Ok(())
    }

    /// 放行；被限速时排队等，超过 max_wait 返回 false
    pub async fn admit(&self, tenant: &str) -> bool {
        let deadline = Instant::now() + self.cfg.max_wait;
        let mut first = true;
        loop {
            let now = Instant::now();
            match self.try_admit(tenant, now, first) {
                Ok(()) => return true,
                Err(wait) if now + wait <= deadline => tokio::time::sleep(wait).await,
                Err(_) => return false,
            }
            first = false;
        }
    }

    /// 记一次转发耗时（不含排队）
    pub fn record(&self, tenant: &str, latency: Duration) {
        let mut st = self.st.lock().expect("公平分配状态");
        let t = st.tenants.entry(tenant.to_string()).or_default();
        t.lat_sum += latency.as_secs_f64();
        t.lat_n += 1;
    }

    /// 周期性调整
    pub fn tick(&self, now: Instant) -> Tick {
        let mut st = self.st.lock().expect("公平分配状态");
        let secs = now.saturating_duration_since(st.last_tick).as_secs_f64().max(1e-3);
        st.last_tick = now;
        for t in st.tenants.values_mut() {
            let (r, d) = (t.count as f64 / secs, t.arrived as f64 / secs);
            t.rate = if t.rate == 0.0 { r } else { t.rate * 0.5 + r * 0.5 };
            t.demand = if t.demand == 0.0 { d } else { t.demand * 0.5 + d * 0.5 };
            t.count = 0;
            t.arrived = 0;
            if t.lat_n > 0 {
                let avg = t.lat_sum / t.lat_n as f64;
                let lat = t.lat.map_or(avg, |l| l * 0.5 + avg * 0.5);
                t.lat = Some(lat);
                t.baseline = Some(match t.baseline {
                    Some(b) if lat >= b => b + (lat - b) * 0.002,
                    _ => lat,
                });
            } else {
                // 本周期没有请求：耗时清空，不拿旧值判断
                t.lat = None;
            }
            t.lat_sum = 0.0;
            t.lat_n = 0;
        }
        // 长时间没有请求的租户不再统计
        st.tenants.retain(|_, t| t.demand > 0.01 || t.limit.is_some());
        // 只看本周期有请求的租户
        let active: Vec<f64> = st.tenants.values().filter(|t| t.lat.is_some()).map(|t| t.rate).filter(|r| *r > 0.5).collect();
        let fair = active.iter().sum::<f64>() / active.len().max(1) as f64;
        // 站在安静的租户一边判断吃紧：它们之中有谁明显比自己的基线慢
        let (factor, excess) = (self.cfg.factor, self.cfg.min_excess.as_secs_f64());
        let saturated = st.tenants.values().any(|t| {
            t.rate > 0.5 && t.rate <= fair * 1.2 && matches!((t.lat, t.baseline), (Some(l), Some(b)) if l > b * factor && l - b > excess)
        });
        let mut out = Tick { saturated, limited: vec![] };
        let min_rate = self.cfg.min_rate;
        for (name, t) in st.tenants.iter_mut() {
            if saturated && active.len() >= 2 && t.rate > fair * 1.2 && t.rate > min_rate {
                // 吃紧：超出平均份额的租户降到当前速率的七成
                let cur = t.limit.unwrap_or(t.rate).min(t.rate.max(min_rate));
                t.limit = Some((cur * 0.7).max(min_rate));
            } else if !saturated && let Some(l) = t.limit {
                // 不吃紧：逐步放开；放到超过实际需求时取消限速
                let next = l * 1.1 + 1.0;
                t.limit = if next > t.demand * 1.2 + 5.0 { None } else { Some(next) };
            }
            if let Some(l) = t.limit {
                out.limited.push((name.clone(), l));
            }
        }
        out.limited.sort_by(|a, b| a.0.cmp(&b.0));
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 模拟一个周期：各租户按给定速率请求（被限速时只放行能放行的），后端耗时为 lat（毫秒，所有租户相同）
    fn run(f: &Fairness, now: &mut Instant, rates: &[(&str, f64)], lat_ms: f64) -> Tick {
        let lats: Vec<(&str, f64, f64)> = rates.iter().map(|(n, r)| (*n, *r, lat_ms)).collect();
        run_each(f, now, &lats)
    }

    /// 同上，但每个租户的后端耗时各不相同：(租户, 速率, 耗时毫秒)
    fn run_each(f: &Fairness, now: &mut Instant, rates: &[(&str, f64, f64)]) -> Tick {
        let step = f.config().tick;
        for (name, rate, lat_ms) in rates {
            let n = (rate * step.as_secs_f64()).round() as u64;
            for i in 0..n {
                let at = *now + step.mul_f64(i as f64 / n.max(1) as f64);
                if f.try_admit(name, at, true).is_ok() {
                    f.record(name, Duration::from_secs_f64(lat_ms / 1000.0));
                }
            }
        }
        *now += step;
        f.tick(*now)
    }

    #[test]
    fn noisy_tenant_is_throttled_only_when_saturated() {
        let f = Fairness::new(Config::default());
        let mut now = Instant::now();
        // 平时：后端 3 毫秒，两个租户都不限
        for _ in 0..8 {
            let t = run(&f, &mut now, &[("quiet", 10.0), ("noisy", 400.0)], 3.0);
            assert!(!t.saturated && t.limited.is_empty(), "{t:?}");
        }
        // 吃紧：耗时升到 15 毫秒，嘈杂租户被限速，安静租户不受影响
        let t = run(&f, &mut now, &[("quiet", 10.0), ("noisy", 400.0)], 15.0);
        assert!(t.saturated);
        assert_eq!(t.limited.len(), 1);
        assert_eq!(t.limited[0].0, "noisy");
        let first = t.limited[0].1;
        let t = run(&f, &mut now, &[("quiet", 10.0), ("noisy", 400.0)], 15.0);
        assert!(t.limited[0].1 < first, "持续吃紧时继续收紧");
        // 恢复：耗时回到 3 毫秒，逐步放开，最终取消
        let mut freed = false;
        for _ in 0..80 {
            if run(&f, &mut now, &[("quiet", 10.0), ("noisy", 400.0)], 3.0).limited.is_empty() {
                freed = true;
                break;
            }
        }
        assert!(freed, "不吃紧时最终取消限速");
    }

    #[test]
    fn single_tenant_is_never_throttled() {
        let f = Fairness::new(Config::default());
        let mut now = Instant::now();
        for _ in 0..4 {
            run(&f, &mut now, &[("only", 400.0)], 3.0);
        }
        let t = run(&f, &mut now, &[("only", 400.0)], 30.0);
        assert!(t.saturated && t.limited.is_empty());
    }

    #[test]
    fn limit_converges_to_fair_share_and_wait_is_bounded() {
        let f = Fairness::new(Config::default());
        let mut now = Instant::now();
        for _ in 0..4 {
            run(&f, &mut now, &[("a", 10.0), ("b", 400.0)], 3.0);
        }
        for _ in 0..30 {
            run(&f, &mut now, &[("a", 10.0), ("b", 400.0)], 30.0);
        }
        let st = f.st.lock().unwrap();
        let l = st.tenants["b"].limit.unwrap();
        // 持续吃紧时一路收紧，停在保底速率（每秒 50 次）上，不再往下
        assert!((50.0..=55.0).contains(&l), "限速应停在保底速率：{l}");
        drop(st);
        // 令牌用完后，下一次要等约 1/限速 秒
        let at = now + Duration::from_secs(1);
        while f.try_admit("b", at, false).is_ok() {}
        let wait = f.try_admit("b", at, false).unwrap_err();
        assert!(wait <= Duration::from_millis(250), "{wait:?}");
    }

    #[test]
    fn heavy_tenant_slowing_itself_down_is_not_saturation() {
        let f = Fairness::new(Config::default());
        let mut now = Instant::now();
        for _ in 0..8 {
            run_each(&f, &mut now, &[("quiet", 10.0, 3.0), ("noisy", 400.0, 3.0)]);
        }
        // 只有嘈杂租户自己的后端变慢，安静租户不受影响：不限速
        for _ in 0..4 {
            let t = run_each(&f, &mut now, &[("quiet", 10.0, 3.0), ("noisy", 400.0, 40.0)]);
            assert!(!t.saturated && t.limited.is_empty(), "{t:?}");
        }
        // 安静租户变慢：限速超出份额的嘈杂租户
        let t = run_each(&f, &mut now, &[("quiet", 10.0, 12.0), ("noisy", 400.0, 40.0)]);
        assert!(t.saturated);
        assert_eq!(t.limited.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>(), ["noisy"]);
    }

    #[test]
    fn quiet_tenant_is_not_throttled_after_noisy_one_stops() {
        let f = Fairness::new(Config::default());
        let mut now = Instant::now();
        for _ in 0..8 {
            run_each(&f, &mut now, &[("quiet", 10.0, 3.0), ("noisy", 400.0, 3.0)]);
        }
        // 压力：两边都变慢，嘈杂租户被限速
        for _ in 0..8 {
            run_each(&f, &mut now, &[("quiet", 10.0, 12.0), ("noisy", 400.0, 40.0)]);
        }
        // 嘈杂租户停下：安静租户在任何时候都不能被限速
        for i in 0..40 {
            let lat = if i < 4 { 12.0 } else { 3.0 };
            let t = run_each(&f, &mut now, &[("quiet", 10.0, lat)]);
            assert!(t.limited.iter().all(|(n, _)| n != "quiet"), "第 {i} 个周期误限了安静租户：{t:?}");
        }
    }

    #[test]
    fn tenants_under_the_floor_are_never_throttled() {
        let f = Fairness::new(Config::default());
        let mut now = Instant::now();
        for _ in 0..8 {
            run_each(&f, &mut now, &[("a", 10.0, 3.0), ("b", 40.0, 3.0)]);
        }
        for _ in 0..8 {
            let t = run_each(&f, &mut now, &[("a", 10.0, 12.0), ("b", 40.0, 12.0)]);
            assert!(t.limited.is_empty(), "保底以内不限速：{t:?}");
        }
    }
}
