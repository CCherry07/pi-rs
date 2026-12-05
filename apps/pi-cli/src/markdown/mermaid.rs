//! Pure-Rust terminal box-drawing Mermaid diagram renderer matching
//! `legacy/pi/packages/coding-agent/src/modes/interactive/components/mermaid.ts`.
//!
//! Renders top-level ```` ```mermaid ```` blocks (`flowchart`/`graph`, `sequenceDiagram`,
//! `stateDiagram`/`stateDiagram-v2`, `classDiagram`, and `erDiagram`) using Unicode box-drawing
//! styled with theme `BorderMuted`, `Text`, and `Accent` tokens.

use std::collections::HashMap;

use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthStr;

#[derive(Clone, Copy, Debug)]
pub(crate) struct MermaidStyle {
    pub(crate) border: Style,
    pub(crate) text: Style,
    pub(crate) edge: Style,
    pub(crate) title: Style,
}

#[derive(Clone, Debug)]
pub(crate) struct MermaidArt {
    pub(crate) lines: Vec<Line<'static>>,
    pub(crate) width: usize,
    pub(crate) warnings: Vec<String>,
}

/// Render Mermaid source into themed Unicode box-drawing lines.
/// Returns `None` if the source does not start with a recognized Mermaid diagram header.
pub(crate) fn render_mermaid(source: &str, style: MermaidStyle) -> Option<MermaidArt> {
    let lines: Vec<&str> = source
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with("%%"))
        .collect();
    let header = *lines.first()?;
    let lower = header.to_ascii_lowercase();

    if lower.starts_with("flowchart") || lower.starts_with("graph") {
        let dir = header
            .split_whitespace()
            .nth(1)
            .unwrap_or("TD")
            .to_ascii_uppercase();
        let horizontal = matches!(dir.as_str(), "LR" | "RL");
        return Some(render_flowchart(&lines[1..], horizontal, style));
    }
    if lower.starts_with("sequencediagram") {
        return Some(render_sequence(&lines[1..], style));
    }
    if lower.starts_with("statediagram") {
        return Some(render_state(&lines[1..], style));
    }
    if lower.starts_with("classdiagram") {
        return Some(render_class(&lines[1..], style));
    }
    if lower.starts_with("erdiagram") {
        return Some(render_er(&lines[1..], style));
    }
    None
}

fn line_width(line: &Line<'_>) -> usize {
    line.spans
        .iter()
        .map(|s| UnicodeWidthStr::width(s.content.as_ref()))
        .sum()
}

fn finalize_art(lines: Vec<Line<'static>>, warnings: Vec<String>) -> MermaidArt {
    let width = lines.iter().map(line_width).max().unwrap_or(0);
    MermaidArt {
        lines,
        width,
        warnings,
    }
}

fn pad_center(text: &str, width: usize) -> String {
    let w = UnicodeWidthStr::width(text);
    if w >= width {
        return text.to_string();
    }
    let diff = width - w;
    let left = diff / 2;
    let right = diff - left;
    format!("{}{text}{}", " ".repeat(left), " ".repeat(right))
}

// ── Flowchart / Graph ──────────────────────────────────────────────────────

#[derive(Clone, Copy, Eq, PartialEq)]
enum NodeShape {
    Box,
    Round,
    Diamond,
}

#[derive(Clone)]
struct FlowNode {
    id: String,
    label: String,
    shape: NodeShape,
}

#[derive(Clone)]
struct FlowEdge {
    from: String,
    to: String,
    label: Option<String>,
    dashed: bool,
}

fn parse_node_token(raw: &str) -> FlowNode {
    let s = raw.trim();
    let brackets: [(&str, &str, NodeShape); 6] = [
        ("([", "])", NodeShape::Round),
        ("[(", ")]", NodeShape::Box),
        ("((", "))", NodeShape::Round),
        ("[", "]", NodeShape::Box),
        ("(", ")", NodeShape::Round),
        ("{", "}", NodeShape::Diamond),
    ];
    for (open, close, shape) in brackets {
        if let Some(open_idx) = s.find(open)
            && s.ends_with(close)
            && open_idx + open.len() <= s.len() - close.len()
        {
            let id = s[..open_idx].trim();
            let inner = s[open_idx + open.len()..s.len() - close.len()]
                .trim()
                .trim_matches('"');
            if !id.is_empty() {
                return FlowNode {
                    id: id.to_string(),
                    label: if inner.is_empty() {
                        id.to_string()
                    } else {
                        inner.to_string()
                    },
                    shape,
                };
            }
        }
    }
    FlowNode {
        id: s.to_string(),
        label: s.to_string(),
        shape: NodeShape::Box,
    }
}

fn parse_flow_edge(line: &str) -> Option<(FlowNode, FlowNode, Option<String>, bool)> {
    // Support: A -->|label| B, A -- label --> B, A -.-> B, A ==> B, A --> B, A --- B
    let connectors: [(&str, bool); 6] = [
        ("-.->", true),
        ("-.-", true),
        ("==>", false),
        ("-->", false),
        ("---", false),
        ("->", false),
    ];
    // First check `A -- label --> B`
    if let Some(dash_start) = line.find(" -- ")
        && let Some(arrow_rel) = line[dash_start + 4..].find(" --> ")
    {
        let lhs = line[..dash_start].trim();
        let label = line[dash_start + 4..dash_start + 4 + arrow_rel]
            .trim()
            .trim_matches('"')
            .to_string();
        let rhs = line[dash_start + 4 + arrow_rel + 5..].trim();
        if !lhs.is_empty() && !rhs.is_empty() {
            return Some((
                parse_node_token(lhs),
                parse_node_token(rhs),
                (!label.is_empty()).then_some(label),
                false,
            ));
        }
    }
    for (conn, dashed) in connectors {
        if let Some(pos) = line.find(conn) {
            let lhs = line[..pos].trim();
            let mut rhs = line[pos + conn.len()..].trim();
            let mut label = None;
            if let Some(rest) = rhs.strip_prefix('|')
                && let Some(end_pipe) = rest.find('|')
            {
                let l = rest[..end_pipe].trim().trim_matches('"');
                if !l.is_empty() {
                    label = Some(l.to_string());
                }
                rhs = rest[end_pipe + 1..].trim();
            }
            if !lhs.is_empty() && !rhs.is_empty() {
                return Some((parse_node_token(lhs), parse_node_token(rhs), label, dashed));
            }
        }
    }
    None
}

fn render_node_box(
    label: &str,
    shape: NodeShape,
    min_inner_w: usize,
    style: MermaidStyle,
) -> [Vec<Span<'static>>; 3] {
    let inner_w = UnicodeWidthStr::width(label).max(min_inner_w);
    let centered = pad_center(label, inner_w);
    let (tl, tr, bl, br, vl, vr) = match shape {
        NodeShape::Box => ("┌", "┐", "└", "┘", "│", "│"),
        NodeShape::Round => ("╭", "╮", "╰", "╯", "│", "│"),
        NodeShape::Diamond => ("◇", "◇", "◇", "◇", "‹", "›"),
    };
    let bar = "─".repeat(inner_w + 2);
    [
        vec![Span::styled(format!("{tl}{bar}{tr}"), style.border)],
        vec![
            Span::styled(format!("{vl} "), style.border),
            Span::styled(centered, style.text),
            Span::styled(format!(" {vr}"), style.border),
        ],
        vec![Span::styled(format!("{bl}{bar}{br}"), style.border)],
    ]
}

fn render_flowchart(body: &[&str], horizontal: bool, style: MermaidStyle) -> MermaidArt {
    let mut order: Vec<String> = Vec::new();
    let mut nodes: HashMap<String, FlowNode> = HashMap::new();
    let mut edges: Vec<FlowEdge> = Vec::new();
    let mut subgraph_title: Option<String> = None;

    let mut register = |node: FlowNode| {
        if let Some(existing) = nodes.get_mut(&node.id) {
            if existing.label == existing.id && node.label != node.id {
                existing.label = node.label;
                existing.shape = node.shape;
            }
        } else {
            order.push(node.id.clone());
            nodes.insert(node.id.clone(), node);
        }
    };

    for &raw in body {
        let lower = raw.to_ascii_lowercase();
        if lower.starts_with("subgraph ") {
            let title = raw["subgraph ".len()..].trim().trim_matches('"');
            if !title.is_empty() {
                subgraph_title = Some(title.to_string());
            }
            continue;
        }
        if lower == "end"
            || lower.starts_with("classdef ")
            || lower.starts_with("class ")
            || lower.starts_with("style ")
            || lower.starts_with("linkstyle ")
            || lower.starts_with("click ")
        {
            continue;
        }
        let cleaned = raw.trim_end_matches(';');
        if let Some((from, to, label, dashed)) = parse_flow_edge(cleaned) {
            let from_id = from.id.clone();
            let to_id = to.id.clone();
            register(from);
            register(to);
            edges.push(FlowEdge {
                from: from_id,
                to: to_id,
                label,
                dashed,
            });
        } else if !cleaned.is_empty() {
            register(parse_node_token(cleaned));
        }
    }

    if order.is_empty() {
        return finalize_art(Vec::new(), vec!["empty flowchart diagram".to_string()]);
    }

    let mut out_lines: Vec<Line<'static>> = Vec::new();
    if let Some(title) = subgraph_title {
        out_lines.push(Line::from(Span::styled(title, style.title)));
    }

    if horizontal && edges.len() <= order.len() {
        // Horizontal LR flow: render nodes side-by-side with arrows between them.
        let mut row0: Vec<Span<'static>> = Vec::new();
        let mut row1: Vec<Span<'static>> = Vec::new();
        let mut row2: Vec<Span<'static>> = Vec::new();
        for (idx, id) in order.iter().enumerate() {
            let node = &nodes[id];
            let [b0, b1, b2] = render_node_box(&node.label, node.shape, 1, style);
            row0.extend(b0);
            row1.extend(b1);
            row2.extend(b2);
            if idx + 1 < order.len() {
                let next_id = &order[idx + 1];
                let edge = edges.iter().find(|e| &e.from == id && &e.to == next_id);
                let (arrow, label_top) = match edge {
                    Some(e) => {
                        let line_ch = if e.dashed { "┄" } else { "─" };
                        let l = e.label.as_deref().unwrap_or("");
                        let w = UnicodeWidthStr::width(l).max(3);
                        (format!("{}▶", line_ch.repeat(w)), pad_center(l, w + 1))
                    }
                    None => ("───▶".to_string(), "    ".to_string()),
                };
                let arrow_w = UnicodeWidthStr::width(arrow.as_str());
                row0.push(Span::styled(label_top, style.text));
                row1.push(Span::styled(arrow, style.edge));
                row2.push(Span::raw(" ".repeat(arrow_w)));
            }
        }
        out_lines.push(Line::from(row0));
        out_lines.push(Line::from(row1));
        out_lines.push(Line::from(row2));
    } else {
        // Vertical TD/TB flow: uniform box width, clean vertical arrows and branch labels.
        let max_label_w = order
            .iter()
            .map(|id| UnicodeWidthStr::width(nodes[id].label.as_str()))
            .max()
            .unwrap_or(4);
        let box_w = max_label_w + 4;
        let center_pad = " ".repeat(box_w / 2);

        for (idx, id) in order.iter().enumerate() {
            let node = &nodes[id];
            let [b0, b1, b2] = render_node_box(&node.label, node.shape, max_label_w, style);
            out_lines.push(Line::from(b0));
            out_lines.push(Line::from(b1));
            out_lines.push(Line::from(b2));

            let outgoing: Vec<&FlowEdge> = edges.iter().filter(|e| &e.from == id).collect();
            if idx + 1 < order.len() {
                let next_id = &order[idx + 1];
                if let Some(edge) = outgoing.iter().find(|e| &e.to == next_id) {
                    let stem = if edge.dashed { "┆" } else { "│" };
                    if let Some(label) = &edge.label {
                        out_lines.push(Line::from(vec![
                            Span::raw(center_pad.clone()),
                            Span::styled(format!("{stem} "), style.edge),
                            Span::styled(label.clone(), style.text),
                        ]));
                    } else {
                        out_lines.push(Line::from(vec![
                            Span::raw(center_pad.clone()),
                            Span::styled(stem, style.edge),
                        ]));
                    }
                    out_lines.push(Line::from(vec![
                        Span::raw(center_pad.clone()),
                        Span::styled("▼", style.edge),
                    ]));
                } else if !outgoing.is_empty() {
                    let targets = outgoing
                        .iter()
                        .map(|e| match &e.label {
                            Some(l) => format!("{l} -> {}", nodes[&e.to].label),
                            None => nodes[&e.to].label.clone(),
                        })
                        .collect::<Vec<_>>()
                        .join(" · ");
                    out_lines.push(Line::from(vec![
                        Span::raw(center_pad.clone()),
                        Span::styled("└─▶ ", style.edge),
                        Span::styled(targets, style.text),
                    ]));
                }
            }
        }
    }

    finalize_art(out_lines, Vec::new())
}

// ── Sequence Diagram ───────────────────────────────────────────────────────

struct SeqMessage {
    from: usize,
    to: usize,
    label: String,
    dashed: bool,
}

fn render_sequence(body: &[&str], style: MermaidStyle) -> MermaidArt {
    let mut ids: Vec<String> = Vec::new();
    let mut labels: HashMap<String, String> = HashMap::new();
    let mut messages: Vec<SeqMessage> = Vec::new();

    let ensure_participant =
        |id: &str, ids: &mut Vec<String>, labels: &mut HashMap<String, String>| -> usize {
            if let Some(pos) = ids.iter().position(|existing| existing == id) {
                return pos;
            }
            ids.push(id.to_string());
            labels
                .entry(id.to_string())
                .or_insert_with(|| id.to_string());
            ids.len() - 1
        };

    for &raw in body {
        let lower = raw.to_ascii_lowercase();
        if let Some(rest) = raw
            .strip_prefix("participant ")
            .or_else(|| raw.strip_prefix("actor "))
        {
            if let Some((id, alias)) = rest.split_once(" as ") {
                let id = id.trim();
                ensure_participant(id, &mut ids, &mut labels);
                labels.insert(id.to_string(), alias.trim().to_string());
            } else {
                ensure_participant(rest.trim(), &mut ids, &mut labels);
            }
            continue;
        }
        if lower.starts_with("note ")
            || lower.starts_with("loop ")
            || lower == "end"
            || lower.starts_with("alt ")
            || lower.starts_with("else")
        {
            continue;
        }
        let arrows = [("-->>", true), ("->>", false), ("-->", true), ("->", false)];
        for (arrow, dashed) in arrows {
            if let Some(pos) = raw.find(arrow) {
                let from_id = raw[..pos].trim();
                let after = raw[pos + arrow.len()..].trim();
                let (to_id, msg) = after
                    .split_once(':')
                    .map(|(t, m)| (t.trim(), m.trim()))
                    .unwrap_or((after, ""));
                if !from_id.is_empty() && !to_id.is_empty() {
                    let from = ensure_participant(from_id, &mut ids, &mut labels);
                    let to = ensure_participant(to_id, &mut ids, &mut labels);
                    messages.push(SeqMessage {
                        from,
                        to,
                        label: msg.to_string(),
                        dashed,
                    });
                }
                break;
            }
        }
    }

    if ids.is_empty() {
        return finalize_art(Vec::new(), vec!["empty sequence diagram".to_string()]);
    }

    let col_w = ids
        .iter()
        .map(|id| UnicodeWidthStr::width(labels[id].as_str()) + 4)
        .chain(
            messages
                .iter()
                .map(|m| UnicodeWidthStr::width(m.label.as_str()) + 4),
        )
        .max()
        .unwrap_or(10)
        .clamp(10, 26);
    let gap = 4usize;
    let stride = col_w + gap;
    let centers: Vec<usize> = (0..ids.len()).map(|i| i * stride + col_w / 2).collect();
    let total_w = ids.len() * col_w + ids.len().saturating_sub(1) * gap;

    let mut out_lines: Vec<Line<'static>> = Vec::new();
    // Header boxes
    let mut top = Vec::new();
    let mut mid = Vec::new();
    let mut bot = Vec::new();
    for (idx, id) in ids.iter().enumerate() {
        if idx > 0 {
            top.push(Span::raw(" ".repeat(gap)));
            mid.push(Span::raw(" ".repeat(gap)));
            bot.push(Span::raw(" ".repeat(gap)));
        }
        let inner = col_w - 2;
        top.push(Span::styled(
            format!("┌{}┐", "─".repeat(inner)),
            style.border,
        ));
        mid.push(Span::styled("│", style.border));
        mid.push(Span::styled(pad_center(&labels[id], inner), style.title));
        mid.push(Span::styled("│", style.border));
        bot.push(Span::styled(
            format!("└{}┘", "─".repeat(inner)),
            style.border,
        ));
    }
    out_lines.push(Line::from(top));
    out_lines.push(Line::from(mid));
    out_lines.push(Line::from(bot));

    let lifeline_line = |centers: &[usize]| -> Line<'static> {
        let mut chars = vec![' '; total_w];
        for &c in centers {
            if c < chars.len() {
                chars[c] = '│';
            }
        }
        Line::from(Span::styled(
            chars.into_iter().collect::<String>(),
            style.border,
        ))
    };

    for msg in &messages {
        out_lines.push(lifeline_line(&centers));
        if msg.from == msg.to {
            let c = centers[msg.from];
            let mut spans = vec![Span::raw(" ".repeat(c))];
            spans.push(Span::styled("├─▶ ", style.edge));
            spans.push(Span::styled(msg.label.clone(), style.text));
            out_lines.push(Line::from(spans));
            continue;
        }
        let left_c = centers[msg.from].min(centers[msg.to]);
        let right_c = centers[msg.from].max(centers[msg.to]);
        let span_w = right_c.saturating_sub(left_c + 1);
        // Label row above arrow
        if !msg.label.is_empty() {
            let centered = pad_center(&msg.label, span_w);
            let mut label_spans = Vec::new();
            let mut cursor = 0usize;
            for &c in &centers {
                if c > left_c && c < right_c {
                    continue;
                }
                if c == left_c {
                    label_spans.push(Span::raw(" ".repeat(c.saturating_sub(cursor))));
                    label_spans.push(Span::styled("│", style.border));
                    label_spans.push(Span::styled(centered.clone(), style.text));
                    cursor = right_c;
                } else {
                    if c > cursor {
                        label_spans.push(Span::raw(" ".repeat(c - cursor)));
                    }
                    label_spans.push(Span::styled("│", style.border));
                    cursor = c + 1;
                }
            }
            out_lines.push(Line::from(label_spans));
        }
        // Arrow row
        let dash = if msg.dashed { '┄' } else { '─' };
        let arrow_str = if msg.from < msg.to {
            format!("{}▶", dash.to_string().repeat(span_w.saturating_sub(1)))
        } else {
            format!("◀{}", dash.to_string().repeat(span_w.saturating_sub(1)))
        };
        let mut arrow_spans = Vec::new();
        let mut cursor = 0usize;
        for &c in &centers {
            if c > left_c && c < right_c {
                continue;
            }
            if c == left_c {
                arrow_spans.push(Span::raw(" ".repeat(c.saturating_sub(cursor))));
                arrow_spans.push(Span::styled("│", style.border));
                arrow_spans.push(Span::styled(arrow_str.clone(), style.edge));
                cursor = right_c;
            } else {
                if c > cursor {
                    arrow_spans.push(Span::raw(" ".repeat(c - cursor)));
                }
                arrow_spans.push(Span::styled("│", style.border));
                cursor = c + 1;
            }
        }
        out_lines.push(Line::from(arrow_spans));
    }
    out_lines.push(lifeline_line(&centers));
    finalize_art(out_lines, Vec::new())
}

// ── State Diagram ──────────────────────────────────────────────────────────

fn render_state(body: &[&str], style: MermaidStyle) -> MermaidArt {
    let mut converted: Vec<String> = Vec::new();
    for &raw in body {
        if let Some((lhs, rest)) = raw.split_once("-->") {
            let from = lhs.trim();
            let (to, label) = rest
                .split_once(':')
                .map(|(t, l)| (t.trim(), Some(l.trim())))
                .unwrap_or((rest.trim(), None));
            let fmt = |id: &str| {
                if id == "[*]" {
                    "START(●)".to_string()
                } else {
                    format!("{id}({id})")
                }
            };
            let line = if let Some(l) = label.filter(|l| !l.is_empty()) {
                format!("{} -->|{l}| {}", fmt(from), fmt(to))
            } else {
                format!("{} --> {}", fmt(from), fmt(to))
            };
            converted.push(line);
        }
    }
    let refs: Vec<&str> = converted.iter().map(String::as_str).collect();
    render_flowchart(&refs, false, style)
}

// ── Class Diagram ──────────────────────────────────────────────────────────

fn render_class(body: &[&str], style: MermaidStyle) -> MermaidArt {
    let mut classes: Vec<(String, Vec<String>)> = Vec::new();
    let mut relations: Vec<String> = Vec::new();
    let mut current: Option<(String, Vec<String>)> = None;

    for &raw in body {
        if let Some((name, mut members)) = current.take() {
            if raw == "}" {
                classes.push((name, members));
            } else {
                members.push(raw.to_string());
                current = Some((name, members));
            }
            continue;
        }
        if let Some(rest) = raw.strip_prefix("class ") {
            if let Some(open) = rest.find('{') {
                let name = rest[..open].trim().to_string();
                let tail = rest[open + 1..].trim();
                if tail.ends_with('}') {
                    classes.push((name, Vec::new()));
                } else {
                    current = Some((name, Vec::new()));
                }
            } else {
                classes.push((rest.trim().to_string(), Vec::new()));
            }
        } else if raw.contains("--") || raw.contains("..") {
            relations.push(raw.to_string());
        }
    }
    if let Some(open) = current {
        classes.push(open);
    }
    if classes.is_empty() && relations.is_empty() {
        return finalize_art(Vec::new(), vec!["empty class diagram".to_string()]);
    }

    let mut out = Vec::new();
    for (idx, (name, members)) in classes.iter().enumerate() {
        if idx > 0 {
            out.push(Line::default());
        }
        let inner_w = members
            .iter()
            .map(|m| UnicodeWidthStr::width(m.as_str()))
            .chain(std::iter::once(UnicodeWidthStr::width(name.as_str())))
            .max()
            .unwrap_or(4);
        let bar = "─".repeat(inner_w + 2);
        out.push(Line::from(Span::styled(format!("┌{bar}┐"), style.border)));
        out.push(Line::from(vec![
            Span::styled("│ ", style.border),
            Span::styled(pad_center(name, inner_w), style.title),
            Span::styled(" │", style.border),
        ]));
        if !members.is_empty() {
            out.push(Line::from(Span::styled(format!("├{bar}┤"), style.border)));
            for m in members {
                let pad = inner_w.saturating_sub(UnicodeWidthStr::width(m.as_str()));
                out.push(Line::from(vec![
                    Span::styled("│ ", style.border),
                    Span::styled(format!("{m}{}", " ".repeat(pad)), style.text),
                    Span::styled(" │", style.border),
                ]));
            }
        }
        out.push(Line::from(Span::styled(format!("└{bar}┘"), style.border)));
    }
    for rel in relations {
        out.push(Line::from(Span::styled(rel, style.edge)));
    }
    finalize_art(out, Vec::new())
}

// ── ER Diagram ─────────────────────────────────────────────────────────────

fn render_er(body: &[&str], style: MermaidStyle) -> MermaidArt {
    let mut out = Vec::new();
    for &raw in body {
        if raw.contains("--") || raw.contains("..") {
            let pretty = raw.replace("--", "──").replace("..", "┄┄");
            out.push(Line::from(Span::styled(pretty, style.edge)));
        } else if !raw.is_empty() && raw != "}" && !raw.ends_with('{') {
            out.push(Line::from(vec![
                Span::styled("  │ ", style.border),
                Span::styled(raw.to_string(), style.text),
            ]));
        } else if let Some(entity) = raw.strip_suffix('{') {
            let name = entity.trim();
            let bar = "─".repeat(UnicodeWidthStr::width(name) + 2);
            out.push(Line::from(Span::styled(format!("┌{bar}┐"), style.border)));
            out.push(Line::from(vec![
                Span::styled("│ ", style.border),
                Span::styled(name.to_string(), style.title),
                Span::styled(" │", style.border),
            ]));
            out.push(Line::from(Span::styled(format!("└{bar}┘"), style.border)));
        }
    }
    if out.is_empty() {
        return finalize_art(Vec::new(), vec!["empty ER diagram".to_string()]);
    }
    finalize_art(out, Vec::new())
}

/// Build a [`MermaidStyle`] from theme foreground tokens (`borderMuted`, `text`, `accent`).
pub(crate) fn mermaid_style(border: Style, text: Style, accent: Style) -> MermaidStyle {
    MermaidStyle {
        border,
        text,
        edge: accent,
        title: accent.add_modifier(Modifier::BOLD),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_style() -> MermaidStyle {
        mermaid_style(Style::default(), Style::default(), Style::default())
    }

    fn plain_text(art: &MermaidArt) -> String {
        art.lines
            .iter()
            .map(|l| {
                l.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn renders_flowchart_lr_and_td_with_box_drawing() {
        let lr = render_mermaid("flowchart LR\nA[Start] -->|go| B[End]", test_style()).unwrap();
        let text = plain_text(&lr);
        assert!(text.contains("┌"));
        assert!(text.contains("Start"));
        assert!(text.contains("End"));
        assert!(text.contains("▶"));
        assert!(lr.warnings.is_empty());

        let td = render_mermaid("graph TD\nA[Build] --> B[Test]", test_style()).unwrap();
        let td_text = plain_text(&td);
        assert!(td_text.contains("Build"));
        assert!(td_text.contains("▼"));
        assert!(td_text.contains("Test"));
    }

    #[test]
    fn renders_sequence_and_class_diagrams() {
        let seq = render_mermaid(
            "sequenceDiagram\nparticipant U as User\nparticipant S as Server\nU->>S: GET /api\nS-->>U: 200 OK",
            test_style(),
        )
        .unwrap();
        let seq_text = plain_text(&seq);
        assert!(seq_text.contains("User"));
        assert!(seq_text.contains("Server"));
        assert!(seq_text.contains("GET /api"));
        assert!(seq_text.contains("200 OK"));
        assert!(seq_text.contains('▶'));
        assert!(seq_text.contains('◀'));

        let cls = render_mermaid("classDiagram\nclass Foo {\n+bar()\n}", test_style()).unwrap();
        let cls_text = plain_text(&cls);
        assert!(cls_text.contains("Foo"));
        assert!(cls_text.contains("+bar()"));
        assert!(cls_text.contains("├"));
    }
}
