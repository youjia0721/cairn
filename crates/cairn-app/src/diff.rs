//! Line-based unified diff shared by the assistant's `apply` preview and the
//! drawer's YAML editor review step.
//!
//! Unchanged lines are prefixed with a space, removals with `-`, additions
//! with `+`. The LCS table is bounded so a pathological manifest cannot make
//! one render frame expensive.
pub fn unified_diff(before: &str, after: &str, max_lines: usize) -> String {
    let a: Vec<&str> = before.lines().collect();
    let b: Vec<&str> = after.lines().collect();
    let (n, m) = (a.len(), b.len());
    if n.saturating_mul(m) > 4_000_000 {
        return format!(
            "object too large to diff line by line ({} → {} lines)",
            n, m
        );
    }
    let mut dp = vec![vec![0u32; m + 1]; n + 1];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            dp[i][j] = if a[i] == b[j] {
                dp[i + 1][j + 1] + 1
            } else {
                dp[i + 1][j].max(dp[i][j + 1])
            };
        }
    }
    let mut lines: Vec<(char, &str)> = Vec::new();
    let (mut i, mut j) = (0usize, 0usize);
    while i < n && j < m {
        if a[i] == b[j] {
            lines.push((' ', a[i]));
            i += 1;
            j += 1;
        } else if dp[i + 1][j] >= dp[i][j + 1] {
            lines.push(('-', a[i]));
            i += 1;
        } else {
            lines.push(('+', b[j]));
            j += 1;
        }
    }
    while i < n {
        lines.push(('-', a[i]));
        i += 1;
    }
    while j < m {
        lines.push(('+', b[j]));
        j += 1;
    }
    if lines.iter().all(|(tag, _)| *tag == ' ') {
        return "no visible changes".into();
    }
    render(&lines, max_lines)
}

/// Diff over whole lines that marks the changed region with context, used by
/// the YAML editor where only the operator's edits matter. Falls back to the
/// full [`unified_diff`] when the edit is large.
pub fn changed_lines(before: &str, after: &str, max_lines: usize) -> String {
    let diff = unified_diff(before, after, usize::MAX);
    if diff == "no visible changes" || !diff.contains('\n') {
        return diff;
    }
    let lines: Vec<(char, &str)> = diff
        .lines()
        .map(|line| {
            let tag = line.chars().next().unwrap_or(' ');
            (tag, line.get(1..).unwrap_or(""))
        })
        .collect();
    let changed: Vec<usize> = lines
        .iter()
        .enumerate()
        .filter(|(_, (tag, _))| *tag != ' ')
        .map(|(index, _)| index)
        .collect();
    if changed.is_empty() {
        return "no visible changes".into();
    }
    // Keep two lines of context around every change, merging windows.
    let mut keep = vec![false; lines.len()];
    for index in changed {
        let start = index.saturating_sub(2);
        let end = (index + 2).min(lines.len() - 1);
        for slot in keep.iter_mut().take(end + 1).skip(start) {
            *slot = true;
        }
    }
    let mut out = String::new();
    let mut shown = 0usize;
    let mut skipped = false;
    for (index, (tag, text)) in lines.iter().enumerate() {
        if !keep[index] {
            skipped = true;
            continue;
        }
        if skipped && !out.is_empty() {
            out.push_str("\n…");
            shown += 1;
        }
        skipped = false;
        if shown >= max_lines {
            out.push_str("\n… more diff lines");
            break;
        }
        if !out.is_empty() {
            out.push('\n');
        }
        out.push(*tag);
        out.push_str(text);
        shown += 1;
    }
    if skipped {
        out.push_str("\n…");
    }
    out
}

fn render(lines: &[(char, &str)], max_lines: usize) -> String {
    let total = lines.len();
    let mut out = String::new();
    for (tag, text) in lines.iter().take(max_lines) {
        if !out.is_empty() {
            out.push('\n');
        }
        out.push(*tag);
        out.push_str(text);
    }
    if total > max_lines {
        out.push_str(&format!("\n… {} more diff lines", total - max_lines));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{changed_lines, unified_diff};

    #[test]
    fn unified_diff_marks_changed_lines_and_caps_output() {
        let before = "kind: ConfigMap\ndata:\n  a: one\n  b: two\n";
        let after = "kind: ConfigMap\ndata:\n  a: one\n  b: three\n  c: four\n";
        let diff = unified_diff(before, after, 60);
        assert!(diff.contains(" kind: ConfigMap"));
        assert!(diff.contains("-  b: two"));
        assert!(diff.contains("+  b: three"));
        assert!(diff.contains("+  c: four"));
        assert_eq!(unified_diff(before, before, 60), "no visible changes");
        let capped = unified_diff(&"a\n".repeat(20), &"b\n".repeat(20), 5);
        assert_eq!(capped.lines().count(), 6);
        assert!(capped.contains("more diff lines"));
    }

    #[test]
    fn changed_lines_keeps_context_around_edits_and_elides_far_lines() {
        let before: String = (0..20).map(|i| format!("line {i}: value\n")).collect();
        let after = before.replace("line 10: value", "line 10: changed");
        let diff = changed_lines(&before, &after, 80);
        assert!(diff.contains("-line 10: value"));
        assert!(diff.contains("+line 10: changed"));
        assert!(diff.contains(" line 8: value"));
        assert!(diff.contains(" line 12: value"));
        assert!(!diff.contains("line 1: value"));
        assert!(diff.contains("…"));
        assert_eq!(changed_lines(&before, &before, 80), "no visible changes");
    }
}
