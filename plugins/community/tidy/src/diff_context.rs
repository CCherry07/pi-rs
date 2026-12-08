//! Diff context trimmer matching `Andy8647/pi-tidy` (`tools/diff-context.ts`).

/// Default context lines written by Pi's edit tool.
pub const PI_DIFF_CONTEXT: usize = 4;

fn is_change_row(row: &str) -> bool {
    row.starts_with('+') || row.starts_with('-')
}

fn is_skip_row(row: &str) -> bool {
    let trimmed = row.trim_start_matches(' ');
    row.starts_with(' ') && trimmed == "..."
}

fn numbered_width(row: &str) -> Option<usize> {
    let bytes = row.as_bytes();
    if bytes.is_empty() || !matches!(bytes[0], b' ' | b'+' | b'-') {
        return None;
    }
    let rest = &row[1..];
    let space_idx = rest.find(' ')?;
    let num_field = &rest[..space_idx];
    let trimmed = num_field.trim_start_matches(' ');
    if !trimmed.is_empty() && trimmed.bytes().all(|b| b.is_ascii_digit()) {
        Some(num_field.len())
    } else {
        None
    }
}

/// Trims a numbered Pi display diff to keep at most `context` unchanged rows (`0..=4`) on each
/// side of every change, replacing omitted stretches with Pi's ` ...` skip marker.
pub fn trim_diff_context(diff: &str, context: usize) -> String {
    if context >= PI_DIFF_CONTEXT {
        return diff.to_string();
    }
    let rows: Vec<&str> = diff.split('\n').collect();
    let Some(width) = rows.iter().find_map(|row| numbered_width(row)) else {
        return diff.to_string();
    };
    if !rows.iter().any(|row| is_change_row(row)) {
        return diff.to_string();
    }
    let skip = format!(" {} ...", " ".repeat(width));
    let mut out: Vec<String> = Vec::with_capacity(rows.len());
    let mut index = 0usize;
    while index < rows.len() {
        if is_change_row(rows[index]) {
            out.push(rows[index].to_string());
            index += 1;
            continue;
        }
        let start = index;
        while index < rows.len() && !is_change_row(rows[index]) {
            index += 1;
        }
        let run = &rows[start..index];
        let lines: Vec<&str> = run
            .iter()
            .copied()
            .filter(|row| !is_skip_row(row))
            .collect();
        let skipped = lines.len() < run.len();
        let after = if start > 0 { context } else { 0 };
        let before = if index < rows.len() { context } else { 0 };
        if !skipped && lines.len() <= after + before {
            for line in lines {
                out.push(line.to_string());
            }
            continue;
        }
        for line in lines.iter().take(after) {
            out.push((*line).to_string());
        }
        out.push(skip.clone());
        let tail_start = lines.len().saturating_sub(before).max(after);
        for line in &lines[tail_start..] {
            out.push((*line).to_string());
        }
    }
    out.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trims_context_lines_and_inserts_skip_markers() {
        let diff = [
            " 1 ctx1", " 2 ctx2", " 3 ctx3", " 4 ctx4", "-5 old", "+5 new", " 6 ctx6", " 7 ctx7",
            " 8 ctx8", " 9 ctx9",
        ]
        .join("\n");

        let trimmed_1 = trim_diff_context(&diff, 1);
        assert_eq!(
            trimmed_1,
            ["   ...", " 4 ctx4", "-5 old", "+5 new", " 6 ctx6", "   ..."].join("\n")
        );

        let trimmed_0 = trim_diff_context(&diff, 0);
        assert_eq!(
            trimmed_0,
            ["   ...", "-5 old", "+5 new", "   ..."].join("\n")
        );

        assert_eq!(trim_diff_context(&diff, 4), diff);
    }
}
