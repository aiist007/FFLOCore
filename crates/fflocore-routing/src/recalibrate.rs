//! P5.2b·F9.3.1 路由离线再校准（**纯提案器**，安全优先排序的零答错风险先行件）。
//!
//! 设计见 `docs/adr/0012-p5-2b-mining-cost-reduction.md`（D1/D2）+
//! `docs/superpowers/specs/2026-06-09-p5-2b-mining-cost-reduction-design.md` §2。
//!
//! **形态（ADR 0012 D2，零答错风险三保证）**：本模块吃「**已 embed** 的历史语料样本 + 现行
//! [`SemanticPolicy`]」→ 产一份 [`RecalibrationProposal`]（重校准的代表性 utterances + 阈值曲线 +
//! rationale）。它**只是提案**——绝不自动应用、不写任何存储、不改运行策略；运维 review → shadow（D5）→
//! 灰度 live，全程人在环。
//!
//! **config-only（ADR 0007 D9）**：提案产物 = **utterances 字符串**（脱敏 query），boot 期再经
//! [`centroid_of`] 算质心，与现行播种机制**同源**。本模块内部用 [`centroid_of`] 重算质心**只为筛选**
//! 哪些样本最具代表性（离重算质心最近者），输出仍是 utterances 而非向量——保 config-only。
//!
//! **纯函数 / 无 I/O**：embedding（唯一 I/O）由**端点**经共享 [`crate::Embedder`]（复用
//! [`crate::CachingEmbedder`] 缓存）预先算好、装进 [`RecalibrationSample::embedding`]；本模块只吃向量，
//! 故是确定性纯函数（同输入同输出），离线单测无需 mock embedder。
//!
//! **诚实边界（spec §1）**：重算质心须 prompt 内容 → 须 opt-in org **且** full 档（内容经 replay 取脱敏
//! 文本）；样本不足的类目**不臆造**空 utterances（空 utterances = boot fail-fast 的坏配置），而是标
//! [`CategoryStatus::InsufficientSamples`]、不入提案、运维保留现配。
//!
//! **保守阈值（spec §2.2②）**：`suggested_threshold` 默认 = 现行阈值（**不擅自放宽**——「宁可少降级不可
//! 误降级关键请求」）；同时给出 [`RecalibrationRationale::threshold_curve`]（降阈值 → 多捕获多少样本），
//! 供运维在 shadow 下据 ROI 自行决定是否调低。

use serde::Serialize;

use crate::semantic::{SemanticPolicy, centroid_of, cosine, normalize};

/// 每类目代表性 utterance 上限（提案 config 体积有界；过多 utterance 无益且臃肿）。
pub const MAX_REPRESENTATIVE_UTTERANCES: usize = 16;

/// 重算质心所需最小样本数（不足 → 不重算该类目、标 [`CategoryStatus::InsufficientSamples`]，
/// 避免少样本质心抖动产生不稳定提案）。
pub const MIN_SAMPLES_TO_RECALIBRATE: usize = 5;

/// 阈值曲线采样点（含端点，步进 0.05）。展示「若把阈值设到此 → 多少比例样本被某类目就近捕获」。
const THRESHOLD_CURVE_POINTS: &[f32] =
    &[0.50, 0.55, 0.60, 0.65, 0.70, 0.75, 0.80, 0.85, 0.90, 0.95];

/// 单条历史语料样本（端点经 P5.2a exporter 取元数据 + `replay` 取脱敏 query，经共享 [`crate::Embedder`]
/// 预算 embedding 后装入）。`query_text` 与 `embedding` 须**同源**（同一条脱敏 query）。
#[derive(Debug, Clone)]
pub struct RecalibrationSample {
    /// 脱敏后的历史 query 文本（replay 取；命中类目时 emit 为提案 utterance）。
    pub query_text: String,
    /// 该 query 的 embedding（端点用与现行质心**同一** embedder model 算，否则维度不等 → cosine=0 不匹配）。
    pub embedding: Vec<f32>,
}

/// 再校准输入：现行策略（类目结构 + 质心 + 阈值）+ 历史语料样本。借用 `current`，不持有热路径大对象。
#[derive(Debug, Clone)]
pub struct RecalibrationInput<'a> {
    /// 该 org 的现行语义策略（端点从配置的路由器取；类目元数据 + 质心 + 阈值的唯一真源）。
    pub current: &'a SemanticPolicy,
    /// 历史语料样本（org 内、脱敏、已 embed）。
    pub samples: Vec<RecalibrationSample>,
}

/// 类目重校准状态（rationale 用，诚实标注哪些类目重算了、哪些样本不足保留现配）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CategoryStatus {
    /// 样本充足，已重算质心、产出代表性 utterances（入提案）。
    Recalibrated,
    /// 样本不足（< [`MIN_SAMPLES_TO_RECALIBRATE`]），不重算、不入提案（运维保留现配）。
    InsufficientSamples,
}

impl CategoryStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            CategoryStatus::Recalibrated => "recalibrated",
            CategoryStatus::InsufficientSamples => "insufficient_samples",
        }
    }
}

/// 重校准后的一个类目（**utterances 形态**，可直接贴进 `[semantic.categories]` config；boot 期再算质心）。
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ProposedCategory {
    /// 命中标签（沿用现行类目名，保可观测标签稳定）。
    pub name: String,
    /// 匹配此类别 → 路由到此 model（沿用现行）。
    pub target_model: String,
    /// 成本档串（`cheap`|`strong`|`unknown`，[`crate::CostTier::as_str`]；沿用现行）。
    pub tier: String,
    /// 代表性脱敏 query（按距重算质心由近及远、去重，至多 [`MAX_REPRESENTATIVE_UTTERANCES`] 条）。
    pub utterances: Vec<String>,
}

/// 单类目 rationale（分数分布 + 状态；运维据此判断重校准质量）。分数 = 样本对**现行**质心的就近余弦
/// （反映现行行为；重算后的质心交给 boot）。
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CategoryRationale {
    pub name: String,
    /// 就近归入本类**且** ≥现行阈值 的样本数（= 用于重算质心的成员数）。
    pub assigned_samples: usize,
    /// 成员对现行质心余弦的均值 / 最小 / 最大（成员为空 → 均 0）。
    pub score_mean: f32,
    pub score_min: f32,
    pub score_max: f32,
    /// 实际产出的代表性 utterance 条数（≤ assigned_samples、≤ 上限、去重后）。
    pub representative_utterances: usize,
    pub status: CategoryStatus,
}

/// 阈值曲线一点：把阈值设到 `threshold` 时、被某类目就近捕获（最近余弦 ≥ threshold）的样本占比。
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ThresholdPoint {
    pub threshold: f32,
    /// 捕获占比 [0,1]（total_samples=0 → 0）。
    pub captured_fraction: f32,
}

/// 再校准 rationale（全局视图 + 逐类目 + 阈值曲线）。
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RecalibrationRationale {
    /// 输入样本总数。
    pub total_samples: usize,
    /// 在**现行阈值**下被某类目就近捕获的样本数（= 各类目 assigned 之和）。
    pub assigned_samples: usize,
    pub current_threshold: f32,
    /// 建议阈值 = 现行（**保守不擅自放宽**；见模块文档与 [`Self::threshold_curve`]）。
    pub suggested_threshold: f32,
    /// 阈值 → 捕获占比 曲线（供运维在 shadow 下据 ROI 自定是否调低阈值）。
    pub threshold_curve: Vec<ThresholdPoint>,
    /// 逐类目分布 + 状态。
    pub per_category: Vec<CategoryRationale>,
}

/// 再校准提案（运维 review → shadow → 灰度；**绝不自动 live**）。
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RecalibrationProposal {
    /// 重校准的类目（**仅含样本充足者**；不足者见 [`RecalibrationRationale::per_category`]，运维保留现配）。
    pub categories: Vec<ProposedCategory>,
    /// 建议阈值（= 现行，保守）。
    pub score_threshold: f32,
    pub rationale: RecalibrationRationale,
}

/// 内部：归一化后的样本 + 原始下标 + 就近类目分配结果。
struct AssignedSample<'a> {
    idx: usize,
    text: &'a str,
    /// 归一化 embedding（与现行/重算质心同空间，可直接 cosine）。
    unit: Vec<f32>,
    /// 最近类目下标 + 余弦（无类目 / 全维度不等 → None）。
    nearest: Option<(usize, f32)>,
}

/// 把样本就近分配到现行类目：归一化 embedding → 与各类目质心 cosine 取最大者为 `nearest`。空类目集 →
/// `nearest=None`。维度不等的质心 cosine 返 0（不 panic）→ 分数 0，由调用处的阈值过滤排除、不污染重算。
fn assign<'a>(
    sample: &'a RecalibrationSample,
    current: &SemanticPolicy,
    idx: usize,
) -> AssignedSample<'a> {
    let unit = normalize(&sample.embedding);
    let mut nearest: Option<(usize, f32)> = None;
    for (ci, cat) in current.categories.iter().enumerate() {
        let score = cosine(&unit, &cat.centroid);
        if nearest.is_none_or(|(_, b)| score > b) {
            nearest = Some((ci, score));
        }
    }
    AssignedSample {
        idx,
        text: &sample.query_text,
        unit,
        nearest,
    }
}

/// 产再校准提案（**纯函数**：同输入同输出、无 I/O、无副作用）。空样本 / 空类目 → 合法空提案（诚实）。
pub fn propose_recalibration(input: &RecalibrationInput) -> RecalibrationProposal {
    let current = input.current;
    let threshold = current.score_threshold;
    let total = input.samples.len();

    // 1) 就近分配全部样本（一次归一化，后续复用）。
    let assigned: Vec<AssignedSample> = input
        .samples
        .iter()
        .enumerate()
        .map(|(idx, s)| assign(s, current, idx))
        .collect();

    // 2) 阈值曲线：每个采样点的「被某类目就近捕获（最近余弦 ≥ 点阈值）」占比。
    let threshold_curve: Vec<ThresholdPoint> = THRESHOLD_CURVE_POINTS
        .iter()
        .map(|&t| {
            let captured = assigned
                .iter()
                .filter(|a| a.nearest.is_some_and(|(_, s)| s >= t))
                .count();
            ThresholdPoint {
                threshold: t,
                captured_fraction: fraction(captured, total),
            }
        })
        .collect();

    // 3) 逐类目重算质心 + 选代表性 utterances。
    let mut proposed = Vec::new();
    let mut per_category = Vec::new();
    let mut assigned_total = 0usize;

    for (ci, cat) in current.categories.iter().enumerate() {
        // 成员 = 最近类目是本类 **且** 现行阈值下被捕获者（成员紧 → 质心稳，保守）。
        let members: Vec<&AssignedSample> = assigned
            .iter()
            .filter(|a| {
                a.nearest
                    .is_some_and(|(idx, s)| idx == ci && s >= threshold)
            })
            .collect();
        assigned_total += members.len();

        let scores: Vec<f32> = members
            .iter()
            .map(|a| a.nearest.map(|(_, s)| s).unwrap_or(0.0))
            .collect();
        let (score_mean, score_min, score_max) = score_stats(&scores);

        if members.len() < MIN_SAMPLES_TO_RECALIBRATE {
            per_category.push(CategoryRationale {
                name: cat.name.clone(),
                assigned_samples: members.len(),
                score_mean,
                score_min,
                score_max,
                representative_utterances: 0,
                status: CategoryStatus::InsufficientSamples,
            });
            continue;
        }

        // 重算质心（centroid_of 内部逐条归一化 → 均值 → 再归一化；传原始 embedding 即可）。
        let member_vecs: Vec<Vec<f32>> = members
            .iter()
            .map(|a| input.samples[a.idx].embedding.clone())
            .collect();
        let new_centroid = centroid_of(&member_vecs);

        // 按距重算质心由近及远排（稳定：分数同则原始下标小者先），去重 query_text，取前 N 条。
        let mut ranked: Vec<(f32, usize, &str)> = members
            .iter()
            .map(|a| (cosine(&a.unit, &new_centroid), a.idx, a.text))
            .collect();
        ranked.sort_by(|x, y| y.0.total_cmp(&x.0).then(x.1.cmp(&y.1)));

        let mut utterances = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for (_, _, text) in ranked {
            if utterances.len() >= MAX_REPRESENTATIVE_UTTERANCES {
                break;
            }
            if seen.insert(text) {
                utterances.push(text.to_string());
            }
        }

        per_category.push(CategoryRationale {
            name: cat.name.clone(),
            assigned_samples: members.len(),
            score_mean,
            score_min,
            score_max,
            representative_utterances: utterances.len(),
            status: CategoryStatus::Recalibrated,
        });
        proposed.push(ProposedCategory {
            name: cat.name.clone(),
            target_model: cat.target_model.clone(),
            tier: cat.tier.as_str().to_string(),
            utterances,
        });
    }

    RecalibrationProposal {
        categories: proposed,
        score_threshold: threshold,
        rationale: RecalibrationRationale {
            total_samples: total,
            assigned_samples: assigned_total,
            current_threshold: threshold,
            // 保守：不擅自放宽阈值（误降级风险 > 漏降级损失）；运维据曲线在 shadow 下自定。
            suggested_threshold: threshold,
            threshold_curve,
            per_category,
        },
    }
}

/// 占比 [0,1]；分母 0 → 0（不除零）。
fn fraction(num: usize, den: usize) -> f32 {
    if den == 0 {
        0.0
    } else {
        num as f32 / den as f32
    }
}

/// 分数分布（均值 / 最小 / 最大）；空 → (0,0,0)。
fn score_stats(scores: &[f32]) -> (f32, f32, f32) {
    if scores.is_empty() {
        return (0.0, 0.0, 0.0);
    }
    let sum: f32 = scores.iter().sum();
    let mean = sum / scores.len() as f32;
    let min = scores.iter().copied().fold(f32::INFINITY, f32::min);
    let max = scores.iter().copied().fold(f32::NEG_INFINITY, f32::max);
    (mean, min, max)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::CostTier;
    use crate::semantic::{SemanticCategory, normalize as norm};

    fn cat(name: &str, target: &str, tier: CostTier, centroid: &[f32]) -> SemanticCategory {
        SemanticCategory {
            name: name.into(),
            target_model: target.into(),
            tier,
            centroid: norm(centroid),
        }
    }

    fn sample(text: &str, embedding: &[f32]) -> RecalibrationSample {
        RecalibrationSample {
            query_text: text.into(),
            embedding: embedding.to_vec(),
        }
    }

    /// 现行策略：两正交类目（cheap 在 x 轴、strong 在 y 轴）+ 阈值。
    fn two_cat_policy(threshold: f32) -> SemanticPolicy {
        SemanticPolicy {
            categories: vec![
                cat("cheap", "mini", CostTier::Cheap, &[1.0, 0.0]),
                cat("strong", "opus", CostTier::Strong, &[0.0, 1.0]),
            ],
            score_threshold: threshold,
        }
    }

    /// 空样本 → 合法空提案：无类目入提案、rationale 全标 InsufficientSamples、曲线全 0（诚实边界）。
    #[test]
    fn empty_samples_yields_valid_empty_proposal() {
        let policy = two_cat_policy(0.8);
        let proposal = propose_recalibration(&RecalibrationInput {
            current: &policy,
            samples: vec![],
        });
        assert!(proposal.categories.is_empty(), "无样本不臆造类目");
        assert_eq!(proposal.score_threshold, 0.8);
        assert_eq!(proposal.rationale.total_samples, 0);
        assert_eq!(proposal.rationale.assigned_samples, 0);
        assert_eq!(proposal.rationale.suggested_threshold, 0.8, "保守=现行");
        assert!(
            proposal
                .rationale
                .per_category
                .iter()
                .all(|c| c.status == CategoryStatus::InsufficientSamples),
            "样本不足的类目全标 InsufficientSamples"
        );
        assert!(
            proposal
                .rationale
                .threshold_curve
                .iter()
                .all(|p| p.captured_fraction == 0.0),
            "无样本 → 曲线全 0（不除零 NaN）"
        );
    }

    /// 空类目集 → 样本无处归、合法空提案（防御）。
    #[test]
    fn empty_categories_yields_empty_proposal() {
        let policy = SemanticPolicy {
            categories: vec![],
            score_threshold: 0.7,
        };
        let proposal = propose_recalibration(&RecalibrationInput {
            current: &policy,
            samples: vec![sample("hi", &[1.0, 0.0])],
        });
        assert!(proposal.categories.is_empty());
        assert!(proposal.rationale.per_category.is_empty());
        assert_eq!(proposal.rationale.total_samples, 1);
        assert_eq!(proposal.rationale.assigned_samples, 0, "无类目可归");
    }

    /// 充足同向样本 → 重算质心 + 产代表性 utterances；元数据沿用现行；保守阈值。
    #[test]
    fn sufficient_samples_recalibrate_category() {
        let policy = two_cat_policy(0.8);
        // 6 条几乎同向 x 轴（cheap）样本（>MIN=5）+ 各异文本。
        let samples = vec![
            sample("q1 summarize", &[1.0, 0.02]),
            sample("q2 summarize", &[0.99, 0.05]),
            sample("q3 tldr", &[1.0, 0.0]),
            sample("q4 tldr", &[0.98, 0.03]),
            sample("q5 brief", &[1.0, 0.01]),
            sample("q6 brief", &[0.97, 0.04]),
        ];
        let proposal = propose_recalibration(&RecalibrationInput {
            current: &policy,
            samples,
        });
        // cheap 类目应被重校准，strong 无样本 → InsufficientSamples。
        let cheap = proposal
            .categories
            .iter()
            .find(|c| c.name == "cheap")
            .expect("cheap 应入提案");
        assert_eq!(cheap.target_model, "mini", "沿用现行 target_model");
        assert_eq!(cheap.tier, "cheap", "沿用现行 tier 串");
        assert!(!cheap.utterances.is_empty() && cheap.utterances.len() <= 6);
        // 全部代表性 utterance 来自输入（不臆造）。
        assert!(
            cheap.utterances.iter().all(|u| u.starts_with('q')),
            "utterances 必来自输入样本"
        );
        assert!(
            !proposal.categories.iter().any(|c| c.name == "strong"),
            "strong 无样本 → 不入提案"
        );
        let strong_r = proposal
            .rationale
            .per_category
            .iter()
            .find(|c| c.name == "strong")
            .unwrap();
        assert_eq!(strong_r.status, CategoryStatus::InsufficientSamples);
        assert_eq!(strong_r.assigned_samples, 0);
        // 保守阈值不变。
        assert_eq!(proposal.score_threshold, 0.8);
        assert_eq!(proposal.rationale.suggested_threshold, 0.8);
    }

    /// 确定性：同输入两次调用产完全相同提案（纯函数）。
    #[test]
    fn proposal_is_deterministic() {
        let policy = two_cat_policy(0.7);
        let mk = || RecalibrationInput {
            current: &policy,
            samples: vec![
                sample("a", &[1.0, 0.1]),
                sample("b", &[0.9, 0.2]),
                sample("c", &[1.0, 0.0]),
                sample("d", &[0.95, 0.15]),
                sample("e", &[0.98, 0.05]),
                sample("f", &[0.97, 0.08]),
            ],
        };
        assert_eq!(
            propose_recalibration(&mk()),
            propose_recalibration(&mk()),
            "纯函数同输入同输出"
        );
    }

    /// 代表性 utterances 去重 + 上限封顶。
    #[test]
    fn utterances_deduped_and_capped() {
        let policy = SemanticPolicy {
            categories: vec![cat("c", "m", CostTier::Cheap, &[1.0, 0.0])],
            score_threshold: 0.5,
        };
        // 20 条同向、文本只有 2 种 → 去重后至多 2 条（且 ≤ 上限）。
        let mut samples = Vec::new();
        for i in 0..20 {
            let text = if i % 2 == 0 { "dup-a" } else { "dup-b" };
            samples.push(sample(text, &[1.0, 0.0]));
        }
        let proposal = propose_recalibration(&RecalibrationInput {
            current: &policy,
            samples,
        });
        let c = &proposal.categories[0];
        assert_eq!(c.utterances.len(), 2, "去重后只剩 2 种文本");
        assert!(c.utterances.contains(&"dup-a".to_string()));
        assert!(c.utterances.contains(&"dup-b".to_string()));
        // rationale：成员 20 条（全 ≥0.5），代表性 2 条。
        let r = &proposal.rationale.per_category[0];
        assert_eq!(r.assigned_samples, 20);
        assert_eq!(r.representative_utterances, 2);
        assert_eq!(r.status, CategoryStatus::Recalibrated);
    }

    /// 上限封顶：充足且文本各异时代表性数 = MAX_REPRESENTATIVE_UTTERANCES。
    #[test]
    fn utterances_capped_at_max() {
        let policy = SemanticPolicy {
            categories: vec![cat("c", "m", CostTier::Cheap, &[1.0, 0.0])],
            score_threshold: 0.5,
        };
        let samples: Vec<_> = (0..(MAX_REPRESENTATIVE_UTTERANCES + 10))
            .map(|i| sample(&format!("uniq-{i}"), &[1.0, 0.0]))
            .collect();
        let proposal = propose_recalibration(&RecalibrationInput {
            current: &policy,
            samples,
        });
        assert_eq!(
            proposal.categories[0].utterances.len(),
            MAX_REPRESENTATIVE_UTTERANCES,
            "代表性 utterance 须封顶"
        );
    }

    /// 阈值曲线单调不增（阈值越高、捕获越少）+ 边界占比正确。
    #[test]
    fn threshold_curve_is_monotone_non_increasing() {
        let policy = two_cat_policy(0.8);
        // 混合分数样本：高置信 x 轴 + 模糊 45°。
        let samples = vec![
            sample("hi1", &[1.0, 0.0]),
            sample("hi2", &[1.0, 0.02]),
            sample("mid1", &[1.0, 1.0]), // 45° → 最近余弦≈0.707
            sample("mid2", &[1.0, 0.9]),
            sample("lo", &[0.3, 0.95]), // 偏 y 轴
        ];
        let proposal = propose_recalibration(&RecalibrationInput {
            current: &policy,
            samples,
        });
        let curve = &proposal.rationale.threshold_curve;
        assert_eq!(curve.len(), THRESHOLD_CURVE_POINTS.len());
        for w in curve.windows(2) {
            assert!(
                w[0].captured_fraction >= w[1].captured_fraction,
                "阈值升高、捕获占比不增：{:?} → {:?}",
                w[0],
                w[1]
            );
        }
        // 占比恒在 [0,1]。
        assert!(
            curve
                .iter()
                .all(|p| (0.0..=1.0).contains(&p.captured_fraction)),
            "捕获占比须在 [0,1]"
        );
    }

    /// 维度不等的样本（坏 embedder 混用）→ cosine=0、归类但低分、不污染重算（保守降级，不 panic）。
    #[test]
    fn dimension_mismatch_samples_do_not_panic() {
        let policy = two_cat_policy(0.5);
        let samples = vec![
            sample("good1", &[1.0, 0.0]),
            sample("good2", &[1.0, 0.01]),
            sample("good3", &[0.99, 0.02]),
            sample("good4", &[1.0, 0.03]),
            sample("good5", &[0.98, 0.0]),
            sample("bad-dim", &[1.0, 0.0, 0.0]), // 维度不等 → cosine 0
        ];
        let proposal = propose_recalibration(&RecalibrationInput {
            current: &policy,
            samples,
        });
        // 不 panic、产出有效提案；bad-dim 余弦 0 < 0.5 阈值 → 不入成员。
        let cheap = proposal.categories.iter().find(|c| c.name == "cheap");
        assert!(cheap.is_some(), "维度不等样本不应阻断重校准");
        assert!(
            !cheap.unwrap().utterances.contains(&"bad-dim".to_string()),
            "低于阈值的维度不等样本不入代表性 utterances"
        );
    }

    #[test]
    fn category_status_labels_are_stable() {
        assert_eq!(CategoryStatus::Recalibrated.as_str(), "recalibrated");
        assert_eq!(
            CategoryStatus::InsufficientSamples.as_str(),
            "insufficient_samples"
        );
    }

    /// 提案可序列化为 JSON（端点返回用）；不含向量、只含 utterances（config-only）。
    #[test]
    fn proposal_serializes_to_json_without_vectors() {
        let policy = two_cat_policy(0.6);
        let samples: Vec<_> = (0..6)
            .map(|i| sample(&format!("s{i}"), &[1.0, 0.05]))
            .collect();
        let proposal = propose_recalibration(&RecalibrationInput {
            current: &policy,
            samples,
        });
        let json = serde_json::to_string(&proposal).expect("提案应可序列化");
        assert!(json.contains("\"utterances\""), "应含 utterances");
        assert!(json.contains("\"score_threshold\""));
        assert!(json.contains("\"threshold_curve\""));
        assert!(
            !json.contains("centroid") && !json.contains("embedding"),
            "提案 config-only：不外泄质心/向量"
        );
    }
}
