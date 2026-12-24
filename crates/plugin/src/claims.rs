//! 声明式网址认领索引（`ClaimIndex`）：多插件汇总、重合主机计算、`site_plugin` 不变量检查与匹配。

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::future::Future;

use url::Url;

use crate::manifest::{ClaimRule, HostPattern, ManifestError, Refuse};
use crate::protocol::ClaimAnswer;

/// 参与认领索引汇总的一个已启用插件。
#[derive(Debug, Clone)]
pub struct PluginClaims {
    pub id: String,
    pub rules: Vec<ClaimRule>,
}

/// 两个已启用插件在主机模式上的重合项。
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct HostOverlap {
    pub pattern: HostPattern,
    /// 覆盖该模式的所有已启用插件编号（按传入顺序排列）。
    pub plugins: Vec<String>,
}

/// `site_plugin` 不变量不成立：存在多个已启用插件按主机认领同一主机范围，而 `site_plugin` 未指向其中之一。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("主机 {host} 同时被插件 {} 认领，但未指定使用哪个插件", plugins.join("、"))]
pub struct InvariantViolation {
    pub host: String,
    pub plugins: Vec<String>,
}

/// 查询认领时的错误。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LookupError<E> {
    #[error(transparent)]
    Invariant(#[from] InvariantViolation),
    #[error("{0}")]
    Ask(E),
}

/// 网址在认领索引中的归属结论。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClaimDecision {
    /// 命中标有 `refuse: "drm"` 的规则：该网址受 DRM 保护，不可下载。
    Drm { plugin: String },
    /// 由指定编号的插件认领。
    Plugin(String),
    /// 没有任何插件认领。
    Nobody,
}

/// 统一粘贴解析（`⌘K`）对单个候选插件的静态扫描条目。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaimCandidateMatch {
    pub plugin_id: String,
    /// 该候选命中的是 `ask: true` 规则，需调用插件 `claim` 异步确认。
    pub needs_ask: bool,
}

/// 统一粘贴解析（`⌘K`）分层静态扫描结果（严格保持主机级规则优先于 `any_host` 规则）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PasteClaimScan {
    pub host_matches: Vec<ClaimCandidateMatch>,
    pub host_drm_plugin: Option<String>,
    pub any_host_matches: Vec<ClaimCandidateMatch>,
    pub any_host_drm_plugin: Option<String>,
}

/// 单插件规则匹配明细（供一致性校验工具定位具体命中的规则下标）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuleTrace {
    pub decision: ClaimDecision,
    /// 命中的规则在插件 `rules` 中的下标；经 `ask` 向进程确认或未命中时记录触发该结论的规则下标。
    pub rule_index: Option<usize>,
    /// 本次匹配是否向插件进程发起了 `claim` 询问。
    pub asked_process: bool,
}

struct CompiledRule {
    any_host: bool,
    hosts: Vec<HostPattern>,
    regex: Option<fancy_regex::Regex>,
    refuse: Option<Refuse>,
    ask: bool,
}

impl CompiledRule {
    fn compile(rule: &ClaimRule) -> Result<Self, ManifestError> {
        let regex =
            match &rule.pattern {
                Some(pattern) => Some(fancy_regex::Regex::new(pattern).map_err(|error| {
                    ManifestError(format!("正则 {pattern:?} 编译失败：{error}"))
                })?),
                None => None,
            };
        Ok(CompiledRule {
            any_host: rule.any_host,
            hosts: rule.hosts.clone(),
            regex,
            refuse: rule.refuse,
            ask: rule.ask,
        })
    }

    /// 正则是否匹配 `url`；`fancy-regex` 回溯超限时按不匹配处理。
    fn matches_url(&self, url: &str) -> bool {
        match &self.regex {
            None => true,
            Some(regex) => regex.is_match(url).unwrap_or(false),
        }
    }
}

struct IndexedPlugin {
    id: String,
    rules: Vec<CompiledRule>,
    /// `any_host: true` 规则在 `rules` 中的下标（按声明顺序）。
    any_host_indices: Vec<usize>,
}

/// 多插件汇总后的声明式网址认领索引。
pub struct ClaimIndex {
    plugins: Vec<IndexedPlugin>,
    /// 精确主机 -> `(plugin_idx, rule_idx)`。
    exact_hosts: HashMap<String, Vec<(usize, usize)>>,
    /// 父域名（对应 `*.domain`） -> `(plugin_idx, rule_idx)`。
    subdomain_hosts: HashMap<String, Vec<(usize, usize)>>,
    /// 主机模式字符串（如 `example.com` 或 `*.example.com`） -> 选定的插件编号。
    site_plugin: BTreeMap<String, String>,
}

/// 单插件在静态阶段对某个网址的判定（供异步 `trace_lookup` 使用）。
#[derive(Clone, Copy)]
enum StaticHit {
    Matched {
        refuse: Option<Refuse>,
        rule_index: usize,
    },
    NeedAsk {
        rule_index: usize,
    },
}

impl ClaimIndex {
    /// 编译各已启用插件的认领规则并构建汇总索引（不强制拦截 `site_plugin` 不变量，调用方可调 [`Self::check_invariants`] 静态检查，或在粘贴查询时按具体主机报错）。
    pub fn build(
        plugins: &[PluginClaims],
        site_plugin: BTreeMap<String, String>,
    ) -> Result<Self, ManifestError> {
        let mut indexed = Vec::with_capacity(plugins.len());
        let mut exact_hosts: HashMap<String, Vec<(usize, usize)>> = HashMap::new();
        let mut subdomain_hosts: HashMap<String, Vec<(usize, usize)>> = HashMap::new();

        for (p_idx, plugin) in plugins.iter().enumerate() {
            let mut compiled = Vec::with_capacity(plugin.rules.len());
            let mut any_host_indices = Vec::new();
            for (r_idx, rule) in plugin.rules.iter().enumerate() {
                let comp = CompiledRule::compile(rule)?;
                if comp.any_host {
                    any_host_indices.push(r_idx);
                } else {
                    for host in &comp.hosts {
                        let list = match host {
                            HostPattern::Exact(h) => exact_hosts.entry(h.clone()).or_default(),
                            HostPattern::Subdomains(d) => {
                                subdomain_hosts.entry(d.clone()).or_default()
                            }
                        };
                        if list.last() != Some(&(p_idx, r_idx)) {
                            list.push((p_idx, r_idx));
                        }
                    }
                }
                compiled.push(comp);
            }
            indexed.push(IndexedPlugin {
                id: plugin.id.clone(),
                rules: compiled,
                any_host_indices,
            });
        }

        let normalized_site_plugin = site_plugin
            .into_iter()
            .filter_map(|(raw_host, plugin_id)| {
                HostPattern::parse(&raw_host)
                    .ok()
                    .map(|pat| (pat.as_pattern_str(), plugin_id))
            })
            .collect();

        Ok(ClaimIndex {
            plugins: indexed,
            exact_hosts,
            subdomain_hosts,
            site_plugin: normalized_site_plugin,
        })
    }

    /// 空索引（无任何插件认领）。
    pub fn empty() -> Self {
        ClaimIndex {
            plugins: Vec::new(),
            exact_hosts: HashMap::new(),
            subdomain_hosts: HashMap::new(),
            site_plugin: BTreeMap::new(),
        }
    }

    /// 汇总中标有 `ask: true` 的规则总数。
    pub fn ask_rule_count(&self) -> usize {
        self.plugins
            .iter()
            .flat_map(|p| &p.rules)
            .filter(|r| r.ask)
            .count()
    }

    /// 计算所有被两个及以上已启用插件按主机认领的重合主机模式（不含 `any_host` 条目）。
    pub fn overlaps(&self) -> Vec<HostOverlap> {
        let per_plugin: Vec<Vec<HostPattern>> = self
            .plugins
            .iter()
            .map(|plugin| {
                let mut set = BTreeSet::new();
                for rule in &plugin.rules {
                    if !rule.any_host {
                        for host in &rule.hosts {
                            set.insert(host.clone());
                        }
                    }
                }
                set.into_iter().collect()
            })
            .collect();

        let mut patterns = BTreeSet::new();
        for i in 0..per_plugin.len() {
            for j in (i + 1)..per_plugin.len() {
                for a in &per_plugin[i] {
                    for b in &per_plugin[j] {
                        if let Some(inter) = a.intersection(b) {
                            patterns.insert(inter);
                        }
                    }
                }
            }
        }

        patterns
            .into_iter()
            .map(|pattern| {
                let covering = self.plugins_covering_pattern(&pattern);
                HostOverlap {
                    pattern,
                    plugins: covering
                        .into_iter()
                        .map(|idx| self.plugins[idx].id.clone())
                        .collect(),
                }
            })
            .collect()
    }

    /// 核对全局 `site_plugin` 不变量：所有重合主机模式及其中更具体的 `site_plugin` 记录都须指向覆盖该范围的已启用插件之一。
    pub fn check_invariants(&self) -> Result<(), InvariantViolation> {
        for overlap in self.overlaps() {
            let chosen = self.preferred_for_pattern(&overlap.pattern);
            if !chosen.is_some_and(|id| overlap.plugins.iter().any(|p| p == id)) {
                return Err(InvariantViolation {
                    host: overlap.pattern.as_pattern_str(),
                    plugins: overlap.plugins,
                });
            }
        }
        for key in self.site_plugin.keys() {
            if let Ok(pat) = HostPattern::parse(key) {
                let covering = self.plugins_covering_pattern(&pat);
                if covering.len() >= 2 {
                    let chosen = self.preferred_for_pattern(&pat);
                    if !chosen
                        .is_some_and(|id| covering.iter().any(|&idx| self.plugins[idx].id == id))
                    {
                        return Err(InvariantViolation {
                            host: pat.as_pattern_str(),
                            plugins: covering
                                .into_iter()
                                .map(|idx| self.plugins[idx].id.clone())
                                .collect(),
                        });
                    }
                }
            }
        }
        Ok(())
    }

    /// 同步快速判定 `url` 是否有插件认领且非 DRM（不启动进程，`ask: true` 的主机条目按未安装时的认领语义处理；用于桌面端剪贴板提示）。
    pub fn is_claimed_sync(&self, url: &Url) -> bool {
        matches!(self.lookup_sync(url), Ok(ClaimDecision::Plugin(_)))
    }

    /// 同步列出所有认领 `url` 的插件编号（按主机命中的排在 `any_host` 前，均按索引顺序去重），以及是否命中标有
    /// `refuse: "drm"` 的规则（不启动进程、不因 `site_plugin` 裁剪候选；供插件页按网址查找用）。
    pub fn matching_plugins_sync(&self, url: &Url) -> (Vec<String>, bool) {
        let Some(host) = http_host(url) else {
            return (Vec::new(), false);
        };
        let url_str = url.as_str();
        let mut matched: Vec<String> = Vec::new();
        let mut drm = false;
        let mut push = |id: &str| {
            if !matched.iter().any(|existing| existing == id) {
                matched.push(id.to_owned());
            }
        };

        for (p_idx, rule_indices) in self.host_candidates(&host) {
            if let Some((refuse, _)) = self.eval_host_rules_sync(p_idx, &rule_indices, url_str) {
                match refuse {
                    Some(Refuse::Drm) => drm = true,
                    None => push(&self.plugins[p_idx].id),
                }
            }
        }
        for plugin in &self.plugins {
            for &r_idx in &plugin.any_host_indices {
                let rule = &plugin.rules[r_idx];
                if rule.matches_url(url_str) {
                    match rule.refuse {
                        Some(Refuse::Drm) => drm = true,
                        None => push(&plugin.id),
                    }
                    break;
                }
            }
        }
        (matched, drm)
    }

    /// 供统一粘贴解析（`⌘K`）使用的分层候选扫描：区分主机级与 `any_host` 规则，保留 `ask: true` 标记与首个 DRM 拒绝插件编号。
    pub fn inspect_candidates_sync(&self, url: &Url) -> PasteClaimScan {
        let Some(host) = http_host(url) else {
            return PasteClaimScan::default();
        };
        let url_str = url.as_str();
        let mut scan = PasteClaimScan::default();

        for (p_idx, rule_indices) in self.host_candidates(&host) {
            let plugin_id = &self.plugins[p_idx].id;
            if let Some(hit) = self.eval_host_rules_static(p_idx, &rule_indices, url_str) {
                match hit {
                    StaticHit::Matched {
                        refuse: Some(Refuse::Drm),
                        ..
                    } => {
                        if scan.host_drm_plugin.is_none() {
                            scan.host_drm_plugin = Some(plugin_id.clone());
                        }
                    }
                    StaticHit::Matched { refuse: None, .. } => {
                        scan.host_matches.push(ClaimCandidateMatch {
                            plugin_id: plugin_id.clone(),
                            needs_ask: false,
                        });
                    }
                    StaticHit::NeedAsk { .. } => {
                        scan.host_matches.push(ClaimCandidateMatch {
                            plugin_id: plugin_id.clone(),
                            needs_ask: true,
                        });
                    }
                }
            }
        }

        for plugin in &self.plugins {
            if scan.host_matches.iter().any(|m| m.plugin_id == plugin.id)
                || scan.host_drm_plugin.as_deref() == Some(plugin.id.as_str())
            {
                continue;
            }
            for &r_idx in &plugin.any_host_indices {
                let rule = &plugin.rules[r_idx];
                if !rule.matches_url(url_str) {
                    continue;
                }
                if rule.ask {
                    scan.any_host_matches.push(ClaimCandidateMatch {
                        plugin_id: plugin.id.clone(),
                        needs_ask: true,
                    });
                } else {
                    match rule.refuse {
                        Some(Refuse::Drm) => {
                            if scan.any_host_drm_plugin.is_none() {
                                scan.any_host_drm_plugin = Some(plugin.id.clone());
                            }
                        }
                        None => {
                            scan.any_host_matches.push(ClaimCandidateMatch {
                                plugin_id: plugin.id.clone(),
                                needs_ask: false,
                            });
                        }
                    }
                }
                break;
            }
        }
        scan
    }

    /// 同步匹配（不调用插件进程；命中未带 `refuse` 的 `ask: true` 规则时按认领算）。
    pub fn lookup_sync(&self, url: &Url) -> Result<ClaimDecision, InvariantViolation> {
        Ok(self.trace_lookup_static(url)?.decision)
    }

    /// 纯静态匹配并返回命中规则下标（不调用插件进程；供 [`Self::lookup_sync`] 与 `plugin-check --static-claims` 共用）。
    pub fn trace_lookup_static(&self, url: &Url) -> Result<RuleTrace, InvariantViolation> {
        let Some(host) = http_host(url) else {
            return Ok(RuleTrace {
                decision: ClaimDecision::Nobody,
                rule_index: None,
                asked_process: false,
            });
        };
        let candidates = self.host_candidates(&host);
        let preferred = self.verify_host_invariant(&host, &candidates)?;
        let url_str = url.as_str();

        let mut matched: Vec<(usize, ClaimDecision, usize)> = Vec::new();
        for &(p_idx, ref rule_indices) in &candidates {
            if let Some((refuse, r_idx)) = self.eval_host_rules_sync(p_idx, rule_indices, url_str) {
                let plugin_id = self.plugins[p_idx].id.clone();
                matched.push((p_idx, decision_of(plugin_id, refuse), r_idx));
            }
        }

        if let Some((decision, r_idx)) = select_winner_trace(matched, preferred, &self.plugins) {
            return Ok(RuleTrace {
                decision,
                rule_index: Some(r_idx),
                asked_process: false,
            });
        }

        for (p_idx, plugin) in self.plugins.iter().enumerate() {
            for &r_idx in &plugin.any_host_indices {
                let rule = &plugin.rules[r_idx];
                if rule.matches_url(url_str) {
                    return Ok(RuleTrace {
                        decision: decision_of(self.plugins[p_idx].id.clone(), rule.refuse),
                        rule_index: Some(r_idx),
                        asked_process: false,
                    });
                }
            }
        }
        Ok(RuleTrace {
            decision: ClaimDecision::Nobody,
            rule_index: None,
            asked_process: false,
        })
    }

    /// 异步匹配：遇到 `ask: true` 的规则时通过 `ask_fn(plugin_id, url)` 询问已装插件的进程（同一网址对同一插件至多问一次）。
    pub async fn lookup<F, Fut, E>(
        &self,
        url: &Url,
        mut ask_fn: F,
    ) -> Result<ClaimDecision, LookupError<E>>
    where
        F: FnMut(&str, &Url) -> Fut,
        Fut: Future<Output = Result<ClaimAnswer, E>>,
    {
        Ok(self.trace_lookup(url, &mut ask_fn).await?.decision)
    }

    /// 同 [`Self::lookup`]，额外返回命中的规则下标与是否询问过进程（供 `plugin-check` 校验测试网址用）。
    pub async fn trace_lookup<F, Fut, E>(
        &self,
        url: &Url,
        ask_fn: &mut F,
    ) -> Result<RuleTrace, LookupError<E>>
    where
        F: FnMut(&str, &Url) -> Fut,
        Fut: Future<Output = Result<ClaimAnswer, E>>,
    {
        let Some(host) = http_host(url) else {
            return Ok(RuleTrace {
                decision: ClaimDecision::Nobody,
                rule_index: None,
                asked_process: false,
            });
        };
        let candidates = self.host_candidates(&host);
        let preferred = self.verify_host_invariant(&host, &candidates)?;
        let url_str = url.as_str();
        let mut asked_cache: HashMap<usize, ClaimAnswer> = HashMap::new();
        let mut asked_any = false;

        // 若存在重合主机的首选插件，先评估它：它命中时无需启动其他重合插件的进程询问 ask
        let mut order: Vec<usize> = (0..candidates.len()).collect();
        if let Some(pref_id) = preferred
            && let Some(pos) = candidates
                .iter()
                .position(|(p_idx, _)| self.plugins[*p_idx].id == pref_id)
        {
            order.remove(pos);
            order.insert(0, pos);
        }

        let mut matched: Vec<(usize, ClaimDecision, Option<usize>)> = Vec::new();
        for pos in order {
            let (p_idx, ref rule_indices) = candidates[pos];
            let Some(hit) = self.eval_host_rules_static(p_idx, rule_indices, url_str) else {
                continue;
            };
            let plugin_id = self.plugins[p_idx].id.clone();
            let resolved = match hit {
                StaticHit::Matched { refuse, rule_index } => {
                    Some((decision_of(plugin_id.clone(), refuse), Some(rule_index)))
                }
                StaticHit::NeedAsk { rule_index, .. } => {
                    let answer = match asked_cache.get(&p_idx).copied() {
                        Some(cached) => cached,
                        None => {
                            asked_any = true;
                            let ans = ask_fn(&plugin_id, url).await.map_err(LookupError::Ask)?;
                            asked_cache.insert(p_idx, ans);
                            ans
                        }
                    };
                    decision_from_answer(&plugin_id, answer).map(|d| (d, Some(rule_index)))
                }
            };
            if let Some((decision, r_idx)) = resolved {
                if preferred == Some(plugin_id.as_str()) {
                    return Ok(RuleTrace {
                        decision,
                        rule_index: r_idx,
                        asked_process: asked_any,
                    });
                }
                matched.push((p_idx, decision, r_idx));
            }
        }

        if !matched.is_empty() {
            matched.sort_by_key(|(p_idx, _, _)| *p_idx);
            let (_, decision, rule_index) = matched.remove(0);
            return Ok(RuleTrace {
                decision,
                rule_index,
                asked_process: asked_any,
            });
        }

        // 按主机没有任何插件认领时，按插件安装先后检查 any_host 规则
        for (p_idx, plugin) in self.plugins.iter().enumerate() {
            for &r_idx in &plugin.any_host_indices {
                let rule = &plugin.rules[r_idx];
                if !rule.matches_url(url_str) {
                    continue;
                }
                if rule.ask {
                    let answer = match asked_cache.get(&p_idx).copied() {
                        Some(cached) => cached,
                        None => {
                            asked_any = true;
                            let ans = ask_fn(&plugin.id, url).await.map_err(LookupError::Ask)?;
                            asked_cache.insert(p_idx, ans);
                            ans
                        }
                    };
                    if let Some(decision) = decision_from_answer(&plugin.id, answer) {
                        return Ok(RuleTrace {
                            decision,
                            rule_index: Some(r_idx),
                            asked_process: asked_any,
                        });
                    }
                } else {
                    return Ok(RuleTrace {
                        decision: decision_of(plugin.id.clone(), rule.refuse),
                        rule_index: Some(r_idx),
                        asked_process: asked_any,
                    });
                }
            }
        }

        Ok(RuleTrace {
            decision: ClaimDecision::Nobody,
            rule_index: None,
            asked_process: asked_any,
        })
    }

    fn eval_host_rules_static(
        &self,
        p_idx: usize,
        rule_indices: &[usize],
        url_str: &str,
    ) -> Option<StaticHit> {
        let rules = &self.plugins[p_idx].rules;
        for &r_idx in rule_indices {
            let rule = &rules[r_idx];
            if rule.ask {
                return Some(StaticHit::NeedAsk { rule_index: r_idx });
            }
            if rule.matches_url(url_str) {
                return Some(StaticHit::Matched {
                    refuse: rule.refuse,
                    rule_index: r_idx,
                });
            }
        }
        None
    }

    fn eval_host_rules_sync(
        &self,
        p_idx: usize,
        rule_indices: &[usize],
        url_str: &str,
    ) -> Option<(Option<Refuse>, usize)> {
        let rules = &self.plugins[p_idx].rules;
        for &r_idx in rule_indices {
            let rule = &rules[r_idx];
            if rule.ask {
                if rule.refuse.is_none() || rule.matches_url(url_str) {
                    return Some((rule.refuse, r_idx));
                }
                continue;
            }
            if rule.matches_url(url_str) {
                return Some((rule.refuse, r_idx));
            }
        }
        None
    }

    /// 收集覆盖 `host` 的各插件及其规则下标（外层按插件传入顺序，内层按规则声明顺序）。
    fn host_candidates(&self, host: &str) -> Vec<(usize, Vec<usize>)> {
        let mut by_plugin: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
        if let Some(exact) = self.exact_hosts.get(host) {
            for &(p_idx, r_idx) in exact {
                by_plugin.entry(p_idx).or_default().push(r_idx);
            }
        }
        let mut rest = host;
        while let Some((_, parent)) = rest.split_once('.') {
            if let Some(subs) = self.subdomain_hosts.get(parent) {
                for &(p_idx, r_idx) in subs {
                    by_plugin.entry(p_idx).or_default().push(r_idx);
                }
            }
            rest = parent;
        }
        by_plugin
            .into_iter()
            .map(|(p_idx, mut indices)| {
                indices.sort_unstable();
                indices.dedup();
                (p_idx, indices)
            })
            .collect()
    }

    /// 若 `candidates` 含 2 个及以上插件，校验 `site_plugin` 是否指向其中之一，并返回选定的插件编号。
    fn verify_host_invariant<'a>(
        &'a self,
        host: &str,
        candidates: &[(usize, Vec<usize>)],
    ) -> Result<Option<&'a str>, InvariantViolation> {
        if candidates.len() < 2 {
            return Ok(None);
        }
        let chosen = self.preferred_for_host(host);
        let valid = chosen.is_some_and(|id| {
            candidates
                .iter()
                .any(|(p_idx, _)| self.plugins[*p_idx].id == id)
        });
        if !valid {
            return Err(InvariantViolation {
                host: host.to_owned(),
                plugins: candidates
                    .iter()
                    .map(|(p_idx, _)| self.plugins[*p_idx].id.clone())
                    .collect(),
            });
        }
        Ok(chosen)
    }

    fn preferred_for_host(&self, host: &str) -> Option<&str> {
        if let Some(plugin) = self.site_plugin.get(host) {
            return Some(plugin.as_str());
        }
        let mut rest = host;
        while let Some((_, parent)) = rest.split_once('.') {
            if let Some(plugin) = self.site_plugin.get(&format!("*.{parent}")) {
                return Some(plugin.as_str());
            }
            rest = parent;
        }
        None
    }

    fn preferred_for_pattern(&self, pattern: &HostPattern) -> Option<&str> {
        match pattern {
            HostPattern::Exact(host) => self.preferred_for_host(host),
            HostPattern::Subdomains(domain) => {
                if let Some(plugin) = self.site_plugin.get(&format!("*.{domain}")) {
                    return Some(plugin.as_str());
                }
                let mut rest = domain.as_str();
                while let Some((_, parent)) = rest.split_once('.') {
                    if let Some(plugin) = self.site_plugin.get(&format!("*.{parent}")) {
                        return Some(plugin.as_str());
                    }
                    rest = parent;
                }
                None
            }
        }
    }

    fn plugins_covering_pattern(&self, target: &HostPattern) -> Vec<usize> {
        self.plugins
            .iter()
            .enumerate()
            .filter_map(|(p_idx, plugin)| {
                let covers = plugin.rules.iter().any(|rule| {
                    !rule.any_host && rule.hosts.iter().any(|h| pattern_covers(h, target))
                });
                covers.then_some(p_idx)
            })
            .collect()
    }

    /// 插件 `plugin_id` 在本索引中是否按主机模式完整覆盖 `target`（不含 `any_host` 规则）。
    pub fn covers_pattern(&self, target: &HostPattern, plugin_id: &str) -> bool {
        self.plugins
            .iter()
            .find(|plugin| plugin.id == plugin_id)
            .is_some_and(|plugin| {
                plugin.rules.iter().any(|rule| {
                    !rule.any_host && rule.hosts.iter().any(|h| pattern_covers(h, target))
                })
            })
    }
}

/// 模式 `superset` 是否完整覆盖 `subset` 的全部主机。
fn pattern_covers(superset: &HostPattern, subset: &HostPattern) -> bool {
    superset.intersection(subset).as_ref() == Some(subset)
}

fn http_host(url: &Url) -> Option<String> {
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    url.host_str().map(str::to_ascii_lowercase)
}

fn decision_of(plugin_id: String, refuse: Option<Refuse>) -> ClaimDecision {
    match refuse {
        Some(Refuse::Drm) => ClaimDecision::Drm { plugin: plugin_id },
        None => ClaimDecision::Plugin(plugin_id),
    }
}

fn decision_from_answer(plugin_id: &str, answer: ClaimAnswer) -> Option<ClaimDecision> {
    match answer {
        ClaimAnswer::Claim => Some(ClaimDecision::Plugin(plugin_id.to_owned())),
        ClaimAnswer::Drm => Some(ClaimDecision::Drm {
            plugin: plugin_id.to_owned(),
        }),
        ClaimAnswer::None => None,
    }
}

fn select_winner_trace(
    mut matched: Vec<(usize, ClaimDecision, usize)>,
    preferred: Option<&str>,
    plugins: &[IndexedPlugin],
) -> Option<(ClaimDecision, usize)> {
    if matched.is_empty() {
        return None;
    }
    if let Some(pref_id) = preferred
        && let Some(pos) = matched
            .iter()
            .position(|(p_idx, _, _)| plugins[*p_idx].id == pref_id)
    {
        let (_, decision, r_idx) = matched.swap_remove(pos);
        return Some((decision, r_idx));
    }
    matched.sort_by_key(|(p_idx, _, _)| *p_idx);
    let (_, decision, r_idx) = matched.remove(0);
    Some((decision, r_idx))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule_json(json: serde_json::Value) -> ClaimRule {
        serde_json::from_value(json).unwrap()
    }

    #[tokio::test]
    async fn rules_match_in_order_and_any_host_runs_after_hosts() {
        let p1 = PluginClaims {
            id: "alpha".to_owned(),
            rules: vec![
                rule_json(serde_json::json!({
                    "hosts": ["drm.example.com"],
                    "refuse": "drm"
                })),
                rule_json(serde_json::json!({
                    "hosts": ["example.com", "*.example.com"],
                    "pattern": r"^https?://[^/]+/v/\d+"
                })),
                rule_json(serde_json::json!({
                    "any_host": true,
                    "pattern": r"^https?://[^/]+/peertube/watch/"
                })),
            ],
        };
        let p2 = PluginClaims {
            id: "beta".to_owned(),
            rules: vec![rule_json(serde_json::json!({
                "hosts": ["self.instance.org"],
                "pattern": r"^https?://self\.instance\.org/peertube/watch/"
            }))],
        };

        let index = ClaimIndex::build(&[p1, p2], BTreeMap::new()).unwrap();
        index.check_invariants().unwrap();

        let drm = Url::parse("https://drm.example.com/item/1").unwrap();
        assert_eq!(
            index.lookup_sync(&drm).unwrap(),
            ClaimDecision::Drm {
                plugin: "alpha".to_owned()
            }
        );
        assert!(!index.is_claimed_sync(&drm));

        let sub = Url::parse("https://a.b.example.com/v/42").unwrap();
        assert_eq!(
            index.lookup_sync(&sub).unwrap(),
            ClaimDecision::Plugin("alpha".to_owned())
        );
        assert!(index.is_claimed_sync(&sub));

        // stripchat 类边界：精确认领 example.org 时不放宽到 stripchat.example.org（除非写了 *.example.org）
        let other = Url::parse("https://example.com/about").unwrap();
        assert_eq!(index.lookup_sync(&other).unwrap(), ClaimDecision::Nobody);

        // beta 按主机认领 self.instance.org，优先于 alpha 的 any_host 规则
        let instance = Url::parse("https://self.instance.org/peertube/watch/9").unwrap();
        assert_eq!(
            index.lookup_sync(&instance).unwrap(),
            ClaimDecision::Plugin("beta".to_owned())
        );

        // 无按主机认领的域名落入 alpha 的 any_host 规则
        let any = Url::parse("https://random.tube/peertube/watch/9").unwrap();
        assert_eq!(
            index.lookup_sync(&any).unwrap(),
            ClaimDecision::Plugin("alpha".to_owned())
        );
    }

    #[tokio::test]
    async fn overlapping_hosts_require_site_plugin_and_route_to_selected() {
        let p1 = PluginClaims {
            id: "one".to_owned(),
            rules: vec![rule_json(serde_json::json!({
                "hosts": ["*.video.test"]
            }))],
        };
        let p2 = PluginClaims {
            id: "two".to_owned(),
            rules: vec![rule_json(serde_json::json!({
                "hosts": ["sub.video.test"]
            }))],
        };

        let broken = ClaimIndex::build(&[p1.clone(), p2.clone()], BTreeMap::new()).unwrap();
        assert_eq!(
            broken.overlaps(),
            vec![HostOverlap {
                pattern: HostPattern::Exact("sub.video.test".to_owned()),
                plugins: vec!["one".to_owned(), "two".to_owned()],
            }]
        );
        assert!(broken.check_invariants().is_err());

        let overlap_url = Url::parse("https://sub.video.test/1").unwrap();
        assert!(broken.lookup_sync(&overlap_url).is_err());

        // 不重合的兄弟子域不受影响
        let non_overlap = Url::parse("https://other.video.test/1").unwrap();
        assert_eq!(
            broken.lookup_sync(&non_overlap).unwrap(),
            ClaimDecision::Plugin("one".to_owned())
        );

        let mut prefs = BTreeMap::new();
        prefs.insert("sub.video.test".to_owned(), "two".to_owned());
        let fixed = ClaimIndex::build(&[p1, p2], prefs).unwrap();
        fixed.check_invariants().unwrap();
        assert_eq!(
            fixed.lookup_sync(&overlap_url).unwrap(),
            ClaimDecision::Plugin("two".to_owned())
        );
    }

    #[tokio::test]
    async fn ask_rules_query_plugin_process_at_most_once() {
        let p = PluginClaims {
            id: " picky ".trim().to_owned(),
            rules: vec![rule_json(serde_json::json!({
                "hosts": ["tricky.test"],
                "pattern": r"^https://tricky\.test/.*",
                "ask": true
            }))],
        };
        let index = ClaimIndex::build(&[p], BTreeMap::new()).unwrap();
        assert_eq!(index.ask_rule_count(), 1);

        let mut calls = 0usize;
        let url = Url::parse("https://tricky.test/watch").unwrap();
        let decision = index
            .lookup(&url, |id, _| {
                calls += 1;
                assert_eq!(id, "picky");
                async { Ok::<_, String>(ClaimAnswer::Claim) }
            })
            .await
            .unwrap();
        assert_eq!(decision, ClaimDecision::Plugin("picky".to_owned()));
        assert_eq!(calls, 1);

        // 单插件多规则：前一条带 refuse: drm 与 ask: true 不匹配时，lookup_sync 继续检查同插件后续规则
        let multi = PluginClaims {
            id: "multi".to_owned(),
            rules: vec![
                rule_json(serde_json::json!({
                    "hosts": ["multi.test"],
                    "pattern": r"^https://multi\.test/drm/.*",
                    "refuse": "drm",
                    "ask": true
                })),
                rule_json(serde_json::json!({
                    "hosts": ["multi.test"],
                    "pattern": r"^https://multi\.test/free/.*"
                })),
            ],
        };
        let m_index = ClaimIndex::build(&[multi], BTreeMap::new()).unwrap();
        let free_url = Url::parse("https://multi.test/free/1").unwrap();
        assert_eq!(
            m_index.lookup_sync(&free_url).unwrap(),
            ClaimDecision::Plugin("multi".to_owned())
        );
        let drm_url = Url::parse("https://multi.test/drm/1").unwrap();
        assert_eq!(
            m_index.lookup_sync(&drm_url).unwrap(),
            ClaimDecision::Drm {
                plugin: "multi".to_owned()
            }
        );
    }

    #[test]
    fn matching_plugins_sync_lists_all_matching_candidates_and_drm() {
        let p1 = PluginClaims {
            id: "alpha".to_owned(),
            rules: vec![rule_json(serde_json::json!({
                "hosts": ["video.test"],
                "pattern": r"^https://video\.test/v/.*"
            }))],
        };
        let p2 = PluginClaims {
            id: "beta".to_owned(),
            rules: vec![
                rule_json(serde_json::json!({
                    "hosts": ["video.test"]
                })),
                rule_json(serde_json::json!({
                    "hosts": ["drm.test"],
                    "refuse": "drm"
                })),
            ],
        };
        let p3 = PluginClaims {
            id: "any".to_owned(),
            rules: vec![rule_json(serde_json::json!({
                "any_host": true,
                "pattern": r"/v/\d+$"
            }))],
        };
        let index = ClaimIndex::build(&[p1, p2, p3], BTreeMap::new()).unwrap();

        let (hits, drm) =
            index.matching_plugins_sync(&Url::parse("https://video.test/v/42").unwrap());
        assert_eq!(hits, vec!["alpha", "beta", "any"]);
        assert!(!drm);

        let (hits, drm) =
            index.matching_plugins_sync(&Url::parse("https://drm.test/play").unwrap());
        assert!(hits.is_empty());
        assert!(drm);

        let (hits, drm) =
            index.matching_plugins_sync(&Url::parse("https://other.test/v/9").unwrap());
        assert_eq!(hits, vec!["any"]);
        assert!(!drm);
    }
}
