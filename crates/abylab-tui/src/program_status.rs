//! Rex Program Status Protocol (OSC 7501, rev 0.4) encoder and emitter.
//!
//! Emits structured terminal status reports (`idle`, `working`, `done`,
//! `blocked`, `error`, `clear`) so supporting terminals (such as Rex) can show
//! live spinners, blocked indicators, completion badges, and subagent records
//! without screen-scraping heuristics.
//!
//! Design choices aligned with abylab's terminal model:
//! - **Blind emission (no feature-detection query)**: OSC 7501 explicitly
//!   permits sending reports without querying first, and abylab's input thread
//!   owns stdin exclusively (same pattern as Kitty keyboard/graphics in `main`
//!   and `pet`).
//! - **Strict compliance on output**: every report enforces the spec's hard
//!   limits (4096-byte sequence, 32-byte `id` segments, 8-level depth, 128-byte
//!   total `id`, 192/2048-byte decoded `title`/`msg`) and strips all C0/DEL/C1
//!   control characters before base64 encoding so a compliant terminal never
//!   discards a report.
//! - **Deduplicated emission**: `StatusEmitter` caches the last report per
//!   record id and writes bytes only when a record actually changes or clears.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, IsTerminal, Write};

use base64::Engine;

/// Stable OSC 7501 `app` identifier for abylab (`[A-Za-z0-9_.+-]{1,32}`).
pub const APP_NAME: &str = "abylab";

/// Hard protocol limits from OSC 7501 rev 0.4.
pub const MAX_SEQUENCE_BYTES: usize = 4096;
pub const MAX_TITLE_DECODED: usize = 192;
pub const MAX_TITLE_ENCODED: usize = 256;
pub const MAX_MSG_DECODED: usize = 2048;
pub const MAX_MSG_ENCODED: usize = 2732;
pub const MAX_ID_BYTES: usize = 128;
pub const MAX_ID_SEGMENT_BYTES: usize = 32;
pub const MAX_ID_DEPTH: usize = 8;

/// Soft single-line cap for `msg` so terminal chrome stays readable and every
/// sequence remains comfortably beneath the 4096-byte hard ceiling.
const SOFT_MSG_DECODED: usize = 240;

/// Cap on simultaneously tracked child records (well below the spec's 64-record
/// minimum requirement).
pub const MAX_CHILD_RECORDS: usize = 48;

/// OSC 7501 `state` values (rev 0.4 baseline).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProgramState {
    Idle,
    Working,
    Done,
    Blocked,
    Error,
    Clear,
}

impl ProgramState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Working => "working",
            Self::Done => "done",
            Self::Blocked => "blocked",
            Self::Error => "error",
            Self::Clear => "clear",
        }
    }
}

/// OSC 7501 `kind` values for `state=blocked` (rev 0.4 baseline).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockedKind {
    Permission,
    Question,
    Auth,
}

impl BlockedKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Permission => "permission",
            Self::Question => "question",
            Self::Auth => "auth",
        }
    }
}

/// One semantic OSC 7501 report addressing either the root record (`id: None`)
/// or a child record (`id: Some(path)`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusReport {
    pub state: ProgramState,
    pub id: Option<String>,
    pub kind: Option<BlockedKind>,
    pub progress: Option<u8>,
    pub app: Option<&'static str>,
    pub title: Option<String>,
    pub msg: Option<String>,
}

impl StatusReport {
    pub fn root(state: ProgramState) -> Self {
        Self {
            state,
            id: None,
            kind: None,
            progress: None,
            app: (state != ProgramState::Clear).then_some(APP_NAME),
            title: None,
            msg: None,
        }
    }

    pub fn child(id: String, state: ProgramState) -> Self {
        Self {
            state,
            id: Some(id),
            kind: None,
            progress: None,
            app: None,
            title: None,
            msg: None,
        }
    }

    pub fn clear_all() -> Self {
        Self::root(ProgramState::Clear)
    }

    pub fn clear_child(id: String) -> Self {
        Self::child(id, ProgramState::Clear)
    }

    pub fn with_kind(mut self, kind: BlockedKind) -> Self {
        self.kind = Some(kind);
        self
    }

    pub fn with_progress(mut self, progress: Option<u8>) -> Self {
        self.progress = progress.map(|p| p.min(100));
        self
    }

    pub fn with_title(mut self, title: impl Into<String>) -> Self {
        self.title = sanitize_single_line(&title.into(), MAX_TITLE_DECODED);
        self
    }

    pub fn with_msg(mut self, msg: impl Into<String>) -> Self {
        self.msg = sanitize_single_line(&msg.into(), SOFT_MSG_DECODED);
        self
    }
}

/// Complete desired status picture for the terminal: one root record plus any
/// active/recent subagent child records.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusSnapshot {
    pub root: StatusReport,
    pub children: Vec<StatusReport>,
}

/// Sanitize free-text `title` / `msg` for OSC 7501:
/// - converts `\r`, `\n`, `\t` into single ASCII spaces and collapses runs;
/// - strips all C0 (`U+0000`–`U+001F`), DEL (`U+007F`), C1 (`U+0080`–`U+009F`),
///   and invisible bidi formatting overrides;
/// - truncates cleanly on a UTF-8 char boundary to at most `max_bytes`.
pub fn sanitize_single_line(raw: &str, max_bytes: usize) -> Option<String> {
    if max_bytes == 0 {
        return None;
    }
    let mut cleaned = String::with_capacity(raw.len().min(max_bytes + 8));
    let mut prev_space = true;
    for ch in raw.chars() {
        if matches!(ch, '\r' | '\n' | '\t' | ' ') {
            if !prev_space {
                cleaned.push(' ');
                prev_space = true;
            }
            continue;
        }
        if is_forbidden_char(ch) {
            continue;
        }
        cleaned.push(ch);
        prev_space = false;
    }
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.len() <= max_bytes {
        return Some(trimmed.to_string());
    }
    Some(truncate_utf8_with_ellipsis(trimmed, max_bytes))
}

fn is_forbidden_char(ch: char) -> bool {
    let code = ch as u32;
    // C0, DEL, C1 control characters (MUST NOT appear in decoded msg/title).
    if code <= 0x1F || code == 0x7F || (0x80..=0x9F).contains(&code) {
        return true;
    }
    // Bidi overrides/isolates & invisible direction marks.
    matches!(
        code,
        0x061C | 0x200E | 0x200F | 0x202A..=0x202E | 0x2066..=0x2069
    )
}

fn truncate_utf8_with_ellipsis(text: &str, max_bytes: usize) -> String {
    const ELLIPSIS: &str = "…"; // 3 bytes
    if max_bytes < ELLIPSIS.len() {
        let mut end = max_bytes;
        while end > 0 && !text.is_char_boundary(end) {
            end -= 1;
        }
        return text[..end].to_string();
    }
    let mut end = max_bytes - ELLIPSIS.len();
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    let prefix = text[..end].trim_end();
    let mut out = String::with_capacity(prefix.len() + ELLIPSIS.len());
    out.push_str(prefix);
    out.push_str(ELLIPSIS);
    out
}

/// Sanitize one `id` path segment into `[A-Za-z0-9_.+-]{1,32}`.
///
/// `abycore` generates agent ids as `agent-<32 hex>` (38 bytes), which would
/// exceed the 32-byte per-segment cap and cause terminals to ignore the report.
/// Those shorten cleanly to `agent-<16 hex>` (22 bytes); any other overlong
/// segment keeps a 23-byte prefix plus an 8-hex FNV-1a suffix (`<= 32` bytes).
pub fn sanitize_id_segment(raw: &str) -> String {
    let sanitized: String = raw
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.' | '+' | '-') {
                ch
            } else {
                '-'
            }
        })
        .collect();
    if sanitized.is_empty() {
        return "sub".into();
    }
    if sanitized.len() <= MAX_ID_SEGMENT_BYTES {
        return sanitized;
    }
    if let Some(hex) = sanitized.strip_prefix("agent-") {
        if hex.len() == 32 && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return format!("agent-{}", &hex[..16]);
        }
    }
    let hash = fnv1a_32(raw.as_bytes());
    let prefix_len = MAX_ID_SEGMENT_BYTES - 9; // 23 + '-' + 8 hex = 32
    format!("{}-{hash:08x}", &sanitized[..prefix_len])
}

fn fnv1a_32(bytes: &[u8]) -> u32 {
    let mut hash: u32 = 0x811c_9dc5;
    for &b in bytes {
        hash ^= u32::from(b);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    hash
}

/// Build a spec-compliant hierarchical `id` (`segment ("/" segment)*`) within
/// the 8-level depth and 128-byte total limits.
pub fn build_record_id(segments: &[&str]) -> Option<String> {
    if segments.is_empty() {
        return None;
    }
    let mut parts: Vec<String> = segments
        .iter()
        .map(|seg| sanitize_id_segment(seg))
        .collect();
    if parts.len() > MAX_ID_DEPTH {
        let drop_count = parts.len() - MAX_ID_DEPTH;
        parts.drain(..drop_count);
    }
    loop {
        let joined = parts.join("/");
        if joined.len() <= MAX_ID_BYTES || parts.len() <= 1 {
            return Some(joined);
        }
        parts.remove(0);
    }
}

/// Validate that an already-constructed `id` obeys the OSC 7501 grammar/limits.
pub fn is_valid_record_id(id: &str) -> bool {
    if id.is_empty() || id.len() > MAX_ID_BYTES {
        return false;
    }
    let mut depth = 0usize;
    for seg in id.split('/') {
        depth += 1;
        if depth > MAX_ID_DEPTH || seg.is_empty() || seg.len() > MAX_ID_SEGMENT_BYTES {
            return false;
        }
        if !seg
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'+' | b'-'))
        {
            return false;
        }
    }
    true
}

/// Encode a `StatusReport` into a raw OSC 7501 escape sequence (`OSC ... ST`).
///
/// Guarantees the emitted sequence obeys every OSC 7501 rev 0.4 syntax rule
/// and hard byte cap (`<= 4096` bytes).
pub fn encode_report(report: &StatusReport) -> String {
    let mut base_pairs: Vec<String> = Vec::with_capacity(6);
    base_pairs.push(format!("state={}", report.state.as_str()));

    if report.state == ProgramState::Blocked {
        if let Some(kind) = report.kind {
            base_pairs.push(format!("kind={}", kind.as_str()));
        }
    }

    if let Some(id) = report.id.as_deref() {
        if is_valid_record_id(id) {
            base_pairs.push(format!("id={id}"));
        } else {
            let parts: Vec<&str> = id.split('/').filter(|s| !s.is_empty()).collect();
            if let Some(safe) = build_record_id(&parts) {
                base_pairs.push(format!("id={safe}"));
            }
        }
    }

    if report.state != ProgramState::Clear {
        if let Some(app) = report.app {
            if !app.is_empty()
                && app.len() <= MAX_ID_SEGMENT_BYTES
                && app
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'+' | b'-'))
            {
                base_pairs.push(format!("app={app}"));
            }
        }

        if matches!(report.state, ProgramState::Working | ProgramState::Blocked) {
            if let Some(progress) = report.progress {
                base_pairs.push(format!("progress={}", progress.min(100)));
            }
        }

        if let Some(title) = report
            .title
            .as_deref()
            .and_then(|t| sanitize_single_line(t, MAX_TITLE_DECODED))
        {
            let encoded = base64::engine::general_purpose::STANDARD.encode(title.as_bytes());
            debug_assert!(encoded.len() <= MAX_TITLE_ENCODED);
            base_pairs.push(format!("title={encoded}"));
        }

        if let Some(msg) = report
            .msg
            .as_deref()
            .and_then(|m| sanitize_single_line(m, MAX_MSG_DECODED))
        {
            // Prefix "\x1b]7501;" (7 bytes) + suffix "\x1b\\" (2 bytes) + ":msg=" (5 bytes)
            let overhead = 7 + 2 + base_pairs.iter().map(|p| p.len() + 1).sum::<usize>() + 5;
            let max_encoded = MAX_SEQUENCE_BYTES
                .saturating_sub(overhead)
                .min(MAX_MSG_ENCODED);
            let max_decoded = (max_encoded / 4) * 3;
            if let Some(bounded) = sanitize_single_line(&msg, max_decoded.min(MAX_MSG_DECODED)) {
                let encoded = base64::engine::general_purpose::STANDARD.encode(bounded.as_bytes());
                debug_assert!(encoded.len() <= MAX_MSG_ENCODED);
                base_pairs.push(format!("msg={encoded}"));
            }
        }
    }

    let seq = format!("\x1b]7501;{}\x1b\\", base_pairs.join(":"));
    debug_assert!(seq.len() <= MAX_SEQUENCE_BYTES);
    seq
}

/// Wrap an escape sequence in a tmux DCS passthrough envelope when running
/// inside tmux (same strategy as `clipboard::osc52_copy`).
pub fn frame_for_terminal(seq: &str, in_tmux: bool) -> String {
    if in_tmux {
        format!("\x1bPtmux;{}\x1b\\", seq.replace('\x1b', "\x1b\x1b"))
    } else {
        seq.to_string()
    }
}

fn in_tmux() -> bool {
    std::env::var_os("TMUX").is_some()
}

/// Pure env/TTY gating logic (unit-testable without mutating process env).
pub fn enabled_for_env(is_tty: bool, env_override: Option<&str>, term: Option<&str>) -> bool {
    if !is_tty {
        return false;
    }
    if let Some(raw) = env_override {
        if matches!(
            raw.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "off" | "no"
        ) {
            return false;
        }
    }
    !term.is_some_and(|t| t.eq_ignore_ascii_case("dumb"))
}

pub fn enabled_for_stdout() -> bool {
    enabled_for_env(
        io::stdout().is_terminal(),
        std::env::var("ABY_PROGRAM_STATUS").ok().as_deref(),
        std::env::var("TERM").ok().as_deref(),
    )
}

pub fn enabled_for_stderr() -> bool {
    enabled_for_env(
        io::stderr().is_terminal(),
        std::env::var("ABY_PROGRAM_STATUS").ok().as_deref(),
        std::env::var("TERM").ok().as_deref(),
    )
}

/// Deduplicating OSC 7501 emitter that tracks the last emitted root and child
/// records and writes only diffs.
pub struct StatusEmitter {
    enabled: bool,
    in_tmux: bool,
    last_root: Option<StatusReport>,
    last_children: BTreeMap<String, StatusReport>,
}

impl StatusEmitter {
    pub fn new(enabled: bool, in_tmux: bool) -> Self {
        Self {
            enabled,
            in_tmux,
            last_root: None,
            last_children: BTreeMap::new(),
        }
    }

    pub fn for_stdout() -> Self {
        Self::new(enabled_for_stdout(), in_tmux())
    }

    pub fn for_stderr() -> Self {
        Self::new(enabled_for_stderr(), in_tmux())
    }

    /// Synchronize the terminal's OSC 7501 records to match `snapshot`.
    ///
    /// Order:
    /// 1. Clear child records no longer present in `snapshot.children` (before
    ///    updating root, mirroring the spec's multi-record example).
    /// 2. Emit root record if changed.
    /// 3. Emit any new/changed child records.
    pub fn sync(&mut self, snapshot: &StatusSnapshot, out: &mut impl Write) -> io::Result<()> {
        if !self.enabled {
            return Ok(());
        }
        let mut wrote = false;

        let desired_ids: BTreeSet<&str> = snapshot
            .children
            .iter()
            .filter_map(|child| child.id.as_deref())
            .collect();

        let gone: Vec<String> = self
            .last_children
            .keys()
            .filter(|id| !desired_ids.contains(id.as_str()))
            .cloned()
            .collect();
        for id in gone {
            self.write_report(&StatusReport::clear_child(id.clone()), out)?;
            self.last_children.remove(&id);
            wrote = true;
        }

        if self.last_root.as_ref() != Some(&snapshot.root) {
            self.write_report(&snapshot.root, out)?;
            self.last_root = Some(snapshot.root.clone());
            wrote = true;
        }

        for child in &snapshot.children {
            let Some(id) = child.id.as_deref() else {
                continue;
            };
            if self.last_children.get(id) != Some(child) {
                self.write_report(child, out)?;
                self.last_children.insert(id.to_string(), child.clone());
                wrote = true;
            }
        }

        if wrote {
            out.flush()?;
        }
        Ok(())
    }

    /// Emit one single-record update (convenience for headless `abylab ask`).
    pub fn emit_root(&mut self, report: StatusReport, out: &mut impl Write) -> io::Result<()> {
        if !self.enabled {
            return Ok(());
        }
        if self.last_root.as_ref() == Some(&report) {
            return Ok(());
        }
        self.write_report(&report, out)?;
        if report.state == ProgramState::Clear {
            self.last_root = None;
            self.last_children.clear();
        } else {
            self.last_root = Some(report);
        }
        out.flush()
    }

    /// Remove every OSC 7501 record on this terminal (`state=clear`).
    #[allow(dead_code)]
    pub fn clear_all(&mut self, out: &mut impl Write) -> io::Result<()> {
        if !self.enabled {
            return Ok(());
        }
        self.write_report(&StatusReport::clear_all(), out)?;
        self.last_root = None;
        self.last_children.clear();
        out.flush()
    }

    fn write_report(&self, report: &StatusReport, out: &mut impl Write) -> io::Result<()> {
        let seq = encode_report(report);
        let framed = frame_for_terminal(&seq, self.in_tmux);
        out.write_all(framed.as_bytes())
    }
}

/// Panic-safe helper called from `restore_terminal()` to clear all OSC 7501
/// records when leaving the TUI.
pub fn clear_stdout() {
    if !enabled_for_stdout() {
        return;
    }
    let seq = encode_report(&StatusReport::clear_all());
    let framed = frame_for_terminal(&seq, in_tmux());
    let mut out = io::stdout();
    let _ = out.write_all(framed.as_bytes());
    let _ = out.flush();
}

/// Emit a terminal error record right before exiting on an unhandled TUI error.
pub fn emit_error_stdout(reason: &str) {
    if !enabled_for_stdout() {
        return;
    }
    let report = StatusReport::root(ProgramState::Error).with_msg(reason);
    let seq = encode_report(&report);
    let framed = frame_for_terminal(&seq, in_tmux());
    let mut out = io::stdout();
    let _ = out.write_all(framed.as_bytes());
    let _ = out.flush();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode_pair(seq: &str, key: &str) -> Option<String> {
        let body = seq.strip_prefix("\x1b]7501;")?.strip_suffix("\x1b\\")?;
        for pair in body.split(':') {
            if let Some((k, v)) = pair.split_once('=') {
                if k == key {
                    return Some(v.to_string());
                }
            }
        }
        None
    }

    #[test]
    fn encodes_root_and_child_reports_matching_osc_7501_syntax() {
        let blocked = StatusReport::root(ProgramState::Blocked)
            .with_kind(BlockedKind::Permission)
            .with_progress(Some(40))
            .with_msg("allow bash?");
        let seq = encode_report(&blocked);
        assert_eq!(
            seq,
            format!(
                "\x1b]7501;state=blocked:kind=permission:app=abylab:progress=40:msg={}\x1b\\",
                base64::engine::general_purpose::STANDARD.encode("allow bash?")
            )
        );

        let child = StatusReport::child("agent-0123456789abcdef".into(), ProgramState::Working)
            .with_title("Code review")
            .with_msg("Running cargo test");
        let child_seq = encode_report(&child);
        assert!(child_seq.starts_with("\x1b]7501;state=working:id=agent-0123456789abcdef:"));
        assert!(
            !child_seq.contains("app="),
            "child inherits app from root: {child_seq}"
        );
        assert_eq!(
            decode_pair(&child_seq, "title").map(|b| String::from_utf8(
                base64::engine::general_purpose::STANDARD.decode(b).unwrap()
            )
            .unwrap()),
            Some("Code review".into())
        );
    }

    #[test]
    fn gates_kind_and_progress_by_state_per_spec() {
        let mut idle = StatusReport::root(ProgramState::Idle);
        idle.kind = Some(BlockedKind::Auth);
        idle.progress = Some(50);
        let seq = encode_report(&idle);
        assert_eq!(seq, "\x1b]7501;state=idle:app=abylab\x1b\\");

        let mut done = StatusReport::root(ProgramState::Done);
        done.progress = Some(100);
        done.kind = Some(BlockedKind::Question);
        assert_eq!(
            encode_report(&done),
            "\x1b]7501;state=done:app=abylab\x1b\\"
        );

        let clear = StatusReport::clear_all();
        assert_eq!(encode_report(&clear), "\x1b]7501;state=clear\x1b\\");

        let clear_child = StatusReport::clear_child("worker-1".into());
        assert_eq!(
            encode_report(&clear_child),
            "\x1b]7501;state=clear:id=worker-1\x1b\\"
        );
    }

    #[test]
    fn sanitizes_control_chars_and_bidi_overrides_from_msg_and_title() {
        let dirty = "line1\nline2\r\t\x00\x1b[31mred\x7f\u{0085}\u{202e}rtl";
        let clean = sanitize_single_line(dirty, MAX_MSG_DECODED).unwrap();
        assert_eq!(clean, "line1 line2 [31mredrtl");
        for ch in clean.chars() {
            assert!(!is_forbidden_char(ch), "forbidden char remained: {ch:?}");
        }

        let report = StatusReport::root(ProgramState::Working).with_msg(dirty);
        let seq = encode_report(&report);
        let b64 = decode_pair(&seq, "msg").unwrap();
        let decoded = String::from_utf8(
            base64::engine::general_purpose::STANDARD
                .decode(b64)
                .unwrap(),
        )
        .unwrap();
        assert_eq!(decoded, "line1 line2 [31mredrtl");
    }

    #[test]
    fn enforces_hard_length_limits_for_title_msg_and_whole_sequence() {
        let long_cjk = "测试消息内容".repeat(500);
        let report = StatusReport::child("sub-1".into(), ProgramState::Working)
            .with_title(long_cjk.clone())
            .with_msg(long_cjk);
        let seq = encode_report(&report);
        assert!(seq.len() <= MAX_SEQUENCE_BYTES, "len={}", seq.len());

        let title_b64 = decode_pair(&seq, "title").unwrap();
        assert!(title_b64.len() <= MAX_TITLE_ENCODED);
        let title_decoded = base64::engine::general_purpose::STANDARD
            .decode(title_b64)
            .unwrap();
        assert!(title_decoded.len() <= MAX_TITLE_DECODED);
        assert!(std::str::from_utf8(&title_decoded).is_ok());

        let msg_b64 = decode_pair(&seq, "msg").unwrap();
        assert!(msg_b64.len() <= MAX_MSG_ENCODED);
        let msg_decoded = base64::engine::general_purpose::STANDARD
            .decode(msg_b64)
            .unwrap();
        assert!(msg_decoded.len() <= MAX_MSG_DECODED);
        assert!(std::str::from_utf8(&msg_decoded).is_ok());
    }

    #[test]
    fn shortens_abycore_38_byte_agent_ids_and_caps_depth_and_total_bytes() {
        let abycore_id = "agent-0123456789abcdef0123456789abcdef";
        assert_eq!(abycore_id.len(), 38);
        let seg = sanitize_id_segment(abycore_id);
        assert_eq!(seg, "agent-0123456789abcdef");
        assert!(seg.len() <= MAX_ID_SEGMENT_BYTES);
        assert!(is_valid_record_id(&seg));

        // Arbitrary overlong id with forbidden characters stays <= 32 bytes and unique.
        let a = sanitize_id_segment("very long subagent name with spaces: and colons #1");
        let b = sanitize_id_segment("very long subagent name with spaces: and colons #2");
        assert!(a.len() <= MAX_ID_SEGMENT_BYTES);
        assert!(b.len() <= MAX_ID_SEGMENT_BYTES);
        assert_ne!(a, b);
        assert!(is_valid_record_id(&a));

        // Depth > 8 and total bytes > 128 are bounded cleanly.
        let deep: Vec<&str> = (0..10).map(|_| "segment-0123456789abcdef").collect();
        let id = build_record_id(&deep).unwrap();
        assert!(is_valid_record_id(&id), "invalid id: {id}");
        assert!(id.len() <= MAX_ID_BYTES);
        assert!(id.split('/').count() <= MAX_ID_DEPTH);
    }

    #[test]
    fn wraps_sequences_for_tmux_passthrough_with_doubled_escapes() {
        let seq = "\x1b]7501;state=idle:app=abylab\x1b\\";
        assert_eq!(frame_for_terminal(seq, false), seq);
        assert_eq!(
            frame_for_terminal(seq, true),
            "\x1bPtmux;\x1b\x1b]7501;state=idle:app=abylab\x1b\x1b\\\x1b\\"
        );
    }

    #[test]
    fn emitter_deduplicates_and_clears_removed_children_before_root_update() {
        let mut emitter = StatusEmitter::new(true, false);
        let mut buf = Vec::new();

        let snap1 = StatusSnapshot {
            root: StatusReport::root(ProgramState::Working).with_msg("Running"),
            children: vec![
                StatusReport::child("a1".into(), ProgramState::Working).with_title("Task 1")
            ],
        };
        emitter.sync(&snap1, &mut buf).unwrap();
        let first = String::from_utf8(std::mem::take(&mut buf)).unwrap();
        assert!(first.contains("state=working:app=abylab"));
        assert!(first.contains("state=working:id=a1:"));

        // Identical snapshot emits zero bytes.
        emitter.sync(&snap1, &mut buf).unwrap();
        assert!(buf.is_empty(), "duplicate snapshot must emit nothing");

        // Clearing child + root done: child clear precedes root done.
        let snap2 = StatusSnapshot {
            root: StatusReport::root(ProgramState::Done).with_msg("Completed"),
            children: vec![],
        };
        emitter.sync(&snap2, &mut buf).unwrap();
        let second = String::from_utf8(std::mem::take(&mut buf)).unwrap();
        let clear_pos = second.find("state=clear:id=a1").expect("child cleared");
        let done_pos = second.find("state=done:app=abylab").expect("root done");
        assert!(
            clear_pos < done_pos,
            "cleared child should precede root done: {second}"
        );
    }

    #[test]
    fn env_gating_respects_tty_opt_out_and_dumb_term() {
        assert!(enabled_for_env(true, None, Some("xterm-256color")));
        assert!(!enabled_for_env(false, None, Some("xterm-256color")));
        assert!(!enabled_for_env(true, Some("0"), Some("xterm-256color")));
        assert!(!enabled_for_env(
            true,
            Some("false"),
            Some("xterm-256color")
        ));
        assert!(!enabled_for_env(true, Some("OFF"), Some("xterm-256color")));
        assert!(!enabled_for_env(true, None, Some("dumb")));
    }
}
