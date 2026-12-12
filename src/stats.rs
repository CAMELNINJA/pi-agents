//! `pi-agents stats`: token and cost totals from the agent records, grouped by agent
//! type, model, workflow or day, so you can see where the money goes.

use crate::registry::{Record, Usage};
use crate::{config, memory};
use anyhow::{bail, Result};
use serde::Serialize;
use std::collections::HashMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Dim {
    /// Agent definition (explore, implementor, …).
    Type,
    /// Model the agent ran on.
    Model,
    /// Workflow that started the agent; `code` for code mode, `direct` for the main agent.
    Workflow,
    /// Workflow run id (`direct` for agents the main agent started).
    Run,
    /// Day the agent started (UTC).
    Day,
}

fn key_part(r: &Record, d: Dim) -> String {
    match d {
        Dim::Type => r.agent_type.clone(),
        Dim::Model => r.model.clone().unwrap_or_else(|| "default".into()),
        Dim::Workflow => r
            .origin
            .as_ref()
            .map_or_else(|| "direct".into(), |o| o.workflow.clone()),
        Dim::Run => r
            .origin
            .as_ref()
            .map_or_else(|| "direct".into(), |o| o.run_id.clone()),
        Dim::Day => memory::date(r.started_at),
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Row {
    pub key: Vec<String>,
    pub agents: u64,
    pub usage: Usage,
}

/// Group records by `dims` (in order), most expensive group first.
pub fn aggregate(recs: &[Record], dims: &[Dim], since_ms: Option<u64>) -> Vec<Row> {
    let mut groups: HashMap<Vec<String>, Row> = HashMap::new();
    for r in recs
        .iter()
        .filter(|r| since_ms.map_or(true, |s| r.started_at >= s))
    {
        let key: Vec<String> = dims.iter().map(|d| key_part(r, *d)).collect();
        let row = groups.entry(key.clone()).or_insert_with(|| Row {
            key,
            agents: 0,
            usage: Usage::default(),
        });
        row.agents += 1;
        row.usage.add(&r.usage);
    }
    let mut rows: Vec<Row> = groups.into_values().collect();
    rows.sort_by(|a, b| {
        b.usage
            .cost
            .total_cmp(&a.usage.cost)
            .then((b.usage.input + b.usage.output).cmp(&(a.usage.input + a.usage.output)))
            .then(a.key.cmp(&b.key))
    });
    rows
}

/// `30m`, `24h`, `7d`, `2w` → milliseconds.
pub fn parse_age(s: &str) -> Result<u64> {
    let s = s.trim();
    let (num, unit) = s.split_at(s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len()));
    let n: u64 = match num.parse() {
        Ok(n) => n,
        Err(_) => bail!("bad duration \"{s}\"; use e.g. 30m, 24h, 7d, 2w"),
    };
    let mult = match unit {
        "m" => 60_000,
        "h" => 3_600_000,
        "d" | "" => 86_400_000,
        "w" => 7 * 86_400_000,
        _ => bail!("bad duration unit in \"{s}\"; use m, h, d or w"),
    };
    Ok(n * mult)
}

fn tokens(n: u64) -> String {
    match n {
        n if n >= 1_000_000 => format!("{:.1}M", n as f64 / 1e6),
        n if n >= 10_000 => format!("{}k", n / 1000),
        n if n >= 1000 => format!("{:.1}k", n as f64 / 1e3),
        n => n.to_string(),
    }
}

pub fn run(by: &[Dim], since: Option<&str>, limit: usize, json: bool) -> Result<()> {
    let by = if by.is_empty() { &[Dim::Type][..] } else { by };
    let since_ms = since
        .map(parse_age)
        .transpose()?
        .map(|age| config::now_ms().saturating_sub(age));
    let recs: Vec<Record> = crate::registry::load_all()
        .into_iter()
        .map(|(r, _)| r)
        .collect();
    let rows = aggregate(&recs, by, since_ms);
    if json {
        println!("{}", serde_json::to_string_pretty(&rows)?);
        return Ok(());
    }
    if rows.is_empty() {
        println!("no agents in this period");
        return Ok(());
    }
    let mut total = Usage::default();
    let mut agents = 0;
    for r in &rows {
        total.add(&r.usage);
        agents += r.agents;
    }
    let labels: Vec<String> = rows.iter().map(|r| r.key.join(" · ")).collect();
    let header = by
        .iter()
        .map(|d| format!("{d:?}").to_uppercase())
        .collect::<Vec<_>>()
        .join(" · ");
    let w = labels
        .iter()
        .map(|l| l.chars().count())
        .chain([header.len(), 5])
        .max()
        .unwrap_or(5)
        .min(60);
    let line = |label: &str, n: u64, u: &Usage| {
        let share = if total.cost > 0.0 {
            format!("{:.0}%", u.cost / total.cost * 100.0)
        } else {
            "-".into()
        };
        println!(
            "{:<w$}  {:>6}  {:>6}  {:>7}  {:>7}  {:>8}  {:>8}  {:>10}  {:>5}",
            label.chars().take(w).collect::<String>(),
            n,
            u.turns,
            tokens(u.input),
            tokens(u.output),
            tokens(u.cache_read),
            tokens(u.cache_write),
            format!("${:.4}", u.cost),
            share,
        );
    };
    println!(
        "{:<w$}  {:>6}  {:>6}  {:>7}  {:>7}  {:>8}  {:>8}  {:>10}  {:>5}",
        header, "AGENTS", "TURNS", "INPUT", "OUTPUT", "CACHE R", "CACHE W", "COST", "SHARE"
    );
    for (row, label) in rows.iter().zip(&labels).take(limit) {
        line(label, row.agents, &row.usage);
    }
    if rows.len() > limit {
        println!("… {} more groups (use --limit)", rows.len() - limit);
    }
    line("TOTAL", agents, &total);
    let unpriced = rows
        .iter()
        .filter(|r| r.usage.cost == 0.0 && r.usage.input + r.usage.output > 0)
        .count();
    if unpriced > 0 {
        println!(
            "\n{unpriced} group(s) used tokens but report $0: pi has no price for that model."
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::{Origin, Status};

    fn rec(ty: &str, model: Option<&str>, wf: Option<&str>, started: u64, cost: f64) -> Record {
        Record {
            id: format!("{ty}{started}"),
            agent_type: ty.into(),
            description: "d".into(),
            status: Status::Done,
            model: model.map(Into::into),
            cwd: "/tmp".into(),
            parent_session: "p".into(),
            session_file: None,
            forked: false,
            worktree: None,
            started_at: started,
            finished_at: None,
            usage: Usage {
                input: 100,
                output: 10,
                cost,
                turns: 1,
                ..Usage::default()
            },
            report: None,
            error: None,
            pid: None,
            runs: 1,
            origin: wf.map(|w| Origin {
                workflow: w.into(),
                run_id: format!("wf-{started}"),
            }),
        }
    }

    #[test]
    fn groups_and_sorts_by_cost() {
        let recs = vec![
            rec("explore", Some("a/m1"), None, 1, 0.1),
            rec("explore", Some("a/m2"), Some("review"), 2, 0.2),
            rec("implementor", None, Some("review"), 3, 1.0),
        ];
        let by_type = aggregate(&recs, &[Dim::Type], None);
        assert_eq!(by_type[0].key, vec!["implementor"]);
        assert_eq!(by_type[1].agents, 2);
        assert_eq!(by_type[1].usage.input, 200);
        assert!((by_type[1].usage.cost - 0.3).abs() < 1e-9);

        let by_wf = aggregate(&recs, &[Dim::Workflow, Dim::Model], None);
        let keys: Vec<_> = by_wf.iter().map(|r| r.key.join("/")).collect();
        assert_eq!(keys, vec!["review/default", "review/a/m2", "direct/a/m1"]);

        let recent = aggregate(&recs, &[Dim::Type], Some(2));
        assert_eq!(recent.iter().map(|r| r.agents).sum::<u64>(), 2);
    }

    #[test]
    fn parses_ages() {
        assert_eq!(parse_age("30m").unwrap(), 30 * 60_000);
        assert_eq!(parse_age("7d").unwrap(), 7 * 86_400_000);
        assert_eq!(parse_age("2").unwrap(), 2 * 86_400_000);
        assert!(parse_age("x").is_err());
        assert!(parse_age("3y").is_err());
    }
}
