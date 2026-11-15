//! zilch OS drivers: the equipment the kernel uses. LLM calls (real HTTP or scripted), file and
//! search tools, git, and commands in the OS sandbox. The kernel checks capabilities first; the
//! drivers then do the work on the kernel's driver-pool threads.

pub mod config;
pub mod llm;
pub mod repomap;
pub mod session;
pub mod tools;

use llm::catalog::CostMeter;
use llm::Backend;
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tools::{FileLocks, ToolCtx, ToolPolicy, ToolRegistry};
use zilch_ipc::{KernelEvent, Pid, PlanTask, Syscall, SyscallResult, TicketId, ToolSpec};
use zilch_kernel::{Access, DriverCtx, Drivers};

/// Tools of each group (the kernel's capabilities restrict their writes further).
/// The main agent reads and plans; it never writes files (its subagents do).
/// fetch_source, web_fetch and web_search exist only with `[web] enabled` (`DriverSet::with_web`).
pub const ARCHITECT_TOOLS: &[&str] =
    &["read_file", "repo_map", "find_definition", "glob", "grep", "git", "fetch_source", "web_fetch", "web_search"];
pub const DEVELOPER_TOOLS: &[&str] = &[
    "read_file",
    "write_file",
    "edit_file",
    "repo_map",
    "find_definition",
    "glob",
    "grep",
    "git",
    "bash",
    "fetch_source",
    "web_fetch",
    "web_search",
];
/// The spec lane: read the code, write only the documents of the spec directory.
pub const SPEC_TOOLS: &[&str] = &[
    "read_file",
    "repo_map",
    "find_definition",
    "glob",
    "grep",
    "git",
    "write_doc",
    "edit_doc",
    "release_spec",
    "fetch_source",
    "web_fetch",
    "web_search",
];
/// Explorers: read-only.
pub const EXPLORER_TOOLS: &[&str] =
    &["read_file", "repo_map", "find_definition", "glob", "grep", "git", "fetch_source", "web_fetch", "web_search"];

/// Per-process content hashes of files read (stale-edit detection).
type ReadHashes = Arc<Mutex<HashMap<PathBuf, String>>>;

/// The workspace's map: from the disk cache brought up to date (only changed files are read), else a
/// scan. Up to date before anyone takes the overview, so it does not flip between sessions (a
/// provider cache miss); the refreshed cache is saved in the background.
fn load_repo_map(cwd: &Path) -> repomap::RepoMap {
    let (mut map, from_cache) = repomap::RepoMap::load_or_build(cwd);
    if from_cache {
        map.refresh(cwd, "");
        let (snapshot, cwd) = (map.clone(), cwd.to_path_buf());
        std::thread::Builder::new().name("zilch-repomap".into()).spawn(move || snapshot.save(&cwd)).ok();
    }
    map
}

pub struct DriverSet {
    cwd: PathBuf,
    policy: Arc<ToolPolicy>,
    tools: ToolRegistry,
    locks: FileLocks,
    hashes: Mutex<HashMap<Pid, ReadHashes>>,
    /// Per process: what read_file / grep / glob showed it that is still in its context.
    shown: Mutex<HashMap<Pid, tools::Shown>>,
    /// Per process: the length of each message of its last model request. The next request must
    /// start with the same messages; if one is gone or changed (compaction, an elided tool output,
    /// a restart with a summary), what it was shown may be gone: its `shown` memory is cleared.
    last_request: Mutex<HashMap<Pid, Vec<usize>>>,
    /// The repository map behind repo_map / find_definition and the lead agents' overview.
    repo_map: Arc<Mutex<repomap::RepoMap>>,
    backends: HashMap<String, Arc<dyn Backend>>,
    /// Where the main agent's conversation is saved (None = no sessions).
    session_file: Mutex<Option<PathBuf>>,
    /// Prices, spend and the dollar cap.
    meter: Arc<CostMeter>,
    /// Session token cap: (limit, used).
    token_cap: Option<(u64, std::sync::atomic::AtomicU64)>,
}

impl DriverSet {
    pub fn new(cwd: &Path, policy: ToolPolicy, backends: HashMap<String, Arc<dyn Backend>>) -> Self {
        Self {
            cwd: cwd.to_path_buf(),
            policy: Arc::new(policy),
            tools: tools::all_tools(),
            locks: FileLocks::default(),
            hashes: Mutex::default(),
            shown: Mutex::default(),
            last_request: Mutex::default(),
            repo_map: Arc::new(Mutex::new(load_repo_map(cwd))),
            backends,
            session_file: Mutex::new(None),
            meter: Arc::new(CostMeter::new(None)),
            token_cap: None,
        }
    }

    /// Prices and the session caps (checked before each model call).
    pub fn with_costs(mut self, meter: Arc<CostMeter>, max_session_tokens: Option<u64>) -> Self {
        self.meter = meter;
        self.token_cap = max_session_tokens.map(|l| (l, std::sync::atomic::AtomicU64::new(0)));
        self
    }

    pub fn meter(&self) -> Arc<CostMeter> {
        self.meter.clone()
    }

    /// Providers this driver set can call.
    pub fn providers(&self) -> Vec<String> {
        let mut v: Vec<String> = self.backends.keys().cloned().collect();
        v.sort();
        v
    }

    /// The spec lane's documents live in `dir` (write_doc / edit_doc / release_spec).
    pub fn with_spec_dir(mut self, dir: PathBuf) -> Self {
        let store = Arc::new(tools::spec_tools::SpecStore::new(dir));
        self.tools.register(Arc::new(tools::spec_tools::WriteDoc(store.clone())));
        self.tools.register(Arc::new(tools::spec_tools::EditDoc(store.clone())));
        self.tools.register(Arc::new(tools::spec_tools::ReleaseSpec(store)));
        self
    }

    /// Outside sources (`[web] enabled`): fetch_source and web_fetch, and web_search when a search
    /// service is configured. Without this the tools don't exist, so no agent is offered them.
    pub fn with_web(mut self, web: &tools::web::WebConfig) -> Self {
        if web.enabled {
            self.tools.register(Arc::new(tools::web::FetchSource));
            self.tools.register(Arc::new(tools::web::WebFetch));
            if let Some(p) = &web.search {
                self.tools.register(Arc::new(tools::web::WebSearch(p.clone())));
            }
        }
        self
    }

    /// Save the main agent's conversation to this file after every served order.
    pub fn with_session_file(self, path: PathBuf) -> Self {
        *self.session_file.lock().unwrap() = Some(path);
        self
    }

    /// Save from now on to this file instead (/clear starts a new session).
    pub fn set_session_file(&self, path: Option<PathBuf>) {
        *self.session_file.lock().unwrap() = path;
    }

    pub fn specs(&self, names: &[&str]) -> Vec<ToolSpec> {
        self.tools.specs(names)
    }

    /// The repository overview for the lead agents' prompts (about `max_chars` long), up to date.
    pub fn repo_overview(&self, max_chars: usize) -> String {
        self.repo_map.lock().unwrap().overview(max_chars)
    }

    /// Remember the shape of a process's model request; when it does not continue the previous one
    /// (a message is gone or was shortened), forget what read_file / grep / glob showed it: those
    /// outputs may no longer be in its context. Comparing totals would miss an old output elided in
    /// the same step that added a larger new one.
    fn note_request(&self, pid: Pid, req: &zilch_ipc::ChatRequest) {
        let now: Vec<usize> = req.messages.iter().map(|m| m.content.as_ref().map_or(0, String::len)).collect();
        let rewritten = match self.last_request.lock().unwrap().insert(pid, now.clone()) {
            Some(before) => before.len() > now.len() || before.iter().zip(&now).any(|(a, b)| a != b),
            None => false,
        };
        if rewritten {
            if let Some(s) = self.shown.lock().unwrap().get(&pid) {
                s.lock().unwrap().clear();
            }
        }
    }

    fn tool_ctx(&self, ctx: &DriverCtx) -> ToolCtx {
        let hashes = self.hashes.lock().unwrap().entry(ctx.pid).or_default().clone();
        let shown = self.shown.lock().unwrap().entry(ctx.pid).or_default().clone();
        ToolCtx {
            agent_id: ctx.pid.to_string(),
            cwd: self.cwd.clone(),
            policy: self.policy.clone(),
            cancel: ctx.cancel.clone(),
            locks: self.locks.clone(),
            read_hashes: hashes,
            shown,
            repo_map: Some(self.repo_map.clone()),
            progress: None,
            alive: Some(ctx.alive.clone()),
        }
    }
}

impl Drivers for DriverSet {
    fn classify(&self, name: &str, args: &Value) -> Access {
        self.tools.classify(&self.cwd, self.policy.sandbox, name, args)
    }

    fn run(&self, ctx: &DriverCtx, call: Syscall) -> SyscallResult {
        match call {
            Syscall::Complete(req) => {
                self.note_request(ctx.pid, &req);
                ctx.bus.publish(zilch_ipc::KernelEvent::RequestParts { pid: ctx.pid, parts: llm::request_parts(&req) });
                let Some(backend) = self.backends.get(&req.binding.provider) else {
                    return SyscallResult::Failed(format!("unknown provider '{}'", req.binding.provider));
                };
                // Session caps: refuse to send a request that would go over them.
                let key = req.binding.key();
                let estimate = (serde_json::to_string(&req.messages).map(|s| s.len()).unwrap_or(0) / 4) as u64;
                if let Some((limit, used)) = &self.token_cap {
                    let used = used.load(std::sync::atomic::Ordering::Relaxed);
                    if used + estimate > *limit {
                        return SyscallResult::Failed(format!(
                            "session token cap reached ({used} used + ~{estimate} for this request > {limit}); raise max_session_tokens to continue"
                        ));
                    }
                }
                if self.meter.would_exceed(&key, estimate) {
                    return SyscallResult::Failed(format!(
                        "session cost cap of ${:.4} would be exceeded (spent ${:.4}); raise max_session_cost to continue",
                        self.meter.limit_usd.unwrap_or(0.0),
                        self.meter.spent()
                    ));
                }
                let (pid, bus) = (ctx.pid, ctx.bus);
                match llm::complete(backend.as_ref(), &req, ctx.cancel, &*ctx.alive, |t, reasoning| {
                    bus.publish(KernelEvent::TextDelta { pid, text: t.to_string(), reasoning })
                }) {
                    Ok((message, usage, cut)) => {
                        self.meter.record(&key, &usage);
                        if let Some((_, used)) = &self.token_cap {
                            used.fetch_add(usage.prompt_tokens + usage.completion_tokens, std::sync::atomic::Ordering::Relaxed);
                        }
                        SyscallResult::Completion { message, usage, cut }
                    }
                    Err(e) => SyscallResult::Failed(format!("{e:#}")),
                }
            }
            Syscall::Tool { name, args, .. } => {
                let Some(tool) = self.tools.get(&name) else { return SyscallResult::Failed(format!("unknown tool '{name}'")) };
                let tctx = self.tool_ctx(ctx);
                match tool.call(args, &tctx) {
                    Ok(out) => SyscallResult::Output(out),
                    // Tool failures are for the model to read and react to.
                    Err(e) => SyscallResult::Output(format!("Error: {e:#}")),
                }
            }
            other => SyscallResult::Failed(format!("not a driver call: {}", other.summary())),
        }
    }

    /// Approved plans are kept beside the session file (`<session dir>/plans/<session>-<ticket>.json`),
    /// never in the project; without a session nothing is written.
    fn save_plan(&self, ticket: TicketId, tasks: &[PlanTask]) {
        let Some(session) = self.session_file.lock().unwrap().clone() else { return };
        let (Some(dir), Some(stem)) = (session.parent(), session.file_stem()) else { return };
        let dir = dir.join("plans");
        let _ = std::fs::create_dir_all(&dir);
        if let Ok(json) = serde_json::to_string_pretty(&serde_json::json!({ "tasks": tasks })) {
            let _ = std::fs::write(dir.join(format!("{}-{ticket}.json", stem.to_string_lossy())), json + "\n");
        }
    }

    fn release(&self, pid: Pid) {
        self.hashes.lock().unwrap().remove(&pid);
        self.shown.lock().unwrap().remove(&pid);
        self.last_request.lock().unwrap().remove(&pid);
    }

    fn save_session(&self, lane: zilch_ipc::Group, snapshot: &Value) {
        if let Some(path) = self.session_file.lock().unwrap().clone() {
            let field = if lane == zilch_ipc::Group::Spec { "spec" } else { "snapshot" };
            let _ = session::save_field(&path, &self.cwd, field, snapshot);
        }
    }
}

#[cfg(test)]
mod shown_tests {
    use super::*;
    use zilch_ipc::llm::{ChatRequest, LlmEvent, Message, ModelBinding};
    use zilch_ipc::EventBus;
    use zilch_kernel::CancelToken;

    #[test]
    fn a_repeated_grep_is_a_note_until_the_process_history_shrinks() {
        let dir = tempfile::tempdir().unwrap();
        let body: String = (0..30).map(|i| format!("fn item_{i}() {{}} // needle\n")).collect();
        std::fs::write(dir.path().join("a.rs"), body).unwrap();
        let llm: Arc<dyn Backend> = Arc::new(llm::fake::ScriptedLlm::new(|_| vec![LlmEvent::TextDelta("ok".into())]));
        let d = DriverSet::new(dir.path(), ToolPolicy { sandbox: false, ..Default::default() }, [("fake".to_string(), llm)].into());
        let (cancel, bus) = (CancelToken::new(), EventBus::new());
        let ctx = DriverCtx { pid: 7, ticket: 1, cancel: &cancel, bus: &bus, alive: Arc::new(|| {}) };
        let grep = || Syscall::Tool { call_id: "c".into(), name: "grep".into(), args: serde_json::json!({"pattern":"needle"}) };
        let ask = |n: usize| {
            let messages = (0..n).map(|i| Message::user(format!("turn {i}"))).collect();
            Syscall::Complete(ChatRequest {
                binding: ModelBinding { provider: "fake".into(), ..Default::default() },
                messages,
                tools: vec![],
                session: None,
            })
        };
        d.run(&ctx, ask(4));
        assert!(d.run(&ctx, grep()).text().contains("a.rs:1:"));
        assert!(d.run(&ctx, grep()).text().starts_with("[same result as your earlier identical grep"));
        d.run(&ctx, ask(6)); // history grew: the earlier output is still there
        assert!(d.run(&ctx, grep()).text().starts_with("[same result"));
        d.run(&ctx, ask(2)); // history shrank (compaction): send it again
        assert!(d.run(&ctx, grep()).text().contains("a.rs:1:"));
        // An old output elided while the history grew overall: also sent again.
        assert!(d.run(&ctx, grep()).text().starts_with("[same result"));
        let mut longer = ask(5);
        if let Syscall::Complete(r) = &mut longer {
            r.messages[1] = Message::user("x");
            r.messages[4] = Message::user("y".repeat(500));
        }
        d.run(&ctx, longer);
        assert!(d.run(&ctx, grep()).text().contains("a.rs:1:"));
    }
}
