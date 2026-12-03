//! Port of `src/standup/claude_logs.py` — stub, not yet ported.
//!
//! PLACEHOLDER written by the `logs` port so the crate compiles: `logs`
//! dispatches to this dialect through [`ClaudeLogs`] (a `logs::DialectModule`) and
//! its [`Reader`] (a `logs::LineReader`). Every body below returns an empty
//! result; the dialect port replaces them, keeping the two names.

use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};

use crate::cache::{DerivedCache, Stamp};
use crate::logs::{DialectModule, EditBlock, JsonObject, LineReader, ParsedLog, Part, Prompt, ToolCall, ToolResult, TurnUsage};
use crate::models::Session;

/// This dialect, as `logs::CLAUDE` holds it.
pub struct ClaudeLogs;

impl DialectModule for ClaudeLogs {
    fn session_id_of(&self, _path: &Path) -> String {
        String::new()
    }
    fn cache_id(&self, _path: &Path) -> String {
        String::new()
    }
    fn peek_cwd(&self, _path: &Path) -> Option<String> {
        None
    }
    fn reader(&self, path: &Path) -> Box<dyn LineReader> {
        Box::new(Reader { path: path.to_path_buf() })
    }
    fn parse_log(&self, path: &Path) -> ParsedLog {
        ParsedLog::new(Session::new(String::new(), path.to_string_lossy()))
    }
    fn session_logs(&self, _root: &Path) -> Vec<PathBuf> {
        Vec::new()
    }
    fn readable_logs(&self, _root: &Path) -> Vec<PathBuf> {
        Vec::new()
    }
    fn swept_session(&self, log: &Path, _stamp: &Stamp, _cache: &mut dyn DerivedCache) -> Session {
        Session::new(String::new(), log.to_string_lossy())
    }
}

/// One file's lines (`logs::LineReader`).
pub struct Reader {
    pub path: PathBuf,
}

impl LineReader for Reader {
    fn edit_tools(&self) -> &'static [&'static str] {
        &[]
    }
    fn timestamp(&mut self, _obj: &JsonObject) -> Option<DateTime<Utc>> {
        None
    }
    fn note_session(&mut self, _session: &mut Session, _obj: &JsonObject) {}
    fn is_interrupt(&self, _obj: &JsonObject) -> bool {
        false
    }
    fn prompt_in(&self, _obj: &JsonObject, _ts: Option<DateTime<Utc>>) -> Option<Prompt> {
        None
    }
    fn tool_calls_in(&mut self, _obj: &JsonObject, _ts: Option<DateTime<Utc>>) -> Vec<ToolCall> {
        Vec::new()
    }
    fn edits_of(&self, _call: &ToolCall) -> Vec<EditBlock> {
        Vec::new()
    }
    fn shell_command(&self, _call: &ToolCall) -> Option<String> {
        None
    }
    fn is_silent(&self, _name: &str) -> bool {
        false
    }
    fn tool_results_in(&self, _obj: &JsonObject) -> Vec<ToolResult> {
        Vec::new()
    }
    fn commit_shas_in(&self, _obj: &JsonObject) -> Vec<String> {
        Vec::new()
    }
    fn turn_usage(&mut self, _obj: &JsonObject, _ts: Option<DateTime<Utc>>) -> Option<TurnUsage> {
        None
    }
    fn assistant_parts(&mut self, _obj: &JsonObject) -> Vec<Part> {
        Vec::new()
    }
    fn activity(&mut self, _obj: &JsonObject, _ts: DateTime<Utc>) -> Option<&'static str> {
        None
    }
    fn hint(&self, _line: &str) -> bool {
        false
    }
}
