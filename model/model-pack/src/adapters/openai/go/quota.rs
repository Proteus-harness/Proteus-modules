use anyhow::{Context, Result, ensure};
use proteus_contracts::contracts::{
    ModelQuotaAmount, ModelQuotaBucket, ModelQuotaSnapshot, ModelQuotaWindow,
};
use serde::Deserialize;
use std::borrow::Cow;

#[derive(Deserialize)]
struct Meter<'a> {
    #[serde(borrow)]
    status: Cow<'a, str>,
    percent: f64,
    #[serde(rename = "resetsAt", borrow)]
    resets_at: Cow<'a, str>,
}
#[derive(Deserialize)]
struct Usage<'a> {
    #[serde(borrow)]
    rolling: Meter<'a>,
    #[serde(borrow)]
    weekly: Meter<'a>,
    #[serde(borrow)]
    monthly: Meter<'a>,
}
#[derive(Deserialize)]
struct Report<'a> {
    #[serde(borrow)]
    usage: Usage<'a>,
}

fn timestamp(s: &str) -> Result<u64> {
    let t = chrono::DateTime::parse_from_rfc3339(s)?.timestamp();
    ensure!(t > 0, "invalid reset time");
    Ok(t as u64)
}

// Usage is mandatory; missing or malformed budget details only add a notice.
pub(super) fn snapshot(
    usage_bytes: Result<Vec<u8>>,
    budget_bytes: Result<Vec<u8>>,
    observed_at: u64,
) -> Result<ModelQuotaSnapshot> {
    let mut snapshot = usage(&usage_bytes?, observed_at)?;
    match budget_bytes.and_then(|bytes| budgets(&bytes)) {
        Ok(values) => snapshot.buckets.extend(values),
        Err(error) => snapshot.notices.push(format!(
            "Не удалось получить денежные бюджеты OpenCode. {error}"
        )),
    }
    snapshot.validate().map_err(anyhow::Error::msg)?;
    Ok(snapshot)
}

fn usage(body: &[u8], observed_at: u64) -> Result<ModelQuotaSnapshot> {
    let Report { usage } = serde_json::from_slice(body).context("invalid OpenCode quota")?;
    let mut limited = false;
    let mut windows = Vec::new();
    for (id, meter, duration_seconds) in [
        ("rolling", usage.rolling, Some(18000)),
        ("weekly", usage.weekly, Some(604800)),
        ("monthly", usage.monthly, None),
    ] {
        ensure!(
            matches!(meter.status.as_ref(), "ok" | "rate-limited")
                && meter.percent.is_finite()
                && meter.percent >= 0.0,
            "invalid OpenCode meter"
        );
        limited |= meter.status == "rate-limited";
        windows.push(ModelQuotaWindow {
            id: id.into(),
            used_percent: meter.percent,
            duration_seconds,
            resets_at: Some(timestamp(&meter.resets_at)?),
            amount: None,
        });
    }
    Ok(ModelQuotaSnapshot {
        observed_at,
        plan: Some("OpenCode Go".into()),
        credits: None,
        notices: vec![],
        buckets: vec![ModelQuotaBucket {
            id: "opencode-go".into(),
            name: Some("OpenCode Go · общий лимит".into()),
            allowed: Some(!limited),
            limit_reached: Some(limited),
            windows,
            informational: false,
        }],
    })
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Rule<'a> {
    #[serde(rename = "ruleID", borrow)]
    rule_id: Cow<'a, str>,
    limit_dollars: f64,
    spent_dollars: f64,
    #[serde(borrow)]
    scope: Cow<'a, str>,
    #[serde(borrow)]
    per: Cow<'a, str>,
    #[serde(borrow)]
    coverage: Cow<'a, str>,
    #[serde(borrow)]
    models: Vec<BudgetModel<'a>>,
    #[serde(borrow)]
    vendors: Vec<Vendor<'a>>,
    #[serde(borrow)]
    resets_at: Cow<'a, str>,
    input_price_at_least: Option<f64>,
    shared: bool,
    picked: bool,
}
#[derive(Deserialize)]
struct BudgetModel<'a> {
    #[serde(rename = "providerID", borrow)]
    provider: Cow<'a, str>,
    #[serde(rename = "modelID", borrow)]
    id: Cow<'a, str>,
    #[serde(borrow)]
    name: Cow<'a, str>,
    #[serde(rename = "spentDollars")]
    spent: Option<f64>,
}
#[derive(Deserialize)]
struct Vendor<'a> {
    #[serde(borrow)]
    id: Cow<'a, str>,
    #[serde(borrow)]
    name: Cow<'a, str>,
}
fn budgets(bytes: &[u8]) -> Result<Vec<ModelQuotaBucket>> {
    let mut deserializer = serde_json::Deserializer::from_slice(bytes);
    let projected = serde::Deserializer::deserialize_seq(&mut deserializer, BudgetRows)
        .context("invalid OpenCode budgets")?;
    deserializer.end().context("invalid OpenCode budgets")?;
    projected
}

struct BudgetRows;

impl<'de> serde::de::Visitor<'de> for BudgetRows {
    type Value = Result<Vec<ModelQuotaBucket>>;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("a sequence")
    }

    fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut rows: A) -> Result<Self::Value, A::Error> {
        let mut projection = Ok(BudgetProjection::default());
        // Decode every row even after a semantic error, so malformed JSON
        // or an invalid row type still outranks an invalid budget projection.
        while let Some(rule) = rows.next_element()? {
            projection = projection.and_then(|mut projected| {
                projected.add(rule)?;
                Ok(projected)
            });
        }
        Ok(projection.map(|projected| projected.buckets))
    }
}

#[derive(Default)]
struct BudgetProjection<'a> {
    buckets: Vec<ModelQuotaBucket>,
    ids: std::collections::HashSet<Cow<'a, str>>,
}

// Duplicate detection belongs only to validation. Release this per-rule
// scratch before constructing output buckets (one bucket per model).
fn validate_coverage(models: &[BudgetModel<'_>], vendors: &[Vendor<'_>]) -> Result<()> {
    let mut model_ids = std::collections::HashSet::new();
    ensure!(
        models.iter().all(|m| !m.id.is_empty()
            && !m.provider.is_empty()
            && !m.name.is_empty()
            && model_ids.insert((&m.provider, &m.id))
            && m.spent.is_none_or(|v| v >= 0.))
            && vendors
                .iter()
                .all(|v| !v.id.is_empty() && !v.name.is_empty()),
        "invalid budget coverage"
    );
    Ok(())
}

impl<'a> BudgetProjection<'a> {
    fn add(&mut self, rule: Rule<'a>) -> Result<()> {
        let _flags = (rule.shared, rule.picked);
        ensure!(
            !rule.rule_id.trim().is_empty()
                && self.ids.insert(rule.rule_id.clone())
                && rule.limit_dollars >= 0.
                && rule.spent_dollars >= 0.
                && rule.input_price_at_least.is_none_or(|x| x >= 0.)
                && matches!(rule.per.as_ref(), "model" | "set")
                && matches!(rule.coverage.as_ref(), "all" | "models"),
            "invalid OpenCode budget rule"
        );
        let scope = match rule.scope.as_ref() {
            "combined" => "Общий бюджет",
            "each" => "Личный бюджет",
            _ => anyhow::bail!("invalid budget scope"),
        };
        let reset = timestamp(&rule.resets_at)?;
        validate_coverage(&rule.models, &rule.vendors)?;
        let mut add = |id: String, name: String, used: f64| -> Result<()> {
            let limit = rule.limit_dollars;
            let pct = if limit == 0. {
                100.
            } else {
                used / limit * 100.
            };
            ensure!(pct.is_finite(), "invalid budget percentage");
            self.buckets.push(ModelQuotaBucket {
                id,
                name: Some(name),
                allowed: None,
                limit_reached: None,
                informational: true,
                windows: vec![ModelQuotaWindow {
                    id: "budget".into(),
                    used_percent: pct,
                    duration_seconds: None,
                    resets_at: Some(reset),
                    amount: Some(ModelQuotaAmount {
                        used,
                        limit,
                        unit: "USD".into(),
                    }),
                }],
            });
            Ok(())
        };
        if rule.per == "model" {
            for m in &rule.models {
                add(
                    format!("budget:{}:{}/{}", rule.rule_id, m.provider, m.id),
                    format!("{scope} · {}", m.name),
                    m.spent.context("missing per-model spend")?,
                )?;
            }
        } else {
            let all_models = rule.coverage == "all";
            let mut names = rule
                .models
                .iter()
                .map(|m| m.name.as_ref())
                .chain(rule.vendors.iter().map(|v| v.name.as_ref()));
            let first = if all_models {
                "все платные модели и сервисы"
            } else {
                names.next().unwrap_or("выбранные модели")
            };
            let mut label = format!("{scope} · {first}");
            if !all_models {
                // Reserve only the displayed suffix, with no joined copy.
                label.reserve_exact(names.clone().map(|name| ", ".len() + name.len()).sum());
                for name in names {
                    label.push_str(", ");
                    label.push_str(name);
                }
            }
            if let Some(price) = rule.input_price_at_least {
                label.push_str(&format!(" · вход от ${price}/млн"));
            }
            add(
                format!("budget:{}", rule.rule_id),
                label,
                rule.spent_dollars,
            )?;
        }
        Ok(())
    }
}
