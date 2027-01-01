use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fmt;
use std::sync::LazyLock;

pub const MAX_INPUT_BYTES: usize = 1024 * 1024;
const MAX_OUTPUT_BYTES: usize = 1_600_000;
const MAX_CHANGES: usize = 2048;
const MAX_FILES: usize = 500;
const MAX_SAFE_INTEGER: u64 = (1 << 53) - 1;

static VISUALIZATION_PATH: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?:^|[\\/])(?:\.codex|(?:\.codex-workspaces|OpenAI[\\/]Codex[\\/]workspaces)",
        r"(?:[\\/]instances[\\/][0-9a-f-]+)?)[\\/]visualizations[\\/][0-9]{4}[\\/]",
        r"[0-9]{2}[\\/][0-9]{2}[\\/][A-Za-z0-9_-]+[\\/][a-z0-9]+(?:-[a-z0-9]+)*\.html\z",
    ))
    .expect("可视化路径正则固定")
});
static HUNK_HEADER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^@@ -[0-9]+(?:,([0-9]+))? \+[0-9]+(?:,([0-9]+))? @@(?: .*)?\z")
        .expect("差异区块正则固定")
});
static DIFF_METADATA: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"^(?:index |old mode |new mode |new file mode |deleted file mode |",
        r"(?:dis)?similarity index |(?:rename|copy) (?:from|to) |--- |\+\+\+ )",
    ))
    .expect("差异元数据正则固定")
});
static BINARY_DIFF: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^Binary files .+ and .+ differ\z").expect("二进制差异正则固定"));

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ChangeType {
    Add,
    Update,
    Delete,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct ChangeKind {
    #[serde(rename = "type")]
    pub change_type: ChangeType,
    pub move_path: Option<String>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct FileChange {
    pub path: String,
    pub kind: ChangeKind,
    pub diff: String,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct DiffBatch {
    pub cwd: Option<String>,
    pub changes: Vec<FileChange>,
}

#[derive(Debug, Default, PartialEq, Eq, Serialize)]
pub struct FileReport {
    pub additions: usize,
    pub deletions: usize,
    pub files: Vec<FileSummary>,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct FileSummary {
    pub path: String,
    pub kind: ChangeType,
    pub additions: usize,
    pub deletions: usize,
    pub binary: bool,
    pub diffs: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReportError {
    BadInput,
    Incomplete,
    TooLarge,
}

impl ReportError {
    pub const fn code(self) -> &'static str {
        match self {
            Self::BadInput => "BAD_REPORT",
            Self::Incomplete => "REPORT_INCOMPLETE",
            Self::TooLarge => "REPORT_TOO_LARGE",
        }
    }
}

impl fmt::Display for ReportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::BadInput => "文件汇总输入格式无效",
            Self::Incomplete => "这份报告的文件差异格式不完整",
            Self::TooLarge => "这份报告的差异过大，请在电脑端查看",
        })
    }
}

impl std::error::Error for ReportError {}

struct ParsedDiff {
    additions: usize,
    deletions: usize,
    binary: bool,
    diff: String,
}

fn parse_hunk_length(text: Option<regex::Match<'_>>) -> Result<u64, ReportError> {
    let Some(text) = text else { return Ok(1) };
    text.as_str()
        .parse::<u64>()
        .ok()
        .filter(|count| *count <= MAX_SAFE_INTEGER)
        .ok_or(ReportError::Incomplete)
}

/// 校验每个区块的原文和修改后行数，防止截断差异被当成完整报告。
fn parse_update(diff: String, renamed: bool) -> Result<ParsedDiff, ReportError> {
    let mut additions = 0;
    let mut deletions = 0;
    let mut old_remaining: u64 = 0;
    let mut new_remaining: u64 = 0;
    let mut seen_header = false;
    let mut seen_hunk = false;
    let mut file_change = renamed;
    for line in diff.strip_suffix('\n').unwrap_or(&diff).split('\n') {
        if line == "\\ No newline at end of file" {
            continue;
        }
        if old_remaining > 0 || new_remaining > 0 {
            match line.as_bytes().first() {
                Some(b' ') if old_remaining > 0 && new_remaining > 0 => {
                    old_remaining -= 1;
                    new_remaining -= 1;
                }
                Some(b'+') if new_remaining > 0 => {
                    new_remaining -= 1;
                    additions += 1;
                }
                Some(b'-') if old_remaining > 0 => {
                    old_remaining -= 1;
                    deletions += 1;
                }
                _ => return Err(ReportError::Incomplete),
            }
            continue;
        }
        if line.starts_with("@@") {
            let hunk = HUNK_HEADER.captures(line).ok_or(ReportError::Incomplete)?;
            old_remaining = parse_hunk_length(hunk.get(1))?;
            new_remaining = parse_hunk_length(hunk.get(2))?;
            seen_hunk = true;
        } else if line.starts_with("diff --git ") {
            if seen_header || seen_hunk {
                return Err(ReportError::Incomplete);
            }
            seen_header = true;
        } else if !seen_hunk && (line == "GIT binary patch" || BINARY_DIFF.is_match(line)) {
            return Ok(ParsedDiff {
                additions: 0,
                deletions: 0,
                binary: true,
                diff,
            });
        } else if !line.is_empty() && (seen_hunk || !DIFF_METADATA.is_match(line)) {
            return Err(ReportError::Incomplete);
        } else if [
            "new mode ",
            "new file mode ",
            "deleted file mode ",
            "rename to ",
            "copy to ",
        ]
        .iter()
        .any(|prefix| line.starts_with(*prefix))
        {
            file_change = true;
        }
    }
    if old_remaining > 0 || new_remaining > 0 || !(seen_hunk || file_change) {
        return Err(ReportError::Incomplete);
    }
    Ok(ParsedDiff {
        additions,
        deletions,
        binary: false,
        diff,
    })
}

fn quote_path(side: &str, path: &str) -> String {
    let path = format!("{side}/{path}");
    if path.bytes().any(|b| b < 32 || b == b'"' || b == b'\\') {
        serde_json::to_string(&path).expect("字符串可序列化")
    } else {
        path
    }
}

/// 新增和删除收到的是完整正文，空文件也必须出现在文件列表中。
fn whole_file(path: &str, text: &str, added: bool) -> ParsedDiff {
    use fmt::Write;

    let old_path = quote_path("a", path);
    let new_path = quote_path("b", path);
    let mode = if added { "new file" } else { "deleted file" };
    let before = if added { "/dev/null" } else { &old_path };
    let after = if added { &new_path } else { "/dev/null" };
    let mut diff = format!(
        "diff --git {old_path} {new_path}\n{mode} mode 100644\n--- {before}\n+++ {after}\n"
    );
    let lines = text.split_terminator('\n');
    let count = lines.clone().count();
    if count > 0 {
        if added {
            let _ = writeln!(diff, "@@ -0,0 +1,{count} @@");
        } else {
            let _ = writeln!(diff, "@@ -1,{count} +0,0 @@");
        }
        let prefix = if added { '+' } else { '-' };
        for line in lines {
            let _ = writeln!(diff, "{prefix}{line}");
        }
        if !text.ends_with('\n') {
            diff.push_str("\\ No newline at end of file\n");
        }
    }
    ParsedDiff {
        additions: if added { count } else { 0 },
        deletions: if added { 0 } else { count },
        binary: false,
        diff,
    }
}

/// 复用旧桥接侧的结构化差异规则。保留文件首次出现顺序以及同一文件的多段差异。
pub fn summarize_diffs(batches: &[DiffBatch]) -> Result<FileReport, ReportError> {
    if batches.len() > MAX_CHANGES {
        return Err(ReportError::BadInput);
    }
    let mut total_changes = 0;
    let mut input_bytes = 0;
    for batch in batches {
        total_changes += batch.changes.len();
        if total_changes > MAX_CHANGES
            || batch
                .cwd
                .as_ref()
                .is_some_and(|cwd| cwd.encode_utf16().count() > 32768)
        {
            return Err(ReportError::BadInput);
        }
        if let Some(cwd) = &batch.cwd {
            input_bytes += cwd.len();
        }
        for change in &batch.changes {
            input_bytes += change.path.len() + change.diff.len();
            input_bytes += change.kind.move_path.as_ref().map_or(0, String::len);
            if input_bytes > MAX_INPUT_BYTES {
                return Err(ReportError::TooLarge);
            }
        }
    }
    if serde_json::to_vec(batches)
        .map_err(|_| ReportError::BadInput)?
        .len()
        > MAX_INPUT_BYTES
    {
        return Err(ReportError::TooLarge);
    }

    let mut report = FileReport::default();
    let mut file_indices = HashMap::new();
    let mut diff_bytes = 0;
    for change in batches.iter().flat_map(|batch| &batch.changes) {
        let kind = change.kind.change_type;
        let path = if kind == ChangeType::Update {
            change.kind.move_path.as_deref().unwrap_or(&change.path)
        } else {
            &change.path
        };
        if path.is_empty() || path.as_bytes().contains(&0) {
            return Err(ReportError::Incomplete);
        }
        if VISUALIZATION_PATH.is_match(path) {
            continue;
        }

        let diff = change.diff.replace("\r\n", "\n");
        let parsed = match kind {
            ChangeType::Update => parse_update(diff, path != change.path)?,
            ChangeType::Add => whole_file(path, &diff, true),
            ChangeType::Delete => whole_file(path, &diff, false),
        };
        diff_bytes += parsed.diff.len();
        if diff_bytes > MAX_OUTPUT_BYTES {
            return Err(ReportError::TooLarge);
        }
        let index = *file_indices.entry(path).or_insert_with(|| {
            let index = report.files.len();
            report.files.push(FileSummary {
                path: path.to_owned(),
                kind,
                additions: 0,
                deletions: 0,
                binary: false,
                diffs: vec![],
            });
            index
        });
        if report.files.len() > MAX_FILES {
            return Err(ReportError::TooLarge);
        }
        let file = &mut report.files[index];
        if kind == ChangeType::Delete || file.kind != ChangeType::Add {
            file.kind = kind;
        }
        file.binary |= parsed.binary;
        file.additions += parsed.additions;
        file.deletions += parsed.deletions;
        file.diffs.push(parsed.diff);
        report.additions += parsed.additions;
        report.deletions += parsed.deletions;
    }
    if serde_json::to_vec(&report)
        .map_err(|_| ReportError::BadInput)?
        .len()
        > MAX_OUTPUT_BYTES
    {
        return Err(ReportError::TooLarge);
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn update(diff: &str) -> Result<ParsedDiff, ReportError> {
        parse_update(diff.to_owned(), false)
    }

    #[test]
    fn keeps_empty_files_and_counts_text_on_either_side() {
        let added = whole_file("空文件.uts", "", true);
        assert_eq!(added.additions, 0);
        assert!(added.diff.ends_with("+++ b/空文件.uts\n"));
        let deleted = whole_file("旧文件.uts", "\n一\n二", false);
        assert_eq!(deleted.deletions, 3);
        assert!(
            deleted
                .diff
                .ends_with("-\n-一\n-二\n\\ No newline at end of file\n")
        );
    }

    #[test]
    fn rejects_extra_truncated_or_malformed_hunk_lines() {
        for diff in [
            "@@ -1,2 +1,2 @@\n-old\n+new\n",
            "@@ -1 +1 @@\n-old\n+new\n+extra\n",
            "@@ -1,0 +1 @@\n-old\n+new\n",
            "@@ -1,9007199254740992 +1 @@\n-old\n+new\n",
        ] {
            assert!(matches!(update(diff), Err(ReportError::Incomplete)));
        }
    }

    #[test]
    fn does_not_count_diff_headers_or_binary_body_as_code() {
        let diff = update("@@ -1 +1 @@\n---原来的代码\n+++新的代码\n").unwrap();
        assert_eq!((diff.additions, diff.deletions, diff.binary), (1, 1, false));
        let diff = update(
            "diff --git a/image.png b/image.png\nGIT binary patch\nliteral 12\n+not-a-line\n",
        )
        .unwrap();
        assert_eq!((diff.additions, diff.deletions, diff.binary), (0, 0, true));
    }

    #[test]
    fn enforces_report_size_bounds() {
        let input = format!(
            "[{{\"changes\":[{{\"path\":\"demo.uts\",\"kind\":{{\"type\":\"add\"}},\"diff\":\"{}\"}}]}}]",
            "x".repeat(MAX_INPUT_BYTES)
        );
        let batch: Vec<DiffBatch> = serde_json::from_str(&input).unwrap();
        assert_eq!(summarize_diffs(&batch), Err(ReportError::TooLarge));
    }
}
