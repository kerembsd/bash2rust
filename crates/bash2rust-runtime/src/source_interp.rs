use std::fs;
use std::path::{Path, PathBuf};

use crate::{
    find_in_path_with, split_words, RedirectMode, RedirectSpec, RuntimeResult, ShellState,
};

impl ShellState {
    /// Evaluates an in-memory Bash snippet (used for `eval "$var"`).
    pub fn eval_bash_str(&mut self, src: &str) -> RuntimeResult<i32> {
        let lines: Vec<String> = src.lines().map(str::to_owned).collect();
        if let Some(rc) = self.exec_sourced_lines(&lines)? {
            return Ok(self.set_status(rc));
        }
        Ok(self.last_status)
    }

    /// Sources and executes a Bash file dynamically at runtime (`source` / `.`).
    pub fn source_file(&mut self, path: &str, args: &[&str]) -> RuntimeResult<i32> {
        let resolved = self.resolve_source_path(path);
        let canon = match fs::canonicalize(&resolved) {
            Ok(p) => p,
            Err(_) => {
                self.emit_builtin_stderr(
                    &format!("bash: {path}: No such file or directory\n"),
                    &[],
                );
                return Ok(self.set_status(1));
            }
        };

        if self.source_stack.contains(&canon) {
            self.emit_builtin_stderr(&format!("bash: {path}: circular source detected\n"), &[]);
            return Ok(self.set_status(1));
        }

        let content = match fs::read_to_string(&canon) {
            Ok(s) => s,
            Err(e) => {
                self.emit_builtin_stderr(&format!("bash: {path}: {e}\n"), &[]);
                return Ok(self.set_status(1));
            }
        };

        self.source_stack.push(canon);
        let saved_args = if args.is_empty() {
            None
        } else {
            let prev = self.positional_args.clone();
            self.positional_args = args.iter().map(|s| (*s).to_owned()).collect();
            Some(prev)
        };

        let lines: Vec<String> = content.lines().map(str::to_owned).collect();
        let res = self.exec_sourced_lines(&lines);

        if let Some(prev) = saved_args {
            self.positional_args = prev;
        }
        self.source_stack.pop();

        match res {
            Ok(Some(rc)) => Ok(self.set_status(rc)),
            Ok(None) => Ok(self.last_status),
            Err(e) => Err(e),
        }
    }

    /// Invokes a function defined in a dynamically sourced file, if present.
    pub fn call_sourced_fn(&mut self, name: &str, args: &[&str]) -> Option<RuntimeResult<i32>> {
        let body = self.sourced_functions.get(name)?.clone();
        let prev_args = self.positional_args.clone();
        self.positional_args = args.iter().map(|s| (*s).to_owned()).collect();
        let res = self.exec_sourced_lines(&body);
        self.positional_args = prev_args;
        Some(match res {
            Ok(Some(rc)) => Ok(self.set_status(rc)),
            Ok(None) => Ok(self.last_status),
            Err(e) => Err(e),
        })
    }

    fn resolve_source_path(&self, path: &str) -> PathBuf {
        if path.contains('/') {
            return PathBuf::from(path);
        }
        let path_var = self
            .get_var("PATH")
            .map(str::to_owned)
            .or_else(|| std::env::var("PATH").ok())
            .unwrap_or_default();
        if let Some(found) = find_in_path_with(path, Some(&path_var), false) {
            return PathBuf::from(found);
        }
        Path::new(".").join(path)
    }

    pub(crate) fn exec_sourced_lines(&mut self, lines: &[String]) -> RuntimeResult<Option<i32>> {
        let mut idx = 0usize;
        while idx < lines.len() {
            let trimmed = lines[idx].trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                idx += 1;
                continue;
            }

            // Function definition: `name() {` or `function name {`
            if let Some(fn_name) = parse_fn_header(trimmed) {
                let mut body = Vec::new();
                let mut depth = 1usize;
                idx += 1;
                while idx < lines.len() && depth > 0 {
                    let t = lines[idx].trim();
                    if t.ends_with('{') && !t.starts_with('#') {
                        depth += 1;
                    }
                    if t == "}" {
                        depth -= 1;
                        if depth == 0 {
                            idx += 1;
                            break;
                        }
                    }
                    body.push(lines[idx].clone());
                    idx += 1;
                }
                self.fn_overrides.remove(&fn_name);
                self.sourced_functions.insert(fn_name, body);
                self.set_status(0);
                continue;
            }

            // `if ...; then ... fi`
            if trimmed.starts_with("if ") {
                let (if_block, next_idx) = collect_if_block(lines, idx);
                idx = next_idx;
                if let Some(rc) = self.exec_sourced_if(&if_block)? {
                    return Ok(Some(rc));
                }
                continue;
            }

            // `for var in ...; do ... done`
            if trimmed.starts_with("for ") {
                let (for_block, next_idx) = collect_for_block(lines, idx);
                idx = next_idx;
                if let Some(rc) = self.exec_sourced_for(&for_block)? {
                    return Ok(Some(rc));
                }
                continue;
            }

            let (logical_stmt, next_idx) = collect_logical_statement(lines, idx);
            idx = next_idx;
            let stmt_trimmed = logical_stmt.trim();
            if stmt_trimmed.is_empty() || stmt_trimmed.starts_with('#') {
                continue;
            }

            if self.try_exec_sourced_array_assign(stmt_trimmed)? {
                continue;
            }

            if let Some(rc) = self.exec_sourced_simple(stmt_trimmed)? {
                return Ok(Some(rc));
            }
        }
        Ok(None)
    }

    fn try_exec_sourced_array_assign(&mut self, stmt: &str) -> RuntimeResult<bool> {
        let mut rest = stmt.trim();
        let mut decl_cmd: Option<&str> = None;
        let mut is_assoc = false;
        let mut is_int = false;
        let mut is_local = false;

        for kw in ["readonly", "declare", "typeset", "local", "export"] {
            if let Some(after) = rest.strip_prefix(kw) {
                if after.starts_with(char::is_whitespace) {
                    decl_cmd = Some(kw);
                    is_local = kw == "local";
                    rest = after.trim_start();
                    while rest.starts_with('-') || rest.starts_with('+') {
                        let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
                        let flag = &rest[..end];
                        if flag.starts_with('-') {
                            if flag.contains('A') {
                                is_assoc = true;
                            }
                            if flag.contains('i') {
                                is_int = true;
                            }
                        }
                        rest = rest[end..].trim_start();
                    }
                    break;
                }
            }
        }
        let _ = decl_cmd;

        let Some(eq_pos) = rest.find('=') else {
            return Ok(false);
        };
        let after_eq = rest[eq_pos + 1..].trim_start();
        if !(after_eq.starts_with('(') && rest.ends_with(')')) {
            return Ok(false);
        }
        let raw_lhs = rest[..eq_pos].trim();
        let (lhs, append) = if let Some(stripped) = raw_lhs.strip_suffix('+') {
            (stripped.trim(), true)
        } else {
            (raw_lhs, false)
        };
        let is_valid_name = !lhs.is_empty()
            && lhs.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
            && !lhs.as_bytes()[0].is_ascii_digit();
        if !is_valid_name {
            return Ok(false);
        }

        if is_local {
            self.snapshot_local_binding(lhs);
        }
        if is_int {
            self.int_vars.insert(lhs.to_owned());
        }

        let inner_start = eq_pos + 1 + (rest[eq_pos + 1..].len() - after_eq.len()) + 1;
        let inner = &rest[inner_start..rest.len() - 1];
        let parsed_items = self.parse_sourced_array_items(inner);
        let has_keyed = parsed_items.iter().any(|(_, is_keyed)| *is_keyed);

        if !has_keyed && !is_assoc && !self.is_assoc_array(lhs) {
            let values: Vec<String> = parsed_items.into_iter().map(|(v, _)| v).collect();
            if append {
                self.append_array(lhs, values);
            } else {
                self.set_array(lhs, values);
            }
        } else {
            if is_assoc && !append {
                self.assoc_arrays.insert(lhs.to_owned(), Vec::new());
            } else if !is_assoc && !self.is_assoc_array(lhs) && !append {
                self.set_array(lhs, Vec::new());
            }
            let use_assoc = is_assoc || self.is_assoc_array(lhs);
            let mut next_idx = if append { self.array_len(lhs) } else { 0 };
            for (item, is_keyed) in parsed_items {
                if is_keyed {
                    if let Some((raw_k, val)) = item[1..].split_once("]=") {
                        if use_assoc {
                            self.set_assoc_elem(lhs, raw_k.to_owned(), val.to_owned());
                        } else {
                            let idx = self.eval_arith(raw_k).max(0) as usize;
                            self.set_array_elem(lhs, idx, val.to_owned());
                            next_idx = idx + 1;
                        }
                        continue;
                    }
                }
                if use_assoc {
                    self.set_assoc_elem(lhs, next_idx.to_string(), item);
                } else {
                    self.set_array_elem(lhs, next_idx, item);
                }
                next_idx += 1;
            }
        }
        self.set_status(0);
        Ok(true)
    }

    fn parse_sourced_array_items(&mut self, inner: &str) -> Vec<(String, bool)> {
        let mut out = Vec::new();
        let mut cur = String::new();
        let mut in_token = false;
        let mut in_single = false;
        let mut in_double = false;
        let mut token_unquoted_bracket_eq = false;
        let mut saw_unquoted_bracket_at_start = false;
        let chars: Vec<char> = inner.chars().collect();
        let mut i = 0usize;

        while i < chars.len() {
            let c = chars[i];
            if !in_single && !in_double && c == '#' && !in_token {
                while i < chars.len() && chars[i] != '\n' {
                    i += 1;
                }
                continue;
            }
            if c == '\'' && !in_double {
                in_single = !in_single;
                in_token = true;
                i += 1;
                continue;
            }
            if c == '"' && !in_single {
                in_double = !in_double;
                in_token = true;
                i += 1;
                continue;
            }
            if c == '\\' && !in_single && i + 1 < chars.len() {
                let next_c = chars[i + 1];
                if in_double && next_c == '\n' {
                    i += 2;
                    continue;
                }
                if in_double && !matches!(next_c, '"' | '\\' | '$' | '`') {
                    cur.push('\\');
                }
                cur.push(next_c);
                in_token = true;
                i += 2;
                continue;
            }
            if c == '$' && !in_single {
                if let Some((expanded, next_i)) =
                    self.try_expand_sourced_dollar(&chars, i, in_double)
                {
                    cur.push_str(&expanded);
                    in_token = true;
                    i = next_i;
                    continue;
                }
            }
            if c.is_whitespace() && !in_single && !in_double {
                if in_token {
                    out.push((std::mem::take(&mut cur), token_unquoted_bracket_eq));
                    in_token = false;
                    token_unquoted_bracket_eq = false;
                    saw_unquoted_bracket_at_start = false;
                }
                i += 1;
                continue;
            }
            if !in_single && !in_double {
                if !in_token && c == '[' {
                    saw_unquoted_bracket_at_start = true;
                } else if saw_unquoted_bracket_at_start && c == '=' && cur.contains(']') {
                    token_unquoted_bracket_eq = true;
                }
            }
            cur.push(c);
            in_token = true;
            i += 1;
        }
        if in_token {
            out.push((cur, token_unquoted_bracket_eq));
        }
        out
    }

    fn try_expand_sourced_dollar(
        &mut self,
        chars: &[char],
        i: usize,
        _in_double: bool,
    ) -> Option<(String, usize)> {
        if i + 2 < chars.len() && chars[i + 1] == '(' && chars[i + 2] == '(' {
            if let Some(end) = find_double_paren_end(chars, i + 3) {
                let expr: String = chars[i + 3..end].iter().collect();
                let val = self.eval_arith(&expr);
                return Some((val.to_string(), end + 2));
            }
        }
        if i + 1 < chars.len() && chars[i + 1] == '{' {
            if let Some(end) = chars[i + 2..].iter().position(|&ch| ch == '}') {
                let inner: String = chars[i + 2..i + 2 + end].iter().collect();
                let val = self.eval_sourced_brace_var(&inner);
                return Some((val, i + 2 + end + 1));
            }
        }
        let mut j = i + 1;
        if j < chars.len() && (chars[j] == '?' || chars[j] == '#') {
            let val = if chars[j] == '?' {
                self.last_status.to_string()
            } else {
                self.positional_args.len().to_string()
            };
            return Some((val, j + 1));
        }
        if j < chars.len() && chars[j].is_ascii_digit() {
            let idx = (chars[j] as usize) - ('0' as usize);
            let val = if idx >= 1 {
                self.positional_args
                    .get(idx - 1)
                    .cloned()
                    .unwrap_or_default()
            } else {
                String::new()
            };
            return Some((val, j + 1));
        }
        while j < chars.len() && (chars[j].is_ascii_alphanumeric() || chars[j] == '_') {
            j += 1;
        }
        if j > i + 1 {
            let name: String = chars[i + 1..j].iter().collect();
            let val = self
                .get_var(&name)
                .map(str::to_owned)
                .or_else(|| std::env::var(&name).ok())
                .unwrap_or_default();
            return Some((val, j));
        }
        None
    }

    fn exec_sourced_if(&mut self, block: &[String]) -> RuntimeResult<Option<i32>> {
        let mut branches: Vec<(String, Vec<String>)> = Vec::new();
        let mut else_body: Vec<String> = Vec::new();
        let mut in_else = false;
        let mut cur_cond = String::new();
        let mut cur_body: Vec<String> = Vec::new();
        let mut depth = 0usize;

        for (i, line) in block.iter().enumerate() {
            let t = line.trim();
            if i == 0 {
                cur_cond = t
                    .strip_prefix("if ")
                    .unwrap_or("")
                    .split("; then")
                    .next()
                    .unwrap_or("")
                    .trim()
                    .to_owned();
                continue;
            }
            if t == "then" {
                continue;
            }
            if t.starts_with("if ") {
                depth += 1;
            } else if t == "fi" {
                if depth == 0 {
                    break;
                }
                depth -= 1;
            } else if depth == 0 && t.starts_with("elif ") {
                branches.push((cur_cond.clone(), std::mem::take(&mut cur_body)));
                cur_cond = t
                    .strip_prefix("elif ")
                    .unwrap_or("")
                    .split("; then")
                    .next()
                    .unwrap_or("")
                    .trim()
                    .to_owned();
                continue;
            } else if depth == 0 && t == "else" {
                branches.push((cur_cond.clone(), std::mem::take(&mut cur_body)));
                in_else = true;
                continue;
            }

            if in_else {
                else_body.push(line.clone());
            } else {
                cur_body.push(line.clone());
            }
        }
        if !in_else {
            branches.push((cur_cond, cur_body));
        }

        for (cond, body) in branches {
            let cond_ok = self.eval_sourced_condition(&cond)?;
            if cond_ok {
                return self.exec_sourced_lines(&body);
            }
        }
        if !else_body.is_empty() {
            return self.exec_sourced_lines(&else_body);
        }
        self.set_status(0);
        Ok(None)
    }

    fn exec_sourced_for(&mut self, block: &[String]) -> RuntimeResult<Option<i32>> {
        let header = block.first().map(|s| s.trim()).unwrap_or("");
        let rest = header.strip_prefix("for ").unwrap_or("");
        let (var_name, list_part) = rest.split_once(" in ").unwrap_or((rest, ""));
        let var_name = var_name.trim();
        let list_raw = list_part.split("; do").next().unwrap_or(list_part).trim();
        let expanded = self.expand_sourced_word(list_raw);
        let items = split_words(&expanded, self.ifs.as_deref());

        let mut body = Vec::new();
        for line in block.iter().skip(1) {
            let t = line.trim();
            if t == "do" || t == "done" {
                continue;
            }
            body.push(line.clone());
        }

        for item in items {
            self.set_var(var_name, item);
            if let Some(rc) = self.exec_sourced_lines(&body)? {
                return Ok(Some(rc));
            }
        }
        Ok(None)
    }

    fn eval_sourced_condition(&mut self, cond: &str) -> RuntimeResult<bool> {
        let t = cond.trim();
        if (t.starts_with("[[ ") && t.ends_with(" ]]"))
            || (t.starts_with("[ ") && t.ends_with(" ]"))
        {
            let inner = if t.starts_with("[[ ") {
                &t[3..t.len() - 3]
            } else {
                &t[2..t.len() - 2]
            }
            .trim();
            let toks = self.parse_sourced_tokens(inner);
            let ok = match toks.as_slice() {
                [op, val] if op == "-n" => !val.is_empty(),
                [op, val] if op == "-z" => val.is_empty(),
                [op, val] if op == "-f" => Path::new(val).is_file(),
                [op, val] if op == "-d" => Path::new(val).is_dir(),
                [op, val] if op == "-e" => Path::new(val).exists(),
                [lhs, op, rhs] if op == "==" || op == "=" => lhs == rhs,
                [lhs, op, rhs] if op == "!=" => lhs != rhs,
                [lhs, op, rhs] if op == "-eq" => {
                    lhs.parse::<i64>().unwrap_or(0) == rhs.parse::<i64>().unwrap_or(0)
                }
                [lhs, op, rhs] if op == "-ne" => {
                    lhs.parse::<i64>().unwrap_or(0) != rhs.parse::<i64>().unwrap_or(0)
                }
                [lhs, op, rhs] if op == "-lt" => {
                    lhs.parse::<i64>().unwrap_or(0) < rhs.parse::<i64>().unwrap_or(0)
                }
                [lhs, op, rhs] if op == "-gt" => {
                    lhs.parse::<i64>().unwrap_or(0) > rhs.parse::<i64>().unwrap_or(0)
                }
                [val] => !val.is_empty(),
                _ => false,
            };
            self.set_status(if ok { 0 } else { 1 });
            return Ok(ok);
        }
        let _ = self.exec_sourced_simple(t)?;
        Ok(self.last_status == 0)
    }

    fn exec_sourced_simple(&mut self, line: &str) -> RuntimeResult<Option<i32>> {
        let (toks, redirs) = self.parse_sourced_tokens_and_redirs(line);
        if toks.is_empty() && redirs.is_empty() {
            return Ok(None);
        }

        // Handle simple `VAR=val` or `VAR+=val` assignment (without command prefix).
        if redirs.is_empty() && toks.len() == 1 && is_assignment_token(&toks[0]) {
            if let Some((raw_k, v)) = toks[0].split_once('=') {
                if let Some(k) = raw_k.strip_suffix('+') {
                    self.append_var(k, v);
                } else {
                    self.set_var(raw_k, v);
                }
                self.set_status(0);
                return Ok(None);
            }
        }

        let redir_specs = build_sourced_redirect_specs(&redirs);
        if toks.is_empty() {
            self.apply_captured_stdio_redirects(&[], &[], &redir_specs)?;
            self.set_status(0);
            return Ok(None);
        }

        let cmd = toks[0].as_str();
        let args: Vec<&str> = toks[1..].iter().map(String::as_str).collect();
        match cmd {
            "return" => {
                let code = args
                    .first()
                    .and_then(|s| s.parse::<i32>().ok())
                    .unwrap_or(self.last_status);
                return Ok(Some(code));
            }
            "source" | "." => {
                if let Some(p) = args.first() {
                    let saved_stdin = self.peek_stdin_state();
                    if !redir_specs.is_empty() {
                        self.push_stdin_from_redirects(&redir_specs)?;
                        self.push_stdout_capture();
                        self.push_stderr_capture();
                    }
                    let res = self.source_file(p, &args[1..]);
                    if !redir_specs.is_empty() {
                        let out = self.pop_stdout_capture_raw();
                        let err = self.pop_stderr_capture_raw();
                        self.set_stdin_state(saved_stdin);
                        let rc = res?;
                        self.apply_captured_stdio_redirects(&out, &err, &redir_specs)?;
                        self.set_status(rc);
                    } else {
                        let rc = res?;
                        self.set_status(rc);
                    }
                }
            }
            _ => {
                if let Some(dispatch) = self.fn_dispatcher {
                    let saved_stdin = self.peek_stdin_state();
                    if !redir_specs.is_empty() {
                        self.push_stdin_from_redirects(&redir_specs)?;
                        self.push_stdout_capture();
                        self.push_stderr_capture();
                    }
                    let dispatch_res = dispatch(self, cmd, &args);
                    if !redir_specs.is_empty() {
                        let out = self.pop_stdout_capture_raw();
                        let err = self.pop_stderr_capture_raw();
                        self.set_stdin_state(saved_stdin);
                        match dispatch_res {
                            Ok(Some(rc)) => {
                                self.apply_captured_stdio_redirects(&out, &err, &redir_specs)?;
                                self.set_status(rc);
                                return Ok(None);
                            }
                            Ok(None) => {}
                            Err(err_box) => {
                                return match err_box.downcast::<super::RuntimeError>() {
                                    Ok(rt_err) => Err(*rt_err),
                                    Err(other) => Err(super::RuntimeError::Io {
                                        program: cmd.to_owned(),
                                        source: std::io::Error::other(other.to_string()),
                                    }),
                                };
                            }
                        }
                    } else {
                        match dispatch_res {
                            Ok(Some(rc)) => {
                                self.set_status(rc);
                                return Ok(None);
                            }
                            Ok(None) => {}
                            Err(err_box) => {
                                return match err_box.downcast::<super::RuntimeError>() {
                                    Ok(rt_err) => Err(*rt_err),
                                    Err(other) => Err(super::RuntimeError::Io {
                                        program: cmd.to_owned(),
                                        source: std::io::Error::other(other.to_string()),
                                    }),
                                };
                            }
                        }
                    }
                }
                if self.sourced_functions.contains_key(cmd) {
                    let saved_stdin = self.peek_stdin_state();
                    if !redir_specs.is_empty() {
                        self.push_stdin_from_redirects(&redir_specs)?;
                        self.push_stdout_capture();
                        self.push_stderr_capture();
                    }
                    let res = self
                        .call_sourced_fn(cmd, &args)
                        .expect("checked contains_key");
                    if !redir_specs.is_empty() {
                        let out = self.pop_stdout_capture_raw();
                        let err = self.pop_stderr_capture_raw();
                        self.set_stdin_state(saved_stdin);
                        let rc = res?;
                        self.apply_captured_stdio_redirects(&out, &err, &redir_specs)?;
                        self.set_status(rc);
                    } else {
                        let rc = res?;
                        self.set_status(rc);
                    }
                } else {
                    let rc = self.run_command_with_redirects(cmd, &args, &[], &redir_specs)?;
                    self.set_status(rc);
                }
            }
        }
        Ok(None)
    }

    fn parse_sourced_tokens(&mut self, input: &str) -> Vec<String> {
        self.parse_sourced_tokens_and_redirs(input).0
    }

    fn parse_sourced_tokens_and_redirs(
        &mut self,
        input: &str,
    ) -> (Vec<String>, Vec<OwnedSourcedRedirect>) {
        #[derive(Clone, Copy, PartialEq, Eq)]
        enum RawKind {
            Word,
            RedirOp,
        }
        let mut raw_tokens: Vec<(String, RawKind, bool)> = Vec::new();
        let mut cur = String::new();
        let mut in_token = false;
        let mut token_quoted = false;
        let mut in_single = false;
        let mut in_double = false;
        let chars: Vec<char> = input.chars().collect();
        let mut i = 0usize;
        while i < chars.len() {
            let c = chars[i];
            if !in_single && !in_double && c == '#' && !in_token {
                while i < chars.len() && chars[i] != '\n' {
                    i += 1;
                }
                continue;
            }
            if c == '\'' && !in_double {
                in_single = !in_single;
                in_token = true;
                token_quoted = true;
                i += 1;
                continue;
            }
            if c == '"' && !in_single {
                in_double = !in_double;
                in_token = true;
                token_quoted = true;
                i += 1;
                continue;
            }
            if c == '\\' && !in_single && i + 1 < chars.len() {
                let next_c = chars[i + 1];
                if next_c == '\n' {
                    i += 2;
                    continue;
                }
                if in_double && !matches!(next_c, '"' | '\\' | '$' | '`') {
                    cur.push('\\');
                }
                cur.push(next_c);
                in_token = true;
                token_quoted = true;
                i += 2;
                continue;
            }
            if c == '$' && !in_single {
                if i + 2 < chars.len() && chars[i + 1] == '(' && chars[i + 2] == '(' {
                    if let Some(end) = find_double_paren_end(&chars, i + 3) {
                        let expr: String = chars[i + 3..end].iter().collect();
                        let val = self.eval_arith(&expr);
                        cur.push_str(&val.to_string());
                        in_token = true;
                        i = end + 2;
                        continue;
                    }
                }
                if i + 1 < chars.len() && chars[i + 1] == '{' {
                    if let Some(end) = chars[i + 2..].iter().position(|&ch| ch == '}') {
                        let inner: String = chars[i + 2..i + 2 + end].iter().collect();
                        let val = self.eval_sourced_brace_var(&inner);
                        cur.push_str(&val);
                        in_token = true;
                        i = i + 2 + end + 1;
                        continue;
                    }
                }
                let mut j = i + 1;
                if j < chars.len() && matches!(chars[j], '@' | '#' | '?' | '!' | '$') {
                    let sym = chars[j];
                    j += 1;
                    match sym {
                        '@' => {
                            if in_double && !self.positional_args.is_empty() {
                                let first = &self.positional_args[0];
                                cur.push_str(first);
                                for extra in &self.positional_args[1..] {
                                    raw_tokens.push((
                                        std::mem::take(&mut cur),
                                        RawKind::Word,
                                        token_quoted,
                                    ));
                                    token_quoted = false;
                                    cur.push_str(extra);
                                }
                                in_token = true;
                            } else {
                                cur.push_str(&self.positional_args.join(" "));
                                in_token = true;
                            }
                        }
                        '#' => {
                            cur.push_str(&self.positional_args.len().to_string());
                            in_token = true;
                        }
                        '?' => {
                            cur.push_str(&self.last_status.to_string());
                            in_token = true;
                        }
                        '!' => {
                            if let Some(pid) = self.last_bg_pid {
                                cur.push_str(&pid.to_string());
                            }
                            in_token = true;
                        }
                        '$' => {
                            cur.push_str(&std::process::id().to_string());
                            in_token = true;
                        }
                        _ => {}
                    }
                    i = j;
                    continue;
                }
                if j < chars.len() && chars[j].is_ascii_digit() {
                    let idx = (chars[j] as usize) - ('0' as usize);
                    if idx >= 1 {
                        if let Some(v) = self.positional_args.get(idx - 1) {
                            cur.push_str(v);
                        }
                    }
                    in_token = true;
                    i = j + 1;
                    continue;
                }
                while j < chars.len() && (chars[j].is_ascii_alphanumeric() || chars[j] == '_') {
                    j += 1;
                }
                if j > i + 1 {
                    let name: String = chars[i + 1..j].iter().collect();
                    if let Some(v) = self.get_var(&name) {
                        cur.push_str(v);
                    } else if let Ok(v) = std::env::var(&name) {
                        cur.push_str(&v);
                    }
                    in_token = true;
                    i = j;
                    continue;
                }
            }
            if !in_single && !in_double {
                if i + 1 < chars.len() && chars[i] == '&' && chars[i + 1] == '>' {
                    if in_token {
                        raw_tokens.push((std::mem::take(&mut cur), RawKind::Word, token_quoted));
                        in_token = false;
                        token_quoted = false;
                    }
                    if i + 2 < chars.len() && chars[i + 2] == '>' {
                        raw_tokens.push(("&>>".to_owned(), RawKind::RedirOp, false));
                        i += 3;
                    } else {
                        raw_tokens.push(("&>".to_owned(), RawKind::RedirOp, false));
                        i += 2;
                    }
                    continue;
                }
                if c == '>' || c == '<' {
                    let fd_prefix =
                        if in_token && !token_quoted && cur.chars().all(|ch| ch.is_ascii_digit()) {
                            in_token = false;
                            std::mem::take(&mut cur)
                        } else {
                            if in_token {
                                raw_tokens.push((
                                    std::mem::take(&mut cur),
                                    RawKind::Word,
                                    token_quoted,
                                ));
                                in_token = false;
                                token_quoted = false;
                            }
                            String::new()
                        };
                    if c == '<' && i + 1 < chars.len() && chars[i + 1] == '>' {
                        raw_tokens.push((format!("{fd_prefix}<>"), RawKind::RedirOp, false));
                        i += 2;
                    } else if c == '>' && i + 1 < chars.len() && chars[i + 1] == '>' {
                        raw_tokens.push((format!("{fd_prefix}>>"), RawKind::RedirOp, false));
                        i += 2;
                    } else if i + 1 < chars.len() && chars[i + 1] == '&' {
                        let mut end = i + 2;
                        if end < chars.len() && chars[end] == '-' {
                            end += 1;
                        } else {
                            while end < chars.len() && chars[end].is_ascii_digit() {
                                end += 1;
                            }
                        }
                        let tail: String = chars[i..end].iter().collect();
                        raw_tokens.push((format!("{fd_prefix}{tail}"), RawKind::RedirOp, false));
                        i = end;
                    } else {
                        raw_tokens.push((format!("{fd_prefix}{c}"), RawKind::RedirOp, false));
                        i += 1;
                    }
                    continue;
                }
            }
            if c.is_whitespace() && !in_single && !in_double {
                if in_token {
                    raw_tokens.push((std::mem::take(&mut cur), RawKind::Word, token_quoted));
                    in_token = false;
                    token_quoted = false;
                }
                i += 1;
                continue;
            }
            cur.push(c);
            in_token = true;
            i += 1;
        }
        if in_token {
            raw_tokens.push((cur, RawKind::Word, token_quoted));
        }

        let mut words = Vec::new();
        let mut redirs = Vec::new();
        let mut idx = 0usize;
        while idx < raw_tokens.len() {
            let (tok, kind, quoted) = &raw_tokens[idx];
            if *kind == RawKind::RedirOp {
                if tok == "&>" {
                    if let Some((target, _, _)) = raw_tokens.get(idx + 1) {
                        redirs.push(OwnedSourcedRedirect {
                            fd: 1,
                            kind: OwnedSourcedRedirectKind::Truncate(target.clone()),
                        });
                        redirs.push(OwnedSourcedRedirect {
                            fd: 2,
                            kind: OwnedSourcedRedirectKind::DupOut(1),
                        });
                        idx += 2;
                        continue;
                    }
                } else if tok == "&>>" {
                    if let Some((target, _, _)) = raw_tokens.get(idx + 1) {
                        redirs.push(OwnedSourcedRedirect {
                            fd: 1,
                            kind: OwnedSourcedRedirectKind::Append(target.clone()),
                        });
                        redirs.push(OwnedSourcedRedirect {
                            fd: 2,
                            kind: OwnedSourcedRedirectKind::DupOut(1),
                        });
                        idx += 2;
                        continue;
                    }
                }
                let digits_len = tok.bytes().take_while(|b| b.is_ascii_digit()).count();
                let explicit_fd = if digits_len > 0 {
                    tok[..digits_len].parse::<u32>().ok()
                } else {
                    None
                };
                let op = &tok[digits_len..];
                match op {
                    "<&-" => {
                        redirs.push(OwnedSourcedRedirect {
                            fd: explicit_fd.unwrap_or(0),
                            kind: OwnedSourcedRedirectKind::CloseFd,
                        });
                    }
                    ">&-" => {
                        redirs.push(OwnedSourcedRedirect {
                            fd: explicit_fd.unwrap_or(1),
                            kind: OwnedSourcedRedirectKind::CloseFd,
                        });
                    }
                    "<>" => {
                        if let Some((target, _, _)) = raw_tokens.get(idx + 1) {
                            redirs.push(OwnedSourcedRedirect {
                                fd: explicit_fd.unwrap_or(0),
                                kind: OwnedSourcedRedirectKind::ReadWrite(target.clone()),
                            });
                            idx += 1;
                        }
                    }
                    ">" => {
                        if let Some((target, _, _)) = raw_tokens.get(idx + 1) {
                            redirs.push(OwnedSourcedRedirect {
                                fd: explicit_fd.unwrap_or(1),
                                kind: OwnedSourcedRedirectKind::Truncate(target.clone()),
                            });
                            idx += 1;
                        }
                    }
                    ">>" => {
                        if let Some((target, _, _)) = raw_tokens.get(idx + 1) {
                            redirs.push(OwnedSourcedRedirect {
                                fd: explicit_fd.unwrap_or(1),
                                kind: OwnedSourcedRedirectKind::Append(target.clone()),
                            });
                            idx += 1;
                        }
                    }
                    "<" => {
                        if let Some((target, _, _)) = raw_tokens.get(idx + 1) {
                            redirs.push(OwnedSourcedRedirect {
                                fd: explicit_fd.unwrap_or(0),
                                kind: OwnedSourcedRedirectKind::Input(target.clone()),
                            });
                            idx += 1;
                        }
                    }
                    _ if op.starts_with(">&") => {
                        if let Ok(target_fd) = op[2..].parse::<u32>() {
                            redirs.push(OwnedSourcedRedirect {
                                fd: explicit_fd.unwrap_or(1),
                                kind: OwnedSourcedRedirectKind::DupOut(target_fd),
                            });
                        }
                    }
                    _ if op.starts_with("<&") => {
                        if let Ok(target_fd) = op[2..].parse::<u32>() {
                            redirs.push(OwnedSourcedRedirect {
                                fd: explicit_fd.unwrap_or(0),
                                kind: OwnedSourcedRedirectKind::DupIn(target_fd),
                            });
                        }
                    }
                    _ => {}
                }
            } else if *quoted {
                words.push(tok.clone());
            } else {
                words.extend(expand_sourced_brace_word(tok));
            }
            idx += 1;
        }
        (words, redirs)
    }

    fn expand_sourced_word(&mut self, input: &str) -> String {
        self.parse_sourced_tokens(input).join(" ")
    }

    fn eval_sourced_brace_var(&self, inner: &str) -> String {
        if let Some(target) = inner.strip_prefix('!') {
            return self.get_indirect(target).unwrap_or_default();
        }
        if let Some((name, def)) = inner.split_once(":-") {
            let val = self.get_sourced_var_or_pos(name);
            return match val {
                Some(v) if !v.is_empty() => v,
                _ => def.to_owned(),
            };
        }
        self.get_sourced_var_or_pos(inner).unwrap_or_default()
    }

    fn get_sourced_var_or_pos(&self, name: &str) -> Option<String> {
        if let Ok(idx) = name.parse::<usize>() {
            if idx >= 1 {
                return self.positional_args.get(idx - 1).cloned();
            }
        }
        self.get_var(name)
            .map(str::to_owned)
            .or_else(|| std::env::var(name).ok())
    }
}

enum OwnedSourcedRedirectKind {
    Truncate(String),
    Append(String),
    Input(String),
    ReadWrite(String),
    DupIn(u32),
    DupOut(u32),
    CloseFd,
}

struct OwnedSourcedRedirect {
    fd: u32,
    kind: OwnedSourcedRedirectKind,
}

fn build_sourced_redirect_specs(redirs: &[OwnedSourcedRedirect]) -> Vec<RedirectSpec<'_>> {
    redirs
        .iter()
        .map(|r| RedirectSpec {
            fd: r.fd,
            mode: match &r.kind {
                OwnedSourcedRedirectKind::Truncate(p) => RedirectMode::OutputTruncate(p.as_str()),
                OwnedSourcedRedirectKind::Append(p) => RedirectMode::OutputAppend(p.as_str()),
                OwnedSourcedRedirectKind::Input(p) => RedirectMode::Input(p.as_str()),
                OwnedSourcedRedirectKind::ReadWrite(p) => RedirectMode::ReadWrite(p.as_str()),
                OwnedSourcedRedirectKind::DupIn(t) => RedirectMode::DupInput { target_fd: *t },
                OwnedSourcedRedirectKind::DupOut(t) => RedirectMode::DupOutput { target_fd: *t },
                OwnedSourcedRedirectKind::CloseFd => RedirectMode::CloseFd,
            },
        })
        .collect()
}

fn expand_sourced_brace_word(word: &str) -> Vec<String> {
    let Some(open) = word.find('{') else {
        return vec![word.to_owned()];
    };
    let mut depth = 0usize;
    let mut close = None;
    for (idx, ch) in word[open..].char_indices() {
        match ch {
            '{' => depth += 1,
            '}' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    close = Some(open + idx);
                    break;
                }
            }
            _ => {}
        }
    }
    let Some(close_idx) = close else {
        return vec![word.to_owned()];
    };
    let prefix = &word[..open];
    let inner = &word[open + 1..close_idx];
    let suffix = &word[close_idx + 1..];

    let expanded_inner = if let Some(items) = expand_sourced_brace_inner(inner) {
        items
    } else {
        return vec![word.to_owned()];
    };
    let mut out = Vec::new();
    for item in expanded_inner {
        let combined = format!("{prefix}{item}{suffix}");
        out.extend(expand_sourced_brace_word(&combined));
    }
    out
}

fn expand_sourced_brace_inner(inner: &str) -> Option<Vec<String>> {
    if let Some((a, rest)) = inner.split_once("..") {
        let (b, step_opt) = if let Some((end_s, step_s)) = rest.split_once("..") {
            (end_s, Some(step_s))
        } else {
            (rest, None)
        };
        if let (Ok(start), Ok(end)) = (a.parse::<i64>(), b.parse::<i64>()) {
            let step = match step_opt {
                Some(s) => s.parse::<i64>().ok()?.abs().max(1),
                None => 1,
            };
            let width =
                if (a.starts_with('0') && a.len() > 1) || (b.starts_with('0') && b.len() > 1) {
                    a.trim_start_matches('-')
                        .len()
                        .max(b.trim_start_matches('-').len())
                } else {
                    0
                };
            let mut out = Vec::new();
            let mut cur = start;
            if start <= end {
                while cur <= end && out.len() < 10_000 {
                    out.push(if width > 0 {
                        format!("{cur:0width$}")
                    } else {
                        cur.to_string()
                    });
                    cur = cur.saturating_add(step);
                }
            } else {
                while cur >= end && out.len() < 10_000 {
                    out.push(if width > 0 {
                        format!("{cur:0width$}")
                    } else {
                        cur.to_string()
                    });
                    cur = cur.saturating_sub(step);
                }
            }
            return Some(out);
        }
        return None;
    }

    // Comma list at top brace level: `{a,b,c}`
    let mut parts = Vec::new();
    let mut depth = 0usize;
    let mut last = 0usize;
    let mut found_comma = false;
    for (idx, ch) in inner.char_indices() {
        match ch {
            '{' => depth += 1,
            '}' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                parts.push(inner[last..idx].to_owned());
                last = idx + 1;
                found_comma = true;
            }
            _ => {}
        }
    }
    if found_comma {
        parts.push(inner[last..].to_owned());
        return Some(parts);
    }
    None
}

fn collect_logical_statement(lines: &[String], start: usize) -> (String, usize) {
    let mut acc = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut paren_depth = 0usize;
    let mut idx = start;

    while idx < lines.len() {
        let line = &lines[idx];
        if !in_single && !in_double && paren_depth > 0 && line.trim_start().starts_with('#') {
            idx += 1;
            continue;
        }
        let mut end_byte = line.len();
        let chars: Vec<(usize, char)> = line.char_indices().collect();
        let mut i = 0usize;
        let mut line_cont = false;
        while i < chars.len() {
            let (bidx, c) = chars[i];
            if in_single {
                if c == '\'' {
                    in_single = false;
                }
                i += 1;
                continue;
            }
            if c == '\\' {
                if i + 1 < chars.len() {
                    i += 2;
                } else {
                    line_cont = true;
                    i += 1;
                }
                continue;
            }
            if in_double {
                if c == '"' {
                    in_double = false;
                }
                i += 1;
                continue;
            }
            if c == '#' && (i == 0 || chars[i - 1].1.is_whitespace() || chars[i - 1].1 == '(') {
                end_byte = bidx;
                break;
            }
            match c {
                '\'' => in_single = true,
                '"' => in_double = true,
                '(' => paren_depth += 1,
                ')' => paren_depth = paren_depth.saturating_sub(1),
                _ => {}
            }
            i += 1;
        }
        if !acc.is_empty() {
            acc.push('\n');
        }
        acc.push_str(&line[..end_byte]);
        idx += 1;
        if !in_single && !in_double && paren_depth == 0 && !line_cont {
            break;
        }
    }
    (acc, idx)
}

fn is_assignment_token(tok: &str) -> bool {
    let Some((raw_name, _)) = tok.split_once('=') else {
        return false;
    };
    let name = raw_name.strip_suffix('+').unwrap_or(raw_name);
    !name.is_empty()
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        && !name.chars().next().is_some_and(|c| c.is_ascii_digit())
}

fn parse_fn_header(trimmed: &str) -> Option<String> {
    if let Some(rest) = trimmed.strip_suffix('{') {
        let r = rest.trim();
        if let Some(name) = r.strip_suffix("()") {
            let n = name.trim();
            if !n.is_empty() && n.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                return Some(n.to_owned());
            }
        }
        if let Some(name) = r.strip_prefix("function ") {
            let n = name.trim().trim_end_matches("()").trim();
            if !n.is_empty() && n.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                return Some(n.to_owned());
            }
        }
    }
    None
}

fn collect_if_block(lines: &[String], start: usize) -> (Vec<String>, usize) {
    let mut out = Vec::new();
    let mut depth = 0usize;
    let mut i = start;
    while i < lines.len() {
        let t = lines[i].trim();
        out.push(lines[i].clone());
        if t.starts_with("if ") {
            depth += 1;
        } else if t == "fi" {
            depth = depth.saturating_sub(1);
            if depth == 0 {
                return (out, i + 1);
            }
        }
        i += 1;
    }
    (out, i)
}

fn collect_for_block(lines: &[String], start: usize) -> (Vec<String>, usize) {
    let mut out = Vec::new();
    let mut depth = 0usize;
    let mut i = start;
    while i < lines.len() {
        let t = lines[i].trim();
        out.push(lines[i].clone());
        if t.starts_with("for ") || t.starts_with("while ") {
            depth += 1;
        } else if t == "done" {
            depth = depth.saturating_sub(1);
            if depth == 0 {
                return (out, i + 1);
            }
        }
        i += 1;
    }
    (out, i)
}

fn find_double_paren_end(chars: &[char], start: usize) -> Option<usize> {
    let mut i = start;
    while i + 1 < chars.len() {
        if chars[i] == ')' && chars[i + 1] == ')' {
            return Some(i);
        }
        i += 1;
    }
    None
}
