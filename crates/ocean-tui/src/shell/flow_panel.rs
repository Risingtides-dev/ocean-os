//! Readable text body for the compact FLOW rail.
//!
//! Display only. Agent rows are reduced from the same Observatory projection
//! the expanded graph draws; the host card comes from the daemon's
//! `GET /v1/host`, so a remote TUI reports the box the work runs on; the
//! factory line is an optional read of an AgentsWorld control API and is
//! hidden whenever that API does not answer.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Utc};
use ocean_observatory::ExecutionPhase;
use ratatui::{
    style::{Color, Modifier, Style},
    text::{Line, Span},
};
use serde::Deserialize;
use unicode_width::UnicodeWidthStr;

use crate::shell::{components::chat::sanitize_line, panel, theme, workflow_graph::WorkflowNode};

/// A finished execution stays listed this long after its last activity.
const FINISHED_TTL_SECS: i64 = 600;
/// Indent stops growing past this depth so deep trees stay inside the rail.
const MAX_INDENT_DEPTH: usize = 3;

/// One sample of the daemon machine, as `GET /v1/host` answers it.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct HostStatus {
    /// False when the daemon's platform exposes no `/proc`.
    #[serde(default)]
    pub available: bool,
    #[serde(default)]
    pub hostname: Option<String>,
    #[serde(default)]
    pub cores: Option<u32>,
    #[serde(default)]
    pub load1: Option<f64>,
    #[serde(default)]
    pub mem_total_kb: Option<u64>,
    #[serde(default)]
    pub mem_available_kb: Option<u64>,
    #[serde(default)]
    pub swap_total_kb: Option<u64>,
    #[serde(default)]
    pub swap_free_kb: Option<u64>,
}

/// AgentsWorld counts for the optional factory line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FactoryCounts {
    pub working: u64,
    pub ci_wait: u64,
    pub queued: u64,
    pub needs_you: u64,
}

impl FactoryCounts {
    /// Reduce the control API's live view. `None` when the body is not that
    /// view, so an unrelated service on the port never draws a line.
    pub fn from_live(body: &serde_json::Value) -> Option<Self> {
        let live = body.get("live").unwrap_or(body);
        let len = |key: &str| live.get(key)?.as_array().map(|items| items.len() as u64);
        let total = |key: &str| live.get(key)?.get("total")?.as_u64();
        Some(Self {
            working: len("working")?,
            ci_wait: len("ci_wait")?,
            queued: total("queued")?,
            needs_you: total("needs_you").unwrap_or(0),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowStatus {
    Queued,
    Running,
    Permission,
    Done,
    Failed,
    Cancelled,
    TimedOut,
}

impl RowStatus {
    fn of(node: &WorkflowNode) -> Self {
        match node.phase {
            ExecutionPhase::Finished => Self::Done,
            ExecutionPhase::Error => Self::Failed,
            ExecutionPhase::Canceled => Self::Cancelled,
            ExecutionPhase::TimedOut => Self::TimedOut,
            _ if node.waiting_permission => Self::Permission,
            ExecutionPhase::Admitted => Self::Queued,
            ExecutionPhase::Running => Self::Running,
        }
    }

    const fn glyph(self) -> &'static str {
        match self {
            Self::Queued => "○",
            Self::Running => "●",
            Self::Permission => "◆",
            Self::Done => "✓",
            Self::Failed => "✗",
            Self::Cancelled => "⊘",
            Self::TimedOut => "◷",
        }
    }

    const fn color(self) -> Color {
        match self {
            Self::Queued => theme::COMMENT,
            Self::Running => theme::BLUE,
            Self::Permission => theme::YELLOW,
            Self::Done => theme::GREEN,
            Self::Failed => theme::RED,
            Self::Cancelled => theme::COMMENT,
            Self::TimedOut => theme::MAGENTA,
        }
    }

    const fn word(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "working",
            Self::Permission => "needs permission",
            Self::Done => "done",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::TimedOut => "timed out",
        }
    }

    const fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Done | Self::Failed | Self::Cancelled | Self::TimedOut
        )
    }
}

/// One execution, ready to draw.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentRow {
    pub depth: usize,
    pub status: RowStatus,
    pub name: String,
    pub model: Option<String>,
    /// The running tool, or the status in words when no tool is known.
    pub doing: String,
    pub elapsed_secs: Option<u64>,
}

/// Rows in parent/child order: trees with live work first, then by newest
/// activity. A finished execution is listed for `FINISHED_TTL_SECS` after its
/// last activity, or for as long as something under it is still listed.
pub fn agent_rows(nodes: &[WorkflowNode], now: DateTime<Utc>) -> Vec<AgentRow> {
    let index: HashMap<&str, usize> = nodes
        .iter()
        .enumerate()
        .map(|(position, node)| (node.execution_id.as_str(), position))
        .collect();
    let mut children: Vec<Vec<usize>> = vec![Vec::new(); nodes.len()];
    let mut roots = Vec::new();
    for (position, node) in nodes.iter().enumerate() {
        match node
            .parent_execution_id
            .as_deref()
            .and_then(|parent| index.get(parent).copied())
            .filter(|parent| *parent != position)
        {
            Some(parent) => children[parent].push(position),
            None => roots.push(position),
        }
    }

    // (listed, has live work, newest activity) for each subtree.
    let mut summary: Vec<Option<(bool, bool, i64)>> = vec![None; nodes.len()];
    let mut visiting = HashSet::new();
    for root in &roots {
        summarize(*root, nodes, &children, now, &mut summary, &mut visiting);
    }

    let mut rows = Vec::new();
    let mut order = roots;
    sort_by_summary(&mut order, nodes, &summary);
    let mut stack: Vec<(usize, usize)> = order.into_iter().rev().map(|root| (root, 0)).collect();
    while let Some((position, depth)) = stack.pop() {
        let Some((true, _, _)) = summary[position] else {
            continue;
        };
        rows.push(row(&nodes[position], depth, now));
        let mut kids = children[position].clone();
        sort_by_summary(&mut kids, nodes, &summary);
        stack.extend(kids.into_iter().rev().map(|kid| (kid, depth + 1)));
    }
    rows
}

fn summarize(
    position: usize,
    nodes: &[WorkflowNode],
    children: &[Vec<usize>],
    now: DateTime<Utc>,
    summary: &mut Vec<Option<(bool, bool, i64)>>,
    visiting: &mut HashSet<usize>,
) -> (bool, bool, i64) {
    if let Some(done) = summary[position] {
        return done;
    }
    if !visiting.insert(position) {
        return (false, false, i64::MIN);
    }
    let node = &nodes[position];
    let newest = node
        .last_activity_at
        .or(node.started_at)
        .map(|at| at.timestamp());
    let live = node.is_active();
    // An execution with no readable timestamp is kept: hiding it would be a guess.
    let fresh = newest.is_none_or(|at| now.timestamp() - at <= FINISHED_TTL_SECS);
    let mut result = (live || fresh, live, newest.unwrap_or(i64::MIN));
    for child in &children[position] {
        let (listed, child_live, child_newest) =
            summarize(*child, nodes, children, now, summary, visiting);
        result.0 |= listed;
        result.1 |= child_live;
        result.2 = result.2.max(child_newest);
    }
    summary[position] = Some(result);
    result
}

fn sort_by_summary(
    order: &mut [usize],
    nodes: &[WorkflowNode],
    summary: &[Option<(bool, bool, i64)>],
) {
    order.sort_by(|left, right| {
        let (_, left_live, left_newest) = summary[*left].unwrap_or((false, false, i64::MIN));
        let (_, right_live, right_newest) = summary[*right].unwrap_or((false, false, i64::MIN));
        right_live
            .cmp(&left_live)
            .then_with(|| right_newest.cmp(&left_newest))
            .then_with(|| nodes[*left].execution_id.cmp(&nodes[*right].execution_id))
    });
}

fn row(node: &WorkflowNode, depth: usize, now: DateTime<Utc>) -> AgentRow {
    let status = RowStatus::of(node);
    let name = node
        .labels
        .first()
        .map(|label| label.trim())
        .filter(|label| !label.is_empty())
        .map(str::to_string)
        .or_else(|| Some(node.producer.id.trim().to_string()).filter(|id| !id.is_empty()))
        .unwrap_or_else(|| node.execution_id.chars().take(8).collect());
    let elapsed_secs = if status.is_terminal() {
        node.duration_millis.map(|millis| millis / 1000)
    } else {
        node.started_at
            .map(|at| (now - at).num_seconds().max(0) as u64)
    };
    let doing = match (&node.tool, status) {
        (Some(tool), RowStatus::Running | RowStatus::Queued) => tool.clone(),
        _ => status.word().to_string(),
    };
    AgentRow {
        depth,
        status,
        name: sanitize_line(&name),
        model: node.model.as_deref().map(sanitize_line),
        doing: sanitize_line(&doing),
        elapsed_secs,
    }
}

/// `42s`, `2m05`, `1h02`: at most five cells.
pub fn elapsed_label(secs: u64) -> String {
    match secs {
        0..=59 => format!("{secs}s"),
        60..=3599 => format!("{}m{:02}", secs / 60, secs % 60),
        _ => format!("{}h{:02}", (secs / 3600).min(999), (secs % 3600) / 60),
    }
}

fn dim() -> Style {
    Style::default().fg(theme::COMMENT)
}

fn heading(text: &str) -> Line<'static> {
    Line::from(Span::styled(
        text.to_string(),
        dim().add_modifier(Modifier::BOLD),
    ))
}

fn agent_lines(row: &AgentRow, width: usize) -> [Line<'static>; 2] {
    let indent = " ".repeat(row.depth.min(MAX_INDENT_DEPTH) * 2);
    let finished = row.status.is_terminal();
    let name_style = if finished {
        dim()
    } else {
        Style::default().fg(theme::FG)
    };
    let elapsed = row.elapsed_secs.map(elapsed_label).unwrap_or_default();
    let used = indent.width()
        + 2
        + if elapsed.is_empty() {
            0
        } else {
            elapsed.width() + 1
        };
    let name = panel::fit_cells(&row.name, width.saturating_sub(used));
    let gap = width.saturating_sub(used + name.width());
    let mut first = vec![
        Span::raw(indent.clone()),
        Span::styled(
            format!("{} ", row.status.glyph()),
            Style::default().fg(row.status.color()),
        ),
        Span::styled(name, name_style),
    ];
    if !elapsed.is_empty() {
        first.push(Span::raw(" ".repeat(gap + 1)));
        first.push(Span::styled(elapsed, dim()));
    }

    let detail = match &row.model {
        Some(model) => format!("{model} · {}", row.doing),
        None => row.doing.clone(),
    };
    let detail_width = width.saturating_sub(indent.width() + 2);
    let detail_style = if row.status == RowStatus::Permission {
        Style::default().fg(theme::YELLOW)
    } else if row.status == RowStatus::Failed {
        Style::default().fg(theme::RED)
    } else {
        dim()
    };
    let second = Line::from(vec![
        Span::raw(format!("{indent}  ")),
        Span::styled(panel::fit_cells(&detail, detail_width), detail_style),
    ]);
    [Line::from(first), second]
}

fn gib(kb: u64) -> String {
    format!("{:.1}", kb as f64 / 1_048_576.0)
}

/// Host card: load against cores, memory in use, swap in use. Each part is
/// coloured on its own, and parts wrap onto further lines when the rail is
/// too narrow for one.
fn host_lines(host: Option<&HostStatus>, width: usize) -> Vec<Line<'static>> {
    let title = match host.and_then(|host| host.hostname.as_deref()) {
        Some(name) if !name.trim().is_empty() => {
            panel::fit_cells(&format!("HOST {}", sanitize_line(name.trim())), width)
        }
        _ => "HOST".to_string(),
    };
    let mut lines = vec![heading(&title)];
    let Some(host) = host.filter(|host| host.available) else {
        let text = if host.is_some() {
            "no /proc on the daemon box"
        } else {
            "not reported by daemon"
        };
        lines.push(Line::from(Span::styled(
            panel::fit_cells(text, width),
            dim(),
        )));
        return lines;
    };

    let mut parts: Vec<(String, Style)> = Vec::new();
    if let Some(load) = host.load1 {
        let cores = host.cores.unwrap_or(0);
        let style = match cores {
            0 => dim(),
            _ if load > f64::from(cores) => Style::default().fg(theme::RED),
            _ if load > f64::from(cores) * 0.7 => Style::default().fg(theme::YELLOW),
            _ => Style::default().fg(theme::FG),
        };
        let text = if cores > 0 {
            format!("load {load:.1}/{cores}")
        } else {
            format!("load {load:.1}")
        };
        parts.push((text, style));
    }
    if let (Some(total), Some(available)) = (host.mem_total_kb, host.mem_available_kb) {
        if total > 0 {
            let used = total.saturating_sub(available);
            let style = if available.saturating_mul(10) < total {
                Style::default().fg(theme::RED)
            } else if available.saturating_mul(5) < total {
                Style::default().fg(theme::YELLOW)
            } else {
                Style::default().fg(theme::FG)
            };
            parts.push((format!("mem {}/{}G", gib(used), gib(total)), style));
        }
    }
    if let (Some(total), Some(free)) = (host.swap_total_kb, host.swap_free_kb) {
        if total > 0 {
            let used = total.saturating_sub(free);
            let style = if used.saturating_mul(2) > total {
                Style::default().fg(theme::YELLOW)
            } else {
                dim()
            };
            parts.push((format!("swap {}/{}G", gib(used), gib(total)), style));
        }
    }

    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut used = 0;
    for (text, style) in parts {
        let needed = text.width() + if used == 0 { 0 } else { 2 };
        if used > 0 && used + needed > width {
            lines.push(Line::from(std::mem::take(&mut spans)));
            used = 0;
        }
        if used > 0 {
            spans.push(Span::raw("  "));
            used += 2;
        }
        used += text.width();
        spans.push(Span::styled(panel::fit_cells(&text, width), style));
    }
    if !spans.is_empty() {
        lines.push(Line::from(spans));
    }
    lines
}

/// The widest wording of the factory counts that fits the rail.
fn factory_text(counts: FactoryCounts, width: usize) -> String {
    let FactoryCounts {
        working,
        ci_wait,
        queued,
        needs_you,
    } = counts;
    let variants = [
        format!("{working} working · {ci_wait} on CI · {queued} queued · {needs_you} need you"),
        format!("{working} work · {ci_wait} ci · {queued} queue · {needs_you} you"),
        format!("{working} work {ci_wait} ci {queued} q {needs_you} you"),
        format!("{working}w {ci_wait}ci {queued}q {needs_you}you"),
    ];
    variants
        .iter()
        .find(|text| text.width() <= width)
        .cloned()
        .unwrap_or_else(|| panel::fit_cells(&variants[3], width))
}

/// The whole compact body: agents on top, host and factory pinned below.
pub fn lines(
    rows: &[AgentRow],
    host: Option<&HostStatus>,
    factory: Option<FactoryCounts>,
    width: usize,
    height: usize,
) -> Vec<Line<'static>> {
    let mut status = host_lines(host, width);
    if let Some(counts) = factory {
        status.push(heading("FACTORY"));
        let style = if counts.needs_you > 0 {
            Style::default().fg(theme::YELLOW)
        } else {
            Style::default().fg(theme::FG)
        };
        status.push(Line::from(Span::styled(factory_text(counts, width), style)));
    }

    let mut out = vec![heading("AGENTS")];
    // One blank line separates the agents from the pinned status block.
    let budget = height.saturating_sub(status.len() + 2);
    if rows.is_empty() {
        out.push(Line::from(Span::styled(
            panel::fit_cells("none running", width),
            dim(),
        )));
    } else {
        let fit = (budget / 2).max(1);
        let shown = if rows.len() > fit {
            fit.saturating_sub(1).max(1)
        } else {
            rows.len()
        };
        for row in &rows[..shown.min(rows.len())] {
            out.extend(agent_lines(row, width));
        }
        if rows.len() > shown {
            out.push(Line::from(Span::styled(
                panel::fit_cells(
                    &format!("+{} more · enter graph", rows.len() - shown),
                    width,
                ),
                dim(),
            )));
        }
    }
    let filler = height.saturating_sub(out.len() + status.len());
    out.extend(std::iter::repeat_with(Line::default).take(filler));
    out.extend(status);
    out.truncate(height.max(1));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use ocean_observatory::{Producer, ProducerKind, TruthProvenance};

    fn at(secs: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(1_800_000_000 + secs, 0).expect("timestamp")
    }

    fn node(id: &str, parent: Option<&str>, phase: ExecutionPhase, last: i64) -> WorkflowNode {
        WorkflowNode {
            execution_id: id.into(),
            parent_execution_id: parent.map(str::to_string),
            phase,
            producer: Producer {
                kind: ProducerKind::Extension,
                id: "crew".into(),
            },
            truth: TruthProvenance::ExtensionAttested,
            labels: vec![id.to_string()],
            duration_millis: None,
            model: None,
            tool: None,
            waiting_permission: false,
            started_at: Some(at(0)),
            last_activity_at: Some(at(last)),
            x: 0.0,
            y: 0.0,
            z: 0.0,
        }
    }

    fn text(lines: &[Line<'_>]) -> Vec<String> {
        lines
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect::<String>()
            })
            .collect()
    }

    #[test]
    fn rows_follow_the_tree_with_live_and_newest_work_first() {
        let nodes = vec![
            node("old-done", None, ExecutionPhase::Finished, 10),
            node("lead", None, ExecutionPhase::Running, 20),
            node("worker-b", Some("lead"), ExecutionPhase::Running, 90),
            node("worker-a", Some("lead"), ExecutionPhase::Finished, 50),
        ];
        let rows = agent_rows(&nodes, at(100));
        let order: Vec<(&str, usize)> = rows
            .iter()
            .map(|row| (row.name.as_str(), row.depth))
            .collect();
        assert_eq!(
            order,
            vec![
                ("lead", 0),
                ("worker-b", 1),
                ("worker-a", 1),
                ("old-done", 0)
            ]
        );
    }

    #[test]
    fn finished_rows_age_out_unless_something_under_them_is_listed() {
        let nodes = vec![
            node("stale", None, ExecutionPhase::Finished, 0),
            node("parent", None, ExecutionPhase::Finished, 0),
            node("child", Some("parent"), ExecutionPhase::Running, 0),
        ];
        let rows = agent_rows(&nodes, at(FINISHED_TTL_SECS + 60));
        let names: Vec<&str> = rows.iter().map(|row| row.name.as_str()).collect();
        assert_eq!(names, vec!["parent", "child"]);
    }

    #[test]
    fn a_row_says_what_the_execution_is_doing() {
        let mut running = node("build", None, ExecutionPhase::Running, 5);
        running.tool = Some("bash".into());
        running.model = Some("opus".into());
        let mut waiting = node("ask", None, ExecutionPhase::Running, 4);
        waiting.tool = Some("write".into());
        waiting.waiting_permission = true;
        let mut failed = node("broke", None, ExecutionPhase::Error, 3);
        failed.duration_millis = Some(65_000);
        let rows = agent_rows(&[running, waiting, failed], at(125));

        assert_eq!(rows[0].status, RowStatus::Running);
        assert_eq!(rows[0].doing, "bash");
        assert_eq!(rows[0].elapsed_secs, Some(125));
        assert_eq!(rows[1].status, RowStatus::Permission);
        assert_eq!(rows[1].doing, "needs permission");
        assert_eq!(rows[2].status, RowStatus::Failed);
        assert_eq!(rows[2].elapsed_secs, Some(65));

        let drawn = text(&agent_lines(&rows[0], 26));
        assert_eq!(drawn[0], "● build               2m05");
        assert_eq!(drawn[1], "  opus · bash");
    }

    #[test]
    fn every_line_fits_a_twenty_eight_column_rail() {
        // A 28-column rail leaves 26 cells inside the panel inset.
        let width = 26;
        let mut deep = node(
            "a-very-long-subagent-role-name",
            None,
            ExecutionPhase::Running,
            5,
        );
        deep.model = Some("a-long-model-alias-name".into());
        deep.tool = Some("a_long_tool_name_here".into());
        let mut child = node(
            "child-of-the-long-one",
            Some(&deep.execution_id),
            ExecutionPhase::Running,
            6,
        );
        child.started_at = Some(at(-40_000));
        let host = HostStatus {
            available: true,
            hostname: Some("a-box-with-a-very-long-hostname".into()),
            cores: Some(4),
            load1: Some(19.92),
            mem_total_kb: Some(7_900_000),
            mem_available_kb: Some(600_000),
            swap_total_kb: Some(4_194_304),
            swap_free_kb: Some(1_048_576),
        };
        let factory = FactoryCounts {
            working: 16,
            ci_wait: 56,
            queued: 44,
            needs_you: 350,
        };
        let rows = agent_rows(&[deep, child], at(10));
        let drawn = lines(&rows, Some(&host), Some(factory), width, 20);
        assert_eq!(drawn.len(), 20);
        for line in text(&drawn) {
            assert!(line.width() <= width, "{line:?} is wider than the rail");
        }
        let joined = text(&drawn).join("\n");
        assert!(joined.contains("load 19.9/4"), "{joined}");
        assert!(joined.contains("mem 7.0/7.5G"), "{joined}");
        assert!(joined.contains("swap 3.0/4.0G"), "{joined}");
        assert!(joined.contains("16w 56ci 44q 350you"), "{joined}");
    }

    #[test]
    fn host_parts_are_coloured_when_the_box_is_under_pressure() {
        let tight = HostStatus {
            available: true,
            hostname: None,
            cores: Some(4),
            load1: Some(6.0),
            mem_total_kb: Some(8_000_000),
            mem_available_kb: Some(500_000),
            swap_total_kb: Some(0),
            swap_free_kb: Some(0),
        };
        let drawn = host_lines(Some(&tight), 40);
        let spans = &drawn[1].spans;
        assert_eq!(spans[0].style.fg, Some(theme::RED), "load above cores");
        assert_eq!(spans[2].style.fg, Some(theme::RED), "memory nearly gone");

        let calm = HostStatus {
            load1: Some(1.0),
            mem_available_kb: Some(6_000_000),
            ..tight
        };
        let drawn = host_lines(Some(&calm), 40);
        assert_eq!(drawn[1].spans[0].style.fg, Some(theme::FG));
        assert_eq!(drawn[1].spans[2].style.fg, Some(theme::FG));
    }

    #[test]
    fn the_empty_panel_shows_the_host_and_hides_an_unreachable_factory() {
        let host = HostStatus {
            available: true,
            hostname: Some("box".into()),
            cores: Some(8),
            load1: Some(0.4),
            mem_total_kb: Some(16_777_216),
            mem_available_kb: Some(8_388_608),
            swap_total_kb: None,
            swap_free_kb: None,
        };
        let drawn = text(&lines(&[], Some(&host), None, 26, 8));
        assert_eq!(drawn[0], "AGENTS");
        assert_eq!(drawn[1], "none running");
        assert_eq!(drawn[6], "HOST box");
        assert_eq!(drawn[7], "load 0.4/8  mem 8.0/16.0G");
        assert!(!drawn.iter().any(|line| line.contains("FACTORY")));
    }

    #[test]
    fn overflowing_rows_are_counted_instead_of_cut_silently() {
        let nodes: Vec<WorkflowNode> = (0..6)
            .map(|n| node(&format!("w{n}"), None, ExecutionPhase::Running, n))
            .collect();
        let rows = agent_rows(&nodes, at(10));
        let drawn = text(&lines(&rows, None, None, 26, 10));
        assert!(
            drawn.iter().any(|line| line.starts_with("+4 more")),
            "{drawn:?}"
        );
    }

    #[test]
    fn factory_counts_come_only_from_a_real_live_view() {
        let live = serde_json::json!({
            "working": [{}, {}],
            "ci_wait": [{}],
            "queued": {"total": 7},
            "needs_you": {"total": 3, "items": []},
        });
        assert_eq!(
            FactoryCounts::from_live(&live),
            Some(FactoryCounts {
                working: 2,
                ci_wait: 1,
                queued: 7,
                needs_you: 3
            })
        );
        assert_eq!(
            FactoryCounts::from_live(&serde_json::json!({"ok": true})),
            None
        );
    }

    #[test]
    fn elapsed_labels_stay_short() {
        assert_eq!(elapsed_label(42), "42s");
        assert_eq!(elapsed_label(125), "2m05");
        assert_eq!(elapsed_label(3_720), "1h02");
    }
}
