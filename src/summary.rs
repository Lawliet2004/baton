//! Renders the compact summary and keeps it within its size limit.

use crate::git::{ChangeKind, ChangedFile};
use crate::text::{clean, clean_path, shorten, shorten_start};

#[derive(Debug, Clone, Default)]
pub struct Summary {
    pub goal: String,
    pub head: Option<String>,
    pub branch: Option<String>,
    pub operation: Option<&'static str>,
    pub files: Vec<ChangedFile>,
    pub checks: Vec<CheckLine>,
    /// Open records only, newest first.
    pub blockers: Vec<RecordLine>,
    pub decisions: Vec<RecordLine>,
    pub next_steps: Vec<RecordLine>,
    /// The most recent handoff note.
    pub handoff: Option<RecordLine>,
    pub warnings: Vec<String>,
    pub max_chars: usize,
}

#[derive(Debug, Clone)]
pub struct CheckLine {
    pub name: String,
    /// `None` when the check has never run.
    pub result: Option<CheckResult>,
}

#[derive(Debug, Clone)]
pub struct CheckResult {
    pub status: CheckStatus,
    /// The useful part of the output, such as the failing test's name.
    pub detail: String,
    pub freshness: Freshness,
    /// For a check that is not passing: when it last did, and what changed.
    pub last_pass: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckStatus {
    Passed,
    Failed,
    TimedOut,
    CouldNotRun,
    Inconclusive,
}

impl CheckStatus {
    const ALL: [Self; 5] = [
        Self::Passed,
        Self::Failed,
        Self::TimedOut,
        Self::CouldNotRun,
        Self::Inconclusive,
    ];

    /// The name used in the database.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Passed => "passed",
            Self::Failed => "failed",
            Self::TimedOut => "timed_out",
            Self::CouldNotRun => "could_not_run",
            Self::Inconclusive => "inconclusive",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|status| status.as_str() == text)
    }

    /// How it is shown. Everything but a pass stands out.
    pub fn label(self) -> &'static str {
        match self {
            Self::Passed => "passed",
            Self::Failed => "FAILED",
            Self::TimedOut => "TIMED OUT",
            Self::CouldNotRun => "COULD NOT RUN",
            Self::Inconclusive => "INCONCLUSIVE",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Freshness {
    Current,
    /// The files are the same, but the commit or the staging area is not.
    SameFiles {
        new_commit: bool,
    },
    Stale {
        files_changed: usize,
    },
    /// The code changed, but the old commit is gone, so it is unclear how much.
    StaleUnknown,
    /// The result is from a different command than the one configured now.
    CommandChanged,
}

#[derive(Debug, Clone)]
pub struct RecordLine {
    pub id: i64,
    pub text: String,
}

impl CheckLine {
    fn is_problem(&self) -> bool {
        self.result
            .as_ref()
            .is_some_and(|r| r.status != CheckStatus::Passed)
    }
}

/// How much of each part to show.
#[derive(Debug, Clone)]
struct Budget {
    decisions: usize,
    files: usize,
    check_detail: usize,
    record_text: usize,
    header_text: usize,
    /// Checks that passed or never ran.
    other_checks: usize,
    warnings: usize,
    problems: usize,
    blockers: usize,
    next_steps: usize,
}

impl Budget {
    fn full(summary: &Summary) -> Self {
        let problems = summary.checks.iter().filter(|c| c.is_problem()).count();
        Self {
            decisions: summary.decisions.len().min(5),
            files: summary.files.len().min(10),
            check_detail: 300,
            record_text: 200,
            header_text: 200,
            other_checks: summary.checks.len() - problems,
            warnings: summary.warnings.len().min(3),
            problems,
            blockers: summary.blockers.len(),
            next_steps: summary.next_steps.len().min(3),
        }
    }
}

/// One part of the budget and the least it can be lowered to.
type Step = (fn(&mut Budget) -> &mut usize, usize);

/// What to give up, in order: old decisions, the file list, check output, then
/// the length of every text. Problems, blockers and next steps lose whole
/// entries only when even their shortened forms cannot all fit, and the
/// summary then says how many are missing.
const STEPS: [Step; 15] = [
    (|b| &mut b.decisions, 1),
    (|b| &mut b.files, 0),
    (|b| &mut b.check_detail, 40),
    (|b| &mut b.decisions, 0),
    (|b| &mut b.record_text, 40),
    (|b| &mut b.header_text, 40),
    (|b| &mut b.other_checks, 0),
    (|b| &mut b.warnings, 1),
    (|b| &mut b.blockers, 3),
    (|b| &mut b.problems, 3),
    (|b| &mut b.check_detail, 10),
    (|b| &mut b.record_text, 20),
    (|b| &mut b.blockers, 1),
    (|b| &mut b.next_steps, 1),
    (|b| &mut b.problems, 1),
];

/// Collects lines, printing each label once, and counts shortened texts.
#[derive(Default)]
struct Page {
    text: String,
    label: &'static str,
    cut_texts: usize,
    cut_chars: usize,
    cut_tools: Vec<&'static str>,
}

impl Page {
    fn line(&mut self, label: &'static str, content: &str) {
        let shown = if self.label == label { "" } else { label };
        self.label = label;
        self.text.push_str(&format!("{shown:<10}{content}\n"));
    }

    fn cut(&mut self, input: &str, max: usize, tool: &'static str) -> String {
        let (text, removed) = shorten(&clean(input), max);
        if removed > 0 {
            self.cut_texts += 1;
            self.cut_chars += removed;
            if !self.cut_tools.contains(&tool) {
                self.cut_tools.push(tool);
            }
        }
        text
    }

    fn records(&mut self, label: &'static str, records: &[RecordLine], show: usize, max: usize) {
        for record in &records[..show] {
            let text = self.cut(&record.text, max, "baton_recall");
            self.line(label, &format!("#{} {text} (claimed)", record.id));
        }
        let hidden = records.len() - show;
        if hidden > 0 {
            self.line(label, &format!("{hidden} more (baton_recall)"));
        }
    }
}

impl Summary {
    /// The summary, never longer than `max_chars` characters.
    pub fn render(&self) -> String {
        let fits = |page: &String| page.chars().count() <= self.max_chars;
        let mut budget = Budget::full(self);
        let mut page = self.render_with(&budget);
        for (part, floor) in STEPS {
            if fits(&page) {
                return page;
            }
            let mut too_big = *part(&mut budget);
            if too_big <= floor {
                continue;
            }
            *part(&mut budget) = floor;
            page = self.render_with(&budget);
            if !fits(&page) {
                continue;
            }
            // This step is enough, so search for the most it can keep.
            let mut fitting = floor;
            while too_big - fitting > 1 {
                let middle = fitting + (too_big - fitting) / 2;
                *part(&mut budget) = middle;
                let candidate = self.render_with(&budget);
                if fits(&candidate) {
                    fitting = middle;
                    page = candidate;
                } else {
                    too_big = middle;
                }
            }
            return page;
        }
        // Cutting is unreachable for limits the config accepts, but the limit
        // is a promise, so enforce it here too.
        shorten(&page, self.max_chars).0
    }

    fn render_with(&self, budget: &Budget) -> String {
        let mut page = Page::default();
        let goal = if self.goal.trim().is_empty() {
            "not set (project.goal in baton.toml)".to_string()
        } else {
            page.cut(&self.goal, budget.header_text, "baton.toml")
        };
        page.line("GOAL", &goal);
        page.line("BRANCH", &self.branch_line(budget));
        self.check_lines(&mut page, budget);
        page.line("CHANGED", &self.changed_line(budget));
        page.records(
            "BLOCKERS",
            &self.blockers,
            budget.blockers,
            budget.record_text,
        );
        page.records(
            "DECIDED",
            &self.decisions,
            budget.decisions,
            budget.record_text,
        );
        page.records(
            "NEXT",
            &self.next_steps,
            budget.next_steps,
            budget.record_text,
        );
        if let Some(handoff) = &self.handoff {
            page.records(
                "HANDOFF",
                std::slice::from_ref(handoff),
                1,
                budget.record_text,
            );
        }
        for warning in &self.warnings[..budget.warnings] {
            let text = page.cut(warning, budget.header_text, "baton doctor");
            page.line("WARNING", &text);
        }
        let hidden = self.warnings.len() - budget.warnings;
        if hidden > 0 {
            page.line("WARNING", &format!("{hidden} more (baton doctor)"));
        }
        if page.cut_texts > 0 {
            let note = format!(
                "{} text{}, {} characters (full text: {})",
                page.cut_texts,
                if page.cut_texts == 1 { "" } else { "s" },
                page.cut_chars,
                page.cut_tools.join(", ")
            );
            page.line("SHORTENED", &note);
        }
        page.text
    }

    fn branch_line(&self, budget: &Budget) -> String {
        let name = match &self.branch {
            Some(name) => shorten(&clean(name), budget.header_text).0,
            None => "detached HEAD".to_string(),
        };
        let commit = match &self.head {
            Some(head) => format!(" @ {}", head.get(..7).unwrap_or(head)),
            None => ", no commits yet".to_string(),
        };
        let files = match self.files.len() {
            0 => "nothing uncommitted".to_string(),
            1 => "1 file uncommitted".to_string(),
            n => format!("{n} files uncommitted"),
        };
        let mut line = format!("{name}{commit}, {files}");
        if let Some(operation) = self.operation {
            line.push_str(&format!(", {operation} in progress"));
        }
        let conflicts = self
            .files
            .iter()
            .filter(|f| f.kind == ChangeKind::Conflicted)
            .count();
        if conflicts > 0 {
            line.push_str(&format!(", {conflicts} conflicted"));
        }
        line
    }

    fn check_lines(&self, page: &mut Page, budget: &Budget) {
        if self.checks.is_empty() {
            page.line("CHECKS", "none configured");
            return;
        }
        let (problems, others): (Vec<_>, Vec<_>) =
            self.checks.iter().partition(|check| check.is_problem());
        let mut shown = problems[..budget.problems].to_vec();
        shown.extend(&others[..budget.other_checks]);
        let width = shown.iter().map(|c| c.name.len()).max().unwrap_or(0);
        for check in shown {
            let outcome = check_outcome(page, check, budget.check_detail);
            page.line("CHECKS", &format!("{:<width$}  {outcome}", check.name));
        }
        let hidden = problems.len() - budget.problems;
        if hidden > 0 {
            page.line(
                "CHECKS",
                &format!("{hidden} more NOT PASSING (baton_verify)"),
            );
        }
        let hidden = others.len() - budget.other_checks;
        if hidden > 0 {
            let note = format!("{hidden} more passed or never run (baton_verify)");
            page.line("CHECKS", &note);
        }
    }

    fn changed_line(&self, budget: &Budget) -> String {
        if self.files.is_empty() {
            return "nothing since the last commit".to_string();
        }
        if budget.files == 0 {
            return format!("{} files (baton_changes)", self.files.len());
        }
        let mut files: Vec<&ChangedFile> = self.files.iter().collect();
        // Conflicts first, then the largest edits.
        files.sort_by_key(|file| {
            let size = file.lines.map_or(0, |(added, removed)| added + removed);
            let settled = file.kind != ChangeKind::Conflicted;
            (settled, std::cmp::Reverse(size), &file.path)
        });
        let mut parts: Vec<String> = files[..budget.files].iter().map(|f| file_text(f)).collect();
        let hidden = files.len() - budget.files;
        if hidden > 0 {
            parts.push(format!("{hidden} more (baton_changes)"));
        }
        parts.join(", ")
    }
}

fn check_outcome(page: &mut Page, check: &CheckLine, max_detail: usize) -> String {
    let Some(result) = &check.result else {
        return "never run".to_string();
    };
    let status = result.status.label();
    let freshness = match result.freshness {
        Freshness::Current => "current code".to_string(),
        Freshness::SameFiles { new_commit: true } => "same files, new commit".to_string(),
        Freshness::SameFiles { new_commit: false } => "same files, staging changed".to_string(),
        Freshness::StaleUnknown => "STALE: code changed since".to_string(),
        Freshness::CommandChanged => "STALE: its command changed since".to_string(),
        Freshness::Stale { files_changed: 1 } => "STALE: 1 file changed since".to_string(),
        Freshness::Stale { files_changed } => {
            format!("STALE: {files_changed} files changed since")
        }
    };
    let detail = page.cut(&result.detail, max_detail, "baton_verify");
    let separator = if detail.is_empty() { "" } else { ": " };
    let last_pass = page.cut(&result.last_pass, max_detail, "baton_verify");
    let bar = if last_pass.is_empty() { "" } else { " | " };
    format!("{status} (observed, {freshness}){separator}{detail}{bar}{last_pass}")
}

fn file_text(file: &ChangedFile) -> String {
    const MAX_PATH: usize = 100;
    let path = shorten_start(&clean_path(&file.path), MAX_PATH);
    let name = match &file.old_path {
        Some(old) => format!("{} -> {path}", shorten_start(&clean_path(old), MAX_PATH)),
        None => path,
    };
    let lines = match file.lines {
        Some((added, removed)) => format!("+{added} -{removed}"),
        None => "(no line count)".to_string(),
    };
    let note = match file.kind {
        ChangeKind::Untracked => " (untracked)",
        ChangeKind::Deleted => " (deleted)",
        ChangeKind::Conflicted => " (CONFLICT)",
        ChangeKind::Added | ChangeKind::Modified | ChangeKind::Renamed => "",
    };
    format!("{name} {lines}{note}")
}
