use crate::domain::dates::Period;
use crate::domain::error::{bail, Result};
use crate::domain::model::{CalculationWarning, Deal, Discriminator, RateSpec, RateType};

pub(crate) fn simple_prepayment_warning() -> CalculationWarning {
    CalculationWarning {
        code: "simple_prepayment_ignored".into(),
        field: "prepayment".into(),
        message: "SIMPLE does not support behavioral prepayment in this sprint; settings ignored"
            .into(),
    }
}

pub fn normalize_deal(deal: &Deal) -> Result<Deal> {
    let mut deal = deal.clone();
    if deal.deal_date > deal.report_date {
        bail!("deal_date is after report_date");
    }
    if deal.maturity_date <= deal.report_date {
        bail!("maturity_date must be after report_date");
    }
    if deal.currency.trim().is_empty() {
        bail!("currency_id is empty");
    }
    finite("current_principal_amt", deal.outstanding_principal)?;
    for (name, value) in [
        ("start_principal_amt", deal.start_principal),
        ("accrued_interest", deal.accrued_interest),
    ] {
        if let Some(value) = value {
            finite(name, value)?;
        }
    }
    validate_rate(&deal.rate_spec)?;
    if let Some(sub) = &deal.sub_rate_spec {
        validate_rate(sub)?;
    }
    if let Some(rule) = &deal.principal_rule {
        validate_rule(rule)?;
    }
    for p in &deal.principal_payments {
        finite("principal_payment", p.amount)?;
        if p.date > deal.maturity_date {
            bail!("principal payment is after maturity");
        }
        if p.amount * deal.outstanding_principal.signum() < 0.0 {
            bail!("principal payment has opposite sign to balance");
        }
    }
    if deal
        .interest_payment_dates
        .iter()
        .any(|d| *d > deal.maturity_date)
    {
        bail!("interest payment is after maturity");
    }
    if deal.discriminator == Discriminator::Simple
        && (deal.behavior_model.is_some() || deal.prepayment.is_some())
    {
        deal.warnings.push(simple_prepayment_warning());
        deal.behavior_model = None;
        deal.prepayment = None;
    }
    if deal.behavior_model.is_some() && deal.prepayment.is_none() {
        bail!("behavior_model_cd requires prepayment_rate_monthly and prepayment_mode (or prepayment_models)");
    }
    // With nonnegative rates, accrued interest follows the asset/liability sign.
    if deal.rate_spec.interest_rate >= 0.0
        && deal
            .accrued_interest
            .is_some_and(|a| a * deal.outstanding_principal < 0.0)
    {
        deal.warnings.push(CalculationWarning {
            code: "accrued_interest_reset".into(),
            field: "accrued_interest".into(),
            message: format!(
                "invalid accrued_interest {:?} replaced with null and recalculated",
                deal.accrued_interest
            ),
        });
        deal.accrued_interest = None;
    }
    let requested: f64 = deal
        .principal_payments
        .iter()
        .filter(|p| p.date > deal.report_date)
        .map(|p| p.amount.abs())
        .sum();
    if requested > deal.outstanding_principal.abs() + 1e-6 {
        deal.warnings.push(CalculationWarning {
            code: "principal_capped".into(), field: "principal_payment".into(),
            message: "explicit principal payments exceed the balance; payments are capped at the remaining debt".into(),
        });
    }
    if deal
        .principal_rule
        .as_ref()
        .and_then(|r| r.period)
        .is_none()
    {
        let mut dates: Vec<_> = deal
            .principal_payments
            .iter()
            .filter(|p| p.date > deal.report_date)
            .map(|p| p.date)
            .collect();
        dates.push(deal.maturity_date);
        dates.sort();
        dates.dedup();
        warn_close(&mut deal.warnings, &dates, "principal_payment");
    }
    if !deal.interest_payment_dates.is_empty() {
        let mut dates = deal.interest_payment_dates.clone();
        dates.push(deal.maturity_date);
        dates.sort();
        dates.dedup();
        warn_close(&mut deal.warnings, &dates, "interest_payment");
    }
    let mut unique = Vec::new();
    deal.warnings.retain(|w| {
        if unique.contains(w) {
            false
        } else {
            unique.push(w.clone());
            true
        }
    });
    Ok(deal)
}

fn warn_close(
    warnings: &mut Vec<CalculationWarning>,
    dates: &[crate::domain::dates::Date],
    field: &str,
) {
    use crate::domain::dates::DateExt;
    if dates.len() >= 2 && dates[dates.len() - 2].add_months(1) > dates[dates.len() - 1] {
        warnings.push(CalculationWarning { code: "explicit_close_dates".into(), field: field.into(), message: "close final explicit dates are retained because the contractual irregular schedule is authoritative".into() });
    }
}

fn finite(name: &str, value: f64) -> Result<()> {
    if !value.is_finite() {
        bail!("{name} must be finite");
    }
    Ok(())
}

fn validate_rule(rule: &crate::domain::dates::ScheduleRule) -> Result<()> {
    if matches!(rule.period, Some(Period::Months(n)) if n>12_000)
        || matches!(rule.period, Some(Period::Days(n)) if n>366_000)
    {
        bail!("schedule period is too large");
    }
    if matches!(rule.period, Some(Period::Months(0) | Period::Days(0))) {
        bail!("schedule period must be positive");
    }
    if matches!(rule.period, Some(Period::Months(_) | Period::Days(_))) && rule.start_date.is_none()
    {
        bail!("schedule start date is required");
    }
    if rule
        .day_num
        .is_some_and(|d| d != -1 && !(1..=31).contains(&d))
    {
        bail!("invalid schedule day number");
    }
    if matches!(rule.period, Some(Period::Days(_))) && rule.day_num.is_some() {
        bail!("day_num is not supported for day periods");
    }
    Ok(())
}

fn validate_rate(spec: &RateSpec) -> Result<()> {
    finite("interest_rate", spec.interest_rate)?;
    for (name, value) in [
        ("cap", spec.cap),
        ("floor", spec.floor),
        ("coefficient", spec.coefficient),
        ("indicator_rate", spec.indicator_rate),
    ] {
        if let Some(value) = value {
            finite(name, value)?;
        }
    }
    if matches!((spec.floor,spec.cap),(Some(f),Some(c)) if f > c) {
        bail!("floor exceeds cap");
    }
    if spec.rate_type == RateType::Float
        && spec.indicator.is_none()
        && spec.indicator_rate.is_none()
    {
        bail!("FLOAT rate has neither an indicator nor base_indicator_rate");
    }
    for r in spec.rate_schedule.iter().chain(&spec.fixed_rate_schedule) {
        finite("scheduled_rate", r.rate)?;
    }
    for rule in [&spec.payment_rule, &spec.repricing_rule]
        .into_iter()
        .flatten()
    {
        validate_rule(rule)?;
    }
    Ok(())
}
