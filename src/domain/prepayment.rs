//! Monthly behavioural rates are applied to the balance after scheduled principal.
use crate::domain::dates::{correct_date, Date, DateExt, Period};
use crate::domain::error::{bail, Error, Result};
use crate::domain::model::Deal;
use chrono::Datelike;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, LazyLock};

pub const MAX_MONTHLY_RATE: f64 = 0.02;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PrepaymentMode {
    ReducePayment,
    ReduceTerm,
}

impl PrepaymentMode {
    pub fn parse(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "reduce_payment" => Ok(Self::ReducePayment),
            "reduce_term" => Ok(Self::ReduceTerm),
            _ => bail!("unsupported prepayment_mode: {s:?}"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ModelSpec {
    pub code: String,
    pub monthly_rate: f64,
    #[serde(default)]
    pub parameters: BTreeMap<String, f64>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PrepaymentConfig {
    pub mode: PrepaymentMode,
    pub models: Vec<ModelSpec>,
}

#[derive(Clone, Copy, Debug)]
pub struct PrepaymentContext {
    pub date: Date,
    pub period_start: Date,
    pub annual_rate: f64,
    pub balance_after_scheduled: f64,
}

/// New models can inspect every deal field and accept their own numeric parameters.
pub trait PrepaymentModel: Send + Sync {
    fn monthly_rate(&self, deal: &Deal, spec: &ModelSpec, ctx: &PrepaymentContext) -> Result<f64>;
}

#[derive(Default)]
pub struct ModelRegistry {
    models: HashMap<String, Arc<dyn PrepaymentModel>>,
}

impl ModelRegistry {
    pub fn register(&mut self, code: impl Into<String>, model: impl PrepaymentModel + 'static) {
        self.models
            .insert(code.into().to_ascii_uppercase(), Arc::new(model));
    }

    pub fn validate(&self, cfg: &PrepaymentConfig) -> Result<()> {
        if cfg.models.is_empty() {
            bail!("prepayment_models must not be empty");
        }
        let mut total = 0.0;
        for spec in &cfg.models {
            if !self.models.contains_key(&spec.code.to_ascii_uppercase()) {
                bail!("unknown prepayment model: {:?}", spec.code);
            }
            check_rate(spec.monthly_rate)?;
            if spec.parameters.values().any(|v| !v.is_finite()) {
                bail!("prepayment model parameters must be finite");
            }
            total += spec.monthly_rate;
        }
        check_rate(total)
    }

    pub fn amount(&self, deal: &Deal, ctx: &PrepaymentContext) -> Result<f64> {
        let Some(cfg) = &deal.prepayment else {
            return Ok(0.0);
        };
        let mut monthly = 0.0;
        for spec in &cfg.models {
            let model = self
                .models
                .get(&spec.code.to_ascii_uppercase())
                .ok_or_else(|| Error::new(format!("unknown prepayment model: {:?}", spec.code)))?;
            let value = model.monthly_rate(deal, spec, ctx)?;
            check_rate(value)?;
            monthly += value;
        }
        check_rate(monthly)?;
        let fraction = 1.0 - (1.0 - monthly).powf(payment_months(deal, ctx)?);
        Ok(ctx.balance_after_scheduled * fraction.clamp(0.0, 1.0))
    }
}

fn check_rate(rate: f64) -> Result<()> {
    if !rate.is_finite() || !(0.0..=MAX_MONTHLY_RATE + 1e-12).contains(&rate) {
        bail!("combined monthly prepayment rate must be between 0 and 0.02, got {rate}");
    }
    Ok(())
}

fn payment_months(deal: &Deal, ctx: &PrepaymentContext) -> Result<f64> {
    if let Some(rule) = &deal.principal_rule {
        if matches!(rule.period, Some(Period::Months(_))) {
            let day = rule
                .day_num
                .or_else(|| rule.start_date.map(|d| d.day() as i32));
            if let Some(day) = day {
                // Clipping February must preserve one contractual month when the
                // following payment returns to day 30/31.
                if correct_date(day, ctx.period_start)? == ctx.period_start
                    && correct_date(day, ctx.date)? == ctx.date
                {
                    return Ok(((ctx.date.year() - ctx.period_start.year()) * 12
                        + ctx.date.month() as i32
                        - ctx.period_start.month() as i32)
                        .max(0) as f64);
                }
            }
        }
    }
    Ok(calendar_months(ctx.period_start, ctx.date))
}

pub fn calendar_months(start: Date, end: Date) -> f64 {
    if end <= start {
        return 0.0;
    }
    let mut months = (end.year() - start.year()) * 12 + end.month() as i32 - start.month() as i32;
    if start.add_months(months) > end {
        months -= 1;
    }
    let anchor = start.add_months(months);
    let next = start.add_months(months + 1);
    months as f64 + anchor.days_until(end) as f64 / anchor.days_until(next) as f64
}

struct Constant;
impl PrepaymentModel for Constant {
    fn monthly_rate(
        &self,
        _deal: &Deal,
        spec: &ModelSpec,
        _ctx: &PrepaymentContext,
    ) -> Result<f64> {
        if !spec.parameters.is_empty() {
            bail!("constant prepayment model accepts no parameters");
        }
        Ok(spec.monthly_rate)
    }
}

struct RateSensitive;
impl PrepaymentModel for RateSensitive {
    fn monthly_rate(&self, _deal: &Deal, spec: &ModelSpec, ctx: &PrepaymentContext) -> Result<f64> {
        let parameter = |key: &str| {
            spec.parameters
                .get(key)
                .copied()
                .ok_or_else(|| Error::new(format!("rate_sensitive requires {key}")))
        };
        if spec
            .parameters
            .keys()
            .any(|k| k != "reference_rate" && k != "sensitivity")
        {
            bail!("unsupported rate_sensitive parameter");
        }
        Ok((spec.monthly_rate
            + parameter("sensitivity")? * (ctx.annual_rate - parameter("reference_rate")?))
        .max(0.0))
    }
}

pub static DEFAULT_MODELS: LazyLock<ModelRegistry> = LazyLock::new(|| {
    let mut registry = ModelRegistry::default();
    registry.register("CONSTANT", Constant);
    registry.register("RATE_SENSITIVE", RateSensitive);
    // Legacy dataset labels are aliases, not calibrated product-specific models.
    for code in [
        "PREPAYMENT_CONSUMER",
        "PREPAYMENT_MORTGAGE",
        "PREPAYMENT_AUTO",
        "PREPAYMENT_MR8_CRED",
        "PREPAYMENT_MR8_DEP",
    ] {
        registry.register(code, Constant);
    }
    registry
});
