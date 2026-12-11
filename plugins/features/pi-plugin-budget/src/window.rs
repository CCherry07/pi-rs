use chrono::{DateTime, Datelike, Days, Local, LocalResult, Months, NaiveDate, TimeZone, Utc};

use crate::config::{BudgetRule, WindowRule};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BudgetTimezone {
    Local,
    Iana(chrono_tz::Tz),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveCycle {
    pub start_ms: i64,
    pub end_exclusive_ms: i64,
    pub start_label: String,
    pub end_label: String,
    pub window_bounds: Option<(i64, i64)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolvedCycle {
    Scheduled {
        starts_at_ms: i64,
        start_label: String,
    },
    Active(ActiveCycle),
    Expired {
        starts_at_ms: i64,
        ended_label: String,
    },
}

pub fn resolve_timezone(timezone: Option<&str>) -> Result<BudgetTimezone, String> {
    match timezone {
        None => Ok(BudgetTimezone::Local),
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Err("timezone must not be empty when specified".to_string());
            }
            trimmed
                .parse::<chrono_tz::Tz>()
                .map(BudgetTimezone::Iana)
                .map_err(|_| format!("unknown IANA timezone '{trimmed}'"))
        }
    }
}

pub fn resolve_rule_cycle(
    rule: &BudgetRule,
    tz: BudgetTimezone,
    now_ms: i64,
) -> Result<ResolvedCycle, String> {
    match (parse_date_only(&rule.start), parse_date_only(&rule.end)) {
        (Some(start_date), Some(end_date)) => resolve_date_only_cycle(
            start_date,
            end_date,
            rule.auto_renew,
            rule.window.as_ref(),
            tz,
            now_ms,
        ),
        (None, None) => resolve_timestamp_cycle(
            &rule.start,
            &rule.end,
            rule.auto_renew,
            rule.window.as_ref(),
            now_ms,
        ),
        _ => Err(format!(
            "start ('{}') and end ('{}') must both be YYYY-MM-DD dates or both be RFC3339 timestamps",
            rule.start, rule.end
        )),
    }
}

fn parse_date_only(raw: &str) -> Option<NaiveDate> {
    let trimmed = raw.trim();
    if trimmed.len() != 10 {
        return None;
    }
    NaiveDate::parse_from_str(trimmed, "%Y-%m-%d").ok()
}

fn resolve_date_only_cycle(
    start_date: NaiveDate,
    end_date: NaiveDate,
    auto_renew: bool,
    window: Option<&WindowRule>,
    tz: BudgetTimezone,
    now_ms: i64,
) -> Result<ResolvedCycle, String> {
    if start_date > end_date {
        return Err(format!(
            "start date ({start_date}) must not be after end date ({end_date})"
        ));
    }
    let end_plus_one = end_date
        .checked_add_days(Days::new(1))
        .ok_or_else(|| format!("end date {end_date} overflows calendar range"))?;

    let initial_start_ms = local_midnight_ms(start_date, tz)?;
    let initial_end_excl_ms = local_midnight_ms(end_plus_one, tz)?;
    if initial_start_ms >= initial_end_excl_ms {
        return Err(format!(
            "start ({start_date}) must precede end ({end_date})"
        ));
    }

    if now_ms < initial_start_ms {
        return Ok(ResolvedCycle::Scheduled {
            starts_at_ms: initial_start_ms,
            start_label: format_date(start_date),
        });
    }

    if !auto_renew {
        if now_ms >= initial_end_excl_ms {
            return Ok(ResolvedCycle::Expired {
                starts_at_ms: initial_start_ms,
                ended_label: format_date(end_date),
            });
        }
        return Ok(ResolvedCycle::Active(build_active_cycle(
            initial_start_ms,
            initial_end_excl_ms,
            format_date(start_date),
            format_date(end_date),
            window,
            now_ms,
        )));
    }

    let now_date = local_date_at(now_ms, tz)?;
    let is_calendar_month = start_date
        .checked_add_months(Months::new(1))
        .is_some_and(|next_month| next_month == end_plus_one);

    let (cycle_start_date, cycle_end_excl_date, cycle_start_ms, cycle_end_excl_ms) =
        if is_calendar_month {
            resolve_calendar_month_period(start_date, now_date, now_ms, tz)?
        } else {
            let span_days = (end_plus_one - start_date).num_days();
            resolve_day_span_period(start_date, span_days, now_date, now_ms, tz)?
        };

    let inclusive_end_date = cycle_end_excl_date
        .checked_sub_days(Days::new(1))
        .ok_or_else(|| "cycle end date underflow".to_string())?;

    Ok(ResolvedCycle::Active(build_active_cycle(
        cycle_start_ms,
        cycle_end_excl_ms,
        format_date(cycle_start_date),
        format_date(inclusive_end_date),
        window,
        now_ms,
    )))
}

fn resolve_calendar_month_period(
    anchor_start: NaiveDate,
    now_date: NaiveDate,
    now_ms: i64,
    tz: BudgetTimezone,
) -> Result<(NaiveDate, NaiveDate, i64, i64), String> {
    let approx_months = (now_date.year() - anchor_start.year()) * 12
        + (now_date.month() as i32 - anchor_start.month() as i32);
    let mut k = u32::try_from(approx_months.max(0)).unwrap_or(0);

    loop {
        let start_d = anchor_start
            .checked_add_months(Months::new(k))
            .ok_or_else(|| "calendar month rollover overflow".to_string())?;
        let end_excl_d = anchor_start
            .checked_add_months(Months::new(k + 1))
            .ok_or_else(|| "calendar month rollover overflow".to_string())?;
        let start_ms = local_midnight_ms(start_d, tz)?;
        let end_excl_ms = local_midnight_ms(end_excl_d, tz)?;
        if now_ms < start_ms && k > 0 {
            k -= 1;
            continue;
        }
        if now_ms >= end_excl_ms {
            k = k
                .checked_add(1)
                .ok_or_else(|| "calendar month index overflow".to_string())?;
            continue;
        }
        return Ok((start_d, end_excl_d, start_ms, end_excl_ms));
    }
}

fn resolve_day_span_period(
    anchor_start: NaiveDate,
    span_days: i64,
    now_date: NaiveDate,
    now_ms: i64,
    tz: BudgetTimezone,
) -> Result<(NaiveDate, NaiveDate, i64, i64), String> {
    let elapsed_days = (now_date - anchor_start).num_days().max(0);
    let mut k = u64::try_from(elapsed_days / span_days).unwrap_or(0);
    let span_u64 = u64::try_from(span_days).map_err(|_| "invalid day span".to_string())?;

    loop {
        let start_offset = k
            .checked_mul(span_u64)
            .ok_or_else(|| "day span rollover overflow".to_string())?;
        let end_offset = start_offset
            .checked_add(span_u64)
            .ok_or_else(|| "day span rollover overflow".to_string())?;
        let start_d = anchor_start
            .checked_add_days(Days::new(start_offset))
            .ok_or_else(|| "day span date overflow".to_string())?;
        let end_excl_d = anchor_start
            .checked_add_days(Days::new(end_offset))
            .ok_or_else(|| "day span date overflow".to_string())?;
        let start_ms = local_midnight_ms(start_d, tz)?;
        let end_excl_ms = local_midnight_ms(end_excl_d, tz)?;
        if now_ms < start_ms && k > 0 {
            k -= 1;
            continue;
        }
        if now_ms >= end_excl_ms {
            k = k
                .checked_add(1)
                .ok_or_else(|| "day span index overflow".to_string())?;
            continue;
        }
        return Ok((start_d, end_excl_d, start_ms, end_excl_ms));
    }
}

fn resolve_timestamp_cycle(
    raw_start: &str,
    raw_end: &str,
    auto_renew: bool,
    window: Option<&WindowRule>,
    now_ms: i64,
) -> Result<ResolvedCycle, String> {
    let start_dt = DateTime::parse_from_rfc3339(raw_start.trim())
        .map_err(|err| format!("invalid start timestamp '{raw_start}': {err}"))?;
    let end_dt = DateTime::parse_from_rfc3339(raw_end.trim())
        .map_err(|err| format!("invalid end timestamp '{raw_end}': {err}"))?;
    let start_ms = start_dt.timestamp_millis();
    let end_excl_ms = end_dt.timestamp_millis();
    if start_ms >= end_excl_ms {
        return Err(format!(
            "start timestamp ({raw_start}) must precede end timestamp ({raw_end})"
        ));
    }
    if now_ms < start_ms {
        return Ok(ResolvedCycle::Scheduled {
            starts_at_ms: start_ms,
            start_label: raw_start.trim().to_string(),
        });
    }
    if !auto_renew {
        if now_ms >= end_excl_ms {
            return Ok(ResolvedCycle::Expired {
                starts_at_ms: start_ms,
                ended_label: raw_end.trim().to_string(),
            });
        }
        return Ok(ResolvedCycle::Active(build_active_cycle(
            start_ms,
            end_excl_ms,
            raw_start.trim().to_string(),
            raw_end.trim().to_string(),
            window,
            now_ms,
        )));
    }
    let span_ms = end_excl_ms - start_ms;
    let k = (now_ms - start_ms) / span_ms;
    let cycle_start_ms = start_ms
        .checked_add(
            k.checked_mul(span_ms)
                .ok_or("timestamp rollover overflow")?,
        )
        .ok_or("timestamp rollover overflow")?;
    let cycle_end_excl_ms = cycle_start_ms
        .checked_add(span_ms)
        .ok_or("timestamp rollover overflow")?;
    let offset = *start_dt.offset();
    let c_start_label = DateTime::<Utc>::from_timestamp_millis(cycle_start_ms)
        .ok_or("timestamp out of range")?
        .with_timezone(&offset)
        .to_rfc3339();
    let c_end_label = DateTime::<Utc>::from_timestamp_millis(cycle_end_excl_ms)
        .ok_or("timestamp out of range")?
        .with_timezone(&offset)
        .to_rfc3339();
    Ok(ResolvedCycle::Active(build_active_cycle(
        cycle_start_ms,
        cycle_end_excl_ms,
        c_start_label,
        c_end_label,
        window,
        now_ms,
    )))
}

fn build_active_cycle(
    start_ms: i64,
    end_exclusive_ms: i64,
    start_label: String,
    end_label: String,
    window: Option<&WindowRule>,
    now_ms: i64,
) -> ActiveCycle {
    let window_bounds = window.map(|win| {
        let win_end = now_ms.min(end_exclusive_ms);
        let win_start = start_ms.max(win_end.saturating_sub(win.length.ms()));
        (win_start, win_end)
    });
    ActiveCycle {
        start_ms,
        end_exclusive_ms,
        start_label,
        end_label,
        window_bounds,
    }
}

fn format_date(date: NaiveDate) -> String {
    date.format("%Y-%m-%d").to_string()
}

fn local_date_at(now_ms: i64, tz: BudgetTimezone) -> Result<NaiveDate, String> {
    let utc = DateTime::<Utc>::from_timestamp_millis(now_ms)
        .ok_or_else(|| format!("timestamp {now_ms} out of range"))?;
    Ok(match tz {
        BudgetTimezone::Local => utc.with_timezone(&Local).date_naive(),
        BudgetTimezone::Iana(zone) => utc.with_timezone(&zone).date_naive(),
    })
}

fn local_midnight_ms(date: NaiveDate, tz: BudgetTimezone) -> Result<i64, String> {
    match tz {
        BudgetTimezone::Local => resolve_local_start_of_day(&Local, date),
        BudgetTimezone::Iana(zone) => resolve_local_start_of_day(&zone, date),
    }
}

fn resolve_local_start_of_day<Tz: TimeZone>(tz: &Tz, date: NaiveDate) -> Result<i64, String> {
    for minute_offset in 0..180_u32 {
        let hour = minute_offset / 60;
        let minute = minute_offset % 60;
        let Some(naive) = date.and_hms_opt(hour, minute, 0) else {
            continue;
        };
        match tz.from_local_datetime(&naive) {
            LocalResult::Single(dt) => return Ok(dt.timestamp_millis()),
            LocalResult::Ambiguous(earliest, _) => return Ok(earliest.timestamp_millis()),
            LocalResult::None => continue,
        }
    }
    Err(format!("could not resolve start of day for {date}"))
}

#[cfg(test)]
mod tests {
    use chrono::DateTime;

    use super::*;
    use crate::config::{WindowDuration, WindowRule};

    fn ts(rfc3339: &str) -> i64 {
        DateTime::parse_from_rfc3339(rfc3339)
            .unwrap()
            .timestamp_millis()
    }

    #[test]
    fn date_only_double_inclusive_converts_to_half_open_midnight() {
        let rule = BudgetRule {
            start: "2026-12-01".into(),
            end: "2026-12-31".into(),
            auto_renew: true,
            limit_usd: 200.0,
            window: None,
        };
        let tz = BudgetTimezone::Iana(chrono_tz::Asia::Shanghai);
        let resolved = resolve_rule_cycle(&rule, tz, ts("2026-12-31T23:59:59.999+08:00")).unwrap();
        assert_eq!(
            resolved,
            ResolvedCycle::Active(ActiveCycle {
                start_ms: ts("2026-12-01T00:00:00+08:00"),
                end_exclusive_ms: ts("2027-01-01T00:00:00+08:00"),
                start_label: "2026-12-01".into(),
                end_label: "2026-12-31".into(),
                window_bounds: None,
            })
        );
    }

    #[test]
    fn sliding_window_clamps_to_cycle_start_so_prior_cycle_spend_never_bleeds() {
        let rule = BudgetRule {
            start: "2026-12-01".into(),
            end: "2026-12-31".into(),
            auto_renew: true,
            limit_usd: 200.0,
            window: Some(WindowRule {
                length: WindowDuration::parse("7d").unwrap(),
                limit_usd: 30.0,
            }),
        };
        let tz = BudgetTimezone::Iana(chrono_tz::Asia::Shanghai);
        let now = ts("2026-12-03T12:00:00+08:00");
        let ResolvedCycle::Active(cycle) = resolve_rule_cycle(&rule, tz, now).unwrap() else {
            panic!("expected active cycle");
        };
        assert_eq!(
            cycle.window_bounds,
            Some((ts("2026-12-01T00:00:00+08:00"), now))
        );

        let mid_month = ts("2026-12-15T12:00:00+08:00");
        let ResolvedCycle::Active(cycle_mid) = resolve_rule_cycle(&rule, tz, mid_month).unwrap()
        else {
            panic!("expected active cycle");
        };
        assert_eq!(
            cycle_mid.window_bounds,
            Some((ts("2026-12-08T12:00:00+08:00"), mid_month))
        );
    }

    #[test]
    fn calendar_month_autorenew_preserves_31st_anchor_across_february() {
        let tz = BudgetTimezone::Iana(chrono_tz::Asia::Shanghai);
        // Case A: 1st..31st full calendar month rolls 01/01..01/31 -> 02/01..02/28 -> 03/01..03/31 -> leap 2028-02-01..2028-02-29
        let full_month = BudgetRule {
            start: "2027-01-01".into(),
            end: "2027-01-31".into(),
            auto_renew: true,
            limit_usd: 200.0,
            window: None,
        };
        let ResolvedCycle::Active(feb) =
            resolve_rule_cycle(&full_month, tz, ts("2027-02-15T10:00:00+08:00")).unwrap()
        else {
            panic!("expected active feb cycle");
        };
        assert_eq!(feb.start_label, "2027-02-01");
        assert_eq!(feb.end_label, "2027-02-28");
        assert_eq!(feb.end_exclusive_ms, ts("2027-03-01T00:00:00+08:00"));

        let ResolvedCycle::Active(mar) =
            resolve_rule_cycle(&full_month, tz, ts("2027-03-31T18:00:00+08:00")).unwrap()
        else {
            panic!("expected active mar cycle");
        };
        assert_eq!(mar.start_label, "2027-03-01");
        assert_eq!(mar.end_label, "2027-03-31");
        assert_eq!(mar.end_exclusive_ms, ts("2027-04-01T00:00:00+08:00"));

        let ResolvedCycle::Active(leap_feb) =
            resolve_rule_cycle(&full_month, tz, ts("2028-02-29T12:00:00+08:00")).unwrap()
        else {
            panic!("expected active leap feb cycle");
        };
        assert_eq!(leap_feb.start_label, "2028-02-01");
        assert_eq!(leap_feb.end_label, "2028-02-29");
        assert_eq!(leap_feb.end_exclusive_ms, ts("2028-03-01T00:00:00+08:00"));

        // Case B: Billing day 31st..Feb 27th -> next period restores 31st (Feb 28..Mar 30 -> Mar 31..Apr 29)
        let anchor_31 = BudgetRule {
            start: "2027-01-31".into(),
            end: "2027-02-27".into(),
            auto_renew: true,
            limit_usd: 200.0,
            window: None,
        };
        let ResolvedCycle::Active(period2) =
            resolve_rule_cycle(&anchor_31, tz, ts("2027-03-10T00:00:00+08:00")).unwrap()
        else {
            panic!("expected period 2");
        };
        assert_eq!(period2.start_label, "2027-02-28");
        assert_eq!(period2.end_label, "2027-03-30");

        let ResolvedCycle::Active(period3) =
            resolve_rule_cycle(&anchor_31, tz, ts("2027-04-01T00:00:00+08:00")).unwrap()
        else {
            panic!("expected period 3");
        };
        assert_eq!(period3.start_label, "2027-03-31");
        assert_eq!(period3.end_label, "2027-04-29");
    }

    #[test]
    fn dst_transition_keeps_local_midnight_on_day_span_rollover() {
        let tz = BudgetTimezone::Iana(chrono_tz::America::New_York);
        let rule = BudgetRule {
            start: "2026-03-05".into(),
            end: "2026-03-11".into(),
            auto_renew: true,
            limit_usd: 50.0,
            window: None,
        };
        // 2026-03-08 springs forward in New_York (-05:00 -> -04:00). Next 7d cycle starts 2026-03-12 00:00 EDT.
        let ResolvedCycle::Active(next) =
            resolve_rule_cycle(&rule, tz, ts("2026-03-12T00:30:00-04:00")).unwrap()
        else {
            panic!("expected active cycle after DST");
        };
        assert_eq!(next.start_label, "2026-03-12");
        assert_eq!(next.end_label, "2026-03-18");
        assert_eq!(next.start_ms, ts("2026-03-12T00:00:00-04:00"));
        assert_eq!(next.end_exclusive_ms, ts("2026-03-19T00:00:00-04:00"));
    }

    #[test]
    fn one_shot_autorenew_false_fails_closed_as_expired_and_before_start_is_scheduled() {
        let tz = BudgetTimezone::Iana(chrono_tz::Asia::Shanghai);
        let rule = BudgetRule {
            start: "2026-12-01".into(),
            end: "2026-12-31".into(),
            auto_renew: false,
            limit_usd: 200.0,
            window: None,
        };
        assert_eq!(
            resolve_rule_cycle(&rule, tz, ts("2026-11-30T23:59:59+08:00")).unwrap(),
            ResolvedCycle::Scheduled {
                starts_at_ms: ts("2026-12-01T00:00:00+08:00"),
                start_label: "2026-12-01".into(),
            }
        );
        assert_eq!(
            resolve_rule_cycle(&rule, tz, ts("2027-01-01T00:00:00+08:00")).unwrap(),
            ResolvedCycle::Expired {
                starts_at_ms: ts("2026-12-01T00:00:00+08:00"),
                ended_label: "2026-12-31".into(),
            }
        );
    }

    #[test]
    fn rfc3339_timestamps_use_direct_half_open_bounds() {
        let tz = BudgetTimezone::Iana(chrono_tz::Asia::Shanghai);
        let rule = BudgetRule {
            start: "2026-12-01T09:00:00+08:00".into(),
            end: "2026-12-08T09:00:00+08:00".into(),
            auto_renew: false,
            limit_usd: 50.0,
            window: None,
        };
        assert!(matches!(
            resolve_rule_cycle(&rule, tz, ts("2026-12-08T08:59:59+08:00")).unwrap(),
            ResolvedCycle::Active(_)
        ));
        assert!(matches!(
            resolve_rule_cycle(&rule, tz, ts("2026-12-08T09:00:00+08:00")).unwrap(),
            ResolvedCycle::Expired { .. }
        ));
    }
}
