use std::sync::Arc;

use pi_plugin::{
    Command, CommandContext, CommandError, CommandOutcome, CommandSpec, NoticeLevel,
    PresentationMode, UiNotification,
};

use crate::config::{BudgetConfig, BudgetRule, WindowDuration, WindowRule};
use crate::service::BudgetService;

pub struct BudgetCommand {
    service: Arc<BudgetService>,
}

impl BudgetCommand {
    pub fn new(service: Arc<BudgetService>) -> Self {
        Self { service }
    }

    pub fn execute_text(
        &self,
        arguments: &str,
        active_provider: Option<&str>,
    ) -> Result<(String, Option<String>), String> {
        let tokens: Vec<&str> = arguments.split_whitespace().collect();
        let message = match tokens.first().copied() {
            None | Some("status") => self.service.status_report()?,
            Some("on") => {
                self.service.config_store().update(&mut |cfg| {
                    if !cfg.has_rules() {
                        return Err(
                            "no budget rules configured yet; run /budget set <usd> --from YYYY-MM-DD --to YYYY-MM-DD"
                                .to_string(),
                        );
                    }
                    cfg.enabled = true;
                    Ok(())
                })?;
                self.service.notify_limit_updated();
                "Budget gate enabled.".to_string()
            }
            Some("off") => {
                self.service.config_store().update(&mut |cfg| {
                    cfg.enabled = false;
                    Ok(())
                })?;
                "Budget gate disabled.".to_string()
            }
            Some("set") => self.handle_set(&tokens[1..])?,
            Some("window") => self.handle_window(&tokens[1..])?,
            Some("limit") => self.handle_limit(&tokens[1..])?,
            Some("sync") => self.handle_sync(&tokens[1..])?,
            Some("help") | Some("--help") | Some("-h") => usage_help(),
            Some(other) => {
                return Err(format!(
                    "unknown /budget subcommand '{other}'.\n{}",
                    usage_help()
                ));
            }
        };
        let status = self.service.footer_status_text(active_provider);
        Ok((message, status))
    }

    fn handle_set(&self, args: &[&str]) -> Result<String, String> {
        let Some(&usd_raw) = args.first() else {
            return Err(
                "usage: /budget set <usd> --from <YYYY-MM-DD> --to <YYYY-MM-DD> [--window <dur>:<usd>] [--no-renew] [--provider <id>]"
                    .to_string(),
            );
        };
        let limit_usd = parse_nonnegative_usd(usd_raw, "cycle limit")?;
        let mut from: Option<String> = None;
        let mut to: Option<String> = None;
        let mut window: Option<WindowRule> = None;
        let mut auto_renew = true;
        let mut provider: Option<String> = None;

        let mut i = 1;
        while i < args.len() {
            match args[i] {
                "--from" => {
                    i += 1;
                    from = Some(
                        args.get(i)
                            .ok_or("missing value after --from")?
                            .to_string(),
                    );
                }
                "--to" => {
                    i += 1;
                    to = Some(args.get(i).ok_or("missing value after --to")?.to_string());
                }
                "--window" => {
                    i += 1;
                    let spec = *args.get(i).ok_or("missing <dur>:<usd> after --window")?;
                    let (dur_str, win_usd_str) = spec.split_once(':').ok_or_else(|| {
                        format!("invalid --window '{spec}': expected '<dur>:<usd>' (e.g. 7d:30)")
                    })?;
                    window = Some(WindowRule {
                        length: WindowDuration::parse(dur_str)?,
                        limit_usd: parse_nonnegative_usd(win_usd_str, "window limit")?,
                    });
                }
                "--no-renew" => auto_renew = false,
                "--provider" => {
                    i += 1;
                    provider = Some(
                        args.get(i)
                            .ok_or("missing provider id after --provider")?
                            .to_string(),
                    );
                }
                flag => return Err(format!("unknown flag '{flag}' for /budget set")),
            }
            i += 1;
        }

        let start = from.ok_or("missing --from <YYYY-MM-DD>")?;
        let end = to.ok_or("missing --to <YYYY-MM-DD>")?;
        let rule = BudgetRule {
            start: start.clone(),
            end: end.clone(),
            auto_renew,
            limit_usd,
            window: window.clone(),
        };
        let scope_label = match &provider {
            Some(p) => format!("provider '{p}'"),
            None => "global".to_string(),
        };

        self.service.config_store().update(&mut |cfg| {
            cfg.enabled = true;
            match &provider {
                Some(p) => {
                    cfg.providers.insert(p.clone(), rule.clone());
                }
                None => {
                    cfg.global = Some(rule.clone());
                }
            }
            Ok(())
        })?;
        self.service.notify_limit_updated();

        let win_desc = match window {
            Some(w) => format!(", {} window ${:.2}", w.length, w.limit_usd),
            None => String::new(),
        };
        Ok(format!(
            "Configured {scope_label} budget: ${limit_usd:.2} ({start} ~ {end}, autoRenew={auto_renew}{win_desc})."
        ))
    }

    fn handle_window(&self, args: &[&str]) -> Result<String, String> {
        let Some(&first) = args.first() else {
            return Err(
                "usage: /budget window <usd> [--length <dur>] [--provider <id>] | /budget window off [--provider <id>]"
                    .to_string(),
            );
        };
        if first == "off" {
            let mut provider: Option<String> = None;
            let mut i = 1;
            while i < args.len() {
                match args[i] {
                    "--provider" => {
                        i += 1;
                        provider = Some(
                            args.get(i)
                                .ok_or("missing provider id after --provider")?
                                .to_string(),
                        );
                    }
                    flag => return Err(format!("unknown flag '{flag}' for /budget window off")),
                }
                i += 1;
            }
            let scope_label = scope_label(provider.as_deref());
            self.service.config_store().update(&mut |cfg| {
                let rule = target_rule_mut(cfg, provider.as_deref())?;
                rule.window = None;
                Ok(())
            })?;
            self.service.notify_limit_updated();
            return Ok(format!("Removed sliding pacing window for {scope_label}."));
        }

        let limit_usd = parse_nonnegative_usd(first, "window limit")?;
        let mut length_override: Option<WindowDuration> = None;
        let mut provider: Option<String> = None;
        let mut i = 1;
        while i < args.len() {
            match args[i] {
                "--length" => {
                    i += 1;
                    let raw = *args.get(i).ok_or("missing duration after --length")?;
                    length_override = Some(WindowDuration::parse(raw)?);
                }
                "--provider" => {
                    i += 1;
                    provider = Some(
                        args.get(i)
                            .ok_or("missing provider id after --provider")?
                            .to_string(),
                    );
                }
                flag => return Err(format!("unknown flag '{flag}' for /budget window")),
            }
            i += 1;
        }

        let mut chosen_len = WindowDuration::parse("7d").unwrap();
        self.service.config_store().update(&mut |cfg| {
            let rule = target_rule_mut(cfg, provider.as_deref())?;
            let length = length_override
                .or_else(|| rule.window.as_ref().map(|w| w.length))
                .unwrap_or_else(|| WindowDuration::parse("7d").unwrap());
            chosen_len = length;
            rule.window = Some(WindowRule { length, limit_usd });
            Ok(())
        })?;
        self.service.notify_limit_updated();
        Ok(format!(
            "Updated {} {} sliding pacing window limit to ${limit_usd:.2}.",
            scope_label(provider.as_deref()),
            chosen_len
        ))
    }

    fn handle_limit(&self, args: &[&str]) -> Result<String, String> {
        let Some(&usd_raw) = args.first() else {
            return Err("usage: /budget limit <usd> [--provider <id>]".to_string());
        };
        let limit_usd = parse_nonnegative_usd(usd_raw, "cycle limit")?;
        let mut provider: Option<String> = None;
        let mut i = 1;
        while i < args.len() {
            match args[i] {
                "--provider" => {
                    i += 1;
                    provider = Some(
                        args.get(i)
                            .ok_or("missing provider id after --provider")?
                            .to_string(),
                    );
                }
                flag => return Err(format!("unknown flag '{flag}' for /budget limit")),
            }
            i += 1;
        }
        self.service.config_store().update(&mut |cfg| {
            let rule = target_rule_mut(cfg, provider.as_deref())?;
            rule.limit_usd = limit_usd;
            Ok(())
        })?;
        self.service.notify_limit_updated();
        Ok(format!(
            "Updated {} cycle limit to ${limit_usd:.2}.",
            scope_label(provider.as_deref())
        ))
    }

    fn handle_sync(&self, args: &[&str]) -> Result<String, String> {
        let Some(&usd_raw) = args.first() else {
            return Err("usage: /budget sync <usd> [--provider <id>]".to_string());
        };
        let actual_usd = parse_nonnegative_usd(usd_raw, "sync amount")?;
        let mut provider: Option<String> = None;
        let mut i = 1;
        while i < args.len() {
            match args[i] {
                "--provider" => {
                    i += 1;
                    provider = Some(
                        args.get(i)
                            .ok_or("missing provider id after --provider")?
                            .to_string(),
                    );
                }
                flag => return Err(format!("unknown flag '{flag}' for /budget sync")),
            }
            i += 1;
        }
        self.service
            .sync_cycle_spend(provider.as_deref(), actual_usd)
    }
}

fn target_rule_mut<'a>(
    cfg: &'a mut BudgetConfig,
    provider: Option<&str>,
) -> Result<&'a mut BudgetRule, String> {
    match provider {
        Some(p) => cfg.providers.get_mut(p).ok_or_else(|| {
            format!(
                "no budget cycle configured for provider '{p}'; run /budget set <usd> --from YYYY-MM-DD --to YYYY-MM-DD --provider {p} first"
            )
        }),
        None => cfg.global.as_mut().ok_or_else(|| {
            "no global budget cycle configured; run /budget set <usd> --from YYYY-MM-DD --to YYYY-MM-DD first"
                .to_string()
        }),
    }
}

fn scope_label(provider: Option<&str>) -> String {
    match provider {
        Some(p) => format!("provider '{p}'"),
        None => "global".to_string(),
    }
}

fn parse_nonnegative_usd(raw: &str, label: &str) -> Result<f64, String> {
    let cleaned = raw.trim().strip_prefix('$').unwrap_or(raw.trim());
    let val: f64 = cleaned
        .parse()
        .map_err(|_| format!("invalid {label} '{raw}': expected a non-negative USD number"))?;
    if !val.is_finite() || val < 0.0 {
        return Err(format!("{label} must be a finite non-negative USD number"));
    }
    Ok(val)
}

fn usage_help() -> String {
    [
        "Usage:",
        "  /budget                                                          Show current budget status & breakdown",
        "  /budget set <usd> --from YYYY-MM-DD --to YYYY-MM-DD [--window 7d:<usd>] [--no-renew] [--provider <id>]",
        "  /budget window <usd> [--length <dur>] [--provider <id>]          Adjust sliding pacing window",
        "  /budget window off [--provider <id>]                             Remove sliding pacing window",
        "  /budget limit <usd> [--provider <id>]                            Adjust cycle total cap",
        "  /budget sync <usd> [--provider <id>]                             Align cycle spend with billing portal",
        "  /budget on | /budget off                                         Enable or disable budget gate",
    ]
    .join("\n")
}

#[async_trait::async_trait]
impl Command for BudgetCommand {
    fn spec(&self) -> CommandSpec {
        CommandSpec {
            name: "budget".into(),
            description:
                "Inspect or adjust spend budget cycles, sliding pacing windows, and invoice calibration"
                    .into(),
            argument_hint: Some("[status | set | window | limit | sync | on | off]".into()),
        }
    }

    async fn execute(
        &self,
        context: CommandContext,
        arguments: String,
    ) -> Result<CommandOutcome, CommandError> {
        let active_provider = context
            .models
            .selection()
            .ok()
            .flatten()
            .map(|sel| sel.provider.to_string());
        match self.execute_text(&arguments, active_provider.as_deref()) {
            Ok((message, footer_status)) => {
                let _ = context.ui.notify(NoticeLevel::Info, message);
                if matches!(context.ui.mode(), Ok(PresentationMode::Tui)) {
                    let _ = context.ui.notification(UiNotification::Status {
                        key: "budget".into(),
                        text: footer_status,
                    });
                }
            }
            Err(error) => {
                let _ = context.ui.notify(NoticeLevel::Error, error);
            }
        }
        Ok(CommandOutcome::Handled)
    }
}

#[cfg(test)]
mod tests {
    use chrono::DateTime;

    use super::*;
    use crate::clock::ManualClock;
    use crate::config::InMemoryBudgetConfigStore;
    use crate::store::InMemoryBudgetStore;
    use crate::subscription::StaticSubscriptionClassifier;

    #[test]
    fn budget_command_set_window_limit_sync_on_off_lifecycle() {
        let now = DateTime::parse_from_rfc3339("2026-12-10T10:00:00+08:00")
            .unwrap()
            .timestamp_millis();
        let service = BudgetService::new(
            Arc::new(InMemoryBudgetConfigStore::new(None)),
            Ok(Arc::new(InMemoryBudgetStore::new())),
            Arc::new(ManualClock::new(now)),
            Arc::new(StaticSubscriptionClassifier),
        );
        let cmd = BudgetCommand::new(service);

        let (set_msg, status) = cmd
            .execute_text(
                "set 200 --from 2026-12-01 --to 2026-12-31 --window 7d:30",
                Some("openai"),
            )
            .unwrap();
        assert!(set_msg.contains("$200.00"));
        assert!(
            status.as_deref().unwrap().contains("7d $0.0/$30"),
            "unexpected status: {status:?}"
        );

        let (sync_msg, _) = cmd.execute_text("sync 85.5", Some("openai")).unwrap();
        assert!(sync_msg.contains("$85.50"));

        // Reject negative and NaN sync values.
        assert!(cmd.execute_text("sync -5", None).is_err());
        assert!(cmd.execute_text("sync NaN", None).is_err());

        let (_, win_status) = cmd
            .execute_text("window 90 --length 10d", Some("openai"))
            .unwrap();
        assert!(win_status.as_deref().unwrap().contains("10d $0.0/$90"));

        let (_, no_win) = cmd.execute_text("window off", Some("openai")).unwrap();
        assert!(no_win.as_deref().unwrap().contains("$85.5/$200"));

        let (_, off_status) = cmd.execute_text("off", Some("openai")).unwrap();
        assert!(off_status.is_none());

        let (_, on_status) = cmd.execute_text("on", Some("openai")).unwrap();
        assert!(on_status.is_some());
    }
}
