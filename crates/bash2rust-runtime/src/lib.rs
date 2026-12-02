//! Runtime compatibility layer for generated `bash2rust` Rust programs.
//!
//! All process execution uses `std::process::Command` directly without invoking `sh -c`.

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::ffi::CString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, IsTerminal, Write};
#[cfg(unix)]
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
#[cfg(unix)]
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use thiserror::Error;

mod source_interp;

/// Embedded source of `bash2rust-runtime/src/lib.rs` for `--standalone` output.
pub const EMBEDDED_RUNTIME_SOURCE: &str = include_str!("lib.rs");

/// Embedded source of `bash2rust-runtime/src/source_interp.rs` for `--standalone` output.
pub const EMBEDDED_SOURCE_INTERP_SOURCE: &str = include_str!("source_interp.rs");

static SIGINT_PENDING: AtomicBool = AtomicBool::new(false);
static SIGTERM_PENDING: AtomicBool = AtomicBool::new(false);

#[cfg(unix)]
extern "C" fn handle_sigint(_: libc::c_int) {
    SIGINT_PENDING.store(true, Ordering::SeqCst);
}

#[cfg(unix)]
extern "C" fn handle_sigterm(_: libc::c_int) {
    SIGTERM_PENDING.store(true, Ordering::SeqCst);
}

#[cfg(unix)]
extern "C" fn bg_sigterm_forward(sig: libc::c_int) {
    // SAFETY: `signal`, `kill`, and `_exit` are async-signal-safe per POSIX.1-2008.
    // Sending to process group `0` (set via `setpgid(0, 0)` in `spawn_background`)
    // ensures child processes like `dd` or `openssl` do not outlive the killed job.
    unsafe {
        libc::signal(sig, libc::SIG_DFL);
        libc::kill(0, sig);
        libc::_exit(128 + sig);
    }
}

/// Callback type for invoking generated shell functions by name from the runtime.
pub type FnDispatcher =
    fn(&mut ShellState, &str, &[&str]) -> Result<Option<i32>, Box<dyn std::error::Error>>;

/// Snapshot of scalar, array, nameref, and integer-attribute variables for subshell isolation.
pub type VarsSnapshot = (
    HashMap<String, String>,
    HashMap<String, Vec<String>>,
    HashMap<String, String>,
    HashSet<String>,
);

#[derive(Debug, Clone)]
struct LocalSavedVar {
    var: Option<String>,
    array: Option<Vec<String>>,
    assoc: Option<Vec<(String, String)>>,
    is_int: bool,
    ifs: Option<Option<String>>,
}

/// Errors returned by `bash2rust-runtime` helpers.
#[derive(Debug, Error)]
pub enum RuntimeError {
    #[error("failed to execute `{program}`: {source}")]
    Io {
        program: String,
        #[source]
        source: std::io::Error,
    },

    #[error("command `{program}` exited with status {code:?}: {stderr}")]
    CommandFailed {
        program: String,
        code: Option<i32>,
        stderr: String,
    },

    #[error("output from `{program}` was not valid UTF-8: {source}")]
    InvalidUtf8 {
        program: String,
        #[source]
        source: std::string::FromUtf8Error,
    },

    #[error("cannot execute an empty pipeline")]
    EmptyPipeline,

    #[error("subshell exited with status {0}")]
    SubshellExit(i32),
}

/// Convenience result alias for runtime operations.
pub type RuntimeResult<T> = Result<T, RuntimeError>;

/// Captured output and exit status of a command or pipeline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandOutput {
    pub stdout: String,
    pub stderr: String,
    pub exit_code: i32,
    pub success: bool,
}

/// Runs a command directly and returns its [`ExitStatus`].
pub fn run_command(program: &str, args: &[&str]) -> RuntimeResult<ExitStatus> {
    Command::new(program)
        .args(args)
        .status()
        .map_err(|source| RuntimeError::Io {
            program: program.to_owned(),
            source,
        })
}

/// Runs a command with extra environment variables and returns its [`ExitStatus`].
pub fn run_command_env(
    program: &str,
    args: &[&str],
    env: &[(&str, &str)],
) -> RuntimeResult<ExitStatus> {
    let mut cmd = Command::new(program);
    cmd.args(args);
    for (k, v) in env {
        cmd.env(k, v);
    }
    cmd.status().map_err(|source| RuntimeError::Io {
        program: program.to_owned(),
        source,
    })
}

/// Runs a command and returns `true` if it exited with status 0.
pub fn exec_ok(program: &str, args: &[&str]) -> bool {
    match program {
        ":" | "true" => true,
        "false" => false,
        _ => run_command(program, args).is_ok_and(|s| s.success()),
    }
}

/// Returns an environment variable's value, or an empty string if unset (matching Bash `$VAR`).
pub fn get_env(name: &str) -> String {
    std::env::var(name).unwrap_or_default()
}

/// Opaque snapshot of active in-process stdin override state.
#[derive(Debug, Clone, Default)]
pub struct StdinState {
    buf: Option<Vec<u8>>,
    pipe: Option<std::sync::Arc<std::sync::Mutex<io::PipeReader>>>,
}

#[derive(Debug, Default)]
struct ProcSubstCleanup(Vec<std::path::PathBuf>);

impl Clone for ProcSubstCleanup {
    fn clone(&self) -> Self {
        Self::default()
    }
}

impl Drop for ProcSubstCleanup {
    fn drop(&mut self) {
        for path in self.0.drain(..) {
            let _ = fs::remove_file(path);
        }
    }
}

/// Tracks mutable shell execution state (`$?`, `set -euo pipefail`, `IFS`, global vars/arrays, capture stack) in generated binaries.
#[derive(Debug, Clone)]
pub struct ShellState {
    pub last_status: i32,
    pub errexit: bool,
    pub errexit_suppress: usize,
    pub subshell_depth: usize,
    pub nounset: bool,
    pub pipefail: bool,
    pub noglob: bool,
    pub shopt_checkwinsize: bool,
    pub shopt_extdebug: bool,
    pub ifs: Option<String>,
    pub vars: HashMap<String, String>,
    pub arrays: HashMap<String, Vec<String>>,
    pub assoc_arrays: HashMap<String, Vec<(String, String)>>,
    pub namerefs: HashMap<String, String>,
    pub int_vars: HashSet<String>,
    local_scopes: Vec<HashMap<String, LocalSavedVar>>,
    pub registered_functions: Vec<String>,
    pub source_stack: Vec<std::path::PathBuf>,
    pub sourced_functions: HashMap<String, Vec<String>>,
    pub stdout_capture_stack: Vec<Vec<u8>>,
    pub stderr_capture_stack: Vec<Vec<u8>>,
    pub stdin_override: Option<Vec<u8>>,
    stdin_pipe: Option<std::sync::Arc<std::sync::Mutex<io::PipeReader>>>,
    pub positional_args: Vec<String>,
    pub last_arg: String,
    pub func_stack: Vec<String>,
    pub argv_counts: Vec<usize>,
    pub fn_overrides: HashMap<String, String>,
    pub fn_dispatcher: Option<FnDispatcher>,
    pub exit_trap: Option<String>,
    pub int_trap: Option<String>,
    pub term_trap: Option<String>,
    pub err_trap: Option<String>,
    pub last_bg_pid: Option<u32>,
    bg_pids: HashSet<u32>,
    bg_statuses: HashMap<u32, i32>,
    proc_subst_files: ProcSubstCleanup,
    proc_subst_seq: u64,
    start_instant: Instant,
    seconds_offset: i64,
    random_state: Cell<u64>,
}

impl Default for ShellState {
    fn default() -> Self {
        let seed = (std::process::id() as u64)
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        let mut vars = HashMap::new();
        vars.insert("IFS".to_owned(), " \t\n".to_owned());
        let mut arrays = HashMap::new();
        let argv0 = std::env::args().next().unwrap_or_default();
        arrays.insert("BASH_SOURCE".to_owned(), vec![argv0.clone()]);
        vars.insert("BASH_SOURCE".to_owned(), argv0);
        let init_pwd = std::env::var("PWD")
            .ok()
            .filter(|p| {
                let cwd = std::env::current_dir().ok();
                cwd.is_some_and(|c| std::fs::canonicalize(p).ok() == std::fs::canonicalize(c).ok())
            })
            .or_else(|| {
                std::env::current_dir()
                    .ok()
                    .map(|p| p.to_string_lossy().into_owned())
            });
        if let Some(pwd) = init_pwd {
            unsafe {
                std::env::set_var("PWD", &pwd);
            }
            vars.insert("PWD".to_owned(), pwd);
        }
        if let Ok(oldpwd) = std::env::var("OLDPWD") {
            vars.insert("OLDPWD".to_owned(), oldpwd);
        }
        Self {
            last_status: 0,
            errexit: false,
            errexit_suppress: 0,
            subshell_depth: 0,
            nounset: false,
            pipefail: false,
            noglob: false,
            shopt_checkwinsize: false,
            shopt_extdebug: false,
            ifs: Some(" \t\n".to_owned()),
            vars,
            arrays,
            assoc_arrays: HashMap::new(),
            namerefs: HashMap::new(),
            int_vars: HashSet::new(),
            local_scopes: Vec::new(),
            registered_functions: Vec::new(),
            source_stack: Vec::new(),
            sourced_functions: HashMap::new(),
            stdout_capture_stack: Vec::new(),
            stderr_capture_stack: Vec::new(),
            stdin_override: None,
            stdin_pipe: None,
            positional_args: Vec::new(),
            last_arg: std::env::args().next().unwrap_or_default(),
            func_stack: Vec::new(),
            argv_counts: Vec::new(),
            fn_overrides: HashMap::new(),
            fn_dispatcher: None,
            exit_trap: None,
            int_trap: None,
            term_trap: None,
            err_trap: None,
            last_bg_pid: None,
            bg_pids: HashSet::new(),
            bg_statuses: HashMap::new(),
            proc_subst_files: ProcSubstCleanup::default(),
            proc_subst_seq: 0,
            start_instant: Instant::now(),
            seconds_offset: 0,
            random_state: Cell::new(seed),
        }
    }
}

impl ShellState {
    /// Registers the generated dynamic function dispatcher for trap callbacks.
    pub fn set_fn_dispatcher(&mut self, dispatcher: FnDispatcher) {
        self.fn_dispatcher = Some(dispatcher);
    }

    /// Overrides the active implementation name for a conditionally redefined Bash function.
    pub fn set_fn_override(&mut self, bash_name: &str, impl_name: &str) {
        self.fn_overrides
            .insert(bash_name.to_owned(), impl_name.to_owned());
    }

    /// Returns the active implementation name for a conditionally redefined Bash function, if any.
    pub fn get_fn_override(&self, bash_name: &str) -> Option<&str> {
        self.fn_overrides.get(bash_name).map(String::as_str)
    }

    /// Registers compiled Bash function names for `declare -F`.
    pub fn register_functions(&mut self, names: &[&str]) {
        for &n in names {
            if !self
                .registered_functions
                .iter()
                .any(|existing| existing == n)
            {
                self.registered_functions.push(n.to_owned());
            }
        }
    }

    /// Joins positional arguments with the first character of `IFS` (or space if unset).
    pub fn join_positional_args(&self, args: &[&str]) -> String {
        let sep = match self.ifs.as_deref() {
            None => " ".to_owned(),
            Some("") => String::new(),
            Some(ifs) => ifs
                .chars()
                .next()
                .map(|c| c.to_string())
                .unwrap_or_default(),
        };
        args.join(&sep)
    }

    /// Returns `true` if `name` was declared as an associative array (`declare -A`).
    pub fn is_assoc_array(&self, name: &str) -> bool {
        let target = self.resolve_nameref(name);
        self.assoc_arrays.contains_key(target)
    }

    /// Sets an associative array entry.
    pub fn set_assoc_elem(&mut self, name: &str, key: String, val: String) {
        let target = self.resolve_nameref(name).to_owned();
        let entries = self.assoc_arrays.entry(target).or_default();
        if let Some(existing) = entries.iter_mut().find(|(k, _)| k == &key) {
            existing.1 = val;
        } else {
            entries.push((key, val));
        }
    }

    /// Appends `suffix` to an associative array entry.
    pub fn append_assoc_elem(&mut self, name: &str, key: String, suffix: &str) {
        let target = self.resolve_nameref(name).to_owned();
        let entries = self.assoc_arrays.entry(target).or_default();
        if let Some(existing) = entries.iter_mut().find(|(k, _)| k == &key) {
            existing.1.push_str(suffix);
        } else {
            entries.push((key, suffix.to_owned()));
        }
    }

    /// Gets an associative array entry.
    pub fn get_assoc_elem(&self, name: &str, key: &str) -> &str {
        let target = self.resolve_nameref(name);
        self.assoc_arrays
            .get(target)
            .and_then(|entries| {
                entries
                    .iter()
                    .find(|(k, _)| k == key)
                    .map(|(_, v)| v.as_str())
            })
            .unwrap_or("")
    }

    /// Returns keys/indices of an associative or indexed array (`${!arr[@]}`).
    pub fn get_array_keys(&self, name: &str) -> Vec<String> {
        let target = self.resolve_nameref(name);
        if let Some(entries) = self.assoc_arrays.get(target) {
            return entries.iter().map(|(k, _)| k.clone()).collect();
        }
        let len = self.array_len(target);
        (0..len).map(|i| i.to_string()).collect()
    }

    /// Pushes a function name onto the `FUNCNAME` call stack (and `BASH_ARGV` if `extdebug`).
    pub fn push_func(&mut self, name: &str) {
        self.func_stack.push(name.to_owned());
        self.argv_counts.push(0);
        self.local_scopes.push(HashMap::new());
    }

    /// Pushes a function name and its arguments (for `shopt -s extdebug` `BASH_ARGV`).
    pub fn push_func_with_args(&mut self, name: &str, args: &[&str]) {
        self.func_stack.push(name.to_owned());
        self.local_scopes.push(HashMap::new());
        if self.shopt_extdebug {
            let count = args.len();
            self.argv_counts.push(count);
            let argv = self.arrays.entry("BASH_ARGV".to_owned()).or_default();
            let mut new_items: Vec<String> = args.iter().rev().map(|s| (*s).to_owned()).collect();
            new_items.append(argv);
            *argv = new_items;
        } else {
            self.argv_counts.push(0);
        }
    }

    /// Pops the current function name from the `FUNCNAME` call stack.
    pub fn pop_func(&mut self) {
        self.func_stack.pop();
        if let Some(count) = self.argv_counts.pop() {
            if self.shopt_extdebug && count > 0 {
                if let Some(argv) = self.arrays.get_mut("BASH_ARGV") {
                    let drain_n = count.min(argv.len());
                    argv.drain(0..drain_n);
                }
            }
        }
        if let Some(saved_frame) = self.local_scopes.pop() {
            for (name, saved) in saved_frame {
                match saved.var {
                    Some(v) => {
                        self.vars.insert(name.clone(), v);
                    }
                    None => {
                        self.vars.remove(&name);
                    }
                }
                match saved.array {
                    Some(a) => {
                        self.arrays.insert(name.clone(), a);
                    }
                    None => {
                        self.arrays.remove(&name);
                    }
                }
                match saved.assoc {
                    Some(m) => {
                        self.assoc_arrays.insert(name.clone(), m);
                    }
                    None => {
                        self.assoc_arrays.remove(&name);
                    }
                }
                if saved.is_int {
                    self.int_vars.insert(name);
                } else {
                    self.int_vars.remove(&name);
                }
                if let Some(prev_ifs) = saved.ifs {
                    self.ifs = prev_ifs;
                }
            }
        }
    }

    /// Evaluates `[[ text =~ pattern ]]` and updates `BASH_REMATCH`.
    pub fn test_regex_match(&mut self, text: &str, pattern: &str) -> bool {
        let normalized = normalize_posix_ere(pattern);
        match regex::Regex::new(&normalized) {
            Ok(re) => {
                if let Some(caps) = re.captures(text) {
                    let mut items = Vec::with_capacity(caps.len());
                    for i in 0..caps.len() {
                        items.push(
                            caps.get(i)
                                .map_or_else(String::new, |m| m.as_str().to_owned()),
                        );
                    }
                    self.arrays.insert("BASH_REMATCH".to_owned(), items);
                    true
                } else {
                    self.arrays.remove("BASH_REMATCH");
                    false
                }
            }
            Err(_) => {
                self.arrays.remove("BASH_REMATCH");
                false
            }
        }
    }

    /// Evaluates Bash `[[ text =~ "quoted_needle" ]]` literal substring match and updates `BASH_REMATCH`.
    pub fn test_str_contains(&mut self, text: &str, needle: &str) -> bool {
        if text.contains(needle) {
            self.arrays
                .insert("BASH_REMATCH".to_owned(), vec![needle.to_owned()]);
            true
        } else {
            self.arrays.remove("BASH_REMATCH");
            false
        }
    }

    /// Snapshot of scalar, array, nameref, and integer-attribute shell variables for subshell isolation.
    pub fn vars_snapshot(&self) -> VarsSnapshot {
        (
            self.vars.clone(),
            self.arrays.clone(),
            self.namerefs.clone(),
            self.int_vars.clone(),
        )
    }

    /// Restores scalar, array, nameref, and integer-attribute shell variables after a subshell finishes.
    pub fn restore_vars(&mut self, snap: VarsSnapshot) {
        self.vars = snap.0;
        self.arrays = snap.1;
        self.namerefs = snap.2;
        self.int_vars = snap.3;
    }

    /// Returns `true` if any namerefs (`declare -n` / `local -n`) are currently active.
    pub fn has_namerefs(&self) -> bool {
        !self.namerefs.is_empty()
    }

    /// Resolves a variable name through `namerefs`, bounded against cycles.
    pub fn resolve_nameref<'a>(&'a self, name: &'a str) -> &'a str {
        let mut cur = name;
        for _ in 0..32 {
            match self.namerefs.get(cur) {
                Some(next) if next != cur => cur = next.as_str(),
                _ => break,
            }
        }
        cur
    }

    /// Resolves an indirect variable expansion (`${!name}`).
    pub fn get_indirect(&self, name: &str) -> Option<String> {
        let target = self
            .get_var(name)
            .map(str::to_owned)
            .or_else(|| std::env::var(name).ok())?;
        if target.is_empty() {
            return None;
        }
        self.get_var(&target)
            .map(str::to_owned)
            .or_else(|| std::env::var(&target).ok())
            .or_else(|| self.resolve_special_var(&target, 1))
    }

    /// Resolves an indirect variable expansion (`${!name}`), honoring `set -u`.
    pub fn get_indirect_checked(&self, name: &str, source: &str, line: usize) -> String {
        let target = self.get_var_or_env_checked(name, source, line);
        if target.is_empty() {
            if self.nounset {
                eprintln!("{source}: line {line}: {name}: invalid indirect expansion");
                std::process::exit(1);
            }
            return String::new();
        }
        self.get_var_or_env_checked(&target, source, line)
    }

    /// Enters a subshell scope.
    pub fn enter_subshell(&mut self) {
        self.subshell_depth += 1;
    }

    /// Leaves a subshell scope.
    pub fn leave_subshell(&mut self) {
        self.subshell_depth = self.subshell_depth.saturating_sub(1);
    }

    /// Returns `true` if currently executing inside a subshell.
    pub fn in_subshell(&self) -> bool {
        self.subshell_depth > 0
    }

    /// Runs the registered `EXIT` trap at most once, if any.
    pub fn run_exit_trap(&mut self) {
        if let Some(handler) = self.exit_trap.take() {
            if let Some(dispatch) = self.fn_dispatcher {
                let fn_name = handler.split_whitespace().next().unwrap_or("");
                if !fn_name.is_empty() && handler.trim() == fn_name {
                    if let Ok(Some(_)) = dispatch(self, fn_name, &[]) {
                        return;
                    }
                }
            }
            let lines: Vec<String> = handler.lines().map(str::to_owned).collect();
            let _ = self.exec_sourced_lines(&lines);
        }
    }

    /// Checks whether `SIGINT` or `SIGTERM` was received and invokes the corresponding trap.
    pub fn check_signals(&mut self) {
        if SIGINT_PENDING.swap(false, Ordering::SeqCst) {
            if let (Some(handler), Some(dispatch)) = (self.int_trap.clone(), self.fn_dispatcher) {
                let fn_name = handler.split_whitespace().next().unwrap_or("");
                if !fn_name.is_empty() {
                    let _ = dispatch(self, fn_name, &[]);
                }
            }
        }
        if SIGTERM_PENDING.swap(false, Ordering::SeqCst) {
            if let (Some(handler), Some(dispatch)) = (self.term_trap.clone(), self.fn_dispatcher) {
                let fn_name = handler.split_whitespace().next().unwrap_or("");
                if !fn_name.is_empty() {
                    let _ = dispatch(self, fn_name, &[]);
                }
            }
        }
    }
    /// Updates and returns `last_status`.
    pub fn set_status(&mut self, code: i32) -> i32 {
        self.last_status = code;
        code
    }

    /// Updates an in-process pipeline exit status accumulator honoring `pipefail`.
    pub fn update_pipeline_rc(&self, pipe_rc: &mut i32) {
        if self.pipefail {
            if self.last_status != 0 {
                *pipe_rc = self.last_status;
            }
        } else {
            *pipe_rc = self.last_status;
        }
    }

    /// Returns `$?` formatted as a decimal string.
    pub fn status_string(&self) -> String {
        self.last_status.to_string()
    }

    /// Sets a global shell variable (evaluating arithmetically if it has the `-i` integer attribute).
    pub fn set_var(&mut self, name: &str, val: impl Into<String>) {
        let target = self.resolve_nameref(name).to_owned();
        let raw_val = val.into();
        let val = if self.int_vars.contains(&target) {
            self.eval_arith(&raw_val).to_string()
        } else {
            raw_val
        };
        if target == "SECONDS" {
            self.seconds_offset = val.trim().parse::<i64>().unwrap_or(0);
            self.start_instant = Instant::now();
            return;
        }
        if target == "RANDOM" {
            let seed = val.trim().parse::<u64>().unwrap_or(0);
            self.random_state.set(seed);
            return;
        }
        if target == "IFS" {
            self.ifs = Some(val.clone());
        }
        self.vars.insert(target, val);
    }

    /// Evaluates `val` arithmetically if `name` has the `-i` integer attribute, updates `__shell`, and returns the stored value.
    pub fn set_var_eval(&mut self, name: &str, val: String) -> String {
        self.set_var(name, val);
        self.get_var(name).unwrap_or("").to_owned()
    }

    /// Snapshots `name` in the active function's `local` scope frame, then sets it with `-i` evaluation.
    pub fn set_local_var_eval(&mut self, name: &str, val: String) -> String {
        self.snapshot_local_binding(name);
        self.set_var_eval(name, val)
    }

    /// Snapshots `name` in the active function's `local` scope frame, clears `-i`, then sets `name`.
    pub fn set_local_var(&mut self, name: &str, val: impl Into<String>) {
        self.snapshot_local_binding(name);
        self.int_vars.remove(name);
        self.set_var(name, val);
    }

    /// Snapshots `name` in the active function's `local` scope frame, then sets the array `name`.
    pub fn set_local_array(&mut self, name: &str, items: Vec<String>) {
        self.snapshot_local_binding(name);
        self.set_array(name, items);
    }

    /// Returns a cleanup mark for temporary `<(cmd)` process-substitution files.
    pub fn proc_subst_mark(&self) -> usize {
        self.proc_subst_files.0.len()
    }

    /// Writes `bytes` to a temporary file for a `<(cmd)` argument and tracks it for cleanup.
    pub fn create_proc_subst_file(&mut self, bytes: &[u8]) -> RuntimeResult<String> {
        let seq = self.proc_subst_seq;
        self.proc_subst_seq = self.proc_subst_seq.wrapping_add(1);
        let path = std::env::temp_dir().join(format!("b2r_ps_{}_{}", std::process::id(), seq));
        fs::write(&path, bytes).map_err(|source| RuntimeError::Io {
            program: path.to_string_lossy().into_owned(),
            source,
        })?;
        let path_str = path.to_string_lossy().into_owned();
        self.proc_subst_files.0.push(path);
        Ok(path_str)
    }

    /// Removes temporary `<(cmd)` files created since `mark`.
    pub fn cleanup_proc_subst(&mut self, mark: usize) {
        if mark < self.proc_subst_files.0.len() {
            for path in self.proc_subst_files.0.drain(mark..) {
                let _ = fs::remove_file(path);
            }
        }
    }

    /// Appends `suffix` (string or integer arithmetic if `name` has `-i`), updates `__shell`, and returns the stored value.
    pub fn append_var_eval(&mut self, name: &str, cur: &str, suffix: &str) -> String {
        let target = self.resolve_nameref(name).to_owned();
        let next = if self.int_vars.contains(&target) {
            let cur_i = self.eval_arith(cur);
            let rhs_i = self.eval_arith(suffix);
            cur_i.wrapping_add(rhs_i).to_string()
        } else {
            format!("{cur}{suffix}")
        };
        if target == "IFS" {
            self.ifs = Some(next.clone());
        }
        self.vars.insert(target, next.clone());
        next
    }

    /// Snapshots `name` in the active function's `local` scope frame, then appends with `-i` evaluation.
    pub fn append_local_var_eval(&mut self, name: &str, cur: &str, suffix: &str) -> String {
        self.snapshot_local_binding(name);
        self.append_var_eval(name, cur, suffix)
    }

    /// Gets a global shell variable if set.
    pub fn get_var(&self, name: &str) -> Option<&str> {
        let target = self.resolve_nameref(name);
        self.vars.get(target).map(String::as_str)
    }

    /// Resolves Bash built-in special variables (`EUID`, `UID`, `PPID`, `HOSTNAME`, `OSTYPE`, `RANDOM`, `SECONDS`, `LINENO`).
    pub fn resolve_special_var(&self, name: &str, line: usize) -> Option<String> {
        match name {
            "EUID" => {
                #[cfg(unix)]
                {
                    // SAFETY: `geteuid` is always safe to call.
                    Some(unsafe { libc::geteuid() }.to_string())
                }
                #[cfg(not(unix))]
                {
                    Some("1000".to_owned())
                }
            }
            "UID" => {
                #[cfg(unix)]
                {
                    // SAFETY: `getuid` is always safe to call.
                    Some(unsafe { libc::getuid() }.to_string())
                }
                #[cfg(not(unix))]
                {
                    Some("1000".to_owned())
                }
            }
            "PPID" => {
                #[cfg(unix)]
                {
                    Some(std::os::unix::process::parent_id().to_string())
                }
                #[cfg(not(unix))]
                {
                    Some("0".to_owned())
                }
            }
            "HOSTNAME" => {
                #[cfg(unix)]
                {
                    let mut buf = [0u8; 256];
                    // SAFETY: `buf` is valid writable memory of length `buf.len()`.
                    let rc = unsafe {
                        libc::gethostname(buf.as_mut_ptr().cast::<libc::c_char>(), buf.len())
                    };
                    if rc == 0 {
                        let nul = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
                        let host = String::from_utf8_lossy(&buf[..nul]).into_owned();
                        if !host.is_empty() {
                            return Some(host);
                        }
                    }
                    Some("localhost".to_owned())
                }
                #[cfg(not(unix))]
                {
                    Some("localhost".to_owned())
                }
            }
            "OSTYPE" => {
                if cfg!(target_os = "macos") {
                    Some("darwin".to_owned())
                } else if cfg!(target_os = "linux") {
                    Some("linux-gnu".to_owned())
                } else {
                    Some(std::env::consts::OS.to_owned())
                }
            }
            "RANDOM" => {
                let next = self
                    .random_state
                    .get()
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                self.random_state.set(next);
                Some(((next >> 16) % 32768).to_string())
            }
            "SECONDS" => {
                let elapsed = self.start_instant.elapsed().as_secs() as i64;
                Some((self.seconds_offset + elapsed).max(0).to_string())
            }
            "LINENO" => Some(line.to_string()),
            "_" => Some(self.last_arg.clone()),
            "$" => Some(std::process::id().to_string()),
            "!" => Some(self.last_bg_pid.map_or_else(String::new, |p| p.to_string())),
            "BASH" => Some("/bin/bash".to_owned()),
            "BASH_VERSION" => Some("5.3.20(1)-release".to_owned()),
            "HOSTTYPE" => Some(std::env::consts::ARCH.to_owned()),
            "FUNCNAME" => Some(self.func_stack.last().cloned().unwrap_or_default()),
            "#" => Some(self.positional_args.len().to_string()),
            "@" => Some(self.positional_args.join(" ")),
            "*" => {
                let refs: Vec<&str> = self.positional_args.iter().map(String::as_str).collect();
                Some(self.join_positional_args(&refs))
            }
            _ => {
                if let Ok(idx) = name.parse::<usize>() {
                    if idx >= 1 {
                        return Some(
                            self.positional_args
                                .get(idx - 1)
                                .cloned()
                                .unwrap_or_default(),
                        );
                    }
                }
                None
            }
        }
    }

    /// Reads a global shell variable or environment variable (or Bash special variable), enforcing `set -u` (`nounset`).
    pub fn get_var_or_env_checked(&self, name: &str, source: &str, line: usize) -> String {
        let target = self.resolve_nameref(name);
        if let Some(v) = self.vars.get(target) {
            return v.clone();
        }
        if let Some(arr) = self.arrays.get(target) {
            return arr.first().cloned().unwrap_or_default();
        }
        if matches!(
            target,
            "_" | "RANDOM"
                | "SECONDS"
                | "LINENO"
                | "BASH"
                | "BASH_VERSION"
                | "HOSTTYPE"
                | "FUNCNAME"
                | "$"
                | "!"
        ) {
            if let Some(v) = self.resolve_special_var(target, line) {
                return v;
            }
        }
        if let Ok(v) = std::env::var(target) {
            return v;
        }
        if let Some(v) = self.resolve_special_var(target, line) {
            return v;
        }
        self.get_env_checked(target, source, line)
    }

    /// Appends `suffix` to a global shell variable (or adds arithmetically if it has the `-i` attribute).
    pub fn append_var(&mut self, name: &str, suffix: &str) {
        let target = self.resolve_nameref(name).to_owned();
        if self.int_vars.contains(&target) {
            let cur_str = self.vars.get(&target).cloned().unwrap_or_default();
            let cur_i = self.eval_arith(&cur_str);
            let rhs_i = self.eval_arith(suffix);
            let next = cur_i.wrapping_add(rhs_i).to_string();
            if target == "IFS" {
                self.ifs = Some(next.clone());
            }
            self.vars.insert(target, next);
            return;
        }
        let entry = self.vars.entry(target.clone()).or_default();
        entry.push_str(suffix);
        if target == "IFS" {
            self.ifs = Some(entry.clone());
        }
    }

    /// Unsets a global shell variable/array (and clears `ifs` if `name == "IFS"`).
    pub fn unset_var(&mut self, name: &str) {
        let target = self.resolve_nameref(name).to_owned();
        if target == "IFS" {
            self.ifs = None;
        }
        self.vars.remove(&target);
        self.arrays.remove(&target);
        self.int_vars.remove(&target);
    }

    /// Sets a global shell array.
    pub fn set_array(&mut self, name: &str, items: Vec<String>) {
        let target = self.resolve_nameref(name).to_owned();
        self.arrays.insert(target, items);
    }

    /// Returns a slice of a global shell array (empty slice if unset).
    pub fn get_array(&self, name: &str) -> &[String] {
        let target = self.resolve_nameref(name);
        if target == "BASH_VERSINFO" {
            static VERSINFO: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
            return VERSINFO
                .get_or_init(|| {
                    vec![
                        "5".to_owned(),
                        "3".to_owned(),
                        "20".to_owned(),
                        "1".to_owned(),
                        "release".to_owned(),
                        format!("{}-{}", std::env::consts::ARCH, std::env::consts::OS),
                    ]
                })
                .as_slice();
        }
        self.arrays.get(target).map(Vec::as_slice).unwrap_or(&[])
    }

    /// Returns an element of a global shell array (or `""` if out of bounds).
    pub fn get_array_elem(&self, name: &str, idx: usize) -> &str {
        let target = self.resolve_nameref(name);
        if target == "FUNCNAME" {
            let len = self.func_stack.len();
            if idx < len {
                return self.func_stack[len - 1 - idx].as_str();
            }
            return "";
        }
        if target == "BASH_VERSINFO" {
            return self
                .get_array(target)
                .get(idx)
                .map(String::as_str)
                .unwrap_or("");
        }
        self.arrays
            .get(target)
            .and_then(|v| v.get(idx))
            .map(String::as_str)
            .unwrap_or("")
    }

    /// Sets an element of a global shell array, growing with empty strings if needed.
    pub fn set_array_elem(&mut self, name: &str, idx: usize, val: impl Into<String>) {
        let target = self.resolve_nameref(name).to_owned();
        let raw_val = val.into();
        let val = if self.int_vars.contains(&target) {
            self.eval_arith(&raw_val).to_string()
        } else {
            raw_val
        };
        let arr = self.arrays.entry(target).or_default();
        if idx >= arr.len() {
            arr.resize(idx + 1, String::new());
        }
        arr[idx] = val;
    }

    /// Appends `suffix` to an indexed array element `arr[idx]+="..."`.
    pub fn append_array_elem(&mut self, name: &str, idx: usize, suffix: &str) {
        let target = self.resolve_nameref(name).to_owned();
        if self.int_vars.contains(&target) {
            let cur = self
                .arrays
                .get(&target)
                .and_then(|arr| arr.get(idx))
                .cloned()
                .unwrap_or_default();
            let cur_i = self.eval_arith(&cur);
            let rhs_i = self.eval_arith(suffix);
            let arr = self.arrays.entry(target).or_default();
            if idx >= arr.len() {
                arr.resize(idx + 1, String::new());
            }
            arr[idx] = cur_i.wrapping_add(rhs_i).to_string();
        } else {
            let arr = self.arrays.entry(target).or_default();
            if idx >= arr.len() {
                arr.resize(idx + 1, String::new());
            }
            arr[idx].push_str(suffix);
        }
    }

    /// Appends items to a global shell array.
    pub fn append_array(&mut self, name: &str, items: Vec<String>) {
        let target = self.resolve_nameref(name).to_owned();
        self.arrays.entry(target).or_default().extend(items);
    }

    /// Returns the length of a global shell array.
    pub fn array_len(&self, name: &str) -> usize {
        let target = self.resolve_nameref(name);
        if target == "FUNCNAME" {
            return self.func_stack.len();
        }
        if target == "BASH_VERSINFO" {
            return 6;
        }
        if let Some(entries) = self.assoc_arrays.get(target) {
            return entries.len();
        }
        self.arrays.get(target).map_or(0, Vec::len)
    }

    /// Evaluates a Bash integer arithmetic expression (`$(( ... ))`, `(( ... ))`, `for (( ... ))`).
    pub fn eval_arith(&mut self, expr: &str) -> i64 {
        self.eval_arith_inner(expr, true, 0)
    }

    /// Evaluates a Bash integer arithmetic expression without expanding `$` parameter references.
    pub fn eval_arith_no_expand(&mut self, expr: &str) -> i64 {
        self.eval_arith_inner(expr, false, 0)
    }

    fn eval_arith_inner(&mut self, expr: &str, expand_dollar: bool, depth: usize) -> i64 {
        if depth > 32 {
            return 0;
        }
        let trimmed = expr.trim();
        if trimmed.is_empty() {
            return 0;
        }
        if expand_dollar && trimmed.contains('$') {
            let expanded = self.expand_arith_expr(trimmed, depth);
            let expanded_trimmed = expanded.trim();
            if expanded_trimmed.is_empty() {
                return 0;
            }
            let mut parser = ArithParser::new(expanded_trimmed, self, depth);
            return parser.parse_comma();
        }
        let mut parser = ArithParser::new(trimmed, self, depth);
        parser.parse_comma()
    }

    fn read_arith_var_str(&self, name: &str) -> String {
        if let Some(v) = self.resolve_special_var(name, 0) {
            return v;
        }
        let target = self.resolve_nameref(name);
        self.vars
            .get(target)
            .cloned()
            .or_else(|| std::env::var(target).ok())
            .unwrap_or_default()
    }

    fn expand_arith_expr(&mut self, expr: &str, depth: usize) -> String {
        let bytes = expr.as_bytes();
        let mut out = String::with_capacity(expr.len());
        let mut i = 0usize;
        while i < bytes.len() {
            if bytes[i] == b'$' && i + 1 < bytes.len() {
                if bytes[i + 1] == b'(' && i + 2 < bytes.len() && bytes[i + 2] == b'(' {
                    if let Some(end) = find_arith_double_paren_end(bytes, i + 3) {
                        let inner = &expr[i + 3..end];
                        let val = self.eval_arith_inner(inner, true, depth + 1);
                        out.push_str(&val.to_string());
                        i = end + 2;
                        continue;
                    }
                }
                if bytes[i + 1] == b'(' && !(i + 2 < bytes.len() && bytes[i + 2] == b'(') {
                    let mut pdepth = 1usize;
                    let mut j = i + 2;
                    let mut in_single = false;
                    let mut in_double = false;
                    while j < bytes.len() && pdepth > 0 {
                        let b = bytes[j];
                        if b == b'\\' && !in_single && j + 1 < bytes.len() {
                            j += 2;
                            continue;
                        }
                        if b == b'\'' && !in_double {
                            in_single = !in_single;
                        } else if b == b'"' && !in_single {
                            in_double = !in_double;
                        } else if !in_single && !in_double {
                            if b == b'(' {
                                pdepth += 1;
                            } else if b == b')' {
                                pdepth -= 1;
                                if pdepth == 0 {
                                    break;
                                }
                            }
                        }
                        j += 1;
                    }
                    if pdepth == 0 {
                        let inner = &expr[i + 2..j];
                        self.push_stdout_capture();
                        let _ = self.eval_bash_str(inner);
                        let captured = self.pop_stdout_capture();
                        out.push_str(captured.trim());
                        i = j + 1;
                        continue;
                    }
                }
                if bytes[i + 1] == b'{' {
                    if let Some(end) = find_arith_brace_end(bytes, i + 2) {
                        let inner = expr[i + 2..end].trim();
                        let expanded = {
                            let mut parser = ArithParser::new("", self, depth);
                            parser.eval_arith_param(inner)
                        };
                        out.push_str(&expanded);
                        i = end + 1;
                        continue;
                    }
                }
                if bytes[i + 1].is_ascii_digit()
                    || matches!(bytes[i + 1], b'@' | b'*' | b'#' | b'?')
                {
                    let name = (bytes[i + 1] as char).to_string();
                    out.push_str(&self.read_arith_var_str(&name));
                    i += 2;
                    continue;
                }
                if bytes[i + 1].is_ascii_alphabetic() || bytes[i + 1] == b'_' {
                    let mut j = i + 2;
                    while j < bytes.len() && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_')
                    {
                        j += 1;
                    }
                    let name = &expr[i + 1..j];
                    out.push_str(&self.read_arith_var_str(name));
                    i = j;
                    continue;
                }
            }
            let ch = expr[i..].chars().next().expect("valid char");
            out.push(ch);
            i += ch.len_utf8();
        }
        out
    }

    /// Pushes a new in-process stdout capture buffer onto the stack (for `$(func)` / pipelines).
    pub fn push_stdout_capture(&mut self) {
        self.stdout_capture_stack.push(Vec::new());
    }

    /// Pops the top stdout capture buffer and trims trailing `\n` / `\r\n` like POSIX `$(...)`.
    pub fn pop_stdout_capture(&mut self) -> String {
        let buf = self.stdout_capture_stack.pop().unwrap_or_default();
        String::from_utf8_lossy(&buf)
            .trim_end_matches('\n')
            .to_owned()
    }

    /// Pops the top stdout capture buffer as raw bytes (for in-process pipeline stages).
    pub fn pop_stdout_capture_raw(&mut self) -> Vec<u8> {
        self.stdout_capture_stack.pop().unwrap_or_default()
    }

    /// Sets the active stdin pipe from `data` for the current command/stage (POSIX pipe FD semantics).
    pub fn push_stdin_override(&mut self, data: Vec<u8>) {
        self.stdin_override = None;
        if let Ok((reader, mut writer)) = io::pipe() {
            if data.is_empty() {
                drop(writer);
            } else if data.len() <= 8192 {
                let _ = writer.write_all(&data);
                drop(writer);
            } else {
                std::thread::spawn(move || {
                    let _ = writer.write_all(&data);
                });
            }
            self.stdin_pipe = Some(std::sync::Arc::new(std::sync::Mutex::new(reader)));
        } else {
            self.stdin_pipe = None;
            self.stdin_override = Some(data);
        }
    }

    /// Takes and clears the active `stdin_override` buffer.
    pub fn take_stdin_override(&mut self) -> Option<Vec<u8>> {
        self.stdin_override.take()
    }

    /// Sets or clears the active `stdin_override` buffer (and clears any active stdin pipe when `None`).
    pub fn set_stdin_override(&mut self, data: Option<Vec<u8>>) {
        if data.is_none() {
            self.stdin_pipe = None;
        }
        self.stdin_override = data;
    }

    /// Snapshots buffer and pipe stdin state without clearing it.
    pub fn peek_stdin_state(&self) -> StdinState {
        StdinState {
            buf: self.stdin_override.clone(),
            pipe: self.stdin_pipe.clone(),
        }
    }

    /// Takes and clears both buffer and pipe stdin state.
    pub fn take_stdin_state(&mut self) -> StdinState {
        StdinState {
            buf: self.stdin_override.take(),
            pipe: self.stdin_pipe.take(),
        }
    }

    /// Restores buffer and pipe stdin state.
    pub fn set_stdin_state(&mut self, state: StdinState) {
        self.stdin_override = state.buf;
        self.stdin_pipe = state.pipe;
    }

    /// Clears any active stdin override or pipe state.
    pub fn clear_stdin_state(&mut self) {
        self.stdin_override = None;
        self.stdin_pipe = None;
    }

    fn clone_stdin_pipe(&self) -> RuntimeResult<Option<io::PipeReader>> {
        let Some(ref arc) = self.stdin_pipe else {
            return Ok(None);
        };
        let guard = arc.lock().map_err(|_| RuntimeError::Io {
            program: "stdin".to_owned(),
            source: io::Error::other("stdin pipe lock poisoned"),
        })?;
        let cloned = guard.try_clone().map_err(|source| RuntimeError::Io {
            program: "stdin".to_owned(),
            source,
        })?;
        Ok(Some(cloned))
    }

    /// Updates the active positional arguments (`$1`..`$N`, `$@`, `$#`).
    pub fn set_positional_args(&mut self, args: &[&str]) {
        self.positional_args = args.iter().map(|s| (*s).to_owned()).collect();
    }

    /// Reads any `fd == 0` input redirection into `stdin_override` for in-process function calls.
    pub fn push_stdin_from_redirects(
        &mut self,
        redirects: &[RedirectSpec<'_>],
    ) -> RuntimeResult<()> {
        for spec in redirects {
            if spec.fd == 0 {
                match spec.mode {
                    RedirectMode::Input(path) => {
                        let bytes = fs::read(path).map_err(|source| RuntimeError::Io {
                            program: path.to_owned(),
                            source,
                        })?;
                        self.push_stdin_override(bytes);
                    }
                    RedirectMode::InputBytes(bytes) => {
                        self.push_stdin_override(bytes.to_vec());
                    }
                    RedirectMode::DupInput { target_fd } if target_fd >= 3 => {
                        if let Ok(mut f) = dup_fd_to_file(target_fd) {
                            let mut bytes = Vec::new();
                            let _ = io::Read::read_to_end(&mut f, &mut bytes);
                            self.push_stdin_override(bytes);
                        }
                    }
                    _ => {}
                }
            }
        }
        Ok(())
    }

    /// Pushes a new in-process stderr capture buffer onto the stack.
    pub fn push_stderr_capture(&mut self) {
        self.stderr_capture_stack.push(Vec::new());
    }

    /// Pops the top stderr capture buffer as raw bytes.
    pub fn pop_stderr_capture_raw(&mut self) -> Vec<u8> {
        self.stderr_capture_stack.pop().unwrap_or_default()
    }

    /// Evaluates an in-memory Bash snippet with explicit stdio redirections.
    pub fn eval_bash_str_with_redirects(
        &mut self,
        src: &str,
        redirects: &[RedirectSpec<'_>],
    ) -> RuntimeResult<i32> {
        if redirects.is_empty() {
            return self.eval_bash_str(src);
        }
        let saved_stdin = self.peek_stdin_state();
        self.push_stdin_from_redirects(redirects)?;
        self.push_stdout_capture();
        self.push_stderr_capture();
        let res = self.eval_bash_str(src);
        let stdout_captured = self.pop_stdout_capture_raw();
        let stderr_captured = self.pop_stderr_capture_raw();
        self.set_stdin_state(saved_stdin);
        let rc = res?;
        self.apply_captured_stdio_redirects(&stdout_captured, &stderr_captured, redirects)?;
        Ok(rc)
    }

    /// Routes captured stdout from an in-process function call according to `redirects`.
    pub fn apply_captured_redirects(
        &mut self,
        captured: &[u8],
        redirects: &[RedirectSpec<'_>],
    ) -> RuntimeResult<()> {
        self.apply_captured_stdio_redirects(captured, &[], redirects)
    }

    /// Routes captured stdout and stderr from an in-process call according to `redirects`.
    pub fn apply_captured_stdio_redirects(
        &mut self,
        stdout_captured: &[u8],
        stderr_captured: &[u8],
        redirects: &[RedirectSpec<'_>],
    ) -> RuntimeResult<()> {
        #[derive(Clone, Copy)]
        enum Dest<'a> {
            Stdout,
            Stderr,
            File(&'a str),
            Fd(u32),
        }

        let mut fd1_dest = Dest::Stdout;
        let mut fd2_dest = Dest::Stderr;
        for spec in redirects {
            match (spec.fd, spec.mode) {
                (1, RedirectMode::OutputTruncate(path)) => {
                    if path != "/dev/null" {
                        let _ = open_output_truncate(path)?;
                    }
                    fd1_dest = Dest::File(path);
                }
                (1, RedirectMode::OutputAppend(path)) => {
                    fd1_dest = Dest::File(path);
                }
                (1, RedirectMode::DupStdoutToStderr)
                | (1, RedirectMode::DupOutput { target_fd: 2 }) => {
                    fd1_dest = fd2_dest;
                }
                (1, RedirectMode::DupOutput { target_fd }) if target_fd >= 3 => {
                    fd1_dest = Dest::Fd(target_fd);
                }
                (2, RedirectMode::OutputTruncate(path)) => {
                    if path != "/dev/null" {
                        let _ = open_output_truncate(path)?;
                    }
                    fd2_dest = Dest::File(path);
                }
                (2, RedirectMode::OutputAppend(path)) => {
                    fd2_dest = Dest::File(path);
                }
                (2, RedirectMode::DupOutput { target_fd: 1 }) => {
                    fd2_dest = fd1_dest;
                }
                (2, RedirectMode::DupOutput { target_fd }) if target_fd >= 3 => {
                    fd2_dest = Dest::Fd(target_fd);
                }
                _ => {}
            }
        }

        let route_one = |shell: &mut Self, bytes: &[u8], dest: Dest<'_>| -> RuntimeResult<()> {
            match dest {
                Dest::Stdout => shell.route_captured_stream_bytes(bytes, true, None),
                Dest::Stderr => shell.route_captured_stream_bytes(bytes, false, None),
                Dest::File(path) => shell.route_captured_stream_bytes(bytes, false, Some(path)),
                Dest::Fd(fd) => write_all_to_fd(fd, bytes),
            }
        };
        route_one(self, stdout_captured, fd1_dest)?;
        route_one(self, stderr_captured, fd2_dest)?;
        Ok(())
    }

    fn route_captured_stream_bytes(
        &mut self,
        bytes: &[u8],
        to_stdout: bool,
        file_path: Option<&str>,
    ) -> RuntimeResult<()> {
        if let Some(path) = file_path {
            if path == "/dev/null" || bytes.is_empty() {
                return Ok(());
            }
            let mut f = OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .map_err(|source| RuntimeError::Io {
                    program: path.to_owned(),
                    source,
                })?;
            f.write_all(bytes).map_err(|source| RuntimeError::Io {
                program: path.to_owned(),
                source,
            })?;
            return Ok(());
        }
        if to_stdout {
            if let Some(top) = self.stdout_capture_stack.last_mut() {
                top.extend_from_slice(bytes);
            } else if !bytes.is_empty() {
                let mut out = io::stdout().lock();
                let _ = out.write_all(bytes);
                let _ = out.flush();
            }
        } else if let Some(top) = self.stderr_capture_stack.last_mut() {
            top.extend_from_slice(bytes);
        } else if !bytes.is_empty() {
            let mut err = io::stderr().lock();
            let _ = err.write_all(bytes);
            let _ = err.flush();
        }
        Ok(())
    }

    /// Executes `program` with `args`, honoring active `stdout_capture_stack` and `stdin_override`.
    pub fn run_command(&mut self, program: &str, args: &[&str]) -> RuntimeResult<i32> {
        self.run_command_env(program, args, &[])
    }

    /// Executes `program` with `args` and `env`, honoring active `stdout_capture_stack` and `stdin_override`.
    pub fn run_command_env(
        &mut self,
        program: &str,
        args: &[&str],
        env: &[(&str, &str)],
    ) -> RuntimeResult<i32> {
        self.run_command_with_redirects(program, args, env, &[])
    }

    fn build_command(&self, program: &str) -> Command {
        if !program.contains('/') {
            if let Some(shell_path) = self.vars.get("PATH") {
                let resolved = find_in_path_with(program, Some(shell_path), false)
                    .unwrap_or_else(|| program.to_owned());
                let mut cmd = Command::new(resolved);
                cmd.env("PATH", shell_path);
                return cmd;
            }
        }
        Command::new(program)
    }

    /// Executes `program` with `args`, `env`, and `redirects`, honoring active `stdout_capture_stack` and `stdin_override`.
    pub fn run_command_with_redirects(
        &mut self,
        program: &str,
        args: &[&str],
        env: &[(&str, &str)],
        redirects: &[RedirectSpec<'_>],
    ) -> RuntimeResult<i32> {
        self.reap_finished_bg_jobs();
        let next_last_arg = args.last().copied().unwrap_or(program).to_owned();
        if let Some(rc) = self.try_run_builtin(program, args, env, redirects)? {
            self.last_arg = next_last_arg;
            return Ok(self.set_status(rc));
        }
        if redirects.is_empty() {
            if let Some(res) = self.call_sourced_fn(program, args) {
                let rc = res?;
                self.last_arg = next_last_arg;
                return Ok(self.set_status(rc));
            }
        }
        self.last_arg = next_last_arg;

        let has_fd0_redir = redirects.iter().any(|r| r.fd == 0);
        let mut stdin_data = if has_fd0_redir {
            None
        } else {
            self.stdin_override.take()
        };
        let pipe_stdin = if !has_fd0_redir && stdin_data.is_none() {
            self.clone_stdin_pipe()?
        } else {
            None
        };
        let capture_stdout = !self.stdout_capture_stack.is_empty();
        let capture_stderr = !self.stderr_capture_stack.is_empty();

        if stdin_data.is_none() && pipe_stdin.is_none() && !capture_stdout && !capture_stderr {
            let resolved_prog;
            let mut env_with_path: Vec<(&str, &str)> = Vec::new();
            let (prog_to_run, env_to_use) =
                if !program.contains('/') && self.vars.contains_key("PATH") {
                    let shell_path = self.vars.get("PATH").map(String::as_str).unwrap_or("");
                    resolved_prog = find_in_path_with(program, Some(shell_path), false)
                        .unwrap_or_else(|| program.to_owned());
                    env_with_path.extend_from_slice(env);
                    if !env.iter().any(|(k, _)| *k == "PATH") {
                        env_with_path.push(("PATH", shell_path));
                    }
                    (resolved_prog.as_str(), env_with_path.as_slice())
                } else {
                    (program, env)
                };
            let status = if redirects.is_empty() {
                run_command_env(prog_to_run, args, env_to_use)?
            } else {
                run_command_with_redirects(prog_to_run, args, env_to_use, redirects)?
            };
            let rc = Self::exit_code_from_status(&status);
            self.set_status(rc);
            self.check_signals();
            return Ok(self.last_status);
        }

        let mut cmd = self.build_command(program);
        cmd.args(args);
        for (k, v) in env {
            cmd.env(k, v);
        }

        let prepared = resolve_command_redirects(&mut cmd, program, redirects)?;
        if prepared.stdin_redirected {
            stdin_data = prepared.stdin_bytes.map(<[u8]>::to_vec);
        } else if stdin_data.is_some() {
            cmd.stdin(Stdio::piped());
        } else if let Some(reader) = pipe_stdin {
            cmd.stdin(Stdio::from(reader));
        }

        let mut route_stdout_to_stdout_cap = false;
        let mut route_stdout_to_stderr_cap = false;
        let mut route_stdout_to_parent_stderr = false;
        let mut route_stderr_to_stdout_cap = false;
        let mut route_stderr_to_stderr_cap = false;
        let mut route_stderr_to_parent_stdout = false;

        match prepared.fd1 {
            ResolvedStream::Opened(idx) => {
                let clone = prepared.files[idx]
                    .try_clone()
                    .map_err(|source| RuntimeError::Io {
                        program: program.to_owned(),
                        source,
                    })?;
                cmd.stdout(Stdio::from(clone));
            }
            ResolvedStream::ParentStdout => {
                if capture_stdout {
                    cmd.stdout(Stdio::piped());
                    route_stdout_to_stdout_cap = true;
                }
            }
            ResolvedStream::ParentStderr => {
                cmd.stdout(Stdio::piped());
                if capture_stderr {
                    route_stdout_to_stderr_cap = true;
                } else {
                    route_stdout_to_parent_stderr = true;
                }
            }
        }
        match prepared.fd2 {
            ResolvedStream::Opened(idx) => {
                let clone = prepared.files[idx]
                    .try_clone()
                    .map_err(|source| RuntimeError::Io {
                        program: program.to_owned(),
                        source,
                    })?;
                cmd.stderr(Stdio::from(clone));
            }
            ResolvedStream::ParentStderr => {
                if capture_stderr {
                    cmd.stderr(Stdio::piped());
                    route_stderr_to_stderr_cap = true;
                }
            }
            ResolvedStream::ParentStdout => {
                cmd.stderr(Stdio::piped());
                if capture_stdout {
                    route_stderr_to_stdout_cap = true;
                } else {
                    route_stderr_to_parent_stdout = true;
                }
            }
        }

        let mut child = cmd.spawn().map_err(|source| RuntimeError::Io {
            program: program.to_owned(),
            source,
        })?;

        let writer_handle = stdin_data.and_then(|data| {
            child.stdin.take().map(|mut child_stdin| {
                std::thread::spawn(move || {
                    let _ = child_stdin.write_all(&data);
                })
            })
        });

        let output = child
            .wait_with_output()
            .map_err(|source| RuntimeError::Io {
                program: program.to_owned(),
                source,
            })?;

        if let Some(h) = writer_handle {
            let _ = h.join();
        }
        if route_stdout_to_stdout_cap {
            if let Some(top) = self.stdout_capture_stack.last_mut() {
                top.extend_from_slice(&output.stdout);
            }
        } else if route_stdout_to_stderr_cap {
            if let Some(top) = self.stderr_capture_stack.last_mut() {
                top.extend_from_slice(&output.stdout);
            }
        } else if route_stdout_to_parent_stderr && !output.stdout.is_empty() {
            let _ = io::stderr().write_all(&output.stdout);
        }
        if route_stderr_to_stdout_cap {
            if let Some(top) = self.stdout_capture_stack.last_mut() {
                top.extend_from_slice(&output.stderr);
            }
        } else if route_stderr_to_stderr_cap {
            if let Some(top) = self.stderr_capture_stack.last_mut() {
                top.extend_from_slice(&output.stderr);
            }
        } else if route_stderr_to_parent_stdout && !output.stderr.is_empty() {
            let _ = io::stdout().write_all(&output.stderr);
        }
        let rc = Self::exit_code_from_status(&output.status);
        self.set_status(rc);
        self.check_signals();
        Ok(self.last_status)
    }

    /// Executes an external pipeline, honoring active `stdout_capture_stack` and `stdin_override`.
    pub fn run_pipeline_inherit_status(
        &mut self,
        stages: &[(&str, &[&str])],
        pipefail: bool,
    ) -> RuntimeResult<i32> {
        self.reap_finished_bg_jobs();
        let stdin_data = self.stdin_override.take();
        let has_pipe = self.stdin_pipe.is_some();
        let capture_stdout = !self.stdout_capture_stack.is_empty();

        let has_builtin = stages.iter().any(|(prog, _)| is_shell_builtin(prog));

        if stdin_data.is_none() && !has_pipe && !capture_stdout && !has_builtin {
            let rc = run_pipeline_inherit_status(stages, pipefail)?;
            return Ok(self.set_status(rc));
        }

        if stages.is_empty() {
            self.clear_stdin_state();
            return Ok(self.set_status(0));
        }

        if stages.len() == 1 {
            if let Some(rc) = self.try_run_builtin(stages[0].0, stages[0].1, &[], &[])? {
                self.clear_stdin_state();
                return Ok(self.set_status(rc));
            }
        }

        let mut cur_input = stdin_data;
        let mut final_rc = 0i32;
        for (idx, (prog, args)) in stages.iter().enumerate() {
            let is_last = idx + 1 == stages.len();
            if let Some(data) = cur_input.take() {
                self.push_stdin_override(data);
            }
            if !is_last || capture_stdout {
                self.push_stdout_capture();
            }
            let rc = self.run_command(prog, args)?;
            if pipefail {
                if rc != 0 {
                    final_rc = rc;
                }
            } else {
                final_rc = rc;
            }
            if !is_last {
                cur_input = Some(self.pop_stdout_capture_raw());
            } else if capture_stdout {
                let out = self.pop_stdout_capture_raw();
                if let Some(top) = self.stdout_capture_stack.last_mut() {
                    top.extend_from_slice(&out);
                }
            }
        }
        self.clear_stdin_state();
        Ok(self.set_status(final_rc))
    }

    /// Converts an [`ExitStatus`] to a Bash-compatible exit code (`128 + signal` on Unix signals).
    pub fn exit_code_from_status(status: &ExitStatus) -> i32 {
        if let Some(code) = status.code() {
            return code;
        }
        #[cfg(unix)]
        if let Some(sig) = status.signal() {
            return 128 + sig;
        }
        1
    }

    /// Exits immediately with `last_status` if `errexit` (`set -e`) is enabled and `last_status != 0`.
    pub fn check_errexit(&mut self) -> RuntimeResult<()> {
        self.check_signals();
        if self.errexit && self.errexit_suppress == 0 && self.last_status != 0 {
            let code = self.last_status;
            if self.subshell_depth > 0 {
                return Err(RuntimeError::SubshellExit(code));
            }
            self.run_exit_trap();
            std::process::exit(code);
        }
        Ok(())
    }

    /// Reads an environment variable, exiting with Bash's `unbound variable` error if `nounset` (`set -u`) is enabled.
    pub fn get_env_checked(&self, name: &str, source: &str, line: usize) -> String {
        if let Ok(v) = std::env::var(name) {
            return v;
        }
        if self.nounset {
            eprintln!("{source}: line {line}: {name}: unbound variable");
            std::process::exit(1);
        }
        String::new()
    }

    /// Applies `set` builtin flags (`-e`/`+e`, `-u`/`+u`, `-f`/`+f`, `-o pipefail`/`+o pipefail`, and `-- args...`).
    /// Returns `true` if positional parameters (`--`) were updated.
    pub fn apply_set_flags(&mut self, args: &[&str]) -> bool {
        let mut i = 0usize;
        while i < args.len() {
            let arg = args[i];
            if arg == "--" {
                self.positional_args = args[i + 1..].iter().map(|s| (*s).to_owned()).collect();
                return true;
            }
            if let Some(rest) = arg.strip_prefix('-').or_else(|| arg.strip_prefix('+')) {
                let enable = arg.starts_with('-');
                if rest.is_empty() {
                    i += 1;
                    continue;
                }
                for ch in rest.chars() {
                    match ch {
                        'e' => self.errexit = enable,
                        'u' => self.nounset = enable,
                        'f' => self.noglob = enable,
                        'o' if i + 1 < args.len() => {
                            i += 1;
                            match args[i] {
                                "errexit" => self.errexit = enable,
                                "nounset" => self.nounset = enable,
                                "pipefail" => self.pipefail = enable,
                                "noglob" => self.noglob = enable,
                                _ => {}
                            }
                        }
                        _ => {}
                    }
                }
            }
            i += 1;
        }
        false
    }

    fn emit_builtin_output(
        &mut self,
        text: &str,
        redirects: &[RedirectSpec<'_>],
    ) -> RuntimeResult<()> {
        self.emit_builtin_output_bytes(text.as_bytes(), redirects)
    }

    fn emit_builtin_output_bytes(
        &mut self,
        bytes: &[u8],
        redirects: &[RedirectSpec<'_>],
    ) -> RuntimeResult<()> {
        let mut fd1_mode: Option<RedirectMode<'_>> = None;
        for spec in redirects {
            if spec.fd == 1 {
                fd1_mode = Some(spec.mode);
            }
        }
        match fd1_mode {
            Some(RedirectMode::OutputTruncate(path)) => {
                fs::write(path, bytes).map_err(|source| RuntimeError::Io {
                    program: path.to_owned(),
                    source,
                })?;
            }
            Some(RedirectMode::OutputAppend(path)) => {
                let mut f = OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(path)
                    .map_err(|source| RuntimeError::Io {
                        program: path.to_owned(),
                        source,
                    })?;
                f.write_all(bytes).map_err(|source| RuntimeError::Io {
                    program: path.to_owned(),
                    source,
                })?;
            }
            Some(RedirectMode::DupStdoutToStderr | RedirectMode::DupOutput { target_fd: 2 }) => {
                if let Some(top) = self.stderr_capture_stack.last_mut() {
                    top.extend_from_slice(bytes);
                } else {
                    let mut stderr = io::stderr().lock();
                    let _ = stderr.write_all(bytes);
                    let _ = stderr.flush();
                }
            }
            Some(RedirectMode::DupOutput { target_fd }) if target_fd >= 3 => {
                write_all_to_fd(target_fd, bytes)?;
            }
            _ => {
                if let Some(top) = self.stdout_capture_stack.last_mut() {
                    top.extend_from_slice(bytes);
                } else if !bytes.is_empty() {
                    let mut stdout = io::stdout().lock();
                    let _ = stdout.write_all(bytes);
                    let _ = stdout.flush();
                }
            }
        }
        Ok(())
    }

    fn emit_builtin_stderr(&mut self, text: &str, redirects: &[RedirectSpec<'_>]) {
        let mut fd2_mode: Option<RedirectMode<'_>> = None;
        for spec in redirects {
            if spec.fd == 2 {
                fd2_mode = Some(spec.mode);
            }
        }
        match fd2_mode {
            Some(RedirectMode::OutputTruncate(path)) => {
                let _ = fs::write(path, text.as_bytes());
            }
            Some(RedirectMode::OutputAppend(path)) => {
                if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) {
                    let _ = f.write_all(text.as_bytes());
                }
            }
            Some(RedirectMode::DupOutput { target_fd: 1 }) => {
                // Route stderr to fd 1's destination (e.g. `&>/dev/null`).
                let mut fd1_mode: Option<RedirectMode<'_>> = None;
                for spec in redirects {
                    if spec.fd == 1 {
                        fd1_mode = Some(spec.mode);
                    }
                }
                match fd1_mode {
                    Some(RedirectMode::OutputTruncate(path)) => {
                        let _ = fs::write(path, text.as_bytes());
                    }
                    Some(RedirectMode::OutputAppend(path)) => {
                        if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) {
                            let _ = f.write_all(text.as_bytes());
                        }
                    }
                    _ => {
                        if let Some(top) = self.stdout_capture_stack.last_mut() {
                            top.extend_from_slice(text.as_bytes());
                        } else if !text.is_empty() {
                            print!("{text}");
                            let _ = io::stdout().flush();
                        }
                    }
                }
            }
            _ => {
                if let Some(top) = self.stderr_capture_stack.last_mut() {
                    top.extend_from_slice(text.as_bytes());
                } else if !text.is_empty() {
                    eprint!("{text}");
                    let _ = io::stderr().flush();
                }
            }
        }
    }

    fn try_run_builtin(
        &mut self,
        program: &str,
        args: &[&str],
        env: &[(&str, &str)],
        redirects: &[RedirectSpec<'_>],
    ) -> RuntimeResult<Option<i32>> {
        match program {
            ":" | "true" => {
                self.emit_builtin_output("", redirects)?;
                Ok(Some(0))
            }
            "false" => {
                self.emit_builtin_output("", redirects)?;
                Ok(Some(1))
            }
            "umask" => Ok(Some(self.builtin_umask(args, redirects)?)),
            "kill" => Ok(Some(self.builtin_kill(args, redirects)?)),
            "cd" => Ok(Some(self.builtin_cd(args, redirects)?)),
            "pwd" => {
                let cwd = std::env::current_dir().map_err(|source| RuntimeError::Io {
                    program: "pwd".to_owned(),
                    source,
                })?;
                self.emit_builtin_output(&format!("{}\n", cwd.display()), redirects)?;
                Ok(Some(0))
            }
            "command" => self.builtin_command(args, env, redirects),
            "builtin" => {
                if args.is_empty() {
                    return Ok(Some(0));
                }
                let inner = args[0];
                if let Some(rc) = self.try_run_builtin(inner, &args[1..], env, redirects)? {
                    Ok(Some(rc))
                } else {
                    self.emit_builtin_stderr(
                        &format!("bash: builtin: {inner}: not a shell builtin\n"),
                        redirects,
                    );
                    Ok(Some(1))
                }
            }
            "type" => Ok(Some(self.builtin_type(args, redirects)?)),
            "let" => Ok(Some(self.builtin_let(args))),
            "declare" | "typeset" | "export" | "readonly" | "local" => {
                let rc = self.builtin_declare(program, args, redirects)?;
                Ok(Some(rc))
            }
            "caller" => Ok(Some(1)),
            "exit" => {
                let code = args
                    .first()
                    .and_then(|s| s.parse::<i32>().ok())
                    .unwrap_or(self.last_status);
                if self.subshell_depth > 0 {
                    return Err(RuntimeError::SubshellExit(code));
                }
                self.run_exit_trap();
                std::process::exit(code);
            }
            "trap" => {
                if args.is_empty() {
                    return Ok(Some(0));
                }
                let handler = args[0];
                let clear = handler == "-";
                for &sig in &args[1..] {
                    match sig {
                        "EXIT" | "0" => {
                            self.exit_trap = if clear {
                                None
                            } else {
                                Some(handler.to_owned())
                            };
                        }
                        "INT" | "SIGINT" | "2" => {
                            self.int_trap = if clear {
                                None
                            } else {
                                Some(handler.to_owned())
                            };
                            #[cfg(unix)]
                            unsafe {
                                let func = if clear {
                                    libc::SIG_DFL
                                } else {
                                    handle_sigint as *const () as usize
                                };
                                libc::signal(libc::SIGINT, func);
                            }
                        }
                        "TERM" | "SIGTERM" | "15" => {
                            self.term_trap = if clear {
                                None
                            } else {
                                Some(handler.to_owned())
                            };
                            #[cfg(unix)]
                            unsafe {
                                let func = if clear {
                                    libc::SIG_DFL
                                } else {
                                    handle_sigterm as *const () as usize
                                };
                                libc::signal(libc::SIGTERM, func);
                            }
                        }
                        "ERR" => {
                            self.err_trap = if clear {
                                None
                            } else {
                                Some(handler.to_owned())
                            };
                        }
                        _ => {}
                    }
                }
                Ok(Some(0))
            }
            "read" => Ok(Some(self.builtin_read(args, redirects)?)),
            "mapfile" | "readarray" => Ok(Some(self.builtin_mapfile(args, redirects)?)),
            "printf" => Ok(Some(self.builtin_printf(args, redirects)?)),
            "shopt" => Ok(Some(self.builtin_shopt(args, redirects)?)),
            "echo" => Ok(Some(self.builtin_echo(args, redirects)?)),
            "unset" => {
                let mut unset_nameref = false;
                for &arg in args {
                    if arg == "-n" {
                        unset_nameref = true;
                        continue;
                    }
                    if !arg.starts_with('-') {
                        if unset_nameref {
                            self.namerefs.remove(arg);
                        } else {
                            self.unset_var(arg);
                        }
                    }
                }
                self.emit_builtin_output("", redirects)?;
                Ok(Some(0))
            }
            "eval" => {
                let src = args.join(" ");
                let rc = self.eval_bash_str_with_redirects(&src, redirects)?;
                Ok(Some(rc))
            }
            "source" | "." => {
                let Some(path) = args.first().copied() else {
                    self.emit_builtin_stderr(
                        "bash: source: filename argument required\n",
                        redirects,
                    );
                    return Ok(Some(2));
                };
                if redirects.is_empty() {
                    let rc = self.source_file(path, &args[1..])?;
                    return Ok(Some(rc));
                }
                self.push_stdout_capture();
                let res = self.source_file(path, &args[1..]);
                let captured = self.pop_stdout_capture_raw();
                let rc = res?;
                self.apply_captured_redirects(&captured, redirects)?;
                Ok(Some(rc))
            }
            "wait" => {
                let rc = self.builtin_wait(args, redirects)?;
                Ok(Some(rc))
            }
            "exec" => {
                let rc = self.builtin_exec(args, redirects)?;
                Ok(Some(rc))
            }
            "hash" | "ulimit" | "enable" | "jobs" | "times" | "dirs" | "shift" | "break"
            | "continue" | "pushd" | "popd" | "getopts" | "alias" | "unalias" | "bg" | "fg"
            | "disown" => {
                self.emit_builtin_output("", redirects)?;
                Ok(Some(0))
            }
            _ => Ok(None),
        }
    }

    fn reap_finished_bg_jobs(&mut self) {
        #[cfg(unix)]
        if !self.bg_pids.is_empty() {
            let tracked: Vec<u32> = self.bg_pids.iter().copied().collect();
            for pid in tracked {
                let mut st: libc::c_int = 0;
                // SAFETY: `waitpid` with `WNOHANG` on an owned background pid is safe.
                let rc = unsafe { libc::waitpid(pid as libc::pid_t, &mut st, libc::WNOHANG) };
                if rc > 0 {
                    self.bg_pids.remove(&pid);
                    self.bg_statuses.insert(pid, decode_wait_status(st));
                }
            }
        }
    }

    /// Executes `f` asynchronously in a child background process (`&`), recording `$!`.
    pub fn spawn_background<F>(&mut self, f: F) -> RuntimeResult<i32>
    where
        F: FnOnce(&mut ShellState) -> Result<(), Box<dyn std::error::Error>>,
    {
        #[cfg(unix)]
        {
            self.reap_finished_bg_jobs();

            let _ = io::stdout().flush();
            let _ = io::stderr().flush();
            // SAFETY: `fflush(NULL)` flushes open C stdio buffers before `fork()`.
            unsafe {
                libc::fflush(std::ptr::null_mut());
            }

            // SAFETY: `fork()` creates a child process inheriting the shell state snapshot.
            let pid = unsafe { libc::fork() };
            if pid < 0 {
                return Err(RuntimeError::Io {
                    program: "fork".to_owned(),
                    source: io::Error::last_os_error(),
                });
            }
            if pid == 0 {
                // Isolate the background child into its own process group so signals
                // terminate descendants (`dd`, `openssl`, pipelines) without orphans,
                // and clear inherited parent traps/handlers so SIGTERM never runs parent cleanup.
                // SAFETY: `setpgid` and `signal` in the forked child before running `f`.
                unsafe {
                    libc::setpgid(0, 0);
                    libc::signal(libc::SIGINT, libc::SIG_IGN);
                    libc::signal(libc::SIGQUIT, libc::SIG_IGN);
                    libc::signal(libc::SIGTERM, bg_sigterm_forward as *const () as usize);
                }
                SIGINT_PENDING.store(false, Ordering::SeqCst);
                SIGTERM_PENDING.store(false, Ordering::SeqCst);
                self.subshell_depth += 1;
                self.exit_trap = None;
                self.int_trap = None;
                self.term_trap = None;
                self.err_trap = None;
                self.last_bg_pid = None;
                self.bg_pids.clear();
                self.bg_statuses.clear();
                let rc = match f(self) {
                    Ok(()) => self.last_status,
                    Err(err) => {
                        let _ = writeln!(io::stderr(), "Error: {err}");
                        1
                    }
                };
                let _ = io::stdout().flush();
                let _ = io::stderr().flush();
                // SAFETY: `_exit` terminates the forked child without parent atexit handlers.
                unsafe { libc::_exit(rc) };
            }

            // SAFETY: Best-effort `setpgid` in parent to eliminate child race before `kill`.
            unsafe {
                libc::setpgid(pid, pid);
            }
            let pid_u32 = pid as u32;
            self.last_bg_pid = Some(pid_u32);
            self.bg_pids.insert(pid_u32);
            self.set_status(0);
            Ok(0)
        }
        #[cfg(not(unix))]
        {
            let rc = match f(self) {
                Ok(()) => self.last_status,
                Err(_) => 1,
            };
            self.set_status(rc);
            Ok(0)
        }
    }

    fn builtin_wait(
        &mut self,
        args: &[&str],
        redirects: &[RedirectSpec<'_>],
    ) -> RuntimeResult<i32> {
        let mut rc = 0i32;
        #[cfg(unix)]
        if args.is_empty() {
            let tracked: Vec<u32> = self.bg_pids.iter().copied().collect();
            for pid in tracked {
                let mut st: libc::c_int = 0;
                // SAFETY: `waitpid` waits on a background child created by `fork()`.
                let w = unsafe { libc::waitpid(pid as libc::pid_t, &mut st, 0) };
                if w > 0 {
                    self.bg_pids.remove(&pid);
                }
            }
            self.bg_statuses.clear();
        } else {
            for &arg in args {
                if arg == "-n" || arg == "-f" || arg == "--" {
                    continue;
                }
                let Ok(pid) = arg.parse::<u32>() else {
                    rc = 127;
                    continue;
                };
                if let Some(code) = self.bg_statuses.remove(&pid) {
                    self.bg_pids.remove(&pid);
                    rc = code;
                    continue;
                }
                let mut st: libc::c_int = 0;
                // SAFETY: `waitpid` on the specified pid returns its exit status or ECHILD.
                let w = unsafe { libc::waitpid(pid as libc::pid_t, &mut st, 0) };
                if w > 0 {
                    self.bg_pids.remove(&pid);
                    rc = decode_wait_status(st);
                } else {
                    self.bg_pids.remove(&pid);
                    rc = 127;
                }
            }
        }
        #[cfg(not(unix))]
        let _ = args;

        self.emit_builtin_output("", redirects)?;
        Ok(rc)
    }

    fn builtin_exec(
        &mut self,
        args: &[&str],
        redirects: &[RedirectSpec<'_>],
    ) -> RuntimeResult<i32> {
        if !args.is_empty() {
            self.emit_builtin_output("", redirects)?;
            return Ok(0);
        }
        #[cfg(unix)]
        for spec in redirects {
            match spec.mode {
                RedirectMode::CloseFd if spec.fd >= 3 => {
                    // SAFETY: Closing an explicit high file descriptor >= 3.
                    unsafe {
                        libc::close(spec.fd as libc::c_int);
                    }
                }
                RedirectMode::ReadWrite(path) | RedirectMode::Input(path) if spec.fd >= 3 => {
                    let res = if matches!(spec.mode, RedirectMode::ReadWrite(_)) {
                        open_redirect_read_write(path)
                    } else if let Some(net_res) = open_dev_net_file(path) {
                        net_res.map_err(|source| RuntimeError::Io {
                            program: path.to_owned(),
                            source,
                        })
                    } else {
                        File::open(path).map_err(|source| RuntimeError::Io {
                            program: path.to_owned(),
                            source,
                        })
                    };
                    match res {
                        Ok(file) => {
                            if let Err(e) = dup2_file_to_fd(&file, spec.fd) {
                                self.emit_builtin_stderr(
                                    &format!("bash: {path}: {e}\n"),
                                    redirects,
                                );
                                return Ok(1);
                            }
                        }
                        Err(e) => {
                            self.emit_builtin_stderr(&format!("bash: {path}: {e}\n"), redirects);
                            return Ok(1);
                        }
                    }
                }
                RedirectMode::OutputTruncate(path) if spec.fd >= 3 => {
                    match open_output_truncate(path) {
                        Ok(file) => {
                            if let Err(e) = dup2_file_to_fd(&file, spec.fd) {
                                self.emit_builtin_stderr(
                                    &format!("bash: {path}: {e}\n"),
                                    redirects,
                                );
                                return Ok(1);
                            }
                        }
                        Err(e) => {
                            self.emit_builtin_stderr(&format!("bash: {path}: {e}\n"), redirects);
                            return Ok(1);
                        }
                    }
                }
                RedirectMode::OutputAppend(path) if spec.fd >= 3 => {
                    match OpenOptions::new().create(true).append(true).open(path) {
                        Ok(file) => {
                            if let Err(e) = dup2_file_to_fd(&file, spec.fd) {
                                self.emit_builtin_stderr(
                                    &format!("bash: {path}: {e}\n"),
                                    redirects,
                                );
                                return Ok(1);
                            }
                        }
                        Err(e) => {
                            self.emit_builtin_stderr(&format!("bash: {path}: {e}\n"), redirects);
                            return Ok(1);
                        }
                    }
                }
                RedirectMode::DupOutput { target_fd } | RedirectMode::DupInput { target_fd }
                    if spec.fd >= 3 =>
                {
                    // SAFETY: Duplicating target_fd onto spec.fd >= 3.
                    let rc =
                        unsafe { libc::dup2(target_fd as libc::c_int, spec.fd as libc::c_int) };
                    if rc < 0 {
                        let e = io::Error::last_os_error();
                        self.emit_builtin_stderr(&format!("bash: {target_fd}: {e}\n"), redirects);
                        return Ok(1);
                    }
                }
                _ => {}
            }
        }
        #[cfg(not(unix))]
        let _ = redirects;
        self.emit_builtin_output("", redirects)?;
        Ok(0)
    }

    fn builtin_kill(
        &mut self,
        args: &[&str],
        redirects: &[RedirectSpec<'_>],
    ) -> RuntimeResult<i32> {
        #[cfg(unix)]
        let sig_table: &[(i32, &str)] = &[
            (libc::SIGHUP, "SIGHUP"),
            (libc::SIGINT, "SIGINT"),
            (libc::SIGQUIT, "SIGQUIT"),
            (libc::SIGILL, "SIGILL"),
            (libc::SIGTRAP, "SIGTRAP"),
            (libc::SIGABRT, "SIGABRT"),
            (libc::SIGFPE, "SIGFPE"),
            (libc::SIGKILL, "SIGKILL"),
            (libc::SIGBUS, "SIGBUS"),
            (libc::SIGSEGV, "SIGSEGV"),
            (libc::SIGSYS, "SIGSYS"),
            (libc::SIGPIPE, "SIGPIPE"),
            (libc::SIGALRM, "SIGALRM"),
            (libc::SIGTERM, "SIGTERM"),
            (libc::SIGURG, "SIGURG"),
            (libc::SIGSTOP, "SIGSTOP"),
            (libc::SIGTSTP, "SIGTSTP"),
            (libc::SIGCONT, "SIGCONT"),
            (libc::SIGCHLD, "SIGCHLD"),
            (libc::SIGTTIN, "SIGTTIN"),
            (libc::SIGTTOU, "SIGTTOU"),
            (libc::SIGIO, "SIGIO"),
            (libc::SIGXCPU, "SIGXCPU"),
            (libc::SIGXFSZ, "SIGXFSZ"),
            (libc::SIGVTALRM, "SIGVTALRM"),
            (libc::SIGPROF, "SIGPROF"),
            (libc::SIGWINCH, "SIGWINCH"),
            (libc::SIGUSR1, "SIGUSR1"),
            (libc::SIGUSR2, "SIGUSR2"),
        ];
        #[cfg(not(unix))]
        let sig_table: &[(i32, &str)] = &[
            (1, "SIGHUP"),
            (2, "SIGINT"),
            (9, "SIGKILL"),
            (15, "SIGTERM"),
        ];

        let resolve_sig = |spec: &str| -> Option<i32> {
            if let Ok(n) = spec.parse::<i32>() {
                return Some(n);
            }
            let upper = spec.to_ascii_uppercase();
            let with_sig = if upper.starts_with("SIG") {
                upper
            } else {
                format!("SIG{upper}")
            };
            sig_table
                .iter()
                .find(|(_, name)| *name == with_sig)
                .map(|(num, _)| *num)
        };

        if args.first().copied() == Some("-l") || args.first().copied() == Some("-L") {
            if args.len() == 1 {
                let mut out = String::new();
                for (i, (num, name)) in sig_table.iter().enumerate() {
                    if i > 0 && i % 5 == 0 {
                        out.push('\n');
                    } else if i > 0 {
                        out.push('\t');
                    }
                    out.push_str(&format!("{num:2}) {name}"));
                }
                out.push('\n');
                self.emit_builtin_output(&out, redirects)?;
                return Ok(0);
            }
            let mut out = String::new();
            for &spec in &args[1..] {
                if let Ok(mut num) = spec.parse::<i32>() {
                    if num > 128 {
                        num -= 128;
                    }
                    if let Some((_, name)) = sig_table.iter().find(|(n, _)| *n == num) {
                        out.push_str(name.strip_prefix("SIG").unwrap_or(name));
                        out.push('\n');
                    } else {
                        return Ok(1);
                    }
                } else if let Some(num) = resolve_sig(spec) {
                    out.push_str(&format!("{num}\n"));
                } else {
                    return Ok(1);
                }
            }
            self.emit_builtin_output(&out, redirects)?;
            return Ok(0);
        }

        #[cfg(unix)]
        let mut sig = libc::SIGTERM;
        #[cfg(not(unix))]
        let mut sig = 15i32;
        let mut idx = 0usize;
        if let Some(&first) = args.first() {
            if first == "-s" || first == "-n" {
                if let Some(&spec) = args.get(1) {
                    let Some(s) = resolve_sig(spec) else {
                        self.emit_builtin_stderr(
                            &format!("kill: {spec}: invalid signal specification\n"),
                            redirects,
                        );
                        return Ok(1);
                    };
                    sig = s;
                    idx = 2;
                } else {
                    return Ok(2);
                }
            } else if let Some(rest) = first.strip_prefix('-') {
                if first != "--" && !rest.is_empty() {
                    if let Some(s) = resolve_sig(rest) {
                        sig = s;
                        idx = 1;
                    }
                }
            }
        }
        if args.get(idx).copied() == Some("--") {
            idx += 1;
        }
        if idx >= args.len() {
            return Ok(2);
        }
        self.reap_finished_bg_jobs();
        let mut status = 0;
        for &pid_str in &args[idx..] {
            let Ok(pid) = pid_str.parse::<i32>() else {
                self.emit_builtin_stderr(
                    &format!("kill: {pid_str}: arguments must be process or job IDs\n"),
                    redirects,
                );
                status = 1;
                continue;
            };
            #[cfg(unix)]
            {
                let pid_u32 = u32::try_from(pid).ok();
                if pid_u32.is_some_and(|p| self.bg_statuses.contains_key(&p)) {
                    status = 1;
                    continue;
                }
                // SAFETY: Sending signal `sig` to process group (when tracked bg job and sig != 0) or `pid`.
                let rc = unsafe {
                    if sig != 0 && pid_u32.is_some_and(|p| self.bg_pids.contains(&p)) {
                        let pgrp_rc = libc::kill(-(pid as libc::pid_t), sig);
                        if pgrp_rc == 0 {
                            0
                        } else {
                            libc::kill(pid as libc::pid_t, sig)
                        }
                    } else {
                        libc::kill(pid as libc::pid_t, sig)
                    }
                };
                if rc != 0 {
                    status = 1;
                }
            }
            #[cfg(not(unix))]
            {
                let _ = (pid, sig);
                status = 1;
            }
        }
        Ok(status)
    }

    fn builtin_umask(
        &mut self,
        args: &[&str],
        redirects: &[RedirectSpec<'_>],
    ) -> RuntimeResult<i32> {
        let mut print_reusable = false;
        let mut symbolic = false;
        let mut mode_arg: Option<&str> = None;
        let mut end_of_opts = false;

        for &arg in args {
            if !end_of_opts && arg == "--" {
                end_of_opts = true;
                continue;
            }
            if !end_of_opts && arg.starts_with('-') && arg.len() > 1 {
                for ch in arg[1..].chars() {
                    match ch {
                        'p' => print_reusable = true,
                        'S' => symbolic = true,
                        _ => {
                            self.emit_builtin_stderr(
                                &format!("bash: umask: -{ch}: invalid option\n"),
                                redirects,
                            );
                            return Ok(2);
                        }
                    }
                }
            } else if mode_arg.is_none() {
                mode_arg = Some(arg);
            }
        }

        if let Some(spec) = mode_arg {
            if spec.chars().all(|c| c.is_ascii_digit()) && !spec.is_empty() {
                if !spec.chars().all(|c| ('0'..='7').contains(&c)) {
                    self.emit_builtin_stderr(
                        &format!("bash: umask: {spec}: octal number out of range\n"),
                        redirects,
                    );
                    return Ok(1);
                }
                match u32::from_str_radix(spec, 8) {
                    Ok(val) => {
                        set_current_umask(val & 0o777);
                        self.emit_builtin_output("", redirects)?;
                        return Ok(0);
                    }
                    Err(_) => {
                        self.emit_builtin_stderr(
                            &format!("bash: umask: {spec}: octal number out of range\n"),
                            redirects,
                        );
                        return Ok(1);
                    }
                }
            }
            let cur = current_umask();
            if let Some(new_mask) = apply_symbolic_umask(cur, spec) {
                set_current_umask(new_mask);
                self.emit_builtin_output("", redirects)?;
                return Ok(0);
            }
            self.emit_builtin_stderr(
                &format!("bash: umask: `{spec}': invalid symbolic mode\n"),
                redirects,
            );
            return Ok(1);
        }

        let mask = current_umask();
        let line = if symbolic {
            let sym = format_symbolic_umask(mask);
            if print_reusable {
                format!("umask -S {sym}\n")
            } else {
                format!("{sym}\n")
            }
        } else if print_reusable {
            format!("umask {mask:04o}\n")
        } else {
            format!("{mask:04o}\n")
        };
        self.emit_builtin_output(&line, redirects)?;
        Ok(0)
    }

    fn builtin_cd(&mut self, args: &[&str], redirects: &[RedirectSpec<'_>]) -> RuntimeResult<i32> {
        let mut target: Option<&str> = None;
        let mut end_of_opts = false;
        for &arg in args {
            if !end_of_opts && arg == "--" {
                end_of_opts = true;
                continue;
            }
            if !end_of_opts && (arg == "-L" || arg == "-P") {
                continue;
            }
            target = Some(arg);
            break;
        }
        let print_dest = target == Some("-");
        let dest = match target {
            None => std::env::var("HOME").unwrap_or_else(|_| "/".to_owned()),
            Some("-") => match std::env::var("OLDPWD") {
                Ok(p) if !p.is_empty() => p,
                _ => {
                    eprintln!("bash: cd: OLDPWD not set");
                    return Ok(1);
                }
            },
            Some(p) => p.to_owned(),
        };
        let old_pwd = std::env::current_dir()
            .map(|p| p.display().to_string())
            .unwrap_or_default();
        if let Err(err) = std::env::set_current_dir(&dest) {
            eprintln!("bash: cd: {dest}: {err}");
            return Ok(1);
        }
        let new_pwd = std::env::current_dir()
            .map(|p| p.display().to_string())
            .unwrap_or(dest);
        unsafe {
            std::env::set_var("OLDPWD", &old_pwd);
            std::env::set_var("PWD", &new_pwd);
        }
        self.vars.insert("OLDPWD".to_owned(), old_pwd);
        self.vars.insert("PWD".to_owned(), new_pwd.clone());
        if print_dest {
            self.emit_builtin_output(&format!("{new_pwd}\n"), redirects)?;
        } else {
            self.emit_builtin_output("", redirects)?;
        }
        Ok(0)
    }

    fn is_defined_function(&self, name: &str) -> bool {
        self.sourced_functions.contains_key(name)
            || self.registered_functions.iter().any(|f| f == name)
    }

    fn builtin_command(
        &mut self,
        args: &[&str],
        env: &[(&str, &str)],
        redirects: &[RedirectSpec<'_>],
    ) -> RuntimeResult<Option<i32>> {
        let mut mode_v = false;
        let mut mode_cap_v = false;
        let mut use_default_path = false;
        let mut idx = 0usize;
        while idx < args.len() {
            let arg = args[idx];
            if arg == "--" {
                idx += 1;
                break;
            }
            if !arg.starts_with('-') || arg.len() == 1 {
                break;
            }
            for ch in arg[1..].chars() {
                match ch {
                    'v' => {
                        mode_v = true;
                        mode_cap_v = false;
                    }
                    'V' => {
                        mode_cap_v = true;
                        mode_v = false;
                    }
                    'p' => use_default_path = true,
                    _ => {
                        self.emit_builtin_stderr(
                            &format!("bash: command: -{ch}: invalid option\n"),
                            redirects,
                        );
                        return Ok(Some(2));
                    }
                }
            }
            idx += 1;
        }
        let rest = &args[idx..];
        let shell_path = self.vars.get("PATH").cloned();
        if mode_v || mode_cap_v {
            let mut all_found = true;
            let mut out = String::new();
            for &name in rest {
                if !use_default_path && self.is_defined_function(name) {
                    if mode_cap_v {
                        out.push_str(&format!("{name} is a function\n"));
                    } else {
                        out.push_str(&format!("{name}\n"));
                    }
                } else if is_shell_builtin(name) {
                    if mode_cap_v {
                        out.push_str(&format!("{name} is a shell builtin\n"));
                    } else {
                        out.push_str(&format!("{name}\n"));
                    }
                } else if let Some(path) =
                    find_in_path_with(name, shell_path.as_deref(), use_default_path)
                {
                    if mode_cap_v {
                        out.push_str(&format!("{name} is {path}\n"));
                    } else {
                        out.push_str(&format!("{path}\n"));
                    }
                } else {
                    if mode_cap_v {
                        self.emit_builtin_stderr(
                            &format!("bash: command: {name}: not found\n"),
                            redirects,
                        );
                    }
                    all_found = false;
                }
            }
            self.emit_builtin_output(&out, redirects)?;
            return Ok(Some(if all_found { 0 } else { 1 }));
        }
        if rest.is_empty() {
            return Ok(Some(0));
        }
        let prog = rest[0];
        let prog_args = &rest[1..];
        if let Some(rc) = self.try_run_builtin(prog, prog_args, env, redirects)? {
            return Ok(Some(rc));
        }
        let status = if redirects.is_empty() {
            run_command_env(prog, prog_args, env)?
        } else {
            run_command_with_redirects(prog, prog_args, env, redirects)?
        };
        Ok(Some(Self::exit_code_from_status(&status)))
    }

    fn builtin_type(
        &mut self,
        args: &[&str],
        redirects: &[RedirectSpec<'_>],
    ) -> RuntimeResult<i32> {
        let mut type_only = false;
        let mut path_only = false;
        let mut force_path = false;
        let mut idx = 0usize;
        while idx < args.len() {
            let arg = args[idx];
            if arg == "--" {
                idx += 1;
                break;
            }
            if arg.starts_with('-') && arg.len() > 1 {
                for ch in arg[1..].chars() {
                    match ch {
                        't' => type_only = true,
                        'p' => path_only = true,
                        'P' => {
                            path_only = true;
                            force_path = true;
                        }
                        _ => {}
                    }
                }
                idx += 1;
            } else {
                break;
            }
        }
        let shell_path = self.vars.get("PATH").cloned();
        let mut all_found = true;
        let mut out = String::new();
        for &name in &args[idx..] {
            if !force_path && self.is_defined_function(name) {
                if path_only {
                    // `type -p <function>` prints nothing and exits 0 in Bash.
                } else if type_only {
                    out.push_str("function\n");
                } else {
                    out.push_str(&format!("{name} is a function\n"));
                }
            } else if !force_path && is_shell_builtin(name) {
                if path_only {
                    // `type -p <builtin>` prints nothing and exits 0 in Bash.
                } else if type_only {
                    out.push_str("builtin\n");
                } else {
                    out.push_str(&format!("{name} is a shell builtin\n"));
                }
            } else if let Some(path) = find_in_path_with(name, shell_path.as_deref(), false) {
                if path_only {
                    out.push_str(&format!("{path}\n"));
                } else if type_only {
                    out.push_str("file\n");
                } else {
                    out.push_str(&format!("{name} is {path}\n"));
                }
            } else {
                if !type_only && !path_only {
                    self.emit_builtin_stderr(
                        &format!("bash: type: {name}: not found\n"),
                        redirects,
                    );
                }
                all_found = false;
            }
        }
        self.emit_builtin_output(&out, redirects)?;
        Ok(if all_found { 0 } else { 1 })
    }

    fn builtin_let(&mut self, args: &[&str]) -> i32 {
        if args.is_empty() {
            return 1;
        }
        let mut last_val = 0i64;
        for &expr in args {
            let trimmed = expr.trim();
            if let Some((lhs, rhs)) = trimmed.split_once('=') {
                let lhs_trimmed = lhs.trim();
                let rhs_val = rhs.trim().parse::<i64>().unwrap_or(0);
                let new_val = if let Some(var) = lhs_trimmed.strip_suffix('+') {
                    let cur = self
                        .get_var(var.trim())
                        .and_then(|s| s.parse::<i64>().ok())
                        .unwrap_or(0);
                    cur + rhs_val
                } else if let Some(var) = lhs_trimmed.strip_suffix('-') {
                    let cur = self
                        .get_var(var.trim())
                        .and_then(|s| s.parse::<i64>().ok())
                        .unwrap_or(0);
                    cur - rhs_val
                } else {
                    rhs_val
                };
                let var_name = lhs_trimmed.trim_end_matches(['+', '-']).trim();
                self.set_var(var_name, new_val.to_string());
                last_val = new_val;
            } else {
                last_val = trimmed.parse::<i64>().unwrap_or(0);
            }
        }
        if last_val == 0 {
            1
        } else {
            0
        }
    }

    fn snapshot_local_binding(&mut self, name: &str) {
        if let Some(frame) = self.local_scopes.last_mut() {
            if !frame.contains_key(name) {
                frame.insert(
                    name.to_owned(),
                    LocalSavedVar {
                        var: self.vars.get(name).cloned(),
                        array: self.arrays.get(name).cloned(),
                        assoc: self.assoc_arrays.get(name).cloned(),
                        is_int: self.int_vars.contains(name),
                        ifs: if name == "IFS" {
                            Some(self.ifs.clone())
                        } else {
                            None
                        },
                    },
                );
            }
        }
    }

    fn builtin_declare(
        &mut self,
        cmd: &str,
        args: &[&str],
        redirects: &[RedirectSpec<'_>],
    ) -> RuntimeResult<i32> {
        let is_local_cmd = cmd == "local";
        let mut export_var = cmd == "export";
        let mut is_array = false;
        let mut is_assoc = false;
        let mut is_nameref = false;
        let mut is_int = false;
        let mut clear_int = false;
        let mut list_funcs = false;
        let mut names_only = Vec::new();
        for &arg in args {
            if (arg.starts_with('-') || arg.starts_with('+')) && arg.len() > 1 {
                if arg.contains('x') && arg.starts_with('-') {
                    export_var = true;
                }
                if arg.contains('a') && arg.starts_with('-') {
                    is_array = true;
                }
                if arg.contains('A') && arg.starts_with('-') {
                    is_assoc = true;
                }
                if arg.contains('F') && arg.starts_with('-') {
                    list_funcs = true;
                }
                if arg.contains('i') && arg.starts_with('-') {
                    is_int = true;
                    clear_int = false;
                }
                if arg.contains('i') && arg.starts_with('+') {
                    is_int = false;
                    clear_int = true;
                }
                if arg.contains('n') && arg.starts_with('-') {
                    is_nameref = true;
                }
                if arg.contains('n') && arg.starts_with('+') {
                    is_nameref = false;
                }
                continue;
            }
            if list_funcs {
                names_only.push(arg);
                continue;
            }
            if is_nameref {
                if let Some((ref_name, target)) = arg.split_once('=') {
                    if !target.is_empty() {
                        self.namerefs.insert(ref_name.to_owned(), target.to_owned());
                    }
                }
                continue;
            }
            if let Some((raw_name, val)) = arg.split_once('=') {
                let append = raw_name.ends_with('+');
                let name = raw_name.strip_suffix('+').unwrap_or(raw_name);
                if is_local_cmd {
                    self.snapshot_local_binding(name);
                    if !is_int && !append {
                        self.int_vars.remove(name);
                    }
                }
                if is_int {
                    self.int_vars.insert(name.to_owned());
                } else if clear_int {
                    self.int_vars.remove(name);
                }
                let trimmed = val.trim();
                if (is_array || trimmed.starts_with('('))
                    && trimmed.starts_with('(')
                    && trimmed.ends_with(')')
                {
                    let inner = trimmed[1..trimmed.len() - 1].trim();
                    let items: Vec<String> = if inner.is_empty() {
                        Vec::new()
                    } else {
                        split_words(inner, None)
                    };
                    if append {
                        self.append_array(name, items);
                    } else {
                        self.set_array(name, items);
                    }
                } else if append {
                    self.append_var(name, val);
                } else {
                    self.set_var(name, val);
                    if export_var {
                        let target = self.resolve_nameref(name).to_owned();
                        let stored = self.vars.get(&target).cloned().unwrap_or_default();
                        unsafe {
                            std::env::set_var(target, stored);
                        }
                    }
                }
            } else {
                if is_local_cmd {
                    self.snapshot_local_binding(arg);
                    self.vars.remove(arg);
                    self.arrays.remove(arg);
                    self.assoc_arrays.remove(arg);
                    self.int_vars.remove(arg);
                }
                if is_int {
                    self.int_vars.insert(arg.to_owned());
                } else if clear_int {
                    self.int_vars.remove(arg);
                }
                if is_assoc {
                    if !self.func_stack.is_empty() {
                        self.assoc_arrays.insert(arg.to_owned(), Vec::new());
                    } else {
                        self.assoc_arrays.entry(arg.to_owned()).or_default();
                    }
                } else if is_array {
                    self.arrays.entry(arg.to_owned()).or_default();
                } else if export_var {
                    if let Some(val) = self.vars.get(arg).cloned() {
                        unsafe {
                            std::env::set_var(arg, val);
                        }
                    }
                }
            }
        }
        if list_funcs {
            let mut all_fns: Vec<String> = self.registered_functions.clone();
            for k in self.sourced_functions.keys() {
                if !all_fns.contains(k) {
                    all_fns.push(k.clone());
                }
            }
            all_fns.sort();
            if names_only.is_empty() {
                let mut out = String::new();
                for f in &all_fns {
                    out.push_str("declare -f ");
                    out.push_str(f);
                    out.push('\n');
                }
                self.emit_builtin_output(&out, redirects)?;
                return Ok(0);
            }
            let mut out = String::new();
            let mut all_ok = true;
            for n in names_only {
                if all_fns.iter().any(|f| f == n) {
                    out.push_str(n);
                    out.push('\n');
                } else {
                    all_ok = false;
                }
            }
            self.emit_builtin_output(&out, redirects)?;
            return Ok(if all_ok { 0 } else { 1 });
        }
        self.emit_builtin_output("", redirects)?;
        Ok(0)
    }

    fn builtin_shopt(
        &mut self,
        args: &[&str],
        redirects: &[RedirectSpec<'_>],
    ) -> RuntimeResult<i32> {
        let mut set_opt = false;
        let mut unset_opt = false;
        let mut quiet = false;
        let mut opts = Vec::new();
        for &arg in args {
            if arg.starts_with('-') && arg.len() > 1 {
                for ch in arg[1..].chars() {
                    match ch {
                        's' => set_opt = true,
                        'u' => unset_opt = true,
                        'q' => quiet = true,
                        _ => {}
                    }
                }
            } else {
                opts.push(arg);
            }
        }
        let mut ok = true;
        for opt in opts {
            match opt {
                "checkwinsize" => {
                    if set_opt {
                        self.shopt_checkwinsize = true;
                        self.refresh_winsize();
                    } else if unset_opt {
                        self.shopt_checkwinsize = false;
                    } else if !quiet {
                        let state = if self.shopt_checkwinsize { "on" } else { "off" };
                        self.emit_builtin_output(&format!("checkwinsize\t{state}\n"), redirects)?;
                    } else if !self.shopt_checkwinsize {
                        ok = false;
                    }
                }
                "extdebug" => {
                    if set_opt {
                        self.shopt_extdebug = true;
                    } else if unset_opt {
                        self.shopt_extdebug = false;
                    } else if !quiet {
                        let state = if self.shopt_extdebug { "on" } else { "off" };
                        self.emit_builtin_output(&format!("extdebug\t{state}\n"), redirects)?;
                    } else if !self.shopt_extdebug {
                        ok = false;
                    }
                }
                _ => {
                    if !set_opt && !unset_opt {
                        ok = false;
                    }
                }
            }
        }
        Ok(if ok { 0 } else { 1 })
    }

    fn refresh_winsize(&mut self) {
        #[cfg(unix)]
        unsafe {
            let mut ws: libc::winsize = std::mem::zeroed();
            for fd in [libc::STDIN_FILENO, libc::STDOUT_FILENO, libc::STDERR_FILENO] {
                if libc::ioctl(fd, libc::TIOCGWINSZ, &mut ws) == 0 && ws.ws_row > 0 && ws.ws_col > 0
                {
                    self.set_var("LINES", ws.ws_row.to_string());
                    self.set_var("COLUMNS", ws.ws_col.to_string());
                    return;
                }
            }
        }
        if self.get_var("LINES").is_none() {
            if let Ok(v) = std::env::var("LINES") {
                self.set_var("LINES", v);
            }
        }
        if self.get_var("COLUMNS").is_none() {
            if let Ok(v) = std::env::var("COLUMNS") {
                self.set_var("COLUMNS", v);
            }
        }
    }

    fn builtin_mapfile(
        &mut self,
        args: &[&str],
        redirects: &[RedirectSpec<'_>],
    ) -> RuntimeResult<i32> {
        let mut strip_delim = false;
        let mut max_count: Option<usize> = None;
        let mut skip_count: usize = 0;
        let mut origin: Option<usize> = None;
        let mut delim: u8 = b'\n';
        let mut array_name = "MAPFILE";
        let mut idx = 0usize;
        let mut end_of_opts = false;

        while idx < args.len() {
            let arg = args[idx];
            if !end_of_opts && arg == "--" {
                end_of_opts = true;
                idx += 1;
                continue;
            }
            if !end_of_opts && arg.starts_with('-') && arg.len() > 1 {
                let chars: Vec<char> = arg[1..].chars().collect();
                let mut c_idx = 0usize;
                while c_idx < chars.len() {
                    match chars[c_idx] {
                        't' => strip_delim = true,
                        'n' if c_idx + 1 == chars.len() && idx + 1 < args.len() => {
                            idx += 1;
                            let n = args[idx].trim().parse::<usize>().unwrap_or(0);
                            max_count = if n == 0 { None } else { Some(n) };
                        }
                        's' if c_idx + 1 == chars.len() && idx + 1 < args.len() => {
                            idx += 1;
                            skip_count = args[idx].trim().parse::<usize>().unwrap_or(0);
                        }
                        'O' if c_idx + 1 == chars.len() && idx + 1 < args.len() => {
                            idx += 1;
                            origin = args[idx].trim().parse::<usize>().ok();
                        }
                        'd' if c_idx + 1 == chars.len() && idx + 1 < args.len() => {
                            idx += 1;
                            delim = args[idx].as_bytes().first().copied().unwrap_or(0);
                        }
                        'C' | 'c' | 'u' if c_idx + 1 == chars.len() && idx + 1 < args.len() => {
                            idx += 1;
                        }
                        _ => {}
                    }
                    c_idx += 1;
                }
            } else {
                array_name = arg;
            }
            idx += 1;
        }

        let mut input_bytes = None;
        for spec in redirects {
            if spec.fd == 0 {
                match spec.mode {
                    RedirectMode::Input(path) => {
                        input_bytes = Some(fs::read(path).map_err(|source| RuntimeError::Io {
                            program: "mapfile".to_owned(),
                            source,
                        })?);
                    }
                    RedirectMode::InputBytes(bytes) => {
                        input_bytes = Some(bytes.to_vec());
                    }
                    _ => {}
                }
            }
        }
        let raw = if let Some(b) = input_bytes {
            b
        } else if let Some(b) = self.stdin_override.take() {
            b
        } else if let Some(pipe_arc) = self.stdin_pipe.clone() {
            use std::io::Read;
            let mut guard = pipe_arc.lock().map_err(|_| RuntimeError::Io {
                program: "mapfile".to_owned(),
                source: io::Error::other("stdin pipe lock poisoned"),
            })?;
            let mut b = Vec::new();
            let _ = guard.read_to_end(&mut b);
            b
        } else {
            use std::io::Read;
            let mut b = Vec::new();
            let _ = io::stdin().read_to_end(&mut b);
            b
        };

        let mut lines = Vec::new();
        let mut start = 0usize;
        let mut skipped = 0usize;
        for (pos, &b) in raw.iter().enumerate() {
            if b == delim {
                let end = if strip_delim { pos } else { pos + 1 };
                if skipped < skip_count {
                    skipped += 1;
                } else {
                    lines.push(String::from_utf8_lossy(&raw[start..end]).into_owned());
                    if max_count.is_some_and(|m| lines.len() >= m) {
                        start = pos + 1;
                        break;
                    }
                }
                start = pos + 1;
            }
        }
        if start < raw.len() && max_count.is_none_or(|m| lines.len() < m) && skipped >= skip_count {
            lines.push(String::from_utf8_lossy(&raw[start..]).into_owned());
        }

        if let Some(orig) = origin {
            for (i, line) in lines.into_iter().enumerate() {
                self.set_array_elem(array_name, orig + i, line);
            }
        } else {
            self.set_array(array_name, lines);
        }
        Ok(0)
    }

    fn builtin_printf(
        &mut self,
        args: &[&str],
        redirects: &[RedirectSpec<'_>],
    ) -> RuntimeResult<i32> {
        let mut target_var: Option<&str> = None;
        let mut idx = 0usize;
        while idx < args.len() {
            if args[idx] == "-v" && idx + 1 < args.len() {
                target_var = Some(args[idx + 1]);
                idx += 2;
            } else if args[idx] == "--" {
                idx += 1;
                break;
            } else {
                break;
            }
        }
        if idx >= args.len() {
            return Ok(0);
        }
        let fmt = args[idx];
        let val_args = &args[idx + 1..];
        let mut out: Vec<u8> = Vec::new();
        let mut arg_i = 0usize;
        let start_epoch = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0)
            - (self.start_instant.elapsed().as_secs() as i64);

        loop {
            let prev_arg_i = arg_i;
            let formatted = format_bash_printf(fmt, val_args, &mut arg_i, start_epoch);
            out.extend_from_slice(&formatted);
            if arg_i >= val_args.len() || arg_i == prev_arg_i {
                break;
            }
        }

        if let Some(var_name) = target_var {
            self.set_var(var_name, String::from_utf8_lossy(&out).into_owned());
        } else {
            self.emit_builtin_output_bytes(&out, redirects)?;
        }
        Ok(0)
    }

    fn builtin_echo(
        &mut self,
        args: &[&str],
        redirects: &[RedirectSpec<'_>],
    ) -> RuntimeResult<i32> {
        let mut no_newline = false;
        let mut interpret_escapes = false;
        let mut idx = 0usize;
        while idx < args.len() {
            let arg = args[idx];
            if arg.starts_with('-')
                && arg.len() > 1
                && arg[1..].chars().all(|c| matches!(c, 'n' | 'e' | 'E'))
            {
                for ch in arg[1..].chars() {
                    match ch {
                        'n' => no_newline = true,
                        'e' => interpret_escapes = true,
                        'E' => interpret_escapes = false,
                        _ => {}
                    }
                }
                idx += 1;
            } else {
                break;
            }
        }
        let joined = args[idx..].join(" ");
        let mut out = if interpret_escapes {
            let (bytes, stop) = unescape_bash_bytes(&joined, true, true);
            if stop {
                no_newline = true;
            }
            bytes
        } else {
            joined.into_bytes()
        };
        if !no_newline {
            out.push(b'\n');
        }
        self.emit_builtin_output_bytes(&out, redirects)?;
        Ok(0)
    }

    fn builtin_read(
        &mut self,
        args: &[&str],
        redirects: &[RedirectSpec<'_>],
    ) -> RuntimeResult<i32> {
        let mut raw_mode = false;
        let mut silent = false;
        let mut prompt: Option<&str> = None;
        let mut nchars: Option<usize> = None;
        let mut timeout_secs: Option<f64> = None;
        let mut has_u_flag = false;
        let mut delim: u8 = b'\n';
        let mut array_var: Option<&str> = None;
        let mut var_names: Vec<&str> = Vec::new();
        let mut idx = 0usize;
        let mut end_of_opts = false;

        while idx < args.len() {
            let arg = args[idx];
            if !end_of_opts && arg == "--" {
                end_of_opts = true;
                idx += 1;
                continue;
            }
            if !end_of_opts && arg.starts_with('-') && arg.len() > 1 {
                let chars: Vec<char> = arg[1..].chars().collect();
                let mut c_idx = 0usize;
                while c_idx < chars.len() {
                    match chars[c_idx] {
                        'r' => raw_mode = true,
                        's' => silent = true,
                        'p' => {
                            if c_idx + 1 == chars.len() && idx + 1 < args.len() {
                                idx += 1;
                                prompt = Some(args[idx]);
                            }
                        }
                        'n' | 'N' => {
                            if c_idx + 1 == chars.len() && idx + 1 < args.len() {
                                idx += 1;
                                nchars = args[idx].parse::<usize>().ok();
                            }
                        }
                        'd' => {
                            if c_idx + 1 == chars.len() && idx + 1 < args.len() {
                                idx += 1;
                                delim = args[idx].as_bytes().first().copied().unwrap_or(0);
                            }
                        }
                        'a' => {
                            if c_idx + 1 == chars.len() && idx + 1 < args.len() {
                                idx += 1;
                                array_var = Some(args[idx]);
                            }
                        }
                        't' => {
                            if c_idx + 1 == chars.len() && idx + 1 < args.len() {
                                idx += 1;
                                timeout_secs = args[idx].trim().parse::<f64>().ok();
                            }
                        }
                        'u' => {
                            has_u_flag = true;
                            if c_idx + 1 == chars.len() && idx + 1 < args.len() {
                                idx += 1;
                            }
                        }
                        _ => {}
                    }
                    c_idx += 1;
                }
            } else {
                var_names.push(arg);
            }
            idx += 1;
        }

        if let Some(p) = prompt {
            self.emit_builtin_stderr(p, redirects);
        }

        let has_rw_proc_subst = redirects
            .iter()
            .any(|r| matches!(r.mode, RedirectMode::ReadWriteProcSubst));
        if has_rw_proc_subst || has_u_flag {
            if let Some(t) = timeout_secs {
                if t > 0.0 {
                    std::thread::sleep(std::time::Duration::from_secs_f64(t));
                }
                return Ok(142);
            }
            return Ok(1);
        }

        // Read from input redirect `< file` / `<<<` / `<<`, else `stdin_override`, else `io::stdin()`.
        let mut input_file_buf: Option<Vec<u8>> = None;
        for spec in redirects {
            if spec.fd == 0 {
                match spec.mode {
                    RedirectMode::Input(path) => {
                        input_file_buf = fs::read(path).ok();
                    }
                    RedirectMode::InputBytes(bytes) => {
                        input_file_buf = Some(bytes.to_vec());
                    }
                    _ => {}
                }
            }
        }

        let mut line_bytes = Vec::new();
        let got_eof: bool;

        if let Some(file_bytes) = input_file_buf {
            if file_bytes.is_empty() {
                got_eof = true;
            } else {
                let end = file_bytes
                    .iter()
                    .position(|&b| b == delim)
                    .unwrap_or(file_bytes.len());
                let take_len = nchars.map_or(end, |n| end.min(n));
                line_bytes.extend_from_slice(&file_bytes[..take_len]);
                got_eof = false;
            }
        } else if let Some(mut buf) = self.stdin_override.take() {
            if buf.is_empty() {
                got_eof = true;
            } else if let Some(n) = nchars {
                let take = n.min(buf.len());
                line_bytes.extend_from_slice(&buf[..take]);
                let rem = buf.split_off(take);
                self.stdin_override = Some(rem);
                got_eof = false;
            } else if let Some(pos) = buf.iter().position(|&b| b == delim) {
                line_bytes.extend_from_slice(&buf[..pos]);
                let rem = buf.split_off(pos + 1);
                self.stdin_override = Some(rem);
                got_eof = false;
            } else {
                line_bytes = buf;
                self.stdin_override = Some(Vec::new());
                got_eof = true;
            }
        } else if let Some(pipe_arc) = self.stdin_pipe.clone() {
            use std::io::Read;
            let mut guard = pipe_arc.lock().map_err(|_| RuntimeError::Io {
                program: "read".to_owned(),
                source: io::Error::other("stdin pipe lock poisoned"),
            })?;
            let mut byte = [0u8; 1];
            let hit_eof: bool;
            loop {
                if let Some(n) = nchars {
                    if line_bytes.len() >= n {
                        hit_eof = false;
                        break;
                    }
                }
                match guard.read(&mut byte) {
                    Ok(0) => {
                        hit_eof = true;
                        break;
                    }
                    Ok(_) => {
                        if nchars.is_none() && byte[0] == delim {
                            hit_eof = false;
                            break;
                        }
                        line_bytes.push(byte[0]);
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => {
                        hit_eof = true;
                        break;
                    }
                }
            }
            got_eof = hit_eof;
        } else {
            #[cfg(unix)]
            let saved_termios = {
                let mut orig: libc::termios = unsafe { std::mem::zeroed() };
                if unsafe { libc::isatty(libc::STDIN_FILENO) } == 1
                    && (delim != b'\n' || nchars.is_some() || silent)
                    && unsafe { libc::tcgetattr(libc::STDIN_FILENO, &mut orig) } == 0
                {
                    let mut raw = orig;
                    if delim != b'\n' || nchars.is_some() {
                        raw.c_lflag &= !(libc::ICANON);
                        raw.c_cc[libc::VMIN] = 1;
                        raw.c_cc[libc::VTIME] = 0;
                    }
                    if silent {
                        raw.c_lflag &= !(libc::ECHO);
                    }
                    unsafe {
                        libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &raw);
                    }
                    Some(orig)
                } else {
                    None
                }
            };

            let mut byte = [0u8; 1];
            let mut read_any = false;
            let mut hit_delim = false;
            let mut timed_out = false;
            let deadline = timeout_secs
                .map(|t| Instant::now() + std::time::Duration::from_secs_f64(t.max(0.0)));
            loop {
                if let Some(n) = nchars {
                    if line_bytes.len() >= n {
                        break;
                    }
                }
                #[cfg(unix)]
                if let Some(dl) = deadline {
                    let rem_ms = dl
                        .saturating_duration_since(Instant::now())
                        .as_millis()
                        .min(i32::MAX as u128) as i32;
                    let mut pfd = libc::pollfd {
                        fd: libc::STDIN_FILENO,
                        events: libc::POLLIN,
                        revents: 0,
                    };
                    let prc = unsafe { libc::poll(&mut pfd, 1, rem_ms) };
                    if prc <= 0 {
                        timed_out = true;
                        break;
                    }
                }
                #[cfg(unix)]
                let nread = unsafe {
                    libc::read(
                        libc::STDIN_FILENO,
                        byte.as_mut_ptr().cast::<libc::c_void>(),
                        1,
                    )
                };
                #[cfg(not(unix))]
                let nread = {
                    use std::io::Read;
                    match io::stdin().read(&mut byte) {
                        Ok(n) => n as isize,
                        Err(_) => -1,
                    }
                };
                if nread <= 0 {
                    break;
                }
                read_any = true;
                if nchars.is_none() && byte[0] == delim {
                    hit_delim = true;
                    break;
                }
                line_bytes.push(byte[0]);
            }
            #[cfg(unix)]
            if let Some(orig) = saved_termios {
                unsafe {
                    libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &orig);
                }
            }
            if timed_out {
                let line = String::from_utf8_lossy(&line_bytes)
                    .trim_end_matches('\r')
                    .to_owned();
                self.assign_read_vars(&line, raw_mode, array_var, &var_names);
                return Ok(142);
            }
            got_eof = !read_any || (!hit_delim && nchars.is_none() && line_bytes.is_empty());
            if read_any && !hit_delim && nchars.is_none() && !line_bytes.is_empty() {
                // Partial last line without trailing newline: Bash assigns vars and returns 1.
                let line = String::from_utf8_lossy(&line_bytes).into_owned();
                self.assign_read_vars(&line, raw_mode, array_var, &var_names);
                return Ok(1);
            }
        }

        let line = String::from_utf8_lossy(&line_bytes)
            .trim_end_matches('\r')
            .to_owned();
        self.assign_read_vars(&line, raw_mode, array_var, &var_names);
        Ok(if got_eof { 1 } else { 0 })
    }

    fn set_read_target(&mut self, target_name: &str, value: &str) {
        if let Some(rest) = target_name.strip_suffix(']') {
            if let Some((arr, idx_expr)) = rest.split_once('[') {
                if !arr.is_empty() {
                    if self.is_assoc_array(arr) {
                        self.set_assoc_elem(arr, idx_expr.to_owned(), value.to_owned());
                    } else {
                        let idx = self.eval_arith(idx_expr).max(0) as usize;
                        self.set_array_elem(arr, idx, value.to_owned());
                    }
                    return;
                }
            }
        }
        self.set_var(target_name, value);
    }

    fn assign_read_vars(
        &mut self,
        line: &str,
        raw_mode: bool,
        array_var: Option<&str>,
        var_names: &[&str],
    ) {
        let processed = if raw_mode {
            line.to_owned()
        } else {
            let mut out = String::with_capacity(line.len());
            let mut chars = line.chars().peekable();
            while let Some(c) = chars.next() {
                if c == '\\' {
                    if let Some(next) = chars.next() {
                        out.push(next);
                    }
                } else {
                    out.push(c);
                }
            }
            out
        };

        if let Some(arr) = array_var {
            let fields = split_words(&processed, self.ifs.as_deref());
            self.set_array(arr, fields);
            return;
        }

        if var_names.is_empty() {
            self.set_var("REPLY", processed);
            return;
        }

        if var_names.len() == 1 {
            let ifs = self.ifs.clone().unwrap_or_else(|| " \t\n".to_owned());
            let trimmed = processed.trim_matches(|c| ifs.contains(c));
            self.set_read_target(var_names[0], trimmed);
            return;
        }

        let ifs = self.ifs.clone().unwrap_or_else(|| " \t\n".to_owned());
        let mut rest = processed.trim_start_matches(|c| ifs.contains(c));
        for (i, &name) in var_names.iter().enumerate() {
            if i + 1 == var_names.len() {
                let tail = rest.trim_end_matches(|c| ifs.contains(c));
                self.set_read_target(name, tail);
            } else if let Some(pos) = rest.find(|c| ifs.contains(c)) {
                self.set_read_target(name, &rest[..pos]);
                rest = rest[pos..].trim_start_matches(|c| ifs.contains(c));
            } else {
                self.set_read_target(name, rest);
                rest = "";
            }
        }
    }
}

fn current_umask() -> u32 {
    #[cfg(unix)]
    // SAFETY: `umask` is always safe to call; we immediately restore the prior mask.
    unsafe {
        let m = libc::umask(0);
        libc::umask(m);
        #[allow(clippy::unnecessary_cast)]
        {
            (m as u32) & 0o777
        }
    }
    #[cfg(not(unix))]
    {
        0o022
    }
}

fn set_current_umask(mask: u32) {
    #[cfg(unix)]
    // SAFETY: `umask` is always safe to call with a valid `mode_t` mask.
    unsafe {
        libc::umask((mask & 0o777) as libc::mode_t);
    }
}

fn format_symbolic_umask(mask: u32) -> String {
    let perms = !mask & 0o777;
    let triad = |bits: u32| -> String {
        let mut s = String::new();
        if bits & 4 != 0 {
            s.push('r');
        }
        if bits & 2 != 0 {
            s.push('w');
        }
        if bits & 1 != 0 {
            s.push('x');
        }
        s
    };
    format!(
        "u={},g={},o={}",
        triad((perms >> 6) & 7),
        triad((perms >> 3) & 7),
        triad(perms & 7)
    )
}

fn apply_symbolic_umask(current_mask: u32, spec: &str) -> Option<u32> {
    let mut perms = !current_mask & 0o777;
    for clause in spec.split(',') {
        if clause.is_empty() {
            return None;
        }
        let bytes = clause.as_bytes();
        let mut idx = 0usize;
        let mut who_mask = 0u32;
        while idx < bytes.len() {
            match bytes[idx] {
                b'u' => who_mask |= 0o700,
                b'g' => who_mask |= 0o070,
                b'o' => who_mask |= 0o007,
                b'a' => who_mask |= 0o777,
                _ => break,
            }
            idx += 1;
        }
        if who_mask == 0 {
            who_mask = 0o777;
        }
        if idx >= bytes.len() {
            return None;
        }
        while idx < bytes.len() {
            let op = bytes[idx];
            if !matches!(op, b'=' | b'+' | b'-') {
                return None;
            }
            idx += 1;
            let mut rwx = 0u32;
            while idx < bytes.len() {
                match bytes[idx] {
                    b'r' => rwx |= 0o444,
                    b'w' => rwx |= 0o222,
                    b'x' => rwx |= 0o111,
                    b'=' | b'+' | b'-' => break,
                    _ => return None,
                }
                idx += 1;
            }
            let bits = rwx & who_mask;
            match op {
                b'=' => perms = (perms & !who_mask) | bits,
                b'+' => perms |= bits,
                b'-' => perms &= !bits,
                _ => unreachable!(),
            }
        }
    }
    Some(!perms & 0o777)
}

/// Returns `true` if `name` is a POSIX/Bash shell builtin recognized by `bash2rust-runtime`.
pub fn is_shell_builtin(name: &str) -> bool {
    matches!(
        name,
        ":" | "true"
            | "false"
            | "umask"
            | "cd"
            | "pwd"
            | "command"
            | "builtin"
            | "type"
            | "let"
            | "declare"
            | "typeset"
            | "export"
            | "readonly"
            | "local"
            | "shift"
            | "break"
            | "continue"
            | "return"
            | "exit"
            | "set"
            | "unset"
            | "echo"
            | "printf"
            | "read"
            | "test"
            | "["
            | "eval"
            | "exec"
            | "source"
            | "."
            | "trap"
            | "hash"
            | "ulimit"
            | "shopt"
            | "caller"
            | "enable"
            | "wait"
            | "jobs"
            | "times"
            | "dirs"
            | "mapfile"
            | "readarray"
            | "pushd"
            | "popd"
            | "getopts"
            | "alias"
            | "unalias"
            | "bg"
            | "fg"
            | "disown"
            | "kill"
    )
}

fn is_executable_file(path: &Path) -> bool {
    if !path.is_file() {
        return false;
    }
    #[cfg(unix)]
    if let Some(s) = path.to_str() {
        if let Ok(c_path) = CString::new(s) {
            // SAFETY: `c_path` is NUL-terminated.
            return unsafe { libc::access(c_path.as_ptr(), libc::X_OK) } == 0;
        }
    }
    true
}

fn find_in_path_with(
    name: &str,
    shell_path: Option<&str>,
    use_default_path: bool,
) -> Option<String> {
    const DEFAULT_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";
    if name.contains('/') {
        let p = Path::new(name);
        return if is_executable_file(p) {
            Some(name.to_owned())
        } else {
            None
        };
    }
    let env_path;
    let search_path = if use_default_path {
        DEFAULT_PATH
    } else if let Some(p) = shell_path.filter(|s| !s.is_empty()) {
        p
    } else {
        env_path = std::env::var("PATH").unwrap_or_default();
        if env_path.is_empty() {
            DEFAULT_PATH
        } else {
            &env_path
        }
    };
    for dir in std::env::split_paths(search_path) {
        let candidate = dir.join(name);
        if is_executable_file(&candidate) {
            return Some(candidate.display().to_string());
        }
    }
    None
}

/// Splits an unquoted expansion value according to POSIX 2.6.5 field-splitting rules.
///
/// - `ifs = None` uses the default `" \t\n"`.
/// - `ifs = Some("")` performs no splitting (empty input yields `vec![]`, non-empty yields `vec![value.to_owned()]`).
/// - IFS whitespace (`' '`, `'\t'`, `'\n'` present in `ifs`) trims leading/trailing runs and collapses consecutive delimiters.
/// - Non-whitespace IFS characters preserve empty fields between consecutive delimiters.
pub fn split_words(value: &str, ifs: Option<&str>) -> Vec<String> {
    let ifs = ifs.unwrap_or(" \t\n");
    if ifs.is_empty() {
        return if value.is_empty() {
            Vec::new()
        } else {
            vec![value.to_owned()]
        };
    }

    let is_ifs_ws = |c: char| matches!(c, ' ' | '\t' | '\n') && ifs.contains(c);
    let is_ifs_non_ws = |c: char| !matches!(c, ' ' | '\t' | '\n') && ifs.contains(c);

    let mut result = Vec::new();
    let mut rest = value.trim_start_matches(is_ifs_ws);

    while !rest.is_empty() {
        let end = rest
            .find(|c| is_ifs_ws(c) || is_ifs_non_ws(c))
            .unwrap_or(rest.len());
        result.push(rest[..end].to_owned());
        rest = &rest[end..];
        rest = rest.trim_start_matches(is_ifs_ws);
        if let Some(first) = rest.chars().next() {
            if is_ifs_non_ws(first) {
                rest = &rest[first.len_utf8()..];
                rest = rest.trim_start_matches(is_ifs_ws);
            }
        }
    }

    result
}

/// Expands a pathname glob pattern (`*`, `?`, `[...]`) following POSIX filename expansion rules.
///
/// - Preserves directory prefixes (e.g. `./*.txt` -> `./a1.txt`, `sub/*.txt` -> `sub/a.txt`).
/// - Hides dotfiles unless the filename pattern explicitly begins with `.`.
/// - Sorts matches lexicographically (`LC_ALL=C` / UTF-8 byte order).
/// - Returns `vec![pattern.to_owned()]` if no metacharacters are present or no files match.
pub fn expand_glob(pattern: &str) -> Vec<String> {
    let (dir_str, prefix, file_pat) = match pattern.rfind('/') {
        Some(pos) => {
            let dir = if pos == 0 { "/" } else { &pattern[..pos] };
            (dir, &pattern[..=pos], &pattern[pos + 1..])
        }
        None => (".", "", pattern),
    };

    if !file_pat.contains(['*', '?', '[']) {
        return vec![pattern.to_owned()];
    }

    let Ok(entries) = std::fs::read_dir(dir_str) else {
        return vec![pattern.to_owned()];
    };

    let mut matches = Vec::new();
    for entry in entries.flatten() {
        let name_os = entry.file_name();
        let Some(name) = name_os.to_str() else {
            continue;
        };
        if glob_match(file_pat, name) {
            matches.push(format!("{prefix}{name}"));
        }
    }

    if matches.is_empty() {
        return vec![pattern.to_owned()];
    }

    matches.sort();
    matches
}

/// Strips shortest/longest prefix or suffix matching glob `pat` from `val` (`#`, `##`, `%`, `%%`).
pub fn param_trim(val: &str, pat: &str, is_suffix: bool, longest: bool) -> String {
    if pat.is_empty() {
        return val.to_owned();
    }
    if let Some(lit) = if !pat.contains(['*', '?', '[', '\\']) {
        Some(pat.to_owned())
    } else {
        unescape_glob_literal(pat)
    } {
        return if is_suffix {
            val.strip_suffix(&lit).unwrap_or(val).to_owned()
        } else {
            val.strip_prefix(&lit).unwrap_or(val).to_owned()
        };
    }
    if let Some(rest) = pat.strip_prefix('*') {
        if let Some(lit) = unescape_glob_literal(rest) {
            return if !is_suffix {
                let pos = if longest {
                    val.rfind(&lit)
                } else {
                    val.find(&lit)
                };
                match pos {
                    Some(i) => val[i + lit.len()..].to_owned(),
                    None => val.to_owned(),
                }
            } else if val.ends_with(&lit) {
                if longest {
                    String::new()
                } else {
                    val[..val.len() - lit.len()].to_owned()
                }
            } else {
                val.to_owned()
            };
        }
    }
    if let Some(rest) = pat.strip_suffix('*') {
        if let Some(lit) = unescape_glob_literal(rest) {
            return if is_suffix {
                let pos = if longest {
                    val.find(&lit)
                } else {
                    val.rfind(&lit)
                };
                match pos {
                    Some(i) => val[..i].to_owned(),
                    None => val.to_owned(),
                }
            } else if val.starts_with(&lit) {
                if longest {
                    String::new()
                } else {
                    val[lit.len()..].to_owned()
                }
            } else {
                val.to_owned()
            };
        }
    }
    let mut boundaries: Vec<usize> = val.char_indices().map(|(i, _)| i).collect();
    boundaries.push(val.len());
    if !is_suffix {
        if longest {
            for &b in boundaries.iter().rev() {
                if pattern_match(pat, &val[..b]) {
                    return val[b..].to_owned();
                }
            }
        } else {
            for &b in &boundaries {
                if pattern_match(pat, &val[..b]) {
                    return val[b..].to_owned();
                }
            }
        }
    } else if longest {
        for &b in &boundaries {
            if pattern_match(pat, &val[b..]) {
                return val[..b].to_owned();
            }
        }
    } else {
        for &b in boundaries.iter().rev() {
            if pattern_match(pat, &val[b..]) {
                return val[..b].to_owned();
            }
        }
    }
    val.to_owned()
}

fn unescape_glob_literal(pat: &str) -> Option<String> {
    let mut out = String::with_capacity(pat.len());
    let mut chars = pat.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            if let Some(next) = chars.next() {
                out.push(next);
            } else {
                out.push('\\');
            }
        } else if matches!(ch, '*' | '?' | '[') {
            return None;
        } else {
            out.push(ch);
        }
    }
    Some(out)
}

fn parse_glob_bracket_to_regex(pat: &str, start: usize) -> Option<(String, usize)> {
    let bytes = pat.as_bytes();
    let mut j = start + 1;
    if j >= bytes.len() {
        return None;
    }
    let mut out = String::from("[");
    if bytes[j] == b'!' || bytes[j] == b'^' {
        out.push('^');
        j += 1;
    }
    if j < bytes.len() && bytes[j] == b']' {
        out.push_str("\\]");
        j += 1;
    }
    while j < bytes.len() {
        if bytes[j] == b']' {
            out.push(']');
            return Some((out, j + 1));
        }
        if bytes[j] == b'[' && j + 1 < bytes.len() && bytes[j + 1] == b':' {
            if let Some(rel_end) = pat[j + 2..].find(":]") {
                let class_end = j + 2 + rel_end + 2;
                out.push_str(&pat[j..class_end]);
                j = class_end;
                continue;
            }
        }
        if bytes[j] == b'\\' && j + 1 < bytes.len() {
            let next = pat[j + 1..].chars().next()?;
            out.push('\\');
            out.push(next);
            j += 1 + next.len_utf8();
            continue;
        }
        let ch = pat[j..].chars().next()?;
        if matches!(ch, '[' | '&' | '|' | '~') {
            out.push('\\');
        }
        out.push(ch);
        j += ch.len_utf8();
    }
    None
}

fn glob_to_regex(pat: &str, anchor: &str) -> Option<regex::Regex> {
    let mut re = String::with_capacity(pat.len() * 2 + 12);
    re.push_str("(?s)");
    if anchor == "prefix" {
        re.push_str("^(?:");
    } else {
        re.push_str("(?:");
    }
    let bytes = pat.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let ch = pat[i..].chars().next()?;
        match ch {
            '*' => {
                re.push_str(".*");
                i += 1;
            }
            '?' => {
                re.push('.');
                i += 1;
            }
            '\\' => {
                i += 1;
                if i < bytes.len() {
                    let next = pat[i..].chars().next()?;
                    re.push_str(&regex::escape(&next.to_string()));
                    i += next.len_utf8();
                } else {
                    re.push_str("\\\\");
                }
            }
            '[' => {
                if let Some((class_re, next_i)) = parse_glob_bracket_to_regex(pat, i) {
                    re.push_str(&class_re);
                    i = next_i;
                } else {
                    re.push_str("\\[");
                    i += 1;
                }
            }
            _ => {
                re.push_str(&regex::escape(&ch.to_string()));
                i += ch.len_utf8();
            }
        }
    }
    if anchor == "suffix" {
        re.push_str(")$");
    } else {
        re.push(')');
    }
    regex::Regex::new(&re).ok()
}

/// Replaces pattern matches with optional prefix (`#`) or suffix (`%`) anchor.
pub fn param_replace_anchored(
    val: &str,
    pat: &str,
    repl: &str,
    replace_all: bool,
    anchor: &str,
) -> String {
    if pat.is_empty() {
        return val.to_owned();
    }
    let lit_owned;
    let lit = if !pat.contains(['*', '?', '[', '\\']) {
        Some(pat)
    } else {
        lit_owned = unescape_glob_literal(pat);
        lit_owned.as_deref()
    };
    if let Some(lit) = lit {
        return match anchor {
            "prefix" => val
                .strip_prefix(lit)
                .map_or_else(|| val.to_owned(), |rest| format!("{repl}{rest}")),
            "suffix" => val
                .strip_suffix(lit)
                .map_or_else(|| val.to_owned(), |rest| format!("{rest}{repl}")),
            _ => {
                if replace_all {
                    val.replace(lit, repl)
                } else {
                    val.replacen(lit, repl, 1)
                }
            }
        };
    }
    if let Some(re) = glob_to_regex(pat, anchor) {
        return match anchor {
            "prefix" => re
                .find(val)
                .map_or_else(|| val.to_owned(), |m| format!("{repl}{}", &val[m.end()..])),
            "suffix" => re.find(val).map_or_else(
                || val.to_owned(),
                |m| format!("{}{repl}", &val[..m.start()]),
            ),
            _ if !replace_all => re.find(val).map_or_else(
                || val.to_owned(),
                |m| format!("{}{repl}{}", &val[..m.start()], &val[m.end()..]),
            ),
            _ => {
                let mut out = String::with_capacity(val.len());
                let mut last_end = 0usize;
                let mut replaced_any = false;
                for m in re.find_iter(val) {
                    if m.is_empty() && replaced_any && m.start() == last_end {
                        continue;
                    }
                    out.push_str(&val[last_end..m.start()]);
                    out.push_str(repl);
                    last_end = m.end();
                    replaced_any = true;
                }
                out.push_str(&val[last_end..]);
                out
            }
        };
    }
    match anchor {
        "prefix" => {
            for end in (1..=val.len()).rev() {
                if val.is_char_boundary(end) && pattern_match(pat, &val[..end]) {
                    return format!("{repl}{}", &val[end..]);
                }
            }
            val.to_owned()
        }
        "suffix" => {
            for start in 0..val.len() {
                if val.is_char_boundary(start) && pattern_match(pat, &val[start..]) {
                    return format!("{}{repl}", &val[..start]);
                }
            }
            val.to_owned()
        }
        _ => {
            let mut out = String::with_capacity(val.len());
            let mut pos = 0usize;
            while pos <= val.len() {
                let mut matched_end: Option<usize> = None;
                for end in (pos + 1..=val.len()).rev() {
                    if val.is_char_boundary(end) && pattern_match(pat, &val[pos..end]) {
                        matched_end = Some(end);
                        break;
                    }
                }
                if let Some(end) = matched_end {
                    out.push_str(repl);
                    pos = end;
                    if !replace_all {
                        out.push_str(&val[pos..]);
                        break;
                    }
                } else if pos < val.len() {
                    let ch = val[pos..].chars().next().expect("valid char");
                    out.push(ch);
                    pos += ch.len_utf8();
                } else {
                    break;
                }
            }
            out
        }
    }
}

/// Replaces first or all occurrences of glob `pat` in `val` with `repl` (`/` and `//`).
pub fn param_replace(val: &str, pat: &str, repl: &str, replace_all: bool) -> String {
    param_replace_anchored(val, pat, repl, replace_all, "none")
}

/// Extracts a character substring `${var:offset[:len]}`.
pub fn param_substr(val: &str, offset: i64, len: Option<i64>) -> String {
    let chars: Vec<char> = val.chars().collect();
    let total = chars.len() as i64;
    let start = if offset < 0 {
        (total + offset).max(0) as usize
    } else {
        (offset as usize).min(chars.len())
    };
    match len {
        Some(l) if l < 0 => {
            let end = (total + l).max(0) as usize;
            if end <= start {
                String::new()
            } else {
                chars[start..end].iter().collect()
            }
        }
        Some(l) => {
            let end = start.saturating_add(l as usize).min(chars.len());
            chars[start..end].iter().collect()
        }
        None => chars[start..].iter().collect(),
    }
}

/// Matches `text` against a Bash `case` glob pattern (`*`, `?`, `[...]`) without dotfile hiding.
pub fn pattern_match(pattern: &str, text: &str) -> bool {
    let pat: Vec<char> = pattern.chars().collect();
    let txt: Vec<char> = text.chars().collect();
    glob_match_chars(&pat, &txt)
}

fn glob_match(pattern: &str, name: &str) -> bool {
    if name.starts_with('.') && !pattern.starts_with('.') {
        return false;
    }
    let pat: Vec<char> = pattern.chars().collect();
    let txt: Vec<char> = name.chars().collect();
    glob_match_chars(&pat, &txt)
}

fn glob_match_chars(pat: &[char], txt: &[char]) -> bool {
    let mut pi = 0usize;
    let mut ti = 0usize;
    let mut star_pi: Option<usize> = None;
    let mut star_ti: usize = 0;

    while ti < txt.len() {
        if pi < pat.len() && pat[pi] == '*' {
            star_pi = Some(pi);
            star_ti = ti;
            pi += 1;
        } else if pi < pat.len() && pat[pi] == '?' {
            pi += 1;
            ti += 1;
        } else if pi < pat.len() && pat[pi] == '[' {
            if let Some((matched, next_pi)) = match_char_class(&pat[pi + 1..], txt[ti]) {
                if matched {
                    pi += 1 + next_pi;
                    ti += 1;
                    continue;
                }
            } else if pat[pi] == txt[ti] {
                pi += 1;
                ti += 1;
                continue;
            }
            if let Some(sp) = star_pi {
                pi = sp + 1;
                star_ti += 1;
                ti = star_ti;
            } else {
                return false;
            }
        } else if pi + 1 < pat.len() && pat[pi] == '\\' {
            if pat[pi + 1] == txt[ti] {
                pi += 2;
                ti += 1;
            } else if let Some(sp) = star_pi {
                pi = sp + 1;
                star_ti += 1;
                ti = star_ti;
            } else {
                return false;
            }
        } else if pi < pat.len() && pat[pi] == txt[ti] {
            pi += 1;
            ti += 1;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }

    while pi < pat.len() && pat[pi] == '*' {
        pi += 1;
    }

    pi == pat.len()
}

/// Normalizes POSIX ERE bracket expressions so Rust's `regex` crate accepts
/// leading `]` inside `[...]` (e.g. `[][]`, `[^]]`) and bare `[` inside `[...]`.
fn normalize_posix_ere(pattern: &str) -> String {
    let chars: Vec<char> = pattern.chars().collect();
    let mut out = String::with_capacity(pattern.len() + 4);
    let mut i = 0;
    while i < chars.len() {
        let ch = chars[i];
        if ch == '\\' {
            out.push('\\');
            i += 1;
            if i < chars.len() {
                out.push(chars[i]);
                i += 1;
            }
            continue;
        }
        if ch != '[' {
            out.push(ch);
            i += 1;
            continue;
        }

        // Entering a bracket expression `[...]`.
        out.push('[');
        i += 1;
        if i < chars.len() && chars[i] == '^' {
            out.push('^');
            i += 1;
        }
        if i < chars.len() && chars[i] == ']' {
            out.push_str("\\]");
            i += 1;
        }
        while i < chars.len() {
            let c = chars[i];
            if c == '\\' {
                out.push('\\');
                i += 1;
                if i < chars.len() {
                    out.push(chars[i]);
                    i += 1;
                }
                continue;
            }
            if c == '[' && i + 1 < chars.len() && matches!(chars[i + 1], ':' | '=' | '.') {
                let delim = chars[i + 1];
                if let Some(rel_end) = chars[i + 2..].windows(2).position(|w| w == [delim, ']']) {
                    let end = i + 2 + rel_end + 2;
                    for &k in &chars[i..end] {
                        out.push(k);
                    }
                    i = end;
                    continue;
                }
            }
            if c == '[' {
                out.push_str("\\[");
                i += 1;
                continue;
            }
            if c == ']' {
                out.push(']');
                i += 1;
                break;
            }
            out.push(c);
            i += 1;
        }
    }
    out
}

fn match_char_class(rest: &[char], ch: char) -> Option<(bool, usize)> {
    if rest.is_empty() {
        return None;
    }
    let mut i = 0usize;
    let negated = if rest[i] == '!' || rest[i] == '^' {
        i += 1;
        true
    } else {
        false
    };

    let mut close = None;
    let mut j = i;
    if j < rest.len() && rest[j] == ']' {
        j += 1;
    }
    while j < rest.len() {
        if rest[j] == '[' && j + 1 < rest.len() && rest[j + 1] == ':' {
            if let Some(rel_end) = rest[j + 2..].windows(2).position(|w| w == [':', ']']) {
                j += 2 + rel_end + 2;
                continue;
            }
        }
        if rest[j] == ']' {
            close = Some(j);
            break;
        }
        j += 1;
    }
    let close_idx = close?;

    let mut matched = false;
    while i < close_idx {
        if rest[i] == '[' && i + 1 < close_idx && rest[i + 1] == ':' {
            if let Some(rel_end) = rest[i + 2..close_idx]
                .windows(2)
                .position(|w| w == [':', ']'])
            {
                let cls: String = rest[i + 2..i + 2 + rel_end].iter().collect();
                let hit = match cls.as_str() {
                    "space" => ch.is_whitespace(),
                    "blank" => ch == ' ' || ch == '\t',
                    "alpha" => ch.is_ascii_alphabetic(),
                    "digit" => ch.is_ascii_digit(),
                    "alnum" => ch.is_ascii_alphanumeric(),
                    "upper" => ch.is_ascii_uppercase(),
                    "lower" => ch.is_ascii_lowercase(),
                    "punct" => ch.is_ascii_punctuation(),
                    "print" => ch.is_ascii_graphic() || ch == ' ',
                    "ascii" => ch.is_ascii(),
                    "cntrl" => ch.is_ascii_control(),
                    "graph" => ch.is_ascii_graphic(),
                    "xdigit" => ch.is_ascii_hexdigit(),
                    _ => false,
                };
                if hit {
                    matched = true;
                }
                i += 2 + rel_end + 2;
                continue;
            }
        }
        if i + 2 < close_idx && rest[i + 1] == '-' {
            let start = rest[i];
            let end = rest[i + 2];
            if start <= ch && ch <= end {
                matched = true;
            }
            i += 3;
        } else {
            if rest[i] == ch {
                matched = true;
            }
            i += 1;
        }
    }

    Some((matched ^ negated, close_idx + 1))
}

/// I/O redirection target mode for [`RedirectSpec`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RedirectMode<'a> {
    OutputTruncate(&'a str),
    OutputAppend(&'a str),
    Input(&'a str),
    ReadWrite(&'a str),
    InputBytes(&'a [u8]),
    ReadWriteProcSubst,
    DupInput { target_fd: u32 },
    DupOutput { target_fd: u32 },
    DupStdoutToStderr,
    CloseFd,
}

#[cfg(unix)]
fn decode_wait_status(status: libc::c_int) -> i32 {
    if libc::WIFEXITED(status) {
        libc::WEXITSTATUS(status)
    } else if libc::WIFSIGNALED(status) {
        128 + libc::WTERMSIG(status)
    } else {
        1
    }
}

fn open_dev_net_file(path: &str) -> Option<io::Result<File>> {
    use std::net::{TcpStream, ToSocketAddrs, UdpSocket};
    use std::time::Duration;

    if let Some(rest) = path.strip_prefix("/dev/tcp/") {
        let Some((host, port_str)) = rest.rsplit_once('/') else {
            return Some(Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid /dev/tcp path",
            )));
        };
        let Ok(port) = port_str.parse::<u16>() else {
            return Some(Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid /dev/tcp port",
            )));
        };
        #[cfg(unix)]
        {
            let addrs = match (host, port).to_socket_addrs() {
                Ok(a) => a,
                Err(e) => return Some(Err(e)),
            };
            let mut last_err = None;
            for addr in addrs {
                match TcpStream::connect_timeout(&addr, Duration::from_secs(5)) {
                    Ok(stream) => {
                        let owned: std::os::fd::OwnedFd = stream.into();
                        return Some(Ok(File::from(owned)));
                    }
                    Err(e) => last_err = Some(e),
                }
            }
            return Some(Err(last_err.unwrap_or_else(|| {
                io::Error::new(io::ErrorKind::AddrNotAvailable, "no resolved addresses")
            })));
        }
        #[cfg(not(unix))]
        return Some(Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "/dev/tcp requires unix",
        )));
    }

    if let Some(rest) = path.strip_prefix("/dev/udp/") {
        let Some((host, port_str)) = rest.rsplit_once('/') else {
            return Some(Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid /dev/udp path",
            )));
        };
        let Ok(port) = port_str.parse::<u16>() else {
            return Some(Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid /dev/udp port",
            )));
        };
        #[cfg(unix)]
        {
            let addrs = match (host, port).to_socket_addrs() {
                Ok(a) => a,
                Err(e) => return Some(Err(e)),
            };
            let mut last_err = None;
            for addr in addrs {
                let bind_addr = if addr.is_ipv6() {
                    "[::]:0"
                } else {
                    "0.0.0.0:0"
                };
                if let Ok(sock) = UdpSocket::bind(bind_addr) {
                    match sock.connect(addr) {
                        Ok(()) => {
                            let owned: std::os::fd::OwnedFd = sock.into();
                            return Some(Ok(File::from(owned)));
                        }
                        Err(e) => last_err = Some(e),
                    }
                }
            }
            return Some(Err(last_err.unwrap_or_else(|| {
                io::Error::new(io::ErrorKind::AddrNotAvailable, "no resolved addresses")
            })));
        }
        #[cfg(not(unix))]
        return Some(Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "/dev/udp requires unix",
        )));
    }

    None
}

fn open_redirect_read_write(path: &str) -> RuntimeResult<File> {
    if let Some(net_res) = open_dev_net_file(path) {
        return net_res.map_err(|source| RuntimeError::Io {
            program: path.to_owned(),
            source,
        });
    }
    OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)
        .map_err(|source| RuntimeError::Io {
            program: path.to_owned(),
            source,
        })
}

fn dup_fd_to_file(fd: u32) -> RuntimeResult<File> {
    #[cfg(unix)]
    {
        use std::os::fd::FromRawFd;
        // SAFETY: `dup` duplicates an open file descriptor and transfers ownership to `File`.
        let duped = unsafe { libc::dup(fd as libc::c_int) };
        if duped < 0 {
            return Err(RuntimeError::Io {
                program: format!("fd {fd}"),
                source: io::Error::last_os_error(),
            });
        }
        // SAFETY: `duped` is a newly allocated valid file descriptor.
        Ok(unsafe { File::from_raw_fd(duped) })
    }
    #[cfg(not(unix))]
    {
        Err(RuntimeError::Io {
            program: format!("fd {fd}"),
            source: io::Error::new(io::ErrorKind::Unsupported, "fd dup requires unix"),
        })
    }
}

#[cfg(unix)]
fn dup2_file_to_fd(file: &File, target_fd: u32) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    // SAFETY: `dup2` duplicates `file`'s raw fd onto `target_fd`.
    let rc = unsafe { libc::dup2(file.as_raw_fd(), target_fd as libc::c_int) };
    if rc < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn write_all_to_fd(fd: u32, bytes: &[u8]) -> RuntimeResult<()> {
    #[cfg(unix)]
    {
        let mut offset = 0usize;
        while offset < bytes.len() {
            // SAFETY: Writing valid slice memory to an open file descriptor.
            let n = unsafe {
                libc::write(
                    fd as libc::c_int,
                    bytes[offset..].as_ptr().cast(),
                    bytes.len() - offset,
                )
            };
            if n < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                if err.kind() == io::ErrorKind::BrokenPipe {
                    return Ok(());
                }
                return Err(RuntimeError::Io {
                    program: format!("fd {fd}"),
                    source: err,
                });
            }
            offset += n as usize;
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        let _ = (fd, bytes);
        Ok(())
    }
}

fn open_output_truncate(path: &str) -> RuntimeResult<File> {
    if path == "/dev/tty" {
        OpenOptions::new()
            .write(true)
            .open(path)
            .map_err(|source| RuntimeError::Io {
                program: path.to_owned(),
                source,
            })
    } else {
        File::create(path).map_err(|source| RuntimeError::Io {
            program: path.to_owned(),
            source,
        })
    }
}

/// A single file-descriptor redirection applied to a spawned command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RedirectSpec<'a> {
    pub fd: u32,
    pub mode: RedirectMode<'a>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ResolvedStream {
    ParentStdout,
    ParentStderr,
    Opened(usize),
}

struct PreparedRedirects<'a> {
    files: Vec<File>,
    fd1: ResolvedStream,
    fd2: ResolvedStream,
    stdin_bytes: Option<&'a [u8]>,
    stdin_redirected: bool,
}

fn resolve_command_redirects<'a>(
    cmd: &mut Command,
    program: &str,
    redirects: &[RedirectSpec<'a>],
) -> RuntimeResult<PreparedRedirects<'a>> {
    let mut files: Vec<File> = Vec::new();
    let mut fd1 = ResolvedStream::ParentStdout;
    let mut fd2 = ResolvedStream::ParentStderr;
    let mut stdin_bytes: Option<&'a [u8]> = None;
    let mut stdin_redirected = false;

    for spec in redirects {
        match (spec.fd, spec.mode) {
            (0, RedirectMode::Input(path)) => {
                let file = if let Some(net_res) = open_dev_net_file(path) {
                    net_res.map_err(|source| RuntimeError::Io {
                        program: path.to_owned(),
                        source,
                    })?
                } else {
                    File::open(path).map_err(|source| RuntimeError::Io {
                        program: path.to_owned(),
                        source,
                    })?
                };
                cmd.stdin(Stdio::from(file));
                stdin_bytes = None;
                stdin_redirected = true;
            }
            (0, RedirectMode::ReadWrite(path)) => {
                let file = open_redirect_read_write(path)?;
                cmd.stdin(Stdio::from(file));
                stdin_bytes = None;
                stdin_redirected = true;
            }
            (0, RedirectMode::DupInput { target_fd }) if target_fd >= 3 => {
                let file = dup_fd_to_file(target_fd)?;
                cmd.stdin(Stdio::from(file));
                stdin_bytes = None;
                stdin_redirected = true;
            }
            (0, RedirectMode::InputBytes(bytes)) => {
                stdin_bytes = Some(bytes);
                cmd.stdin(Stdio::piped());
                stdin_redirected = true;
            }
            (fd @ (1 | 2), RedirectMode::OutputTruncate(path)) => {
                let file = open_output_truncate(path)?;
                let idx = files.len();
                files.push(file);
                if fd == 1 {
                    fd1 = ResolvedStream::Opened(idx);
                } else {
                    fd2 = ResolvedStream::Opened(idx);
                }
            }
            (fd @ (1 | 2), RedirectMode::OutputAppend(path)) => {
                let file = OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(path)
                    .map_err(|source| RuntimeError::Io {
                        program: path.to_owned(),
                        source,
                    })?;
                let idx = files.len();
                files.push(file);
                if fd == 1 {
                    fd1 = ResolvedStream::Opened(idx);
                } else {
                    fd2 = ResolvedStream::Opened(idx);
                }
            }
            (fd @ (1 | 2), RedirectMode::ReadWrite(path)) => {
                let file = open_redirect_read_write(path)?;
                let idx = files.len();
                files.push(file);
                if fd == 1 {
                    fd1 = ResolvedStream::Opened(idx);
                } else {
                    fd2 = ResolvedStream::Opened(idx);
                }
            }
            (fd @ (1 | 2), RedirectMode::DupOutput { target_fd }) if target_fd >= 3 => {
                let file = dup_fd_to_file(target_fd)?;
                let idx = files.len();
                files.push(file);
                if fd == 1 {
                    fd1 = ResolvedStream::Opened(idx);
                } else {
                    fd2 = ResolvedStream::Opened(idx);
                }
            }
            (1, RedirectMode::DupStdoutToStderr | RedirectMode::DupOutput { target_fd: 2 }) => {
                fd1 = fd2;
            }
            (2, RedirectMode::DupOutput { target_fd: 1 }) => {
                fd2 = fd1;
            }
            (fd @ (1 | 2), RedirectMode::CloseFd) => {
                let file = open_output_truncate("/dev/null").map_err(|source| match source {
                    RuntimeError::Io { source, .. } => RuntimeError::Io {
                        program: program.to_owned(),
                        source,
                    },
                    other => other,
                })?;
                let idx = files.len();
                files.push(file);
                if fd == 1 {
                    fd1 = ResolvedStream::Opened(idx);
                } else {
                    fd2 = ResolvedStream::Opened(idx);
                }
            }
            _ => {}
        }
    }

    Ok(PreparedRedirects {
        files,
        fd1,
        fd2,
        stdin_bytes,
        stdin_redirected,
    })
}

/// Executes a command with explicit stdin/stdout/stderr redirections (`>`, `>>`, `<`, `2>&1`).
pub fn run_command_with_redirects(
    program: &str,
    args: &[&str],
    env: &[(&str, &str)],
    redirects: &[RedirectSpec<'_>],
) -> RuntimeResult<ExitStatus> {
    let mut cmd = Command::new(program);
    cmd.args(args);
    for (k, v) in env {
        cmd.env(k, v);
    }

    let prepared = resolve_command_redirects(&mut cmd, program, redirects)?;
    if let ResolvedStream::Opened(idx) = prepared.fd1 {
        let cloned = prepared.files[idx]
            .try_clone()
            .map_err(|source| RuntimeError::Io {
                program: program.to_owned(),
                source,
            })?;
        cmd.stdout(Stdio::from(cloned));
    }
    if let ResolvedStream::Opened(idx) = prepared.fd2 {
        let cloned = prepared.files[idx]
            .try_clone()
            .map_err(|source| RuntimeError::Io {
                program: program.to_owned(),
                source,
            })?;
        cmd.stderr(Stdio::from(cloned));
    }

    let io_err = |source| RuntimeError::Io {
        program: program.to_owned(),
        source,
    };

    let pipe_copy =
        |mut cmd: Command, share_stdout: bool, to_stdout: bool| -> RuntimeResult<ExitStatus> {
            let (mut reader, writer) = io::pipe().map_err(io_err)?;
            if share_stdout {
                let writer2 = writer.try_clone().map_err(io_err)?;
                cmd.stdout(Stdio::from(writer));
                cmd.stderr(Stdio::from(writer2));
            } else if to_stdout {
                cmd.stderr(Stdio::from(writer));
            } else {
                cmd.stdout(Stdio::from(writer));
            }
            let mut child = cmd.spawn().map_err(io_err)?;
            drop(cmd);
            let writer_handle = prepared.stdin_bytes.and_then(|bytes| {
                let owned = bytes.to_vec();
                child.stdin.take().map(|mut stdin| {
                    std::thread::spawn(move || {
                        let _ = stdin.write_all(&owned);
                    })
                })
            });
            let copy_res = if to_stdout {
                io::copy(&mut reader, &mut io::stdout())
            } else {
                io::copy(&mut reader, &mut io::stderr())
            };
            let status = child.wait().map_err(io_err)?;
            if let Some(h) = writer_handle {
                let _ = h.join();
            }
            copy_res.map_err(io_err)?;
            Ok(status)
        };

    match (prepared.fd1, prepared.fd2) {
        (ResolvedStream::ParentStdout, ResolvedStream::ParentStdout) => pipe_copy(cmd, true, true),
        (ResolvedStream::ParentStderr, ResolvedStream::ParentStderr) => pipe_copy(cmd, true, false),
        (ResolvedStream::ParentStderr, _) => pipe_copy(cmd, false, false),
        (_, ResolvedStream::ParentStdout) => pipe_copy(cmd, false, true),
        _ => {
            if let Some(bytes) = prepared.stdin_bytes {
                let mut child = cmd.spawn().map_err(io_err)?;
                if let Some(mut stdin) = child.stdin.take() {
                    let _ = stdin.write_all(bytes);
                }
                child.wait().map_err(io_err)
            } else {
                cmd.status().map_err(io_err)
            }
        }
    }
}

/// Executes a command and returns its raw byte stdout and exit code.
pub fn command_subst_raw_bytes(program: &str, args: &[&str]) -> RuntimeResult<(Vec<u8>, i32)> {
    let output = Command::new(program)
        .args(args)
        .output()
        .map_err(|source| RuntimeError::Io {
            program: program.to_owned(),
            source,
        })?;
    Ok((
        output.stdout,
        ShellState::exit_code_from_status(&output.status),
    ))
}

/// Executes a command and returns its raw UTF-8 stdout (preserving trailing newlines) and exit code.
pub fn command_subst_raw(program: &str, args: &[&str]) -> RuntimeResult<(String, i32)> {
    let (stdout_bytes, rc) = command_subst_raw_bytes(program, args)?;
    let stdout = String::from_utf8(stdout_bytes).map_err(|source| RuntimeError::InvalidUtf8 {
        program: program.to_owned(),
        source,
    })?;
    Ok((stdout, rc))
}

/// Executes a command and returns its trimmed UTF-8 stdout and exit code (Bash `$(...)`).
pub fn command_subst_with_status(program: &str, args: &[&str]) -> RuntimeResult<(String, i32)> {
    let (stdout, code) = command_subst_raw(program, args)?;
    Ok((trim_trailing_newlines(&stdout).to_owned(), code))
}

/// Executes a command and returns its UTF-8 stdout with trailing newlines stripped (Bash `$(...)`).
pub fn command_subst(program: &str, args: &[&str]) -> RuntimeResult<String> {
    let output = Command::new(program)
        .args(args)
        .output()
        .map_err(|source| RuntimeError::Io {
            program: program.to_owned(),
            source,
        })?;

    if !output.status.success() {
        return Err(RuntimeError::CommandFailed {
            program: program.to_owned(),
            code: output.status.code(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        });
    }

    let stdout = String::from_utf8(output.stdout).map_err(|source| RuntimeError::InvalidUtf8 {
        program: program.to_owned(),
        source,
    })?;
    Ok(trim_trailing_newlines(&stdout).to_owned())
}

impl ShellState {
    /// Executes `program` for command substitution `$(...)` with explicit redirections
    /// (including `3>&1 1>/dev/tty 2>&3 3>&-` fd-swapping for `dialog`/`whiptail` menus)
    /// and records the child's exit code in `self.last_status`.
    pub fn command_subst_with_redirects(
        &mut self,
        program: &str,
        args: &[&str],
        redirects: &[RedirectSpec<'_>],
    ) -> RuntimeResult<String> {
        let mut fd3_to_stdout = false;
        let mut fd2_to_fd3 = false;
        let mut fd2_to_fd1 = false;
        let mut fd2_path: Option<(&str, bool)> = None;
        let mut fd1_path: Option<(&str, bool)> = None;
        let mut fd0_path: Option<&str> = None;
        let mut fd0_bytes: Option<&[u8]> = None;

        for spec in redirects {
            match (spec.fd, spec.mode) {
                (0, RedirectMode::Input(path)) => {
                    fd0_path = Some(path);
                    fd0_bytes = None;
                }
                (0, RedirectMode::InputBytes(bytes)) => {
                    fd0_bytes = Some(bytes);
                    fd0_path = None;
                }
                (1, RedirectMode::OutputTruncate(path)) => fd1_path = Some((path, false)),
                (1, RedirectMode::OutputAppend(path)) => fd1_path = Some((path, true)),
                (2, RedirectMode::OutputTruncate(path)) => fd2_path = Some((path, false)),
                (2, RedirectMode::OutputAppend(path)) => fd2_path = Some((path, true)),
                (2, RedirectMode::DupOutput { target_fd: 1 }) => fd2_to_fd1 = true,
                (3, RedirectMode::DupOutput { target_fd: 1 }) => fd3_to_stdout = true,
                (2, RedirectMode::DupOutput { target_fd: 3 }) => fd2_to_fd3 = true,
                _ => {}
            }
        }

        let capture_stderr = fd3_to_stdout && fd2_to_fd3;
        if !capture_stderr && is_shell_builtin(program) {
            let saved_stdin = self.peek_stdin_state();
            if fd0_path.is_some() || fd0_bytes.is_some() {
                self.push_stdin_from_redirects(redirects)?;
            } else {
                self.set_stdin_state(saved_stdin.clone());
            }
            self.push_stdout_capture();
            self.push_stdout_capture();
            self.push_stderr_capture();
            let res = self.try_run_builtin(program, args, &[], &[]);
            let stdout_cap = self.pop_stdout_capture_raw();
            let stderr_cap = self.pop_stderr_capture_raw();
            if fd0_path.is_some() || fd0_bytes.is_some() {
                self.set_stdin_state(saved_stdin);
            }
            if let Some(rc) = res? {
                self.set_status(rc);
                self.apply_captured_stdio_redirects(&stdout_cap, &stderr_cap, redirects)?;
                return Ok(self.pop_stdout_capture());
            }
            let _ = self.pop_stdout_capture_raw();
        }
        let mut stdin_override_data = if fd0_path.is_none() && fd0_bytes.is_none() {
            self.stdin_override.take()
        } else {
            None
        };
        let pipe_stdin =
            if fd0_path.is_none() && fd0_bytes.is_none() && stdin_override_data.is_none() {
                self.clone_stdin_pipe()?
            } else {
                None
            };
        let mut cmd = self.build_command(program);
        cmd.args(args);

        if let Some(path) = fd0_path {
            let file = File::open(path).map_err(|source| RuntimeError::Io {
                program: path.to_owned(),
                source,
            })?;
            cmd.stdin(Stdio::from(file));
        } else if fd0_bytes.is_some() || stdin_override_data.is_some() {
            cmd.stdin(Stdio::piped());
        } else if let Some(reader) = pipe_stdin {
            cmd.stdin(Stdio::from(reader));
        } else if matches!(program, "dialog" | "whiptail") {
            if let Ok(tty) = File::open("/dev/tty") {
                cmd.stdin(Stdio::from(tty));
            }
        }

        if capture_stderr {
            if let Some((path, append)) = fd1_path {
                let file = if append {
                    OpenOptions::new().create(true).append(true).open(path)
                } else if path == "/dev/tty" {
                    OpenOptions::new().write(true).open(path)
                } else {
                    File::create(path)
                }
                .map_err(|source| RuntimeError::Io {
                    program: path.to_owned(),
                    source,
                })?;
                cmd.stdout(Stdio::from(file));
            } else {
                cmd.stdout(Stdio::inherit());
            }
            cmd.stderr(Stdio::piped());
        } else {
            cmd.stdout(Stdio::piped());
            if fd2_to_fd1 {
                cmd.stderr(Stdio::piped());
            } else if let Some((path, append)) = fd2_path {
                let file = if append {
                    OpenOptions::new().create(true).append(true).open(path)
                } else if path == "/dev/tty" {
                    OpenOptions::new().write(true).open(path)
                } else {
                    File::create(path)
                }
                .map_err(|source| RuntimeError::Io {
                    program: path.to_owned(),
                    source,
                })?;
                cmd.stderr(Stdio::from(file));
            } else {
                cmd.stderr(Stdio::inherit());
            }
        }

        let mut child = cmd.spawn().map_err(|source| RuntimeError::Io {
            program: program.to_owned(),
            source,
        })?;
        let stdin_payload = fd0_bytes
            .map(<[u8]>::to_vec)
            .or_else(|| stdin_override_data.take());
        let writer_handle = stdin_payload.and_then(|bytes| {
            child.stdin.take().map(|mut stdin| {
                std::thread::spawn(move || {
                    let _ = stdin.write_all(&bytes);
                })
            })
        });
        let output = child
            .wait_with_output()
            .map_err(|source| RuntimeError::Io {
                program: program.to_owned(),
                source,
            })?;
        if let Some(h) = writer_handle {
            let _ = h.join();
        }

        let rc = Self::exit_code_from_status(&output.status);
        self.set_status(rc);
        let captured = if capture_stderr {
            output.stderr
        } else if fd2_to_fd1 {
            let mut merged = output.stdout;
            merged.extend_from_slice(&output.stderr);
            merged
        } else {
            output.stdout
        };
        let text = String::from_utf8(captured).map_err(|source| RuntimeError::InvalidUtf8 {
            program: program.to_owned(),
            source,
        })?;
        Ok(trim_trailing_newlines(&text).to_owned())
    }

    /// Executes a pipeline command substitution, honoring active `stdin_override`.
    pub fn run_pipeline_subst(&mut self, stages: &[(&str, &[&str])]) -> RuntimeResult<String> {
        if let Some(data) = self.stdin_override.take() {
            self.push_stdin_override(data);
        }
        let has_builtin = stages.iter().any(|(prog, _)| is_shell_builtin(prog));
        if self.stdin_pipe.is_some() || has_builtin {
            let saved = self.peek_stdin_state();
            self.push_stdout_capture();
            let res = self.run_pipeline_inherit_status(stages, false);
            let out = self.pop_stdout_capture();
            self.set_stdin_state(saved);
            let _ = res?;
            return Ok(out);
        }
        run_pipeline_subst(stages)
    }
}

/// Executes a multi-stage pipeline (`stages[0] | stages[1] | ...`) and reaps all child processes.
pub fn run_pipeline(stages: &[(&str, &[&str])]) -> RuntimeResult<CommandOutput> {
    if stages.is_empty() {
        return Err(RuntimeError::EmptyPipeline);
    }

    let mut children: Vec<(String, Child)> = Vec::with_capacity(stages.len());
    let mut prev_stdout: Option<std::process::ChildStdout> = None;

    for (idx, &(program, args)) in stages.iter().enumerate() {
        let mut cmd = Command::new(program);
        cmd.args(args);

        if let Some(stdout) = prev_stdout.take() {
            cmd.stdin(Stdio::from(stdout));
        }

        let is_last = idx + 1 == stages.len();
        cmd.stdout(Stdio::piped());
        if is_last {
            cmd.stderr(Stdio::piped());
        }

        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(source) => {
                for (_, mut earlier) in children {
                    let _ = earlier.kill();
                    let _ = earlier.wait();
                }
                return Err(RuntimeError::Io {
                    program: program.to_owned(),
                    source,
                });
            }
        };

        if !is_last {
            prev_stdout = child.stdout.take();
        }
        children.push((program.to_owned(), child));
    }

    let (last_prog, last_child) = children.pop().expect("non-empty pipeline");
    let last_res = last_child
        .wait_with_output()
        .map_err(|source| RuntimeError::Io {
            program: last_prog.clone(),
            source,
        });

    // Unconditionally reap all upstream stage processes even if a wait fails.
    let mut wait_err: Option<RuntimeError> = None;
    for (prog, mut child) in children {
        if let Err(source) = child.wait() {
            if wait_err.is_none() {
                wait_err = Some(RuntimeError::Io {
                    program: prog,
                    source,
                });
            }
        }
    }

    let last_out = last_res?;
    if let Some(err) = wait_err {
        return Err(err);
    }

    let stdout =
        String::from_utf8(last_out.stdout).map_err(|source| RuntimeError::InvalidUtf8 {
            program: last_prog,
            source,
        })?;
    let stderr = String::from_utf8_lossy(&last_out.stderr).into_owned();

    Ok(CommandOutput {
        stdout,
        stderr,
        exit_code: last_out.status.code().unwrap_or(-1),
        success: last_out.status.success(),
    })
}

/// Executes a pipeline and returns its stdout (with trailing newlines stripped) and exit code.
pub fn run_pipeline_subst_with_status(stages: &[(&str, &[&str])]) -> RuntimeResult<(String, i32)> {
    let out = run_pipeline(stages)?;
    Ok((
        trim_trailing_newlines(&out.stdout).to_owned(),
        out.exit_code,
    ))
}

/// Executes a pipeline and returns its stdout with trailing newlines stripped (`$(cmd1 | cmd2)`).
pub fn run_pipeline_subst(stages: &[(&str, &[&str])]) -> RuntimeResult<String> {
    let out = run_pipeline(stages)?;
    Ok(trim_trailing_newlines(&out.stdout).to_owned())
}

/// Executes a pipeline and returns `true` if the final stage exited with status 0.
pub fn run_pipeline_ok(stages: &[(&str, &[&str])]) -> bool {
    run_pipeline(stages).is_ok_and(|out| out.success)
}

/// Executes a multi-stage pipeline where the final stage inherits stdout/stderr (for top-level pipelines).
pub fn run_pipeline_inherit(stages: &[(&str, &[&str])]) -> RuntimeResult<ExitStatus> {
    if stages.is_empty() {
        return Err(RuntimeError::EmptyPipeline);
    }

    let mut children: Vec<(String, Child)> = Vec::with_capacity(stages.len());
    let mut prev_stdout: Option<std::process::ChildStdout> = None;

    for (idx, &(program, args)) in stages.iter().enumerate() {
        let mut cmd = Command::new(program);
        cmd.args(args);

        if let Some(stdout) = prev_stdout.take() {
            cmd.stdin(Stdio::from(stdout));
        }

        let is_last = idx + 1 == stages.len();
        if !is_last {
            cmd.stdout(Stdio::piped());
        }

        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(source) => {
                for (_, mut earlier) in children {
                    let _ = earlier.kill();
                    let _ = earlier.wait();
                }
                return Err(RuntimeError::Io {
                    program: program.to_owned(),
                    source,
                });
            }
        };

        if !is_last {
            prev_stdout = child.stdout.take();
        }
        children.push((program.to_owned(), child));
    }

    let (last_prog, mut last_child) = children.pop().expect("non-empty pipeline");
    let last_res = last_child.wait().map_err(|source| RuntimeError::Io {
        program: last_prog,
        source,
    });

    let mut wait_err: Option<RuntimeError> = None;
    for (prog, mut child) in children {
        if let Err(source) = child.wait() {
            if wait_err.is_none() {
                wait_err = Some(RuntimeError::Io {
                    program: prog,
                    source,
                });
            }
        }
    }

    let status = last_res?;
    if let Some(err) = wait_err {
        return Err(err);
    }
    Ok(status)
}

/// Executes a multi-stage pipeline with inherited stdout/stderr, reaping all stages and returning
/// the Bash-compatible pipeline exit code (rightmost non-zero if `pipefail`, else last stage).
pub fn run_pipeline_inherit_status(
    stages: &[(&str, &[&str])],
    pipefail: bool,
) -> RuntimeResult<i32> {
    if stages.is_empty() {
        return Err(RuntimeError::EmptyPipeline);
    }

    let mut children: Vec<(String, Child)> = Vec::with_capacity(stages.len());
    let mut prev_stdout: Option<std::process::ChildStdout> = None;

    for (idx, &(program, args)) in stages.iter().enumerate() {
        let mut cmd = Command::new(program);
        cmd.args(args);

        if let Some(stdout) = prev_stdout.take() {
            cmd.stdin(Stdio::from(stdout));
        }

        let is_last = idx + 1 == stages.len();
        if !is_last {
            cmd.stdout(Stdio::piped());
        }

        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(source) => {
                for (_, mut earlier) in children {
                    let _ = earlier.kill();
                    let _ = earlier.wait();
                }
                return Err(RuntimeError::Io {
                    program: program.to_owned(),
                    source,
                });
            }
        };

        if !is_last {
            prev_stdout = child.stdout.take();
        }
        children.push((program.to_owned(), child));
    }

    let mut codes = Vec::with_capacity(children.len());
    let mut wait_err: Option<RuntimeError> = None;
    for (prog, mut child) in children {
        match child.wait() {
            Ok(status) => codes.push(ShellState::exit_code_from_status(&status)),
            Err(source) => {
                if wait_err.is_none() {
                    wait_err = Some(RuntimeError::Io {
                        program: prog,
                        source,
                    });
                }
            }
        }
    }

    if let Some(err) = wait_err {
        return Err(err);
    }

    if pipefail {
        Ok(codes.iter().copied().rfind(|&c| c != 0).unwrap_or(0))
    } else {
        Ok(codes.last().copied().unwrap_or(0))
    }
}

/// Equivalent to Bash `[ -d path ]`.
pub fn test_dir(path: &str) -> bool {
    Path::new(path).is_dir()
}

/// Equivalent to Bash `[ -f path ]`.
pub fn test_file(path: &str) -> bool {
    Path::new(path).is_file()
}

/// Equivalent to Bash `[ -e path ]`.
pub fn test_exists(path: &str) -> bool {
    Path::new(path).exists()
}

/// Equivalent to Bash `[ -r path ]`.
pub fn test_readable(path: &str) -> bool {
    #[cfg(unix)]
    if let Ok(c_path) = CString::new(path) {
        // SAFETY: `c_path` is NUL-terminated.
        return unsafe { libc::access(c_path.as_ptr(), libc::R_OK) } == 0;
    }
    fs::File::open(path).is_ok()
}

/// Equivalent to Bash `[ -w path ]`.
pub fn test_writable(path: &str) -> bool {
    #[cfg(unix)]
    if let Ok(c_path) = CString::new(path) {
        // SAFETY: `c_path` is NUL-terminated.
        return unsafe { libc::access(c_path.as_ptr(), libc::W_OK) } == 0;
    }
    fs::metadata(path).is_ok_and(|m| !m.permissions().readonly())
}

/// Equivalent to Bash `[ -s path ]`.
pub fn test_non_empty_file(path: &str) -> bool {
    fs::metadata(path).is_ok_and(|m| m.is_file() && m.len() > 0)
}

/// Equivalent to Bash `[ -L path ]` / `[ -h path ]`.
pub fn test_symlink(path: &str) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink())
}

/// Equivalent to Bash `[[ -b path ]]`.
pub fn test_block_device(path: &str) -> bool {
    #[cfg(unix)]
    {
        fs::metadata(path).is_ok_and(|m| m.file_type().is_block_device())
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        false
    }
}

/// Equivalent to Bash `[[ -c path ]]`.
pub fn test_char_device(path: &str) -> bool {
    #[cfg(unix)]
    {
        fs::metadata(path).is_ok_and(|m| m.file_type().is_char_device())
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        false
    }
}

/// Equivalent to Bash `[[ -x path ]]`.
pub fn test_executable(path: &str) -> bool {
    #[cfg(unix)]
    {
        fs::metadata(path).is_ok_and(|m| (m.permissions().mode() & 0o111) != 0)
    }
    #[cfg(not(unix))]
    {
        Path::new(path).exists()
    }
}

/// Equivalent to Bash `[[ -t fd ]]`.
pub fn test_fd_terminal(fd_str: &str) -> bool {
    match fd_str.trim().parse::<i32>() {
        Ok(0) => io::stdin().is_terminal(),
        Ok(1) => io::stdout().is_terminal(),
        Ok(2) => io::stderr().is_terminal(),
        _ => false,
    }
}

/// Equivalent to Bash `[[ -O path ]]`.
pub fn test_owned_by_euid(path: &str) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // SAFETY: `geteuid` is always safe to call.
        let euid = unsafe { libc::geteuid() };
        fs::metadata(path).is_ok_and(|m| m.uid() == euid)
    }
    #[cfg(not(unix))]
    {
        Path::new(path).exists()
    }
}

/// Equivalent to Bash `[[ text =~ pattern ]]`.
pub fn test_regex_match(text: &str, pattern: &str) -> bool {
    regex::Regex::new(pattern).is_ok_and(|re| re.is_match(text))
}

/// Equivalent to Bash case modification `${var^}`, `${var^^}`, `${var,}`, `${var,,}`, `${var~}`, `${var~~}`.
pub fn param_case_modify(val: &str, pattern: &str, mode: &str) -> String {
    let all = matches!(mode, "upper_all" | "lower_all" | "toggle_all");
    let mut out = String::with_capacity(val.len());
    let mut modified_first = false;
    for ch in val.chars() {
        let should_apply = (all || !modified_first)
            && (pattern.is_empty() || glob_match(pattern, &ch.to_string()));
        if should_apply {
            modified_first = true;
            match mode {
                "upper_first" | "upper_all" => {
                    for uc in ch.to_uppercase() {
                        out.push(uc);
                    }
                }
                "lower_first" | "lower_all" => {
                    for lc in ch.to_lowercase() {
                        out.push(lc);
                    }
                }
                "toggle_first" | "toggle_all" => {
                    if ch.is_uppercase() {
                        for lc in ch.to_lowercase() {
                            out.push(lc);
                        }
                    } else if ch.is_lowercase() {
                        for uc in ch.to_uppercase() {
                            out.push(uc);
                        }
                    } else {
                        out.push(ch);
                    }
                }
                _ => out.push(ch),
            }
        } else {
            out.push(ch);
        }
    }
    out
}

/// Equivalent to Bash `[ -n s ]`.
pub fn test_str_non_empty(s: &str) -> bool {
    !s.is_empty()
}

/// Equivalent to Bash `[ -z s ]`.
pub fn test_str_empty(s: &str) -> bool {
    s.is_empty()
}

/// Equivalent to Bash `[ a = b ]` / `[ a == b ]`.
pub fn test_str_eq(a: &str, b: &str) -> bool {
    a == b
}

/// Equivalent to Bash `[ a != b ]`.
pub fn test_str_ne(a: &str, b: &str) -> bool {
    a != b
}

/// Equivalent to Bash `[ a -eq b ]`.
pub fn test_int_eq(a: &str, b: &str) -> bool {
    parse_int_pair(a, b).is_some_and(|(x, y)| x == y)
}

/// Equivalent to Bash `[ a -ne b ]`.
pub fn test_int_ne(a: &str, b: &str) -> bool {
    parse_int_pair(a, b).is_some_and(|(x, y)| x != y)
}

/// Equivalent to Bash `[ a -lt b ]`.
pub fn test_int_lt(a: &str, b: &str) -> bool {
    parse_int_pair(a, b).is_some_and(|(x, y)| x < y)
}

/// Equivalent to Bash `[ a -le b ]`.
pub fn test_int_le(a: &str, b: &str) -> bool {
    parse_int_pair(a, b).is_some_and(|(x, y)| x <= y)
}

/// Equivalent to Bash `[ a -gt b ]`.
pub fn test_int_gt(a: &str, b: &str) -> bool {
    parse_int_pair(a, b).is_some_and(|(x, y)| x > y)
}

/// Equivalent to Bash `[ a -ge b ]`.
pub fn test_int_ge(a: &str, b: &str) -> bool {
    parse_int_pair(a, b).is_some_and(|(x, y)| x >= y)
}

fn contains_bare_arith_ident(s: &str) -> bool {
    let b = s.as_bytes();
    let mut i = 0usize;
    while i < b.len() {
        if b[i] == b'0' && i + 1 < b.len() && matches!(b[i + 1], b'x' | b'X') {
            i += 2;
            while i < b.len() && b[i].is_ascii_hexdigit() {
                i += 1;
            }
            continue;
        }
        if b[i].is_ascii_digit() {
            while i < b.len() && b[i].is_ascii_digit() {
                i += 1;
            }
            if i < b.len() && b[i] == b'#' {
                i += 1;
                while i < b.len() && (b[i].is_ascii_alphanumeric() || matches!(b[i], b'_' | b'@')) {
                    i += 1;
                }
            }
            continue;
        }
        if b[i].is_ascii_alphabetic() || b[i] == b'_' {
            return true;
        }
        i += 1;
    }
    false
}

fn parse_test_int_operand(s: &str) -> Option<i64> {
    let t = s.trim();
    if t.is_empty() {
        return None;
    }
    if let Ok(v) = t.parse::<i64>() {
        return Some(v);
    }
    if let Some(hex) = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
        return i64::from_str_radix(hex, 16).ok();
    }
    if let Some(hex) = t.strip_prefix("-0x").or_else(|| t.strip_prefix("-0X")) {
        return i64::from_str_radix(hex, 16).ok().map(i64::wrapping_neg);
    }
    if let Some((base_s, digits)) = t.split_once('#') {
        let neg = base_s.starts_with('-');
        let abs_base = base_s
            .strip_prefix('-')
            .or_else(|| base_s.strip_prefix('+'))
            .unwrap_or(base_s);
        if let Ok(base) = abs_base.parse::<u32>() {
            if (2..=64).contains(&base) && !digits.is_empty() {
                let v = parse_base_int(digits, base);
                return Some(if neg { v.wrapping_neg() } else { v });
            }
        }
        return None;
    }
    if contains_bare_arith_ident(t) {
        return None;
    }
    let mut shell = ShellState::default();
    let mut parser = ArithParser::new(t, &mut shell, 0);
    let val = parser.parse_comma();
    parser.skip_ws();
    if parser.pos == parser.src.len() {
        Some(val)
    } else {
        None
    }
}

fn parse_int_pair(a: &str, b: &str) -> Option<(i64, i64)> {
    let x = parse_test_int_operand(a)?;
    let y = parse_test_int_operand(b)?;
    Some((x, y))
}

fn trim_trailing_newlines(s: &str) -> &str {
    s.trim_end_matches('\n')
}

fn find_arith_double_paren_end(bytes: &[u8], start: usize) -> Option<usize> {
    let mut i = start;
    let mut depth = 0usize;
    let mut in_single = false;
    let mut in_double = false;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\\' && !in_single && i + 1 < bytes.len() {
            i += 2;
            continue;
        }
        if b == b'\'' && !in_double {
            in_single = !in_single;
        } else if b == b'"' && !in_single {
            in_double = !in_double;
        } else if !in_single && !in_double {
            if b == b'(' {
                depth += 1;
            } else if b == b')' {
                if depth == 0 && i + 1 < bytes.len() && bytes[i + 1] == b')' {
                    return Some(i);
                }
                depth = depth.saturating_sub(1);
            }
        }
        i += 1;
    }
    None
}

fn find_arith_brace_end(bytes: &[u8], start: usize) -> Option<usize> {
    let mut i = start;
    let mut depth = 1usize;
    let mut in_single = false;
    let mut in_double = false;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\\' && !in_single && i + 1 < bytes.len() {
            i += 2;
            continue;
        }
        if b == b'\'' && !in_double {
            in_single = !in_single;
        } else if b == b'"' && !in_single {
            in_double = !in_double;
        } else if !in_single && !in_double {
            if b == b'{' {
                depth += 1;
            } else if b == b'}' {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
            }
        }
        i += 1;
    }
    None
}

struct ArithParser<'a> {
    src: &'a [u8],
    pos: usize,
    shell: &'a mut ShellState,
    depth: usize,
}

impl<'a> ArithParser<'a> {
    fn new(input: &'a str, shell: &'a mut ShellState, depth: usize) -> Self {
        Self {
            src: input.as_bytes(),
            pos: 0,
            shell,
            depth,
        }
    }

    fn skip_ws(&mut self) {
        while self.pos < self.src.len() && self.src[self.pos].is_ascii_whitespace() {
            self.pos += 1;
        }
    }

    fn starts_with(&mut self, pat: &[u8]) -> bool {
        self.skip_ws();
        self.src[self.pos..].starts_with(pat)
    }

    fn eat(&mut self, pat: &[u8]) -> bool {
        if self.starts_with(pat) {
            self.pos += pat.len();
            true
        } else {
            false
        }
    }

    fn read_var_str(&self, name: &str) -> String {
        self.shell.read_arith_var_str(name)
    }

    fn read_var_i64(&mut self, name: &str) -> i64 {
        let raw = self.read_var_str(name);
        let t = raw.trim();
        if t.is_empty() {
            return 0;
        }
        if let Ok(n) = t.parse::<i64>() {
            return n;
        }
        if self.depth >= 32 {
            return 0;
        }
        self.shell.eval_arith_inner(t, false, self.depth + 1)
    }

    fn eval_arith_param(&mut self, inner: &str) -> String {
        if let Some(target) = inner.strip_prefix('!') {
            return self.shell.get_indirect(target.trim()).unwrap_or_default();
        }
        if let Some((var_name, def_val)) = inner.split_once(":-") {
            let cur = self.read_var_str(var_name.trim());
            if cur.is_empty() {
                return def_val.to_owned();
            }
            return cur;
        }
        if let Some((var_name, def_val)) = inner.split_once(":+") {
            let cur = self.read_var_str(var_name.trim());
            if cur.is_empty() {
                return String::new();
            }
            return def_val.to_owned();
        }
        if let Some((var_name, def_val)) = inner.split_once(":=") {
            let cur = self.read_var_str(var_name.trim());
            if cur.is_empty() {
                self.shell.set_var(var_name.trim(), def_val);
                return def_val.to_owned();
            }
            return cur;
        }
        if let Some((var_name, def_val)) = inner.split_once('=') {
            let vn = var_name.trim();
            if self.shell.get_var(vn).is_none() && std::env::var(vn).is_err() {
                self.shell.set_var(vn, def_val);
                return def_val.to_owned();
            }
            return self.read_var_str(vn);
        }
        if let Some(rest) = inner.strip_prefix('#') {
            if let Some(arr_name) = rest
                .strip_suffix("[@]")
                .or_else(|| rest.strip_suffix("[*]"))
            {
                return self.shell.array_len(arr_name.trim()).to_string();
            }
            return self.read_var_str(rest).chars().count().to_string();
        }
        if let Some(colon_pos) = inner.find(':') {
            let var_name = inner[..colon_pos].trim();
            let slice_spec = &inner[colon_pos + 1..];
            if !slice_spec.starts_with('-')
                && !slice_spec.starts_with('=')
                && !slice_spec.starts_with('+')
                && !slice_spec.starts_with('?')
            {
                let val = self.read_var_str(var_name);
                let mut parts = slice_spec.splitn(2, ':');
                let off_s = parts.next().unwrap_or("0").trim();
                let off = parse_int_str(off_s);
                let chars: Vec<char> = val.chars().collect();
                let start = if off < 0 {
                    chars.len().saturating_sub(off.unsigned_abs() as usize)
                } else {
                    (off as usize).min(chars.len())
                };
                if let Some(len_s) = parts.next() {
                    let len = parse_int_str(len_s.trim());
                    if len <= 0 {
                        return String::new();
                    }
                    let end = start.saturating_add(len as usize).min(chars.len());
                    return chars[start..end].iter().collect();
                }
                return chars[start..].iter().collect();
            }
        }
        if let Some(op_pos) = inner
            .bytes()
            .position(|b| !(b.is_ascii_alphanumeric() || b == b'_'))
        {
            let var_name = &inner[..op_pos];
            let rest = &inner[op_pos..];
            if !var_name.is_empty() {
                if let Some(def_val) = rest.strip_prefix('-') {
                    let vn = var_name.trim();
                    if self.shell.get_var(vn).is_none() && std::env::var(vn).is_err() {
                        return def_val.to_owned();
                    }
                    return self.read_var_str(vn);
                }
                if let Some(alt_val) = rest.strip_prefix('+') {
                    let vn = var_name.trim();
                    if self.shell.get_var(vn).is_none() && std::env::var(vn).is_err() {
                        return String::new();
                    }
                    return alt_val.to_owned();
                }
                if let Some((replace_all, after_slash)) = rest
                    .strip_prefix("//")
                    .map(|r| (true, r))
                    .or_else(|| rest.strip_prefix('/').map(|r| (false, r)))
                {
                    let (pat, repl) = after_slash.split_once('/').unwrap_or((after_slash, ""));
                    let val = self.read_var_str(var_name);
                    return param_replace(&val, pat, repl, replace_all);
                }
                if let Some((pat, is_suffix, longest)) = rest
                    .strip_prefix("##")
                    .map(|p| (p, false, true))
                    .or_else(|| rest.strip_prefix('#').map(|p| (p, false, false)))
                    .or_else(|| rest.strip_prefix("%%").map(|p| (p, true, true)))
                    .or_else(|| rest.strip_prefix('%').map(|p| (p, true, false)))
                {
                    let val = self.read_var_str(var_name);
                    return param_trim(&val, pat, is_suffix, longest);
                }
            }
        }
        self.read_var_str(inner)
    }

    fn write_var_i64(&mut self, name: &str, val: i64) -> i64 {
        self.shell.vars.insert(name.to_owned(), val.to_string());
        val
    }

    fn parse_comma(&mut self) -> i64 {
        let mut val = self.parse_assign();
        while self.eat(b",") {
            val = self.parse_assign();
        }
        val
    }

    fn parse_assign(&mut self) -> i64 {
        self.skip_ws();
        let saved = self.pos;
        if let Some(name) = self.try_parse_bare_ident() {
            let op = if self.eat(b"=") && !self.src.get(self.pos).is_some_and(|&b| b == b'=') {
                Some("=")
            } else if self.eat(b"+=") {
                Some("+=")
            } else if self.eat(b"-=") {
                Some("-=")
            } else if self.eat(b"*=") {
                Some("*=")
            } else if self.eat(b"/=") {
                Some("/=")
            } else if self.eat(b"%=") {
                Some("%=")
            } else {
                None
            };
            if let Some(op) = op {
                let rhs = self.parse_assign();
                let cur = self.read_var_i64(&name);
                let next = match op {
                    "=" => rhs,
                    "+=" => cur.wrapping_add(rhs),
                    "-=" => cur.wrapping_sub(rhs),
                    "*=" => cur.wrapping_mul(rhs),
                    "/=" => {
                        if rhs == 0 {
                            0
                        } else {
                            cur.wrapping_div(rhs)
                        }
                    }
                    "%=" => {
                        if rhs == 0 {
                            0
                        } else {
                            cur.wrapping_rem(rhs)
                        }
                    }
                    _ => rhs,
                };
                return self.write_var_i64(&name, next);
            }
        }
        self.pos = saved;
        self.parse_ternary()
    }

    fn skip_ternary_branch(&mut self, stop_on_colon: bool) {
        let mut depth = 0usize;
        while self.pos < self.src.len() {
            let b = self.src[self.pos];
            if b == b'(' {
                depth += 1;
            } else if b == b')' {
                if depth == 0 {
                    break;
                }
                depth -= 1;
            } else if depth == 0 && (b == b',' || (stop_on_colon && b == b':')) {
                break;
            }
            self.pos += 1;
        }
    }

    fn parse_ternary(&mut self) -> i64 {
        let cond = self.parse_log_or();
        if self.eat(b"?") {
            if cond != 0 {
                let then_v = self.parse_comma();
                if self.eat(b":") {
                    self.skip_ternary_branch(false);
                }
                then_v
            } else {
                self.skip_ternary_branch(true);
                let _ = self.eat(b":");
                self.parse_ternary()
            }
        } else {
            cond
        }
    }

    fn parse_log_or(&mut self) -> i64 {
        let mut lhs = self.parse_log_and();
        while self.eat(b"||") {
            let rhs = self.parse_log_and();
            lhs = i64::from(lhs != 0 || rhs != 0);
        }
        lhs
    }

    fn parse_log_and(&mut self) -> i64 {
        let mut lhs = self.parse_bit_or();
        while self.eat(b"&&") {
            let rhs = self.parse_bit_or();
            lhs = i64::from(lhs != 0 && rhs != 0);
        }
        lhs
    }

    fn parse_bit_or(&mut self) -> i64 {
        let mut lhs = self.parse_bit_xor();
        while self.starts_with(b"|") && !self.starts_with(b"||") {
            self.pos += 1;
            let rhs = self.parse_bit_xor();
            lhs |= rhs;
        }
        lhs
    }

    fn parse_bit_xor(&mut self) -> i64 {
        let mut lhs = self.parse_bit_and();
        while self.eat(b"^") {
            let rhs = self.parse_bit_and();
            lhs ^= rhs;
        }
        lhs
    }

    fn parse_bit_and(&mut self) -> i64 {
        let mut lhs = self.parse_eq();
        while self.starts_with(b"&") && !self.starts_with(b"&&") {
            self.pos += 1;
            let rhs = self.parse_eq();
            lhs &= rhs;
        }
        lhs
    }

    fn parse_eq(&mut self) -> i64 {
        let mut lhs = self.parse_rel();
        loop {
            if self.eat(b"==") {
                let rhs = self.parse_rel();
                lhs = i64::from(lhs == rhs);
            } else if self.eat(b"!=") {
                let rhs = self.parse_rel();
                lhs = i64::from(lhs != rhs);
            } else {
                break;
            }
        }
        lhs
    }

    fn parse_rel(&mut self) -> i64 {
        let mut lhs = self.parse_shift();
        loop {
            if self.eat(b"<=") {
                let rhs = self.parse_shift();
                lhs = i64::from(lhs <= rhs);
            } else if self.eat(b">=") {
                let rhs = self.parse_shift();
                lhs = i64::from(lhs >= rhs);
            } else if self.starts_with(b"<") && !self.starts_with(b"<<") {
                self.pos += 1;
                let rhs = self.parse_shift();
                lhs = i64::from(lhs < rhs);
            } else if self.starts_with(b">") && !self.starts_with(b">>") {
                self.pos += 1;
                let rhs = self.parse_shift();
                lhs = i64::from(lhs > rhs);
            } else {
                break;
            }
        }
        lhs
    }

    fn parse_shift(&mut self) -> i64 {
        let mut lhs = self.parse_add();
        loop {
            if self.eat(b"<<") {
                let rhs = self.parse_add();
                lhs = lhs.wrapping_shl((rhs & 63) as u32);
            } else if self.eat(b">>") {
                let rhs = self.parse_add();
                lhs = lhs.wrapping_shr((rhs & 63) as u32);
            } else {
                break;
            }
        }
        lhs
    }

    fn parse_add(&mut self) -> i64 {
        let mut lhs = self.parse_mul();
        loop {
            if self.starts_with(b"+") && !self.starts_with(b"++") && !self.starts_with(b"+=") {
                self.pos += 1;
                let rhs = self.parse_mul();
                lhs = lhs.wrapping_add(rhs);
            } else if self.starts_with(b"-") && !self.starts_with(b"--") && !self.starts_with(b"-=")
            {
                self.pos += 1;
                let rhs = self.parse_mul();
                lhs = lhs.wrapping_sub(rhs);
            } else {
                break;
            }
        }
        lhs
    }

    fn parse_mul(&mut self) -> i64 {
        let mut lhs = self.parse_unary();
        loop {
            if self.starts_with(b"*") && !self.starts_with(b"*=") {
                self.pos += 1;
                let rhs = self.parse_unary();
                lhs = lhs.wrapping_mul(rhs);
            } else if self.starts_with(b"/") && !self.starts_with(b"/=") {
                self.pos += 1;
                let rhs = self.parse_unary();
                lhs = if rhs == 0 { 0 } else { lhs.wrapping_div(rhs) };
            } else if self.starts_with(b"%") && !self.starts_with(b"%=") {
                self.pos += 1;
                let rhs = self.parse_unary();
                lhs = if rhs == 0 { 0 } else { lhs.wrapping_rem(rhs) };
            } else {
                break;
            }
        }
        lhs
    }

    fn parse_unary(&mut self) -> i64 {
        if self.eat(b"++") {
            if let Some(name) = self.try_parse_bare_ident() {
                let next = self.read_var_i64(&name).wrapping_add(1);
                return self.write_var_i64(&name, next);
            }
            return 0;
        }
        if self.eat(b"--") {
            if let Some(name) = self.try_parse_bare_ident() {
                let next = self.read_var_i64(&name).wrapping_sub(1);
                return self.write_var_i64(&name, next);
            }
            return 0;
        }
        if self.eat(b"+") {
            return self.parse_unary();
        }
        if self.eat(b"-") {
            return self.parse_unary().wrapping_neg();
        }
        if self.eat(b"!") {
            return i64::from(self.parse_unary() == 0);
        }
        if self.eat(b"~") {
            return !self.parse_unary();
        }
        self.parse_primary()
    }

    fn parse_primary(&mut self) -> i64 {
        if self.eat(b"(") {
            let val = self.parse_comma();
            let _ = self.eat(b")");
            return val;
        }

        self.skip_ws();
        if self.pos >= self.src.len() {
            return 0;
        }

        // `${#arr[@]}` / `${#arr[*]}` / `${#var}` / `${var:off:len}` / `${var}`
        if self.src[self.pos..].starts_with(b"${") {
            self.pos += 2;
            if let Some(rel_end) = self.src[self.pos..].iter().position(|&b| b == b'}') {
                let inner = std::str::from_utf8(&self.src[self.pos..self.pos + rel_end])
                    .unwrap_or("")
                    .trim();
                self.pos += rel_end + 1;
                let expanded = self.eval_arith_param(inner);
                return parse_int_str(&expanded);
            }
            return 0;
        }

        // `$var` or `$1`..`$9` or `$_`
        if self.src[self.pos] == b'$' {
            self.pos += 1;
            if self.pos < self.src.len() && self.src[self.pos].is_ascii_digit() {
                let d = self.src[self.pos] as char;
                self.pos += 1;
                let name = d.to_string();
                return self.read_var_i64(&name);
            }
            if let Some(name) = self.try_parse_bare_ident() {
                return self.read_var_i64(&name);
            }
            return 0;
        }

        // Integer literal (`base#digits`, hex `0x...`, or decimal)
        if self.src[self.pos].is_ascii_digit() {
            let start = self.pos;
            while self.pos < self.src.len()
                && (self.src[self.pos].is_ascii_alphanumeric() || self.src[self.pos] == b'_')
            {
                self.pos += 1;
            }
            if self.pos < self.src.len() && self.src[self.pos] == b'#' {
                let base_str = std::str::from_utf8(&self.src[start..self.pos]).unwrap_or("10");
                let base = base_str.parse::<u32>().unwrap_or(10);
                self.pos += 1;
                let digits_str = if self.src[self.pos..].starts_with(b"${") {
                    self.pos += 2;
                    if let Some(rel_end) = self.src[self.pos..].iter().position(|&b| b == b'}') {
                        let inner = std::str::from_utf8(&self.src[self.pos..self.pos + rel_end])
                            .unwrap_or("")
                            .trim();
                        self.pos += rel_end + 1;
                        self.eval_arith_param(inner)
                    } else {
                        String::new()
                    }
                } else if self.src[self.pos..].starts_with(b"$") {
                    self.pos += 1;
                    if let Some(name) = self.try_parse_bare_ident() {
                        self.read_var_str(&name)
                    } else {
                        String::new()
                    }
                } else {
                    let d_start = self.pos;
                    while self.pos < self.src.len()
                        && (self.src[self.pos].is_ascii_alphanumeric()
                            || self.src[self.pos] == b'_'
                            || self.src[self.pos] == b'@')
                    {
                        self.pos += 1;
                    }
                    std::str::from_utf8(&self.src[d_start..self.pos])
                        .unwrap_or("0")
                        .to_owned()
                };
                return parse_base_int(&digits_str, base);
            }
            let tok = std::str::from_utf8(&self.src[start..self.pos]).unwrap_or("0");
            return parse_int_str(tok);
        }

        // Bare identifier (with optional `[idx]` array subscript or postfix `++` / `--`)
        if let Some(name) = self.try_parse_bare_ident() {
            if self.eat(b"[") {
                let idx_val = self.parse_comma();
                let _ = self.eat(b"]");
                if idx_val < 0 {
                    return 0;
                }
                let cur = self
                    .shell
                    .get_array_elem(&name, idx_val as usize)
                    .trim()
                    .parse::<i64>()
                    .unwrap_or(0);
                if self.eat(b"++") {
                    self.shell.set_array_elem(
                        &name,
                        idx_val as usize,
                        cur.wrapping_add(1).to_string(),
                    );
                } else if self.eat(b"--") {
                    self.shell.set_array_elem(
                        &name,
                        idx_val as usize,
                        cur.wrapping_sub(1).to_string(),
                    );
                }
                return cur;
            }
            let cur = self.read_var_i64(&name);
            if self.eat(b"++") {
                self.write_var_i64(&name, cur.wrapping_add(1));
            } else if self.eat(b"--") {
                self.write_var_i64(&name, cur.wrapping_sub(1));
            }
            return cur;
        }

        self.pos += 1;
        0
    }

    fn try_parse_bare_ident(&mut self) -> Option<String> {
        self.skip_ws();
        let start = self.pos;
        if start < self.src.len()
            && (self.src[start].is_ascii_alphabetic() || self.src[start] == b'_')
        {
            self.pos += 1;
            while self.pos < self.src.len()
                && (self.src[self.pos].is_ascii_alphanumeric() || self.src[self.pos] == b'_')
            {
                self.pos += 1;
            }
            let name = std::str::from_utf8(&self.src[start..self.pos]).ok()?;
            return Some(name.to_owned());
        }
        None
    }
}

fn parse_printf_int(arg: &str) -> i64 {
    if let Some(rest) = arg.strip_prefix('\'').or_else(|| arg.strip_prefix('"')) {
        return rest.bytes().next().map_or(0, |b| b as i64);
    }
    parse_int_str(arg)
}

fn push_char_utf8(out: &mut Vec<u8>, ch: char) {
    let mut buf = [0u8; 4];
    out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
}

fn unescape_bash_bytes(s: &str, stop_on_c: bool, echo_octal_zero: bool) -> (Vec<u8>, bool) {
    let mut out = Vec::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('n') => out.push(b'\n'),
                Some('t') => out.push(b'\t'),
                Some('r') => out.push(b'\r'),
                Some('\\') => out.push(b'\\'),
                Some('a') => out.push(0x07),
                Some('b') => out.push(0x08),
                Some('f') => out.push(0x0c),
                Some('v') => out.push(0x0b),
                Some('e') | Some('E') => out.push(0x1b),
                Some('c') if stop_on_c => return (out, true),
                Some('x') => {
                    let mut hex = String::new();
                    for _ in 0..2 {
                        if let Some(&nc) = chars.peek() {
                            if nc.is_ascii_hexdigit() {
                                hex.push(nc);
                                chars.next();
                            } else {
                                break;
                            }
                        }
                    }
                    if let Ok(v) = u8::from_str_radix(&hex, 16) {
                        out.push(v);
                    } else {
                        out.extend_from_slice(b"\\x");
                    }
                }
                Some('0') if echo_octal_zero => {
                    let mut oct = String::new();
                    for _ in 0..3 {
                        if let Some(&nc) = chars.peek() {
                            if ('0'..='7').contains(&nc) {
                                oct.push(nc);
                                chars.next();
                            } else {
                                break;
                            }
                        }
                    }
                    let v = if oct.is_empty() {
                        0
                    } else {
                        u8::from_str_radix(&oct, 8).unwrap_or(0)
                    };
                    out.push(v);
                }
                Some(d @ '0'..='7') if !echo_octal_zero => {
                    let mut oct = String::from(d);
                    for _ in 0..2 {
                        if let Some(&nc) = chars.peek() {
                            if ('0'..='7').contains(&nc) {
                                oct.push(nc);
                                chars.next();
                            } else {
                                break;
                            }
                        }
                    }
                    if let Ok(v) = u8::from_str_radix(&oct, 8) {
                        out.push(v);
                    }
                }
                Some(other) => {
                    out.push(b'\\');
                    push_char_utf8(&mut out, other);
                }
                None => out.push(b'\\'),
            }
        } else {
            push_char_utf8(&mut out, c);
        }
    }
    (out, false)
}

fn format_strftime(fmt: &str, epoch_opt: Option<i64>, start_epoch: i64) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let ts = match epoch_opt {
        None | Some(-1) => now,
        Some(-2) => start_epoch,
        Some(v) => v,
    };
    #[cfg(unix)]
    {
        let t = ts as libc::time_t;
        let mut tm: libc::tm = unsafe { std::mem::zeroed() };
        unsafe extern "C" {
            fn tzset();
        }
        unsafe {
            tzset();
            libc::localtime_r(&t, &mut tm);
        }
        let c_fmt = std::ffi::CString::new(fmt).unwrap_or_default();
        let mut buf = vec![0u8; 256];
        let n = unsafe {
            libc::strftime(
                buf.as_mut_ptr().cast::<libc::c_char>(),
                buf.len(),
                c_fmt.as_ptr(),
                &tm,
            )
        };
        if n > 0 {
            return String::from_utf8_lossy(&buf[..n]).into_owned();
        }
    }
    let _ = ts;
    String::new()
}

fn format_bash_printf(fmt: &str, args: &[&str], arg_i: &mut usize, start_epoch: i64) -> Vec<u8> {
    let bytes = fmt.as_bytes();
    let mut out = Vec::with_capacity(fmt.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            let mut j = i + 1;
            if j < bytes.len() {
                if bytes[j] == b'x' {
                    j += 1;
                    while j < bytes.len() && j < i + 4 && bytes[j].is_ascii_hexdigit() {
                        j += 1;
                    }
                } else if (b'0'..=b'7').contains(&bytes[j]) {
                    j += 1;
                    while j < bytes.len() && j < i + 4 && (b'0'..=b'7').contains(&bytes[j]) {
                        j += 1;
                    }
                } else {
                    j += 1;
                }
            }
            let (unesc, _) = unescape_bash_bytes(&fmt[i..j], false, false);
            out.extend_from_slice(&unesc);
            i = j;
            continue;
        }
        if bytes[i] != b'%' {
            let ch = fmt[i..].chars().next().expect("valid utf8");
            push_char_utf8(&mut out, ch);
            i += ch.len_utf8();
            continue;
        }
        i += 1;
        if i < bytes.len() && bytes[i] == b'%' {
            out.push(b'%');
            i += 1;
            continue;
        }
        // `%(fmt)T`
        if i < bytes.len() && bytes[i] == b'(' {
            if let Some(close_rel) = fmt[i + 1..].find(")T") {
                let tfmt = &fmt[i + 1..i + 1 + close_rel];
                let epoch_opt = if *arg_i < args.len() {
                    let s = args[*arg_i];
                    *arg_i += 1;
                    if s.is_empty() {
                        None
                    } else {
                        Some(parse_printf_int(s))
                    }
                } else {
                    None
                };
                out.extend_from_slice(format_strftime(tfmt, epoch_opt, start_epoch).as_bytes());
                i += 1 + close_rel + 2;
                continue;
            }
        }
        // Flags
        let mut left_align = false;
        let mut zero_pad = false;
        let mut plus_sign = false;
        let mut space_sign = false;
        while i < bytes.len() && matches!(bytes[i], b'-' | b'0' | b'+' | b' ' | b'#') {
            match bytes[i] {
                b'-' => left_align = true,
                b'0' => zero_pad = true,
                b'+' => plus_sign = true,
                b' ' => space_sign = true,
                _ => {}
            }
            i += 1;
        }
        // Width
        let mut width: Option<usize> = None;
        if i < bytes.len() && bytes[i] == b'*' {
            i += 1;
            let w = if *arg_i < args.len() {
                let v = parse_printf_int(args[*arg_i]);
                *arg_i += 1;
                v
            } else {
                0
            };
            if w < 0 {
                left_align = true;
                width = Some(w.unsigned_abs() as usize);
            } else {
                width = Some(w as usize);
            }
        } else {
            let w_start = i;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
            if i > w_start {
                width = fmt[w_start..i].parse::<usize>().ok();
            }
        }
        // Precision
        let mut precision: Option<usize> = None;
        if i < bytes.len() && bytes[i] == b'.' {
            i += 1;
            if i < bytes.len() && bytes[i] == b'*' {
                i += 1;
                let p = if *arg_i < args.len() {
                    let v = parse_printf_int(args[*arg_i]);
                    *arg_i += 1;
                    v
                } else {
                    0
                };
                precision = Some(p.max(0) as usize);
            } else {
                let p_start = i;
                while i < bytes.len() && bytes[i].is_ascii_digit() {
                    i += 1;
                }
                precision = Some(fmt[p_start..i].parse::<usize>().unwrap_or(0));
            }
        }
        if i >= bytes.len() {
            break;
        }
        let spec = bytes[i] as char;
        i += 1;
        let arg = if *arg_i < args.len() {
            let a = args[*arg_i];
            *arg_i += 1;
            a
        } else {
            ""
        };
        if spec == 'b' {
            let (mut b_bytes, stop) = unescape_bash_bytes(arg, true, false);
            if let Some(p) = precision {
                b_bytes.truncate(p);
            }
            pad_printf_bytes(&mut out, &b_bytes, width, left_align, zero_pad);
            if stop {
                return out;
            }
            continue;
        }
        let rendered = match spec {
            's' => {
                let mut s = arg.to_owned();
                if let Some(p) = precision {
                    s = s.chars().take(p).collect();
                }
                s
            }
            'c' => arg
                .chars()
                .next()
                .map(|c| c.to_string())
                .unwrap_or_default(),
            'd' | 'i' => {
                let v = parse_printf_int(arg);
                let sign = if v < 0 {
                    "-"
                } else if plus_sign {
                    "+"
                } else if space_sign {
                    " "
                } else {
                    ""
                };
                let digits = v.unsigned_abs().to_string();
                format_num_pad(sign, &digits, width, precision, left_align, zero_pad)
            }
            'u' => {
                let v = parse_printf_int(arg) as u64;
                format_num_pad("", &v.to_string(), width, precision, left_align, zero_pad)
            }
            'o' => {
                let v = parse_printf_int(arg) as u64;
                format_num_pad(
                    "",
                    &format!("{v:o}"),
                    width,
                    precision,
                    left_align,
                    zero_pad,
                )
            }
            'x' => {
                let v = parse_printf_int(arg) as u64;
                format_num_pad(
                    "",
                    &format!("{v:x}"),
                    width,
                    precision,
                    left_align,
                    zero_pad,
                )
            }
            'X' => {
                let v = parse_printf_int(arg) as u64;
                format_num_pad(
                    "",
                    &format!("{v:X}"),
                    width,
                    precision,
                    left_align,
                    zero_pad,
                )
            }
            'f' | 'F' => {
                let v = arg.trim().parse::<f64>().unwrap_or(0.0);
                let p = precision.unwrap_or(6);
                format!("{v:.p$}")
            }
            _ => arg.to_owned(),
        };
        if matches!(spec, 's' | 'c' | 'f' | 'F') {
            pad_printf_bytes(&mut out, rendered.as_bytes(), width, left_align, zero_pad);
        } else {
            out.extend_from_slice(rendered.as_bytes());
        }
    }
    out
}

fn pad_printf_bytes(
    out: &mut Vec<u8>,
    bytes: &[u8],
    width: Option<usize>,
    left_align: bool,
    zero_pad: bool,
) {
    let Some(w) = width else {
        out.extend_from_slice(bytes);
        return;
    };
    let len = match std::str::from_utf8(bytes) {
        Ok(s) => s.chars().count(),
        Err(_) => bytes.len(),
    };
    if len >= w {
        out.extend_from_slice(bytes);
        return;
    }
    let pad_byte = if zero_pad && !left_align { b'0' } else { b' ' };
    let pad_len = w - len;
    if left_align {
        out.extend_from_slice(bytes);
        out.resize(out.len() + pad_len, pad_byte);
    } else {
        out.resize(out.len() + pad_len, pad_byte);
        out.extend_from_slice(bytes);
    }
}

fn format_num_pad(
    sign: &str,
    digits: &str,
    width: Option<usize>,
    precision: Option<usize>,
    left_align: bool,
    zero_pad: bool,
) -> String {
    let prec_digits = match precision {
        Some(p) if digits.len() < p => {
            let z: String = std::iter::repeat_n('0', p - digits.len()).collect();
            format!("{z}{digits}")
        }
        _ => digits.to_owned(),
    };
    let total_len = sign.len() + prec_digits.len();
    let Some(w) = width else {
        return format!("{sign}{prec_digits}");
    };
    if total_len >= w {
        return format!("{sign}{prec_digits}");
    }
    let pad_len = w - total_len;
    if zero_pad && !left_align && precision.is_none() {
        let z: String = std::iter::repeat_n('0', pad_len).collect();
        format!("{sign}{z}{prec_digits}")
    } else {
        let sp: String = std::iter::repeat_n(' ', pad_len).collect();
        if left_align {
            format!("{sign}{prec_digits}{sp}")
        } else {
            format!("{sp}{sign}{prec_digits}")
        }
    }
}

fn parse_base_int(digits: &str, base: u32) -> i64 {
    if !(2..=64).contains(&base) {
        return 0;
    }
    let mut acc: i64 = 0;
    for b in digits.trim().bytes() {
        let d = match b {
            b'0'..=b'9' => (b - b'0') as u32,
            b'a'..=b'z' => (b - b'a' + 10) as u32,
            b'A'..=b'Z' => (b - b'A' + (if base <= 36 { 10 } else { 36 })) as u32,
            b'@' => 62,
            b'_' => 63,
            _ => return 0,
        };
        if d >= base {
            return 0;
        }
        acc = acc.wrapping_mul(base as i64).wrapping_add(d as i64);
    }
    acc
}

fn parse_int_str(s: &str) -> i64 {
    let t = s.trim();
    if let Some(hex) = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
        i64::from_str_radix(hex, 16).unwrap_or(0)
    } else if let Some((base_s, digits)) = t.split_once('#') {
        if let Ok(base) = base_s.parse::<u32>() {
            parse_base_int(digits, base)
        } else {
            0
        }
    } else {
        t.parse::<i64>().unwrap_or(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_subst_captures_and_trims() {
        let out = command_subst("printf", &["hello\n\n"]).expect("printf");
        assert_eq!(out, "hello");
    }

    #[test]
    fn run_pipeline_pipes_and_reaps() {
        let out = run_pipeline(&[("printf", &["hello\n"]), ("tr", &["a-z", "A-Z"])])
            .expect("pipeline should succeed");
        assert!(out.success);
        assert_eq!(out.exit_code, 0);
        assert_eq!(out.stdout, "HELLO\n");

        let subst = run_pipeline_subst(&[("printf", &["world\n"]), ("tr", &["a-z", "A-Z"])])
            .expect("pipeline subst");
        assert_eq!(subst, "WORLD");
        assert!(run_pipeline_ok(&[("true", &[])]));
    }

    #[test]
    fn run_command_and_exec_ok() {
        let status = run_command("true", &[]).expect("run true");
        assert!(status.success());
        assert!(exec_ok("true", &[]));
        assert!(!exec_ok("false", &[]));
    }

    #[test]
    fn file_and_dir_tests() {
        let dir = std::env::temp_dir();
        let dir_str = dir.to_str().expect("temp_dir utf8");
        assert!(test_dir(dir_str));
        assert!(test_exists(dir_str));
        assert!(!test_file(dir_str));

        let file_path = dir.join("bash2rust_runtime_test_file.txt");
        fs::write(&file_path, "data").expect("write temp file");
        let file_str = file_path.to_str().expect("file utf8");

        assert!(test_file(file_str));
        assert!(test_exists(file_str));
        assert!(test_non_empty_file(file_str));
        assert!(test_readable(file_str));
        assert!(!test_dir(file_str));

        let _ = fs::remove_file(&file_path);
        assert!(!test_exists(file_str));
    }

    #[test]
    fn string_and_int_tests() {
        assert!(test_str_non_empty("abc"));
        assert!(test_str_empty(""));
        assert!(test_str_eq("a", "a"));
        assert!(test_str_ne("a", "b"));
        assert!(test_int_eq("42", "42"));
        assert!(test_int_lt("3", "10"));
        assert!(test_int_ge("10", "10"));
        assert!(!test_int_eq("abc", "10"));
    }

    #[test]
    fn get_env_and_redirections_work() {
        assert_eq!(get_env("BASH2RUST_DEFINITELY_UNSET_VAR_12345"), "");
        std::env::set_var("BASH2RUST_TEST_ENV_VAR", "hello_env");
        assert_eq!(get_env("BASH2RUST_TEST_ENV_VAR"), "hello_env");
        std::env::remove_var("BASH2RUST_TEST_ENV_VAR");

        let dir = std::env::temp_dir();
        let out_path = dir.join("bash2rust_redir_out.txt");
        let out_str = out_path.to_str().expect("utf8");

        // Truncate `>`
        let status1 = run_command_with_redirects(
            "printf",
            &["line1\n"],
            &[],
            &[RedirectSpec {
                fd: 1,
                mode: RedirectMode::OutputTruncate(out_str),
            }],
        )
        .expect("redirect >");
        assert!(status1.success());

        // Append `>>`
        let status2 = run_command_with_redirects(
            "printf",
            &["line2\n"],
            &[],
            &[RedirectSpec {
                fd: 1,
                mode: RedirectMode::OutputAppend(out_str),
            }],
        )
        .expect("redirect >>");
        assert!(status2.success());

        let contents = fs::read_to_string(&out_path).expect("read out");
        assert_eq!(contents, "line1\nline2\n");

        // Input `<` + `2>&1` into a second file
        let out2_path = dir.join("bash2rust_redir_in_out.txt");
        let out2_str = out2_path.to_str().expect("utf8");
        let status3 = run_command_with_redirects(
            "cat",
            &[],
            &[],
            &[
                RedirectSpec {
                    fd: 0,
                    mode: RedirectMode::Input(out_str),
                },
                RedirectSpec {
                    fd: 1,
                    mode: RedirectMode::OutputTruncate(out2_str),
                },
                RedirectSpec {
                    fd: 2,
                    mode: RedirectMode::DupOutput { target_fd: 1 },
                },
            ],
        )
        .expect("redirect < and 2>&1");
        assert!(status3.success());
        assert_eq!(
            fs::read_to_string(&out2_path).expect("read out2"),
            "line1\nline2\n"
        );

        let _ = fs::remove_file(&out_path);
        let _ = fs::remove_file(&out2_path);

        // `2>&1` without stdout redirected to a file (exercises `io::pipe()` branch).
        let status4 = run_command_with_redirects(
            "true",
            &[],
            &[],
            &[RedirectSpec {
                fd: 2,
                mode: RedirectMode::DupOutput { target_fd: 1 },
            }],
        )
        .expect("redirect 2>&1 pipe");
        assert!(status4.success());
    }

    #[test]
    fn split_words_posix_ifs_rules() {
        assert_eq!(
            split_words("alpha beta gamma", None),
            vec!["alpha", "beta", "gamma"]
        );
        assert_eq!(split_words("", None), Vec::<String>::new());
        assert_eq!(split_words("   \t\n  ", None), Vec::<String>::new());
        assert_eq!(split_words("   a   b   ", None), vec!["a", "b"]);
        assert_eq!(
            split_words("one:two::four", Some(":")),
            vec!["one", "two", "", "four"]
        );
        assert_eq!(split_words("a : b", Some(": ")), vec!["a", "b"]);
        assert_eq!(split_words("a:b", Some("")), vec!["a:b"]);
        assert_eq!(split_words("", Some("")), Vec::<String>::new());
    }

    #[test]
    fn expand_glob_posix_rules() {
        let dir = std::env::temp_dir().join(format!(
            "bash2rust_glob_test_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("time")
                .as_nanos()
        ));
        fs::create_dir_all(&dir).expect("mkdir");
        for name in [
            "a1.txt",
            "a2.txt",
            "b10.txt",
            "file1.dat",
            "file2.dat",
            "file9.dat",
            ".hidden.dat",
        ] {
            fs::write(dir.join(name), "").expect("touch");
        }
        let d = dir.to_str().expect("utf8");

        assert_eq!(
            expand_glob(&format!("{d}/a?.txt")),
            vec![format!("{d}/a1.txt"), format!("{d}/a2.txt")]
        );
        assert_eq!(
            expand_glob(&format!("{d}/*.txt")),
            vec![
                format!("{d}/a1.txt"),
                format!("{d}/a2.txt"),
                format!("{d}/b10.txt")
            ]
        );
        assert_eq!(
            expand_glob(&format!("{d}/file[12].dat")),
            vec![format!("{d}/file1.dat"), format!("{d}/file2.dat")]
        );
        assert_eq!(
            expand_glob(&format!("{d}/file[!19].dat")),
            vec![format!("{d}/file2.dat")]
        );
        assert_eq!(
            expand_glob(&format!("{d}/*.dat")),
            vec![
                format!("{d}/file1.dat"),
                format!("{d}/file2.dat"),
                format!("{d}/file9.dat")
            ]
        );
        assert_eq!(
            expand_glob(&format!("{d}/.*.dat")),
            vec![format!("{d}/.hidden.dat")]
        );
        assert_eq!(
            expand_glob(&format!("{d}/no_such_*.xyz")),
            vec![format!("{d}/no_such_*.xyz")]
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn shell_state_apply_set_flags_works() {
        let mut shell = ShellState::default();
        assert!(!shell.errexit && !shell.nounset && !shell.pipefail);

        shell.apply_set_flags(&["-euo", "pipefail"]);
        assert!(shell.errexit && shell.nounset && shell.pipefail);

        shell.apply_set_flags(&["+e", "+o", "pipefail"]);
        assert!(!shell.errexit && shell.nounset && !shell.pipefail);

        shell.apply_set_flags(&["-o", "errexit", "+u"]);
        assert!(shell.errexit && !shell.nounset && !shell.pipefail);
    }

    #[test]
    fn pattern_match_case_rules() {
        assert!(pattern_match("*.rs", "main.rs"));
        assert!(!pattern_match("*.rs", "main.sh"));
        assert!(pattern_match("*", ".hidden"));
        assert!(pattern_match("err_*", "err_timeout"));
        assert!(pattern_match("file[12].dat", "file2.dat"));
        assert!(!pattern_match("file[12].dat", "file3.dat"));
        assert!(pattern_match("a?c", "abc"));
    }

    #[test]
    fn shell_state_arith_and_var_array_helpers_work() {
        let mut sh = ShellState::default();
        sh.set_var("x", "10");
        sh.set_var("y", "3");
        assert_eq!(sh.eval_arith("x * 2 + y"), 23);
        assert_eq!(sh.eval_arith("0x10 + 5"), 21);
        assert_eq!(sh.eval_arith("x += 5, ++x"), 16);
        assert_eq!(sh.get_var("x"), Some("16"));
        assert_eq!(sh.eval_arith("y > 2 ? 42 : 99"), 42);
        assert_eq!(sh.eval_arith("10 / 0"), 0);

        sh.set_array("arr", vec!["a".to_owned(), "b".to_owned(), "c".to_owned()]);
        assert_eq!(sh.eval_arith("${#arr[@]}"), 3);
        assert_eq!(sh.get_array_elem("arr", 1), "b");
        sh.set_array_elem("arr", 4, "e");
        assert_eq!(sh.array_len("arr"), 5);
        assert_eq!(sh.get_array_elem("arr", 3), "");
    }

    #[test]
    fn extended_test_helpers_work() {
        assert!(test_regex_match("err_404_not_found", r"^err_[0-9]+"));
        assert!(!test_regex_match("ok_200", r"^err_[0-9]+"));
        let _ = test_fd_terminal("1");
        assert!(!test_fd_terminal("99"));
    }

    #[test]
    fn shell_state_capture_and_stdin_override_work() {
        let mut sh = ShellState::default();
        sh.push_stdout_capture();
        let rc = sh
            .run_command("printf", &["hello\nworld\n"])
            .expect("capture printf");
        assert_eq!(rc, 0);
        assert_eq!(sh.pop_stdout_capture(), "hello\nworld");

        sh.push_stdin_override(b"alpha\nbeta\n".to_vec());
        sh.push_stdout_capture();
        let rc2 = sh
            .run_command("tr", &["a-z", "A-Z"])
            .expect("stdin_override tr");
        assert_eq!(rc2, 0);
        assert_eq!(sh.pop_stdout_capture(), "ALPHA\nBETA");
    }

    #[test]
    fn builtin_umask_octal_symbolic_and_invalid() {
        let saved = current_umask();
        let mut sh = ShellState::default();

        assert_eq!(sh.run_command("umask", &["027"]).unwrap(), 0);
        sh.push_stdout_capture();
        assert_eq!(sh.run_command("umask", &[]).unwrap(), 0);
        assert_eq!(sh.pop_stdout_capture(), "0027");

        sh.push_stdout_capture();
        assert_eq!(sh.run_command("umask", &["-p"]).unwrap(), 0);
        assert_eq!(sh.pop_stdout_capture(), "umask 0027");

        sh.push_stdout_capture();
        assert_eq!(sh.run_command("umask", &["-S"]).unwrap(), 0);
        assert_eq!(sh.pop_stdout_capture(), "u=rwx,g=rx,o=");

        assert_eq!(sh.run_command("umask", &["u=rwx,g=rx,o=rx"]).unwrap(), 0);
        sh.push_stdout_capture();
        assert_eq!(sh.run_command("umask", &[]).unwrap(), 0);
        assert_eq!(sh.pop_stdout_capture(), "0022");

        assert_eq!(sh.run_command("umask", &["0999"]).unwrap(), 1);

        set_current_umask(saved);
    }

    #[test]
    fn builtin_dispatch_colon_true_false_command_and_type() {
        let mut sh = ShellState::default();
        assert_eq!(sh.run_command(":", &["ignored"]).unwrap(), 0);
        assert_eq!(sh.run_command("true", &[]).unwrap(), 0);
        assert_eq!(sh.run_command("false", &[]).unwrap(), 1);
        assert!(exec_ok(":", &[]));
        assert!(exec_ok("true", &[]));
        assert!(!exec_ok("false", &[]));

        sh.push_stdout_capture();
        assert_eq!(sh.run_command("command", &["-v", "umask"]).unwrap(), 0);
        assert_eq!(sh.pop_stdout_capture(), "umask");

        sh.push_stdout_capture();
        assert_eq!(sh.run_command("command", &["-V", "true"]).unwrap(), 0);
        assert_eq!(sh.pop_stdout_capture(), "true is a shell builtin");

        assert_eq!(
            sh.run_command("command", &["-v", "__nonexistent_cmd_xyz__"])
                .unwrap(),
            1
        );

        sh.push_stdout_capture();
        assert_eq!(sh.run_command("type", &["-t", "umask"]).unwrap(), 0);
        assert_eq!(sh.pop_stdout_capture(), "builtin");

        sh.sourced_functions
            .insert("dns_mock_add".to_owned(), vec!["return 0".to_owned()]);
        sh.push_stdout_capture();
        assert_eq!(sh.run_command("type", &["-t", "dns_mock_add"]).unwrap(), 0);
        assert_eq!(sh.pop_stdout_capture(), "function");
        sh.push_stdout_capture();
        assert_eq!(
            sh.run_command("command", &["-v", "dns_mock_add"]).unwrap(),
            0
        );
        assert_eq!(sh.pop_stdout_capture(), "dns_mock_add");

        assert_eq!(sh.run_command("let", &["x=42"]).unwrap(), 0);
        assert_eq!(sh.get_var("x"), Some("42"));
        assert_eq!(sh.run_command("let", &["x=0"]).unwrap(), 1);
    }

    #[test]
    fn builtin_read_stdin_override_and_multi_vars() {
        let mut sh = ShellState::default();
        sh.push_stdin_override(b"alpha beta gamma\nsecond\n".to_vec());

        assert_eq!(sh.run_command("read", &["-r", "a", "b"]).unwrap(), 0);
        assert_eq!(sh.get_var("a"), Some("alpha"));
        assert_eq!(sh.get_var("b"), Some("beta gamma"));

        assert_eq!(sh.run_command("read", &["-r"]).unwrap(), 0);
        assert_eq!(sh.get_var("REPLY"), Some("second"));

        assert_eq!(sh.run_command("read", &["-r", "eof_var"]).unwrap(), 1);
        assert_eq!(sh.get_var("eof_var"), Some(""));
    }

    #[test]
    fn special_vars_and_fd_swap_capture_work() {
        let mut sh = ShellState {
            nounset: true,
            ..ShellState::default()
        };
        assert!(!sh.get_var_or_env_checked("EUID", "t.sh", 1).is_empty());
        assert!(!sh.get_var_or_env_checked("UID", "t.sh", 2).is_empty());
        assert!(!sh.get_var_or_env_checked("PPID", "t.sh", 3).is_empty());
        assert!(!sh.get_var_or_env_checked("HOSTNAME", "t.sh", 4).is_empty());
        assert!(!sh.get_var_or_env_checked("OSTYPE", "t.sh", 5).is_empty());
        let r: u32 = sh
            .get_var_or_env_checked("RANDOM", "t.sh", 6)
            .parse()
            .unwrap();
        assert!(r < 32768);
        assert_eq!(sh.get_var_or_env_checked("LINENO", "t.sh", 42), "42");
        sh.set_var("SECONDS", "10");
        let s: i64 = sh
            .get_var_or_env_checked("SECONDS", "t.sh", 7)
            .parse()
            .unwrap();
        assert!(s >= 10);

        let out = sh
            .command_subst_with_redirects(
                "sh",
                &["-c", "echo stdout_msg; echo stderr_msg >&2; exit 3"],
                &[
                    RedirectSpec {
                        fd: 3,
                        mode: RedirectMode::DupOutput { target_fd: 1 },
                    },
                    RedirectSpec {
                        fd: 1,
                        mode: RedirectMode::OutputTruncate("/dev/null"),
                    },
                    RedirectSpec {
                        fd: 2,
                        mode: RedirectMode::DupOutput { target_fd: 3 },
                    },
                    RedirectSpec {
                        fd: 3,
                        mode: RedirectMode::CloseFd,
                    },
                ],
            )
            .unwrap();
        assert_eq!(out, "stderr_msg");
        assert_eq!(sh.last_status, 3);
    }

    #[test]
    fn source_file_circular_guard_and_nameref_declare_n() {
        let dir = std::env::temp_dir().join(format!("bash2rust_src_cyc_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let a = dir.join("a.sh");
        let b = dir.join("b.sh");
        std::fs::write(&a, format!("A=1\nsource {}\n", b.display())).unwrap();
        std::fs::write(&b, format!("B=2\nsource {}\n", a.display())).unwrap();

        let mut sh = ShellState::default();
        let rc = sh.source_file(a.to_str().unwrap(), &[]).unwrap();
        assert_eq!(rc, 1);
        assert_eq!(sh.get_var("A"), Some("1"));
        assert_eq!(sh.get_var("B"), Some("2"));
        assert!(sh.source_stack.is_empty());

        let redir_rc = sh
            .run_command_with_redirects(
                "source",
                &[a.to_str().unwrap()],
                &[],
                &[RedirectSpec {
                    fd: 2,
                    mode: RedirectMode::OutputTruncate("/dev/null"),
                }],
            )
            .unwrap();
        assert_eq!(redir_rc, 1);
        let _ = std::fs::remove_dir_all(&dir);

        sh.set_var("orig", "init");
        assert_eq!(sh.run_command("declare", &["-n", "r=orig"]).unwrap(), 0);
        assert_eq!(sh.get_var("r"), Some("init"));
        sh.set_var("r", "updated");
        assert_eq!(sh.get_var("orig"), Some("updated"));
        assert_eq!(sh.run_command("unset", &["-n", "r"]).unwrap(), 0);
        assert_eq!(sh.get_var("orig"), Some("updated"));
    }

    #[test]
    fn eval_arith_indirect_and_nested_vars() {
        let mut sh = ShellState::default();
        sh.set_var("_m_opts", "40 + 2");
        assert_eq!(sh.eval_arith("$_m_opts"), 42);
        assert_eq!(sh.eval_arith("_m_opts"), 42);

        sh.set_var("a", "10");
        sh.set_var("x", "a + 5");
        assert_eq!(sh.eval_arith("$x * 2"), 20);
        assert_eq!(sh.eval_arith("x * 2"), 30);

        assert_eq!(sh.eval_arith("${unset_v:-10} + 5"), 15);
        sh.set_var("hex", "ff");
        assert_eq!(sh.eval_arith("16#${hex}"), 255);

        sh.set_var("cycle", "cycle");
        assert_eq!(sh.eval_arith("cycle"), 0);
    }

    #[test]
    fn eval_with_redirects_captures_stderr_and_stdout() {
        let mut sh = ShellState::default();
        sh.set_var("cmd", "__nonexistent_cmd_xyz__");
        sh.push_stderr_capture();
        let rc = sh
            .eval_bash_str_with_redirects(
                "type \"$cmd\"",
                &[
                    RedirectSpec {
                        fd: 1,
                        mode: RedirectMode::OutputTruncate("/dev/null"),
                    },
                    RedirectSpec {
                        fd: 2,
                        mode: RedirectMode::DupOutput { target_fd: 1 },
                    },
                ],
            )
            .unwrap();
        let leaked_err = sh.pop_stderr_capture_raw();
        assert_eq!(rc, 1);
        assert!(leaked_err.is_empty(), "stderr leaked: {:?}", leaked_err);

        sh.push_stdout_capture();
        let rc2 = sh
            .eval_bash_str_with_redirects(
                "type \"$cmd\"",
                &[RedirectSpec {
                    fd: 2,
                    mode: RedirectMode::DupOutput { target_fd: 1 },
                }],
            )
            .unwrap();
        let out2 = sh.pop_stdout_capture();
        assert_eq!(rc2, 1);
        assert!(out2.contains("not found"), "expected not found in: {out2}");
    }

    #[test]
    fn default_ifs_and_command_subst_stdin_override_work() {
        let mut sh = ShellState::default();
        assert_eq!(sh.ifs.as_deref(), Some(" \t\n"));
        assert_eq!(sh.get_var("IFS"), Some(" \t\n"));

        let saved_ifs = sh.get_var_or_env_checked("IFS", "t.sh", 1);
        assert_eq!(saved_ifs, " \t\n");
        sh.set_var("IFS", " ");
        assert_eq!(sh.ifs.as_deref(), Some(" "));
        sh.set_var("IFS", saved_ifs);
        assert_eq!(sh.ifs.as_deref(), Some(" \t\n"));
        assert_eq!(
            split_words("curl --silent --user-agent", sh.ifs.as_deref()),
            vec!["curl", "--silent", "--user-agent"]
        );

        // Non-reading command subst (like `xxd --help`) must NOT drain the stage's pipe FD.
        sh.push_stdin_override(b"hello\\/world\n".to_vec());
        let noop = sh.command_subst_with_redirects("true", &[], &[]).unwrap();
        assert_eq!(noop, "");
        let decoded = sh
            .command_subst_with_redirects("sed", &["s#\\\\/#/#g"], &[])
            .unwrap();
        assert_eq!(decoded, "hello/world");

        sh.push_stdin_override(b"abc\n".to_vec());
        let pipe_out = sh.run_pipeline_subst(&[("tr", &["a-z", "A-Z"])]).unwrap();
        assert_eq!(pipe_out, "ABC");

        let out_file = std::env::temp_dir().join(format!(
            "bash2rust_sourced_redir_{}.txt",
            std::process::id()
        ));
        sh.set_var("OUT_F", out_file.to_str().unwrap());
        sh.set_var("VAL", "txt_ok");
        sh.push_stdout_capture();
        let rc_eval = sh
            .eval_bash_str("printf \"%s\" \"$VAL\" > \"$OUT_F\"")
            .unwrap();
        let eval_stdout = sh.pop_stdout_capture();
        assert_eq!(rc_eval, 0);
        assert_eq!(eval_stdout, "");
        assert_eq!(fs::read_to_string(&out_file).unwrap(), "txt_ok");
        let _ = fs::remove_file(&out_file);
    }

    #[test]
    fn kill_builtin_lists_signals() {
        let mut sh = ShellState::default();
        sh.push_stdout_capture();
        assert_eq!(sh.run_command("kill", &["-l"]).unwrap(), 0);
        let list_out = sh.pop_stdout_capture();
        assert!(
            list_out.contains("SIGTERM") && list_out.contains("SIGHUP"),
            "got: {list_out}"
        );
        sh.push_stdout_capture();
        assert_eq!(sh.run_command("kill", &["-l", "15"]).unwrap(), 0);
        assert_eq!(sh.pop_stdout_capture().trim(), "TERM");
        #[cfg(unix)]
        {
            let pid_str = std::process::id().to_string();
            assert_eq!(sh.run_command("kill", &["-0", &pid_str]).unwrap(), 0);
            assert_eq!(
                sh.run_pipeline_inherit_status(
                    &[("kill", &["-l"]), ("grep", &["-q", "SIG"])],
                    false
                )
                .unwrap(),
                0
            );
            assert_eq!(
                sh.run_pipeline_subst(&[("kill", &["-l"]), ("grep", &["-o", "SIGTERM"])])
                    .unwrap(),
                "SIGTERM"
            );
        }
    }

    #[test]
    fn int_vars_read_array_targets_and_sourced_tls_data() {
        let mut sh = ShellState::default();
        assert_eq!(
            sh.run_command("declare", &["-i", "TLS_NR_CIPHERS=0"])
                .unwrap(),
            0
        );
        sh.push_func("outer");
        assert_eq!(sh.run_command("local", &["-i", "i=0"]).unwrap(), 0);
        sh.append_var("i", "1");
        sh.append_var("i", "1");
        assert_eq!(sh.get_var("i"), Some("2"));

        sh.push_func("inner");
        assert_eq!(sh.run_command("local", &["-i", "i=99"]).unwrap(), 0);
        assert_eq!(sh.get_var("i"), Some("99"));
        sh.pop_func();

        assert_eq!(sh.get_var("i"), Some("2"));
        sh.set_var("TLS_NR_CIPHERS", "i");
        assert_eq!(sh.get_var("TLS_NR_CIPHERS"), Some("2"));
        sh.pop_func();
        assert_eq!(sh.get_var("i"), None);

        sh.set_var("i", "1");
        sh.push_stdin_override(b"0x1301 - TLS_AES_256_GCM_SHA384\n".to_vec());
        assert_eq!(
            sh.run_command("read", &["hexc", "n", "TLS_CIPHER_OSSL_NAME[i]"])
                .unwrap(),
            0
        );
        assert_eq!(sh.get_var("hexc"), Some("0x1301"));
        assert_eq!(
            sh.get_array_elem("TLS_CIPHER_OSSL_NAME", 1),
            "TLS_AES_256_GCM_SHA384"
        );

        let sourced = r#"
readonly TLS13_CIPHER="
13,01, 13,02"

readonly -a TLS13_KEY_SHARES=(
[0x15]="-----BEGIN EC PARAMETERS-----
abc==
-----END EC PARAMETERS-----"
# [0x29]="commented_out
[0x17]="key17"
)

names+=("Android 2.3.7")
minDhBits+=(-1)
warning+=("")
"#;
        assert_eq!(sh.eval_bash_str(sourced).unwrap(), 0);
        assert_eq!(sh.get_var("TLS13_CIPHER"), Some("\n13,01, 13,02"));
        assert_eq!(
            sh.get_array_elem("TLS13_KEY_SHARES", 0x15),
            "-----BEGIN EC PARAMETERS-----\nabc==\n-----END EC PARAMETERS-----"
        );
        assert_eq!(sh.get_array_elem("TLS13_KEY_SHARES", 0x17), "key17");
        assert_eq!(sh.get_array_elem("TLS13_KEY_SHARES", 0x29), "");
        assert_eq!(sh.get_array("names"), &["Android 2.3.7"]);
        assert_eq!(sh.get_array("minDhBits"), &["-1"]);
        assert_eq!(sh.get_array("warning"), &[""]);
    }

    #[test]
    fn posix_char_classes_and_ere_leading_close_bracket() {
        assert!(!pattern_match("*[![:ascii:]]*", "localhost"));
        assert!(pattern_match("*[![:ascii:]]*", "café.example"));
        assert!(pattern_match("[[:xdigit:]]*", "deadBEEF"));
        assert!(!pattern_match("[[:xdigit:]]*", "xyz"));
        assert_eq!(param_replace("ab\x07cd\n", "[[:cntrl:]]", "", true), "abcd");
        assert!(pattern_match("[[:graph:]]", "!"));
        assert!(!pattern_match("[[:graph:]]", " "));

        let mut sh = ShellState::default();
        assert!(sh.test_regex_match("localhost", "^[][a-zA-Z0-9.:-]+$"));
        assert!(sh.test_regex_match("[::1]", "^[][a-zA-Z0-9.:-]+$"));
        assert!(!sh.test_regex_match("bad host", "^[][a-zA-Z0-9.:-]+$"));
        assert!(!sh.test_regex_match("abc", "^[^]a]+$"));
        assert!(sh.test_regex_match("xyz", "^[^]a]+$"));
        assert!(sh.test_regex_match("Hello", "[[:alpha:]]+"));
        assert_eq!(
            sh.get_var_or_env_checked("BASH_REMATCH", "test", 1),
            "Hello"
        );

        let pid_str = sh.get_var_or_env_checked("$", "test", 1);
        assert_eq!(pid_str, std::process::id().to_string());

        sh.push_stdout_capture();
        assert_eq!(sh.eval_bash_str("echo {1..5}").unwrap(), 0);
        assert_eq!(sh.pop_stdout_capture(), "1 2 3 4 5");

        assert_eq!(
            sh.eval_bash_str("exec 42<>/dev/tcp/127.0.0.1/1 2>/dev/null")
                .unwrap(),
            1
        );
        assert_eq!(sh.eval_bash_str("exec 42<&-").unwrap(), 0);
    }

    #[test]
    fn int_cmp_hex_arith_and_raw_printf_echo_bytes() {
        assert!(test_int_lt("0x03", "0x04"));
        assert!(test_int_eq("16#ff", "255"));
        assert!(test_int_eq("1950-0", "1950"));
        assert!(test_int_lt("1950-1945", "10"));
        assert!(!test_int_eq("abc", "0"));
        assert!(!test_int_lt("123abc", "200"));

        let mut sh = ShellState::default();
        sh.push_stdout_capture();
        assert_eq!(
            sh.run_command("printf", &["--", r"\xde\xad\xbe\xef%04ss", "15"])
                .unwrap(),
            0
        );
        assert_eq!(
            sh.pop_stdout_capture_raw(),
            b"\xde\xad\xbe\xef0015s".to_vec()
        );

        sh.push_stdout_capture();
        assert_eq!(
            sh.run_command("echo", &["-en", r"\xde\xad\0101"]).unwrap(),
            0
        );
        assert_eq!(sh.pop_stdout_capture_raw(), b"\xde\xadA".to_vec());
    }

    #[test]
    fn round5_redirect_order_anchors_bash_source_pwd_and_str_contains() {
        let dir = std::env::temp_dir();
        let pid = std::process::id();
        let out_file = dir.join(format!("b2r_r5_out_{pid}.txt"));
        let err_file = dir.join(format!("b2r_r5_err_{pid}.txt"));
        let out_s = out_file.to_str().expect("utf8");
        let err_s = err_file.to_str().expect("utf8");

        let mut sh = ShellState::default();
        assert!(!sh.get_var("PWD").unwrap_or("").is_empty());
        assert!(!sh.get_array("BASH_SOURCE").is_empty());

        // `2>&1 </dev/null >out 2>err`: 2>err overrides earlier 2>&1, nothing leaks to stdout capture.
        sh.push_stdout_capture();
        let rc = sh
            .run_command_with_redirects(
                "/bin/sh",
                &["-c", "echo out_msg; echo err_msg >&2"],
                &[],
                &[
                    RedirectSpec {
                        fd: 2,
                        mode: RedirectMode::DupOutput { target_fd: 1 },
                    },
                    RedirectSpec {
                        fd: 0,
                        mode: RedirectMode::Input("/dev/null"),
                    },
                    RedirectSpec {
                        fd: 1,
                        mode: RedirectMode::OutputTruncate(out_s),
                    },
                    RedirectSpec {
                        fd: 2,
                        mode: RedirectMode::OutputTruncate(err_s),
                    },
                ],
            )
            .expect("redirect order");
        assert_eq!(rc, 0);
        assert_eq!(sh.pop_stdout_capture_raw(), Vec::<u8>::new());
        assert_eq!(fs::read_to_string(&out_file).unwrap(), "out_msg\n");
        assert_eq!(fs::read_to_string(&err_file).unwrap(), "err_msg\n");

        // Free fn `run_command_with_redirects` follows the exact same order.
        let status = run_command_with_redirects(
            "/bin/sh",
            &["-c", "echo out2; echo err2 >&2"],
            &[],
            &[
                RedirectSpec {
                    fd: 2,
                    mode: RedirectMode::DupOutput { target_fd: 1 },
                },
                RedirectSpec {
                    fd: 1,
                    mode: RedirectMode::OutputTruncate(out_s),
                },
                RedirectSpec {
                    fd: 2,
                    mode: RedirectMode::OutputTruncate(err_s),
                },
            ],
        )
        .expect("free redirect order");
        assert!(status.success());
        assert_eq!(fs::read_to_string(&out_file).unwrap(), "out2\n");
        assert_eq!(fs::read_to_string(&err_file).unwrap(), "err2\n");
        let _ = fs::remove_file(&out_file);
        let _ = fs::remove_file(&err_file);

        // Prefix/suffix anchors + literal backslash-escaped pattern
        assert_eq!(
            param_replace_anchored("a3b3", "3", "", false, "prefix"),
            "a3b3"
        );
        assert_eq!(
            param_replace_anchored("3a3b", "3", "", false, "prefix"),
            "a3b"
        );
        assert_eq!(
            param_replace_anchored("a3b3", "3", "X", false, "suffix"),
            "a3bX"
        );
        assert_eq!(
            param_replace_anchored("foo{\\\"bar", "{\\\\\"", "\" \"", true, "none"),
            "foo\" \"bar"
        );
        let big = "\\x0\\".repeat(500);
        assert_eq!(
            param_replace_anchored(&big, "\\\\x0\\\\", "\\x00\\", true, "none"),
            "\\x00\\".repeat(500)
        );
        let ciphers = "ECDHE-RSA-AES128-SHA256 AES256-SHA RC4-MD5 ".repeat(200);
        let stripped = param_replace_anchored(&ciphers, "*RC4-[A-Z0-9]* ", "", true, "none");
        assert!(!stripped.contains("RC4-MD5"));
        assert_eq!(
            param_replace_anchored("TLSv1.2 ECDHE C67", "[cC][67]", "XX", true, "none"),
            "TLSv1.2 ECDHE XX7"
        );
        assert_eq!(param_replace_anchored("ab", "*", "X", true, "none"), "X");

        sh.append_array_elem("kx", 0, "Kx=ECDH");
        sh.append_array_elem("kx", 0, " 253");
        assert_eq!(sh.get_array("kx"), vec!["Kx=ECDH 253"]);

        sh.push_func_with_args("lets_roll", &[]);
        sh.set_local_var_eval("ret", "1".to_owned());
        sh.int_vars.insert("ret".to_owned());
        sh.push_func_with_args("sslv2_sockets", &[]);
        sh.set_local_var("ret", "");
        assert_eq!(sh.get_var("ret"), Some(""));
        sh.pop_func();
        assert_eq!(sh.get_var("ret"), Some("1"));
        assert!(sh.int_vars.contains("ret"));
        sh.pop_func();

        let mark = sh.proc_subst_mark();
        let ps_path = sh.create_proc_subst_file(b"CERT_DATA\n").unwrap();
        assert_eq!(fs::read_to_string(&ps_path).unwrap(), "CERT_DATA\n");
        sh.cleanup_proc_subst(mark);
        assert!(!std::path::Path::new(&ps_path).exists());

        // Fast-path `param_trim` checks (`literal`, `*lit`, `lit*`)
        assert_eq!(param_trim("a=b=c", "*=", false, false), "b=c");
        assert_eq!(param_trim("a=b=c", "*=", false, true), "c");
        assert_eq!(param_trim("a=b=c", "=*", true, false), "a=b");
        assert_eq!(param_trim("a=b=c", "=*", true, true), "a");
        assert_eq!(param_trim("abc", "*", false, false), "abc");
        assert_eq!(param_trim("abc", "*", false, true), "");
        assert_eq!(param_trim("abc", "*", true, false), "abc");
        assert_eq!(param_trim("abc", "*", true, true), "");
        assert_eq!(param_trim("a*b", "a\\*", false, false), "b");

        // Quoted =~ literal substring match + BASH_REMATCH update
        assert!(sh.test_str_contains("TLS Web Server Authentication", "Web Server"));
        assert_eq!(sh.get_array("BASH_REMATCH"), vec!["Web Server"]);
        assert!(!sh.test_str_contains("TLS Client", "a.*b"));
        assert!(sh.get_array("BASH_REMATCH").is_empty());
    }
}
