//! Git Lens — per-line git blame annotations for every file in OpenIDEA.
//!
//! Reads attribution from the host's built-in `vcs` interface (no git CLI, no
//! file-system access): end-of-line inlay hints show `author · relative time ·
//! subject` on every line (blank lines are skipped), hover cards show the full
//! commit details for the line under the pointer, commands copy the current
//! line's blame / commit hash, and a status bar item shows the repository
//! branch, ahead/behind and changed-file count.
//!
//! Many real-world workspaces are a folder of independent repositories (the
//! root itself has no `.git`), where the host's project-rooted `vcs` calls
//! return nothing. For those files the plugin falls back to running `git
//! blame --porcelain --contents -` from the file's own directory (capability
//! `process:git`): repository discovery walks up from the file, and the exact
//! editor text goes through stdin, so unsaved edits stay attributed to "not
//! committed yet".
//!
//! Attribution is cached per (path, text fingerprint) so the 50 ms provider
//! budget is spent on git only when the text actually changed; files over
//! 1 MiB and non-git projects are negatively cached as "no data".

use std::collections::HashMap;
use std::rc::Rc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use openidea_plugin::hover::{Hover, HoverProvider};
use openidea_plugin::inlay_hints::{InlayHint, InlayHints, InlayKind};
use openidea_plugin::providers::Document;
use openidea_plugin::{
    host, BlameLine, Context, Decoration, Error, Event, EventKind, Invocation, LogLevel,
    NotificationLevel, Plugin, Position, Range as EditorRange, RepositoryStatus, StatusItem,
};

const STATUS_ID: &str = "git-lens";
const STORAGE_KEY: &str = "blame-enabled";
/// The editor decoration set that carries the per-line labels.
const SET_ID: &str = "blame";
/// Skip blame for huge files: keeps the provider call inside its budget.
const MAX_FILE_BYTES: usize = 1 << 20;
/// Byte cap for the end-of-line label (host cap is 256).
const MAX_LABEL_BYTES: usize = 200;
/// Byte cap for the hint tooltip (host cap is 1 KiB).
const MAX_TOOLTIP_BYTES: usize = 900;
/// At most this many cached files (full text fingerprints, so entries are small).
const MAX_CACHE_FILES: usize = 64;
const SHORT_HASH: usize = 7;

// ---- Attribution core ---------------------------------------------------------------

fn short_hash(commit: &str) -> String {
    let end = commit
        .char_indices()
        .nth(SHORT_HASH)
        .map(|(i, _)| i)
        .unwrap_or(commit.len());
    commit[..end].to_string()
}

/// All-zero hash or a missing author is how the host marks uncommitted lines.
fn is_uncommitted(b: &BlameLine) -> bool {
    b.author.trim().is_empty() || b.commit.chars().all(|c| c == '0')
}

/// FNV-1a over the document text: a cheap "has the text changed" check.
fn fingerprint(text: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in text.as_bytes() {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// UTC wall-clock date-time of a Unix timestamp ("2026-12-18 06:20 UTC").
fn format_utc(ts: i64) -> String {
    let days = ts.div_euclid(86_400);
    let secs = ts.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02} UTC",
        secs / 3600,
        (secs % 3600) / 60
    )
}

/// Howard Hinnant's civil-from-days: days since 1970-01-01 → (y, m, d).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Coarse relative age ("3 天前" / "3 days ago"); clock skew clamps to "just now".
fn relative_time(now: i64, date: i64, zh: bool) -> String {
    let diff = (now - date).max(0);
    let (min, hour, day) = (60, 3600, 86_400);
    if diff < min {
        return if zh { "刚刚".into() } else { "just now".into() };
    }
    let (n, unit, plural) = if diff < hour {
        (diff / min, ("分钟", "minute"), ("分钟", "minutes"))
    } else if diff < day {
        (diff / hour, ("小时", "hour"), ("小时", "hours"))
    } else if diff < 7 * day {
        (diff / day, ("天", "day"), ("天", "days"))
    } else if diff < 30 * day {
        (diff / (7 * day), ("周", "week"), ("周", "weeks"))
    } else if diff < 365 * day {
        (diff / (30 * day), ("个月", "month"), ("个月", "months"))
    } else {
        (diff / (365 * day), ("年", "year"), ("年", "years"))
    };
    if zh {
        format!("{n} {}前", unit.0)
    } else {
        format!("{n} {} ago", if n == 1 { unit.1 } else { plural.1 })
    }
}

/// Cuts `s` to at most `max` bytes on a char boundary, appending an ellipsis.
fn truncate_bytes(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut end = max.saturating_sub(3);
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &s[..end])
}

/// End-of-line position (UTF-16 column of the line's length).
fn line_end_position(text: &str, line: u32) -> Position {
    let mut cur = 0u32;
    let mut last = Position { line: 0, character: 0 };
    for raw in text.split('\n') {
        let content = raw.strip_suffix('\r').unwrap_or(raw);
        last = Position {
            line: cur,
            character: content.chars().map(|c| c.len_utf16() as u32).sum(),
        };
        if cur == line {
            return last;
        }
        cur += 1;
    }
    last
}

// ---- git CLI fallback (nested multi-repo workspaces) --------------------------------

/// Directory and file name of an absolute path (`/` and `\` both work).
fn split_parent(path: &str) -> Option<(&str, &str)> {
    let idx = path.rfind(['/', '\\'])?;
    if idx == 0 {
        return None; // "/main.rs" — no usable directory part
    }
    let (dir, rest) = path.split_at(idx);
    let file = &rest[1..];
    if dir.is_empty() || file.is_empty() {
        return None;
    }
    Some((dir, file))
}

/// Parses `git blame --porcelain` output into per-line records, indexed by the
/// 1-based final line number. Commit metadata (author/time/summary) is attached
/// to every line it introduced; uncommitted lines keep an all-zero hash.
fn parse_porcelain(out: &str) -> Vec<BlameLine> {
    // commit → (author, unix time, summary), from the first block that had it.
    let mut meta: HashMap<String, (String, i64, String)> = HashMap::new();
    let mut cur: Option<(String, u32)> = None; // (sha, final line, 1-based)
    let mut lines: Vec<BlameLine> = Vec::new();
    for raw in out.split('\n') {
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        if line.starts_with('\t') {
            if let Some((sha, fin)) = cur.take() {
                let idx = (fin as usize).saturating_sub(1);
                if lines.len() <= idx {
                    lines.resize_with(idx + 1, || BlameLine {
                        line: 0,
                        commit: String::new(),
                        author: String::new(),
                        date: 0,
                        summary: String::new(),
                    });
                }
                let (author, date, summary) = meta.get(&sha).cloned().unwrap_or_default();
                lines[idx] = BlameLine { line: idx as u32, commit: sha, author, date, summary };
            }
            continue;
        }
        let mut parts = line.splitn(4, ' ');
        let first = parts.next().unwrap_or("");
        let is_header = first.len() >= 7
            && first.chars().all(|c| c.is_ascii_hexdigit())
            && parts.next().is_some()
            && parts.next().is_some();
        if is_header {
            let fin = line
                .split(' ')
                .nth(2)
                .and_then(|s| s.parse::<u32>().ok())
                .unwrap_or(0);
            cur = Some((first.to_string(), fin));
        } else if let Some((sha, _)) = &cur {
            let e = meta.entry(sha.clone()).or_default();
            if let Some(v) = line.strip_prefix("author ") {
                e.0 = v.to_string();
            } else if let Some(v) = line.strip_prefix("author-time ") {
                e.1 = v.parse().unwrap_or(0);
            } else if let Some(v) = line.strip_prefix("summary ") {
                e.2 = v.to_string();
            }
        }
    }
    lines
}

/// Asks `git` directly from the file's own directory, so repository discovery
/// walks up and finds nested repositories the project-rooted host VCS misses.
/// The exact editor text goes through stdin (`--contents -`), so unsaved edits
/// are attributed to "not committed yet" like the host path does.
fn git_blame_fallback(path: &str, text: &str) -> Option<Vec<BlameLine>> {
    let (dir, file) = split_parent(path)?;
    let out = host::run_command(
        &host::Command::new("git")
            .arg("-C")
            .arg(dir)
            .arg("blame")
            .arg("--porcelain")
            .arg("--contents")
            .arg("-")
            .arg("--")
            .arg(file),
        None,
        Some(text),
    )
    .ok()?;
    if out.status != Some(0) {
        return None;
    }
    let lines = parse_porcelain(&out.stdout);
    if lines.is_empty() { None } else { Some(lines) }
}

// ---- Display strings ----------------------------------------------------------------

/// `sengitwang · 3 天前 · 修复登录崩溃` (shown on every blame'd line).
fn line_label(b: &BlameLine, zh: bool, now: i64) -> String {
    if is_uncommitted(b) {
        return if zh {
            "未提交的更改".into()
        } else {
            "Uncommitted changes".into()
        };
    }
    let head = format!("{} · {}", b.author.trim(), relative_time(now, b.date, zh));
    let budget = MAX_LABEL_BYTES.saturating_sub(head.len() + 3);
    let subject = truncate_bytes(b.summary.trim(), budget.max(1));
    if subject.is_empty() {
        head
    } else {
        format!("{head} · {subject}")
    }
}

/// Tooltip of an end-of-line hint: short hash, author, absolute date, subject.
fn line_tooltip(b: &BlameLine, zh: bool, now: i64) -> String {
    if is_uncommitted(b) {
        return if zh {
            "工作区中尚未提交的修改".into()
        } else {
            "A working-tree change that has not been committed yet".into()
        };
    }
    let line = format!(
        "{} · {} · {} · {}",
        short_hash(&b.commit),
        b.author.trim(),
        relative_time(now, b.date, zh),
        b.summary.trim()
    );
    truncate_bytes(&line, MAX_TOOLTIP_BYTES)
}

/// Hover markdown card for one line's commit.
fn commit_markdown(b: &BlameLine, zh: bool, now: i64) -> String {
    if is_uncommitted(b) {
        return if zh {
            "**未提交的更改**\n\n此行是工作区中尚未提交的修改，保存并提交后会归到具体的提交。".into()
        } else {
            "**Uncommitted changes**\n\nThis line is a working-tree change that has not been committed yet; after a commit it will be attributed to that commit.".into()
        };
    }
    let md = format!(
        "**`{}`** · {}\n{} · {}\n\n{}",
        short_hash(&b.commit),
        b.author.trim(),
        format_utc(b.date),
        relative_time(now, b.date, zh),
        b.summary.trim()
    );
    // The subject already covers the first paragraph; keep the card short.
    truncate_bytes(&md, 2_000)
}

/// Text copied by *Copy Blame*: `abc1234 (sengitwang, 2026-12-18 06:20 UTC): subject`.
fn blame_copy_text(b: &BlameLine) -> String {
    if is_uncommitted(b) {
        return "(uncommitted)".to_string();
    }
    format!(
        "{} ({}, {}): {}",
        short_hash(&b.commit),
        b.author.trim(),
        format_utc(b.date),
        b.summary.trim()
    )
}

/// `⎇ main ↑2 ↓3 ~5`, operation prefixed, short hash when detached.
fn status_text(s: &RepositoryStatus) -> String {
    let mut text = match (&s.branch, &s.commit) {
        (Some(branch), _) => format!("⎇ {branch}"),
        (None, Some(commit)) => format!("⎇ {}", short_hash(commit)),
        (None, None) => "⎇ –".to_string(),
    };
    if s.ahead > 0 {
        text.push_str(&format!(" ↑{}", s.ahead));
    }
    if s.behind > 0 {
        text.push_str(&format!(" ↓{}", s.behind));
    }
    if s.changed_files > 0 {
        text.push_str(&format!(" ~{}", s.changed_files));
    }
    if let Some(op) = &s.operation {
        if !op.is_empty() {
            text = format!("[{op}] {text}");
        }
    }
    text
}

// ---- Plugin state -------------------------------------------------------------------

struct CachedBlame {
    fingerprint: u64,
    /// `None`: over the size cap, not under git, denied (untrusted) or empty —
    /// cached so a non-git file does not retry on every keystroke.
    blame: Option<Rc<[BlameLine]>>,
}

#[derive(Default)]
pub struct GitLens {
    /// `None` until restored from storage once.
    enabled: Option<bool>,
    cache: HashMap<String, CachedBlame>,
    locale_zh: Option<bool>,
    /// File directory → branch, for workspaces whose root is not a repository
    /// (nested multi-repo layout). Cleared on `vcs-changed`.
    branches: HashMap<String, Option<String>>,
    /// The (path, line) currently labeled, if any — exactly one line is
    /// annotated at a time: the one under the pointer.
    hovered: Option<(String, u32)>,
    /// Recently seen editor texts, so high-frequency cursor events reuse the
    /// last text instead of making the host re-serialize the whole document
    /// per event. Invalidated on document-changed / file-opened.
    docs: HashMap<String, Rc<str>>,
}

impl GitLens {
    fn is_enabled(&mut self) -> bool {
        if self.enabled.is_none() {
            let stored = host::storage::get(STORAGE_KEY).ok().flatten();
            self.enabled = Some(stored.map(|v| v != "0").unwrap_or(true));
        }
        self.enabled.unwrap()
    }

    fn set_enabled(&mut self, on: bool) {
        self.enabled = Some(on);
        let _ = host::storage::set(STORAGE_KEY, if on { "1" } else { "0" });
    }

    fn zh(&mut self) -> bool {
        *self
            .locale_zh
            .get_or_insert_with(|| host::locale().starts_with("zh"))
    }

    /// Blame for `path` at the exact text `text` (fingerprint cache).
    fn blame_for(&mut self, path: &str, text: &str) -> Option<Rc<[BlameLine]>> {
        if text.is_empty() || text.len() > MAX_FILE_BYTES {
            return None;
        }
        let fp = fingerprint(text);
        if let Some(c) = self.cache.get(path) {
            if c.fingerprint == fp {
                return c.blame.clone();
            }
        }
        let blame = host::project_of(path)
            .and_then(|p| p.vcs_blame(path).ok())
            .filter(|v| !v.is_empty())
            .map(|v| Rc::from(v.into_boxed_slice()))
            .or_else(|| git_blame_fallback(path, text).map(|v| Rc::from(v.into_boxed_slice())));
        if self.cache.len() >= MAX_CACHE_FILES {
            self.cache.clear();
        }
        self.cache.insert(path.to_owned(), CachedBlame { fingerprint: fp, blame: blame.clone() });
        blame
    }

    /// Branch of the repository that contains `dir`, via git (cached per
    /// directory; the cache doubles as negative caching for non-repo dirs).
    fn branch_of(&mut self, dir: &str) -> Option<String> {
        if let Some(cached) = self.branches.get(dir) {
            return cached.clone();
        }
        let branch = host::run_command(
            &host::Command::new("git")
                .arg("-C")
                .arg(dir)
                .arg("rev-parse")
                .arg("--abbrev-ref")
                .arg("HEAD"),
            None,
            None,
        )
        .ok()
        .filter(|o| o.status == Some(0))
        .map(|o| o.stdout.trim().to_string())
        .filter(|b| !b.is_empty());
        if self.branches.len() >= 64 {
            self.branches.clear();
        }
        self.branches.insert(dir.to_string(), branch.clone());
        branch
    }

    /// Shows the blame label of exactly one line — the one under the pointer —
    /// replacing any previously labeled line. Everything interesting is logged
    /// through `host::log`, which lands in the IDE log — the plugin's own
    /// flight recorder when something does not show up.
    fn show_line(&mut self, path: &str, line: u32) {
        if !self.is_enabled() {
            return self.clear_labels("annotations are off");
        }
        if self.hovered.as_ref().is_some_and(|(p, l)| p == path && *l == line) {
            return; // already labeled
        }
        let text = match host::project_of(path) {
            Some(project) => match project.read_file(path) {
                Ok(t) => t,
                Err(e) => {
                    host::log(LogLevel::Warn, &format!("git-lens: read failed for {path}: {e:?}"));
                    return self.clear_labels("read failed");
                }
            },
            None => return self.clear_labels("file is outside any open project"),
        };
        // Cache the read: caret events with a cold cache land here, and the
        // following cursor events must not re-read the file.
        if self.docs.len() >= 8 {
            self.docs.clear();
        }
        self.docs.insert(path.to_string(), Rc::from(text.as_str()));
        self.show_line_text(path, &text, line);
    }

    /// The text-bearing variant: the editor's own buffer wins over the project
    /// read, so freshly typed lines label correctly.
    fn show_line_text(&mut self, path: &str, text: &str, line: u32) {
        if !self.is_enabled() {
            return self.clear_labels("annotations are off");
        }
        if self.hovered.as_ref().is_some_and(|(p, l)| p == path && *l == line) {
            return; // already labeled
        }
        // The decoration set follows files, so a different file means the old
        // label must go before the new one is placed.
        if self.hovered.as_ref().is_some_and(|(hp, _)| hp != path) {
            let _ = host::clear_decorations(SET_ID);
            self.hovered = None;
        }
        let blank = text
            .split('\n')
            .nth(line as usize)
            .is_none_or(|l| l.trim().is_empty());
        let blame = self.blame_for(path, text);
        let item = match blame.as_ref().and_then(|b| b.get(line as usize)) {
            Some(b) if !blank => Decoration {
                range: EditorRange::new(
                    Position { line, character: 0 },
                    line_end_position(text, line),
                ),
                style: "muted".into(),
                hover: Some(line_tooltip(b, self.zh(), now_unix())),
                after: Some(line_label(b, self.zh(), now_unix())),
            },
            _ => {
                // Blank line, out-of-range line, or no blame data: just clear.
                if blame.is_none() {
                    host::log(LogLevel::Info, &format!("git-lens: no blame data for {path} (not under git?)"));
                }
                return self.clear_labels("nothing to show for this line");
            }
        };
        match host::set_decorations(path, SET_ID, &[item]) {
            Ok(()) => {
                self.hovered = Some((path.to_string(), line));
                host::log(
                    LogLevel::Info,
                    &format!("git-lens: labeled line {} of {path}", line + 1),
                );
            }
            Err(e) => host::log(LogLevel::Error, &format!("git-lens: set decorations failed for {path}: {e:?}")),
        }
    }

    /// Labels the line under the cursor of the invocation's focused editor, if
    /// any. This is the reliable trigger — the hover provider is a bonus.
    ///
    /// Cursor moves never change the text, so the document text comes from a
    /// small cache: this handler runs on every editor action, and asking the
    /// host to serialize the full document each time is latency the user feels.
    fn show_cursor_line(&mut self, ctx: &Invocation) {
        let Some(editor) = ctx.editor() else { return };
        let path = editor.path();
        let text: Rc<str> = match self.docs.get(&path) {
            Some(t) => t.clone(),
            None => {
                let Ok(doc) = editor.document() else { return };
                let t: Rc<str> = Rc::from(doc.text.as_str());
                if self.docs.len() >= 8 {
                    self.docs.clear();
                }
                self.docs.insert(path.clone(), t.clone());
                t
            }
        };
        let Ok(selections) = editor.selections() else { return };
        let line = selections.first().map(|r| r.start.line).unwrap_or(0);
        self.show_line_text(&path, &text, line);
    }

    /// Removes every label and resets the hovered-line marker.
    fn clear_labels(&mut self, why: &str) {
        if self.hovered.take().is_some() {
            let _ = host::clear_decorations(SET_ID);
            host::log(LogLevel::Info, &format!("git-lens: cleared labels ({why})"));
        } else {
            self.hovered = None;
        }
    }

    /// Refreshes the status bar branch item. The host's project-rooted status
    /// wins; when the project root is not a repository (nested multi-repo
    /// workspace) the focused file's own repository is used instead.
    fn refresh_status(&mut self, project: Option<openidea_plugin::Project>, path: Option<&str>) {
        let project = match project {
            Some(p) => Some(p),
            None => host::projects().ok().and_then(|mut v| {
                if v.is_empty() { None } else { Some(v.remove(0)) }
            }),
        };
        if let Some(project) = &project {
            match project.vcs_status() {
                Ok(Some(s)) => {
                    self.set_status_from_repo(&s);
                    return;
                }
                Ok(None) => {} // root not a repository — try the file's own repo below
                Err(_) => return,
            }
        }
        let item = path
            .and_then(split_parent)
            .and_then(|(dir, _)| self.branch_of(dir));
        let Some(branch) = item else {
            let _ = host::remove_status_item(STATUS_ID);
            return;
        };
        let zh = self.zh();
        let _ = host::set_status_item(
            STATUS_ID,
            &StatusItem {
                text: format!("⎇ {branch}"),
                tooltip: Some(if zh {
                    format!("Git Lens — {branch}（此文件所在仓库），点击切换行尾 blame 标注")
                } else {
                    format!("Git Lens — {branch} (this file's repository); click to toggle blame annotations")
                }),
                command: Some("toggle".into()),
            },
        );
    }

    fn set_status_from_repo(&mut self, status: &RepositoryStatus) {
        let zh = self.zh();
        let branch = match &status.branch {
            Some(b) => b.clone(),
            None => format!("({})", if zh { "分离 HEAD" } else { "detached HEAD" }),
        };
        let tooltip = if zh {
            format!("Git Lens — {branch}，点击切换行尾 blame 标注")
        } else {
            format!("Git Lens — {branch}; click to toggle blame annotations")
        };
        let _ = host::set_status_item(
            STATUS_ID,
            &StatusItem {
                text: status_text(status),
                tooltip: Some(tooltip),
                command: Some("toggle".into()),
            },
        );
    }

    fn notify_toggle(&self, on: bool, zh: bool) {
        let (title, body) = if on {
            (
                "Git Lens",
                if zh { "行尾 blame 标注已开启" } else { "Blame annotations are on" },
            )
        } else {
            (
                "Git Lens",
                if zh { "行尾 blame 标注已关闭" } else { "Blame annotations are off" },
            )
        };
        host::notify(NotificationLevel::Info, title, body);
    }

    /// Shared body of the two copy commands (testable without an Invocation).
    fn copy_line(&mut self, path: &str, text: &str, line: u32, hash_only: bool) -> Result<Option<String>, Error> {
        let zh = self.zh();
        let Some(blame) = self.blame_for(path, text) else {
            return Ok(Some(if zh {
                "Git Lens：此文件没有可用的 blame 数据（可能不在 Git 仓库中）".into()
            } else {
                "Git Lens: no blame data for this file (not under git?)".into()
            }));
        };
        let Some(b) = blame.get(line as usize) else {
            return Ok(Some(if zh {
                "Git Lens：当前行没有对应的 blame 记录".into()
            } else {
                "Git Lens: no blame record for the current line".into()
            }));
        };
        let payload = if hash_only {
            short_hash(&b.commit)
        } else {
            blame_copy_text(b)
        };
        match host::copy_to_clipboard(&payload) {
            Ok(()) => {
                let msg = if zh {
                    format!("已复制：{payload}")
                } else {
                    format!("Copied: {payload}")
                };
                host::notify(NotificationLevel::Info, "Git Lens", &msg);
                Ok(None)
            }
            Err(Error::Denied(cap)) => Err(Error::Denied(cap)),
            Err(e) => Err(e),
        }
    }
}

// ---- Providers ----------------------------------------------------------------------

impl InlayHints for GitLens {
    /// One hint on every non-blank line: each line carries its own
    /// `author · relative time · subject`, like GitLens file blame.
    fn inlay_hints(&mut self, doc: &Document, range: EditorRange) -> Vec<InlayHint> {
        if !self.is_enabled() {
            return Vec::new();
        }
        let Some(blame) = self.blame_for(&doc.path, &doc.text) else {
            return Vec::new();
        };
        let zh = self.zh();
        let now = now_unix();
        let line_text = |line: u32| -> &str {
            doc.text
                .split('\n')
                .nth(line as usize)
                .map(|raw| raw.strip_suffix('\r').unwrap_or(raw))
                .unwrap_or("")
        };
        let mut out = Vec::new();
        for line in range.start.line..=range.end.line {
            let Some(b) = blame.get(line as usize) else {
                break;
            };
            // Blank lines get no annotation — a dangling label after nothing
            // is pure noise.
            if line_text(line).trim().is_empty() {
                continue;
            }
            out.push(
                InlayHint::new(line_end_position(&doc.text, line), line_label(b, zh, now))
                    .kind(InlayKind::Other)
                    .tooltip(line_tooltip(b, zh, now))
                    .padding_left(),
            );
        }
        out
    }
}

impl HoverProvider for GitLens {
    /// The hover card carries the full commit details; the hovered line itself
    /// gets the single end-of-line label (one line at a time).
    fn hover(&mut self, doc: &Document, at: Position) -> Option<Hover> {
        if !self.is_enabled() {
            self.clear_labels("annotations are off");
            return None;
        }
        self.show_line(&doc.path, at.line);
        let blame = self.blame_for(&doc.path, &doc.text)?;
        let b = blame.get(at.line as usize)?;
        Some(Hover::new(commit_markdown(b, self.zh(), now_unix())))
    }
}

// ---- Lifecycle, commands, events ----------------------------------------------------

impl Plugin for GitLens {
    fn activate(&mut self, _ctx: &Context) -> Result<(), Error> {
        let mut ok = Vec::new();
        let mut failed = Vec::new();
        for kind in [EventKind::VcsChanged, EventKind::FileOpened, EventKind::EditorFocused, EventKind::ActionPerformed] {
            match host::subscribe(kind) {
                Ok(()) => ok.push(kind.name()),
                Err(e) => failed.push(format!("{} ({e:?})", kind.name())),
            }
        }
        // caret-moved is newer than this SDK's EventKind enum, but the WIT
        // interface takes the kind by name and delivers it as `Event::Other`.
        // The editor emits one per caret change (~100 ms cadence), so the
        // label follows the pointer in real time; action-performed stays as a
        // fallback for IDEs without it. Needs only the `events` capability.
        #[cfg(target_arch = "wasm32")]
        match openidea_plugin::bindings::openidea::plugin::events::subscribe("caret-moved") {
            Ok(()) => ok.push("caret-moved"),
            Err(e) => failed.push(format!("caret-moved ({e:?})")),
        }
        // document-changed is only delivered for paths named via subscribe-paths.
        match host::subscribe_paths(EventKind::DocumentChanged.name(), &["**"]) {
            Ok(()) => ok.push(EventKind::DocumentChanged.name()),
            Err(e) => failed.push(format!("{} paths ({e:?})", EventKind::DocumentChanged.name())),
        }
        host::log(
            LogLevel::Info,
            &format!(
                "git-lens v{} activated; subscribed: [{}], failed: [{}]",
                env!("CARGO_PKG_VERSION"),
                ok.join(", "),
                failed.join(", ")
            ),
        );
        self.refresh_status(None, None);
        Ok(())
    }

    fn run_command(
        &mut self,
        id: &str,
        ctx: &Invocation,
        _arg: Option<&str>,
    ) -> Result<Option<String>, Error> {
        match id {
            "toggle" => {
                let on = !self.is_enabled();
                self.set_enabled(on);
                let zh = self.zh();
                self.notify_toggle(on, zh);
                if on {
                    // Label the cursor line immediately.
                    self.show_cursor_line(ctx);
                } else {
                    self.clear_labels("annotations are off");
                }
                Ok(None)
            }
            "copy-blame" | "copy-hash" => {
                let editor = ctx.editor().ok_or_else(|| {
                    Error::Invalid("Git Lens: no file is open".into())
                })?;
                let path = editor.path();
                let doc = editor.document()?;
                let line = editor
                    .selections()?
                    .first()
                    .map(|r| r.start.line)
                    .unwrap_or(0);
                self.copy_line(&path, &doc.text, line, id == "copy-hash")
            }
            _ => Err(Error::NotFound(format!("unknown command {id}"))),
        }
    }

    fn handle_events(&mut self, events: &[Event], ctx: &Invocation) {
        let started = Instant::now();
        let mut path: Option<String> = None;
        let mut changed: Option<String> = None;
        let mut status_refresh = false;
        let mut action_id: Option<String> = None;
        // A caret batch carries its own position, so the label does not need
        // the invocation's editor at all; several moves in one batch: last wins.
        let mut caret_line: Option<u32> = None;
        for e in events {
            match e {
                Event::VcsChanged(_) => {
                    status_refresh = true;
                    self.branches.clear();
                    self.cache.clear();
                    self.clear_labels("repository changed");
                }
                Event::FileOpened(p) => {
                    status_refresh = true;
                    self.docs.remove(p);
                    host::log(LogLevel::Info, &format!("git-lens: event file-opened {p}"));
                    path = Some(p.clone());
                }
                Event::EditorFocused(Some(p)) => {
                    status_refresh = true;
                    host::log(LogLevel::Info, &format!("git-lens: event editor-focused {p}"));
                    path = Some(p.clone());
                }
                Event::EditorFocused(None) => status_refresh = true,
                // Editor actions (clicks, cursor moves) re-label the focused
                // line, so the label follows the pointer. This is the
                // highest-frequency channel: label only, no status bar work —
                // anything slow here delays every following event batch.
                Event::ActionPerformed(a) => {
                    action_id = Some(a.action.clone());
                    path = ctx.editor().map(|e| e.path());
                }
                Event::Other { kind, data } if kind == "caret-moved" => {
                    let Ok(v) = serde_json::from_str::<serde_json::Value>(data) else { continue };
                    if let Some(p) = v.get("path").and_then(|p| p.as_str()) {
                        path = Some(p.to_owned());
                        caret_line = v.get("line").and_then(|l| l.as_u64()).map(|l| l as u32);
                    }
                }
                Event::DocumentChanged(dc) => {
                    if let Some(root) = &dc.project {
                        let root = root.trim_end_matches(['/', '\\']);
                        changed = Some(format!("{root}/{}", dc.path));
                    }
                }
                _ => {}
            }
        }
        if let Some(cp) = &changed {
            self.docs.remove(cp);
        }
        // Typing in the labeled file re-shows the same line (the blame may
        // have shifted underneath it); typing elsewhere keeps the label.
        if let (Some((hp, line)), Some(cp)) = (self.hovered.clone(), changed) {
            if hp == cp {
                self.hovered = None;
                self.show_line(&hp, line);
            }
        }
        // The focused line is labeled right away. Caret events carry the
        // position directly (the real-time channel); editor actions and focus
        // changes fall back to reading the invocation's selection.
        if let (Some(p), Some(line)) = (path.clone(), caret_line) {
            let text = self.docs.get(&p).cloned();
            match text {
                Some(t) => self.show_line_text(&p, &t, line),
                None => self.show_line(&p, line),
            }
        } else if path.is_some() {
            self.show_cursor_line(ctx);
        }
        if status_refresh {
            self.refresh_status(ctx.project(), path.as_deref());
        }
        // Flight recorder: one line per action batch with the handler's own
        // cost, so a lag complaint can be pinned on event delivery (long gaps
        // between entries) versus handling (large ms numbers).
        if let Some(id) = action_id {
            host::log(
                LogLevel::Info,
                &format!(
                    "git-lens: action \"{id}\" handled in {}ms",
                    started.elapsed().as_millis()
                ),
            );
        }
    }
}

openidea_plugin::register_plugin!(GitLens, hover);

// ---- Tests --------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use openidea_plugin::mock::MockHost;
    use openidea_plugin::{ActionSource, ActionPerformed, ProcessOutput};

    const PATH: &str = "/project/src/main.rs";

    fn doc(text: &str) -> Document {
        Document {
            path: PATH.to_string(),
            language: "rust".into(),
            version: 1,
            text: text.to_string(),
        }
    }

    fn blame_of(commits: &[(&str, &str, i64, &str)]) -> Vec<BlameLine> {
        commits
            .iter()
            .enumerate()
            .map(|(i, (commit, author, date, summary))| BlameLine {
                line: i as u32,
                commit: (*commit).into(),
                author: (*author).into(),
                date: *date,
                summary: (*summary).into(),
            })
            .collect()
    }

    fn commit(id: &str, author: &str, date: i64, subject: &str) -> openidea_plugin::CommitInfo {
        openidea_plugin::CommitInfo {
            id: id.into(),
            short_id: id.chars().take(7).collect(),
            author: author.into(),
            author_email: format!("{author}@example.com"),
            date,
            subject: subject.into(),
            body: String::new(),
            parents: vec![],
        }
    }

    fn full_range(text: &str) -> EditorRange {
        let lines = text.split('\n').count() as u32;
        EditorRange::new(
            Position { line: 0, character: 0 },
            Position { line: lines.saturating_sub(1), character: 0 },
        )
    }

    const T0: i64 = 1_800_000_000; // fixed "now" for deterministic relative times

    #[test]
    fn relative_time_units() {
        let zh = |now: i64, d: i64| relative_time(now, now - d, true);
        let en = |now: i64, d: i64| relative_time(now, now - d, false);
        assert_eq!(zh(T0, 0), "刚刚");
        assert_eq!(zh(T0, 30), "刚刚");
        assert_eq!(zh(T0, 90), "1 分钟前");
        assert_eq!(zh(T0, 3600 * 3), "3 小时前");
        assert_eq!(zh(T0, 86_400 * 2), "2 天前");
        assert_eq!(zh(T0, 86_400 * 14), "2 周前");
        assert_eq!(zh(T0, 86_400 * 60), "2 个月前");
        assert_eq!(zh(T0, 86_400 * 800), "2 年前");
        assert_eq!(en(T0, 60), "1 minute ago");
        assert_eq!(en(T0, 120), "2 minutes ago");
        assert_eq!(en(T0, 86_400), "1 day ago");
        // Future timestamps (clock skew) clamp to "just now".
        assert_eq!(zh(T0, -100), "刚刚");
    }

    #[test]
    fn utc_formatting() {
        assert_eq!(format_utc(0), "1970-01-01 00:00 UTC");
        // 2026-12-17 = 350 days after 2026-01-01 (20454 days after the epoch).
        assert_eq!(format_utc(1_797_465_600), "2026-12-17 00:00 UTC");
        assert_eq!(format_utc(1_797_480_000), "2026-12-17 04:00 UTC");
    }

    #[test]
    fn truncation_is_char_boundary_safe() {
        assert_eq!(truncate_bytes("short", 50), "short");
        let long = "修复登录时的空指针崩溃问题".repeat(10);
        let cut = truncate_bytes(&long, 30);
        assert!(cut.len() <= 30);
        assert!(cut.ends_with('…'));
        assert!(cut.is_char_boundary(cut.len()));
    }

    #[test]
    fn line_end_positions() {
        let text = "abc\r\n你好\nlast";
        assert_eq!(line_end_position(text, 0).character, 3);
        assert_eq!(line_end_position(text, 1).character, 2); // UTF-16 cols of 你好
        assert_eq!(line_end_position(text, 2).character, 4);
        // Beyond the last line clamps to it.
        assert_eq!(line_end_position(text, 9).character, 4);
        assert_eq!(line_end_position("", 0).character, 0);
    }

    #[test]
    fn uncommitted_and_short_hash() {
        assert_eq!(short_hash("0123456789abcdef"), "0123456");
        assert_eq!(short_hash("abc"), "abc");
        let b = BlameLine {
            line: 0,
            commit: "0".repeat(40),
            author: String::new(),
            date: T0,
            summary: String::new(),
        };
        assert!(is_uncommitted(&b));
        assert_eq!(line_label(&b, true, T0), "未提交的更改");
        assert_eq!(line_label(&b, false, T0), "Uncommitted changes");
        assert!(commit_markdown(&b, true, T0).contains("未提交"));
        assert_eq!(blame_copy_text(&b), "(uncommitted)");
    }

    #[test]
    fn line_label_and_copy_text() {
        let b = BlameLine {
            line: 0,
            commit: "0123456789abcdef".into(),
            author: "sengitwang".into(),
            date: T0 - 3600,
            summary: "修复登录崩溃".into(),
        };
        assert_eq!(line_label(&b, true, T0), "sengitwang · 1 小时前 · 修复登录崩溃");
        assert!(line_tooltip(&b, true, T0).starts_with("0123456 · sengitwang ·"));
        assert_eq!(
            blame_copy_text(&b),
            format!("0123456 (sengitwang, {}): 修复登录崩溃", format_utc(T0 - 3600))
        );
        let md = commit_markdown(&b, true, T0);
        assert!(md.contains("**`0123456`**"));
        assert!(md.contains("sengitwang"));
        assert!(md.contains("修复登录崩溃"));
    }

    #[test]
    fn status_text_variants() {
        let s = RepositoryStatus {
            root: "/project".into(),
            branch: Some("main".into()),
            commit: Some("a".repeat(40)),
            upstream: Some("origin/main".into()),
            ahead: 2,
            behind: 3,
            operation: None,
            changed_files: 5,
        };
        assert_eq!(status_text(&s), "⎇ main ↑2 ↓3 ~5");
        let merge = RepositoryStatus { operation: Some("merge".into()), ..s.clone() };
        assert_eq!(status_text(&merge), "[merge] ⎇ main ↑2 ↓3 ~5");
        let detached = RepositoryStatus { branch: None, ..s.clone() };
        assert!(status_text(&detached).starts_with("⎇ aaaaaaa"));
    }

    #[test]
    fn inlays_cover_every_line() {
        let mock = MockHost::install().with_capabilities(&["vcs.read", "editor.read"]);
        mock.set_vcs_reads(
            vec![commit("aaaaaaaa", "alice", T0 - 3600, "add main"),
                 commit("bbbbbbbb", "bob", T0 - 60, "fix typo")],
            PATH,
            blame_of(&[
                ("aaaaaaaa", "alice", T0 - 3600, "add main"),
                ("aaaaaaaa", "alice", T0 - 3600, "add main"),
                ("aaaaaaaa", "alice", T0 - 3600, "add main"),
                ("bbbbbbbb", "bob", T0 - 60, "fix typo"),
                ("bbbbbbbb", "bob", T0 - 60, "fix typo"),
            ]),
            None,
        );
        let text = "a\nb\nc\nd\ne\n";
        let mut p = GitLens::default();
        let hints = InlayHints::inlay_hints(&mut p, &doc(text), full_range(text));
        let lines: Vec<u32> = hints.iter().map(|h| h.position.line).collect();
        assert_eq!(lines, vec![0, 1, 2, 3, 4], "every line carries its own label");
        assert!(hints[0].label.contains("alice") && hints[0].label.contains("add main"));
        assert!(hints[4].label.contains("bob") && hints[4].label.contains("fix typo"));
        assert_eq!(hints[0].position.character, 1, "end of line 0");
    }

    #[test]
    fn blank_lines_are_skipped() {
        let mock = MockHost::install().with_capabilities(&["vcs.read"]);
        mock.set_vcs_reads(
            vec![],
            PATH,
            blame_of(&[
                ("aaaaaaaa", "alice", T0, "one"),
                ("aaaaaaaa", "alice", T0, "one"),
                ("aaaaaaaa", "alice", T0, "one"),
                ("aaaaaaaa", "alice", T0, "one"),
                ("aaaaaaaa", "alice", T0, "one"),
            ]),
            None,
        );
        let text = "a\n\n \n\t\nlast";
        let mut p = GitLens::default();
        let hints = InlayHints::inlay_hints(&mut p, &doc(text), full_range(text));
        let lines: Vec<u32> = hints.iter().map(|h| h.position.line).collect();
        assert_eq!(lines, vec![0, 4], "blank and whitespace-only lines get no hint");
    }

    // ---- git CLI fallback -----------------------------------------------------------

    /// Real `git blame --porcelain` shape: each content line is preceded by its
    /// own header; metadata lines follow the header that introduced the commit.
    /// Commit "aaaa" covers two grouped lines, "bbbb" one, plus one uncommitted.
    const SAMPLE_PORCELAIN: &str = "\
aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa 1 1 2
author alice
author-mail alice@x.com
author-time 1797465600
author-tz +0800
summary add main
previous bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb src/main.rs
filename src/main.rs
\tline one
aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa 2 2
\tline two
bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb 1 3 1
author bob
author-mail bob@x.com
author-time 1797480000
author-tz +0800
summary fix typo
filename src/main.rs
\tline three
0000000000000000000000000000000000000000 1 4 1
author Not Committed Yet
author-mail <not.committed.yet>
author-time 0
author-tz +0000
summary Version of src/main.rs from the working tree
filename src/main.rs
\tline four
";

    #[test]
    fn porcelain_parser_covers_groups_and_uncommitted() {
        let blame = parse_porcelain(SAMPLE_PORCELAIN);
        assert_eq!(blame.len(), 4);
        assert_eq!(blame[0].author, "alice");
        assert_eq!(blame[0].summary, "add main");
        assert_eq!(blame[0].date, 1_797_465_600);
        // The second grouped line reuses the commit metadata, header only.
        assert_eq!(blame[1].commit, "a".repeat(40));
        assert_eq!(blame[1].author, "alice");
        assert_eq!(blame[2].author, "bob");
        assert_eq!(blame[2].summary, "fix typo");
        // All-zero hash + "Not Committed Yet" → uncommitted, as with the host path.
        assert!(is_uncommitted(&blame[3]));
        assert_eq!(line_label(&blame[3], true, T0), "未提交的更改");
        assert!(line_label(&blame[0], true, T0).contains("alice"));
    }

    #[test]
    fn split_parent_paths() {
        assert_eq!(split_parent("D:/work/repo/src/main.rs"), Some(("D:/work/repo/src", "main.rs")));
        assert_eq!(split_parent("D:\\work\\main.rs"), Some(("D:\\work", "main.rs")));
        assert_eq!(split_parent("main.rs"), None);
        assert_eq!(split_parent("/main.rs"), None);
    }

    #[test]
    fn nested_repo_falls_back_to_git_cli() {
        let mock = MockHost::install()
            .with_capabilities(&["vcs.read", "editor.read", "process:git"]);
        // Host has no data: the workspace root is not a repository.
        mock.set_vcs_reads(vec![], PATH, vec![], None);
        mock.on_process("git", move |args, stdin| {
            assert_eq!(args.first().map(String::as_str), Some("-C"));
            assert!(stdin.is_some(), "editor text goes through stdin");
            Ok(ProcessOutput {
                status: Some(0),
                stdout: SAMPLE_PORCELAIN.into(),
                stderr: String::new(),
            })
        });
        let mut p = GitLens::default();
        let text = "one\ntwo\nthree\nfour\n";
        let hints = InlayHints::inlay_hints(&mut p, &doc(text), full_range(text));
        assert_eq!(hints.len(), 4, "fallback blame annotates every line");
        assert!(hints[0].label.contains("alice") && hints[0].label.contains("add main"));
        assert!(hints[2].label.contains("bob"));
        assert!(hints[3].label.contains("ncommitted"), "{}", hints[3].label);
        // Hover and copy commands ride on the same fallback data.
        let h = HoverProvider::hover(&mut p, &doc(text), Position { line: 0, character: 0 }).unwrap();
        assert!(h.markdown.contains("alice"), "{}", h.markdown);
    }

    #[test]
    fn fallback_denied_or_failing_leaves_no_hints() {
        // No `process:git` capability: the fallback is denied, no hints, no panic.
        let mock = MockHost::install().with_capabilities(&["vcs.read", "editor.read"]);
        mock.set_vcs_reads(vec![], PATH, vec![], None);
        let mut p = GitLens::default();
        let text = "one\n";
        assert!(InlayHints::inlay_hints(&mut p, &doc(text), full_range(text)).is_empty());

        // Granted but git fails: still no hints.
        let mock2 = MockHost::install()
            .with_capabilities(&["vcs.read", "editor.read", "process:git"]);
        mock2.set_vcs_reads(vec![], PATH, vec![], None);
        mock2.on_process("git", |_args, _stdin| {
            Ok(ProcessOutput { status: Some(128), stdout: String::new(), stderr: "fatal".into() })
        });
        assert!(InlayHints::inlay_hints(&mut p, &doc(text), full_range(text)).is_empty());
    }

    #[test]
    fn status_bar_falls_back_to_file_repo_branch() {
        let mock = MockHost::install().with_capabilities(&["vcs.read", "process:git"]);
        let runs = std::rc::Rc::new(std::cell::Cell::new(0u32));
        let runs2 = runs.clone();
        mock.on_process("git", move |args, _stdin| {
            runs2.set(runs2.get() + 1);
            assert!(args.contains(&"rev-parse".to_string()));
            Ok(ProcessOutput {
                status: Some(0),
                stdout: "release/Release-W4-V2701-0128\n".into(),
                stderr: String::new(),
            })
        });
        let mut p = GitLens::default();
        let inv = mock.invocation();
        Plugin::handle_events(&mut p, &[Event::FileOpened("/repo/src/main.rs".into())], &inv);
        let items = mock.status_items();
        let item = items.get(STATUS_ID).expect("branch item");
        assert_eq!(item.text, "⎇ release/Release-W4-V2701-0128");

        // Another file in the same directory: served from the branch cache.
        Plugin::handle_events(&mut p, &[Event::EditorFocused(Some("/repo/src/other.rs".into()))], &inv);
        assert_eq!(mock.status_items().get(STATUS_ID).unwrap().text, "⎇ release/Release-W4-V2701-0128");
        assert_eq!(runs.get(), 1, "one git call, second focus is cached");

        // A repository change invalidates the cache: the next focus re-queries.
        Plugin::handle_events(&mut p, &[Event::VcsChanged("/repo".into())], &inv);
        Plugin::handle_events(&mut p, &[Event::EditorFocused(Some("/repo/src/other.rs".into()))], &inv);
        assert_eq!(runs.get(), 2, "cache cleared by vcs-changed");
    }

    // ---- decoration rendering -------------------------------------------------------

    #[test]
    fn editor_actions_move_the_label_with_the_cursor() {
        let mock = MockHost::install()
            .with_capabilities(&["vcs.read", "editor.read", "project.read", "events", "events.input"]);
        mock.set_vcs_reads(
            vec![],
            PATH,
            blame_of(&[
                ("aaaaaaaa", "alice", T0 - 3600, "add main"),
                ("bbbbbbbb", "bob", T0 - 60, "fix typo"),
            ]),
            None,
        );
        let text = "one\ntwo\n";
        let mut p = GitLens::default();
        let inv = mock.invocation();
        let action = Event::ActionPerformed(ActionPerformed {
            action: "editor.cursorMove".into(),
            title: "Move Cursor".into(),
            source: ActionSource::Keyboard,
            shortcut: None,
        });

        // Cursor on line 0.
        mock.open_editor(PATH, "rust", text, &[(0, 0, 0, 0)]);
        Plugin::handle_events(&mut p, &[action.clone()], &inv);
        let sets = mock.decorations();
        let items = sets.get(&(SET_ID.to_string(), PATH.to_string())).expect("label after action");
        assert_eq!(items[0].range.start.line, 0);
        assert!(items[0].after.as_deref().unwrap().contains("alice"));

        // Cursor moved to line 1: the label moves with it.
        mock.open_editor(PATH, "rust", text, &[(1, 2, 1, 2)]);
        Plugin::handle_events(&mut p, &[action], &inv);
        let sets = mock.decorations();
        let items = sets.get(&(SET_ID.to_string(), PATH.to_string())).expect("label follows cursor");
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].range.start.line, 1);
        assert!(items[0].after.as_deref().unwrap().contains("bob"));
    }

    #[test]
    fn caret_moved_events_follow_the_pointer_in_real_time() {
        let mock = MockHost::install().with_capabilities(&["vcs.read", "editor.read", "project.read"]);
        mock.set_vcs_reads(
            vec![],
            PATH,
            blame_of(&[
                ("aaaaaaaa", "alice", T0 - 3600, "add main"),
                ("bbbbbbbb", "bob", T0 - 60, "fix typo"),
            ]),
            None,
        );
        let text = "one\ntwo\n";
        mock.add_file(PATH, text);
        let mut p = GitLens::default();
        // No editor open in the invocation: caret events carry their own
        // {path, line, col} position, so they must not depend on it.
        let caret = |line: u32| Event::Other {
            kind: "caret-moved".into(),
            data: format!("{{\"path\":\"{PATH}\",\"line\":{line},\"col\":0,\"settled\":false}}"),
        };

        // Caret on line 0.
        Plugin::handle_events(&mut p, &[caret(0)], &mock.invocation());
        let sets = mock.decorations();
        let items = sets.get(&(SET_ID.to_string(), PATH.to_string())).expect("label after caret event");
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].range.start.line, 0);
        assert!(items[0].after.as_deref().unwrap().contains("alice"));

        // Caret moved to line 1: the label follows, still exactly one line.
        Plugin::handle_events(&mut p, &[caret(1)], &mock.invocation());
        let sets = mock.decorations();
        let items = sets.get(&(SET_ID.to_string(), PATH.to_string())).expect("label follows caret");
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].range.start.line, 1);
        assert!(items[0].after.as_deref().unwrap().contains("bob"));

        // The settled event (600 ms after the caret rests) is a no-op.
        let settled = Event::Other {
            kind: "caret-moved".into(),
            data: format!("{{\"path\":\"{PATH}\",\"line\":1,\"col\":0,\"settled\":true}}"),
        };
        Plugin::handle_events(&mut p, &[settled], &mock.invocation());
        let sets = mock.decorations();
        let items = sets.get(&(SET_ID.to_string(), PATH.to_string())).unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].range.start.line, 1);

        // Several moves in one batch: the last one wins.
        Plugin::handle_events(&mut p, &[caret(0), caret(1)], &mock.invocation());
        let sets = mock.decorations();
        let items = sets.get(&(SET_ID.to_string(), PATH.to_string())).unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].range.start.line, 1);
    }

    #[test]
    fn hover_labels_exactly_one_line() {
        let mock = MockHost::install()
            .with_capabilities(&["vcs.read", "editor.read", "project.read"]);
        mock.set_vcs_reads(
            vec![],
            PATH,
            blame_of(&[
                ("aaaaaaaa", "alice", T0 - 3600, "add main"),
                ("bbbbbbbb", "bob", T0 - 60, "fix typo"),
            ]),
            None,
        );
        let text = "one\ntwo\n";
        mock.add_file(PATH, text);
        let mut p = GitLens::default();

        // Hovering line 0 labels exactly that line.
        HoverProvider::hover(&mut p, &doc(text), Position { line: 0, character: 0 }).unwrap();
        let sets = mock.decorations();
        let items = sets
            .get(&(SET_ID.to_string(), PATH.to_string()))
            .expect("decoration set after hover");
        assert_eq!(items.len(), 1, "one line at a time");
        assert_eq!(items[0].style, "muted");
        assert!(items[0].after.as_deref().unwrap().contains("alice"), "{}", items[0].after.as_deref().unwrap());
        assert!(items[0].hover.as_deref().unwrap().contains("aaaaaaa"));
        assert_eq!(items[0].range.end.character, 3, "range covers the whole line");

        // Hovering line 1 moves the label there — still exactly one.
        HoverProvider::hover(&mut p, &doc(text), Position { line: 1, character: 0 }).unwrap();
        let sets = mock.decorations();
        let items = sets.get(&(SET_ID.to_string(), PATH.to_string())).unwrap();
        assert_eq!(items.len(), 1);
        assert!(items[0].after.as_deref().unwrap().contains("bob"));
        assert_eq!(items[0].range.start.line, 1);
    }

    #[test]
    fn document_changed_refreshes_the_hovered_line() {
        let mock = MockHost::install()
            .with_capabilities(&["vcs.read", "editor.read", "project.read"]);
        mock.set_vcs_reads(
            vec![],
            PATH,
            blame_of(&[("aaaaaaaa", "alice", T0, "add main")]),
            None,
        );
        let text = "changed on disk\n";
        mock.add_file(PATH, text);
        let mut p = GitLens::default();
        let inv = mock.invocation();
        let dc = openidea_plugin::DocumentChanged {
            path: "src/main.rs".into(),
            project: Some("/project".into()),
            base_version: 1,
            version: 2,
            changes: vec![],
        };
        // Hover first, then type: the label follows the (possibly shifted) blame.
        HoverProvider::hover(&mut p, &doc(text), Position { line: 0, character: 0 }).unwrap();
        Plugin::handle_events(&mut p, &[Event::DocumentChanged(dc)], &inv);
        let sets = mock.decorations();
        let items = sets
            .get(&(SET_ID.to_string(), PATH.to_string()))
            .expect("label refreshed on document-changed");
        assert_eq!(items.len(), 1);
        assert!(items[0].after.as_deref().unwrap().contains("alice"));

        // Editing another file does not touch this label.
        let dc2 = openidea_plugin::DocumentChanged {
            path: "src/other.rs".into(),
            project: Some("/project".into()),
            base_version: 1,
            version: 2,
            changes: vec![],
        };
        Plugin::handle_events(&mut p, &[Event::DocumentChanged(dc2)], &inv);
        assert!(
            mock.decorations().contains_key(&(SET_ID.to_string(), PATH.to_string())),
            "other file's edits keep the label"
        );
    }

    #[test]
    fn hover_labels_from_git_fallback() {
        let mock = MockHost::install()
            .with_capabilities(&["vcs.read", "editor.read", "project.read", "process:git"]);
        mock.set_vcs_reads(vec![], PATH, vec![], None);
        mock.on_process("git", move |args, stdin| {
            if args.contains(&"blame".to_string()) {
                assert!(stdin.is_some(), "editor text goes through stdin");
                Ok(ProcessOutput { status: Some(0), stdout: SAMPLE_PORCELAIN.into(), stderr: String::new() })
            } else {
                // The status bar's rev-parse.
                Ok(ProcessOutput { status: Some(0), stdout: "release/R1\n".into(), stderr: String::new() })
            }
        });
        let text = "one\ntwo\nthree\nfour\n";
        mock.add_file(PATH, text);
        let mut p = GitLens::default();
        HoverProvider::hover(&mut p, &doc(text), Position { line: 3, character: 0 }).unwrap();
        let sets = mock.decorations();
        let items = sets
            .get(&(SET_ID.to_string(), PATH.to_string()))
            .expect("fallback blame labels the hovered line");
        assert_eq!(items.len(), 1);
        assert!(items[0].after.as_deref().unwrap().contains("ncommitted"));
    }

    #[test]
    fn toggle_clears_the_label_and_hover_restores_it() {
        let mock = MockHost::install()
            .with_capabilities(&["vcs.read", "editor.read", "project.read"]);
        mock.set_vcs_reads(
            vec![],
            PATH,
            blame_of(&[("aaaaaaaa", "alice", T0, "add main")]),
            None,
        );
        let text = "hello\n";
        mock.add_file(PATH, text);
        let mut p = GitLens::default();
        let inv = mock.invocation();
        HoverProvider::hover(&mut p, &doc(text), Position { line: 0, character: 0 }).unwrap();
        assert!(mock.decorations().contains_key(&(SET_ID.to_string(), PATH.to_string())));

        Plugin::run_command(&mut p, "toggle", &inv, None).unwrap();
        assert!(
            !mock.decorations().contains_key(&(SET_ID.to_string(), PATH.to_string())),
            "toggling off clears the label"
        );
        assert!(HoverProvider::hover(&mut p, &doc(text), Position { line: 0, character: 0 }).is_none());

        Plugin::run_command(&mut p, "toggle", &inv, None).unwrap();
        assert!(
            !mock.decorations().contains_key(&(SET_ID.to_string(), PATH.to_string())),
            "toggling on does not label until a hover"
        );
        HoverProvider::hover(&mut p, &doc(text), Position { line: 0, character: 0 }).unwrap();
        assert!(
            mock.decorations().contains_key(&(SET_ID.to_string(), PATH.to_string())),
            "hover after re-enable labels the line"
        );
    }

    #[test]
    fn non_git_files_clear_decorations() {
        let mock = MockHost::install()
            .with_capabilities(&["vcs.read", "editor.read", "project.read"]);
        mock.set_vcs_reads(vec![], PATH, vec![], None);
        mock.add_file(PATH, "no blame here\n");
        let mut p = GitLens::default();
        Plugin::handle_events(&mut p, &[Event::FileOpened(PATH.into())], &mock.invocation());
        assert!(
            !mock.decorations().contains_key(&(SET_ID.to_string(), PATH.to_string())),
            "no blame data → decorations cleared"
        );
    }

    #[test]
    fn visible_range_limits_hints() {
        let mock = MockHost::install().with_capabilities(&["vcs.read"]);
        mock.set_vcs_reads(
            vec![],
            PATH,
            blame_of(&[
                ("aaaaaaaa", "alice", T0, "one"),
                ("bbbbbbbb", "bob", T0, "two"),
                ("cccccccc", "carol", T0, "three"),
            ]),
            None,
        );
        let text = "1\n2\n3\n";
        let mut p = GitLens::default();
        let range = EditorRange::new(Position { line: 1, character: 0 }, Position { line: 2, character: 0 });
        let hints = InlayHints::inlay_hints(&mut p, &doc(text), range);
        let lines: Vec<u32> = hints.iter().map(|h| h.position.line).collect();
        assert_eq!(lines, vec![1, 2], "only lines inside the requested range");
    }

    #[test]
    fn uncommitted_lines_are_labeled() {
        let mock = MockHost::install().with_capabilities(&["vcs.read"]);
        let mut blame = blame_of(&[("aaaaaaaa", "alice", T0 - 60, "old line")]);
        blame.push(BlameLine {
            line: 1,
            commit: "0".repeat(40),
            author: String::new(),
            date: T0,
            summary: String::new(),
        });
        mock.set_vcs_reads(vec![], PATH, blame, None);
        let text = "old\nnew";
        let mut p = GitLens::default();
        let hints = InlayHints::inlay_hints(&mut p, &doc(text), full_range(text));
        assert_eq!(hints.len(), 2);
        assert!(hints[0].label.contains("alice"));
        assert!(hints[1].label.contains("changes"), "{}", hints[1].label);
        let hover = HoverProvider::hover(&mut p, &doc(text), Position { line: 1, character: 0 }).unwrap();
        assert!(hover.markdown.contains("Uncommitted"), "{}", hover.markdown);
    }

    #[test]
    fn hover_shows_commit_card() {
        let mock = MockHost::install().with_capabilities(&["vcs.read"]);
        mock.set_vcs_reads(
            vec![commit("aaaaaaaa", "alice", 1_797_465_600, "add main")],
            PATH,
            blame_of(&[("aaaaaaaa", "alice", 1_797_465_600, "add main")]),
            None,
        );
        let mut p = GitLens::default();
        let h = HoverProvider::hover(&mut p, &doc("x"), Position { line: 0, character: 0 }).unwrap();
        assert!(h.markdown.contains("aaaaaaa"), "{}", h.markdown);
        assert!(h.markdown.contains("alice") && h.markdown.contains("add main"), "{}", h.markdown);
        assert!(h.markdown.contains("2026-12-17"), "{}", h.markdown);
        // No data for the file: no hover.
        let mut empty = GitLens::default();
        let other = Document {
            path: "/project/none.rs".into(),
            language: "rust".into(),
            version: 1,
            text: "x".into(),
        };
        assert!(HoverProvider::hover(&mut empty, &other, Position { line: 0, character: 0 }).is_none());
    }

    #[test]
    fn toggle_disables_hints_and_persists() {
        let mock = MockHost::install().with_capabilities(&["vcs.read", "editor.read", "storage"]);
        mock.set_vcs_reads(
            vec![],
            PATH,
            blame_of(&[("aaaaaaaa", "alice", T0, "one"), ("aaaaaaaa", "alice", T0, "one")]),
            None,
        );
        let text = "a\nb";
        let mut p = GitLens::default();
        assert!(!InlayHints::inlay_hints(&mut p, &doc(text), full_range(text)).is_empty());

        let inv = mock.invocation();
        Plugin::run_command(&mut p, "toggle", &inv, None).unwrap();
        assert!(InlayHints::inlay_hints(&mut p, &doc(text), full_range(text)).is_empty());
        assert_eq!(mock.storage().get(STORAGE_KEY).unwrap(), "0");

        Plugin::run_command(&mut p, "toggle", &inv, None).unwrap();
        assert!(!InlayHints::inlay_hints(&mut p, &doc(text), full_range(text)).is_empty());
        assert_eq!(mock.storage().get(STORAGE_KEY).unwrap(), "1");

        // A fresh instance restores the preference (currently: on).
        let mut fresh = GitLens::default();
        assert!(!InlayHints::inlay_hints(&mut fresh, &doc(text), full_range(text)).is_empty());
    }

    #[test]
    fn copy_commands_fill_clipboard() {
        let mock = MockHost::install().with_capabilities(&["vcs.read", "editor.read", "clipboard"]);
        mock.set_vcs_reads(
            vec![],
            PATH,
            blame_of(&[("aaaaaaaa", "alice", T0 - 86_400, "add main")]),
            None,
        );
        mock.open_editor(PATH, "rust", "let x = 1;\n", &[(0, 0, 0, 4)]);
        let inv = mock.invocation();
        let mut p = GitLens::default();

        Plugin::run_command(&mut p, "copy-hash", &inv, None).unwrap();
        assert_eq!(mock.clipboard().as_deref(), Some("aaaaaaa"));

        Plugin::run_command(&mut p, "copy-blame", &inv, None).unwrap();
        let copied = mock.clipboard().unwrap();
        assert!(copied.contains("aaaaaaa") && copied.contains("alice") && copied.contains("add main"), "{copied}");
        assert!(mock.notifications().iter().any(|n| n.body.contains("Copied") || n.body.contains("已复制")));
    }

    #[test]
    fn copy_without_editor_or_data_is_graceful() {
        let mock = MockHost::install().with_capabilities(&["vcs.read", "editor.read"]);
        let inv = mock.invocation();
        let mut p = GitLens::default();
        // No editor open at all → a clear error, not a panic.
        assert!(Plugin::run_command(&mut p, "copy-blame", &inv, None).is_err());
        // Editor open but the file has no blame data → a friendly message.
        mock.open_editor("/project/none.rs", "rust", "x\n", &[(0, 0, 0, 0)]);
        let msg = Plugin::run_command(&mut p, "copy-blame", &inv, None).unwrap().unwrap();
        assert!(msg.contains("no blame data") || msg.contains("没有可用的 blame"), "{msg}");
    }

    #[test]
    fn blame_cache_follows_text_changes() {
        let mock = MockHost::install().with_capabilities(&["vcs.read"]);
        mock.set_vcs_reads(
            vec![],
            PATH,
            blame_of(&[
                ("aaaaaaaa", "alice", T0, "old 1"),
                ("aaaaaaaa", "alice", T0, "old 2"),
            ]),
            None,
        );
        let mut p = GitLens::default();
        let text = "1\n2\n";
        let hints = InlayHints::inlay_hints(&mut p, &doc(text), full_range(text));
        assert_eq!(hints.len(), 2);

        // Text changed: the fingerprint no longer matches, blame is fetched again —
        // and lines beyond the (stale, shorter) blame list simply get no hint.
        let grown = "1\n2\n3\n4\n";
        let hints = InlayHints::inlay_hints(&mut p, &doc(grown), full_range(grown));
        let lines: Vec<u32> = hints.iter().map(|h| h.position.line).collect();
        assert_eq!(lines, vec![0, 1], "lines past the stale blame list are skipped");
    }

    #[test]
    fn non_git_files_get_no_hints() {
        let mock = MockHost::install().with_capabilities(&["vcs.read"]);
        mock.set_vcs_reads(vec![], PATH, blame_of(&[("aaaaaaaa", "alice", T0, "x")]), None);
        let mut p = GitLens::default();
        let other = Document {
            path: "/project/outside.log".into(),
            language: "log".into(),
            version: 1,
            text: "no data".into(),
        };
        assert!(InlayHints::inlay_hints(&mut p, &other, full_range(&other.text)).is_empty());
        // Repeated calls stay cached and empty (negative cache).
        assert!(InlayHints::inlay_hints(&mut p, &other, full_range(&other.text)).is_empty());
    }

    #[test]
    fn oversized_and_empty_documents_are_skipped() {
        let mock = MockHost::install().with_capabilities(&["vcs.read"]);
        mock.set_vcs_reads(vec![], PATH, blame_of(&[("aaaaaaaa", "alice", T0, "x")]), None);
        let mut p = GitLens::default();
        let huge = Document {
            path: PATH.into(),
            language: "text".into(),
            version: 1,
            text: "a".repeat(MAX_FILE_BYTES + 1),
        };
        assert!(InlayHints::inlay_hints(&mut p, &huge, full_range(&huge.text)).is_empty());
        assert!(InlayHints::inlay_hints(&mut p, &doc(""), full_range("")).is_empty());
    }

    #[test]
    fn status_bar_tracks_the_repository() {
        let mock = MockHost::install().with_capabilities(&["vcs.read"]);
        mock.set_vcs_status(Some(RepositoryStatus {
            root: "/project".into(),
            branch: Some("main".into()),
            commit: Some("a".repeat(40)),
            upstream: Some("origin/main".into()),
            ahead: 2,
            behind: 0,
            operation: None,
            changed_files: 3,
        }));
        let mut p = GitLens::default();
        let inv = mock.invocation();
        Plugin::handle_events(&mut p, &[Event::VcsChanged("/project".into())], &inv);
        let items = mock.status_items();
        let item = items.get(STATUS_ID).expect("branch item");
        assert_eq!(item.text, "⎇ main ↑2 ~3");
        assert_eq!(item.command.as_deref(), Some("toggle"));

        // Outside any repository the item disappears again.
        mock.set_vcs_status(None);
        Plugin::handle_events(&mut p, &[Event::VcsChanged("/project".into())], &inv);
        assert!(!mock.status_items().contains_key(STATUS_ID));
    }

    #[test]
    fn unknown_commands_are_reported() {
        let mock = MockHost::install();
        let mut p = GitLens::default();
        let inv = mock.invocation();
        assert!(matches!(
            Plugin::run_command(&mut p, "nope", &inv, None),
            Err(Error::NotFound(_))
        ));
    }

    #[test]
    fn fuzz_random_documents_never_panic() {
        let mock = MockHost::install().with_capabilities(&["vcs.read"]);
        let mut blame = Vec::new();
        let mut state = 0x9E37_79B9u64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        for i in 0..40u32 {
            let h = format!("{:040x}", next());
            blame.push(BlameLine {
                line: i,
                commit: h,
                author: if i % 5 == 0 { String::new() } else { "作者".into() },
                date: (next() % 100) as i64 * 86_400,
                summary: if i % 3 == 0 { String::new() } else { "修复 😀 崩溃".into() },
            });
        }
        mock.set_vcs_reads(vec![], PATH, blame, None);
        let mut p = GitLens::default();
        let fragments = ["a\n", "你好\n", "\r\n", "😀\n", "", "\n", "x"];
        for _ in 0..200 {
            let mut text = String::new();
            for _ in 0..(next() % 12 + 1) {
                text.push_str(fragments[(next() as usize) % fragments.len()]);
            }
            let d = doc(&text);
            let _ = InlayHints::inlay_hints(&mut p, &d, full_range(&text));
            let lines = text.split('\n').count();
            let _ = HoverProvider::hover(&mut p, &d, Position { line: (next() as u32) % lines as u32, character: 0 });
            let _ = p.copy_line(PATH, &text, (next() as u32) % lines as u32, next() % 2 == 0);
        }
    }
}
