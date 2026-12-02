//! Rust code generation from `bash2rust-ir`.

pub mod error;

use std::collections::{HashMap, HashSet};

use bash2rust_ir::{
    AndOrStmt, ArithForStmt, AssignTarget, AssignValue, Assignment, BinaryTestOp, Block,
    CaseModifyMode, CaseStmt, CommandCall, FileTestOp, ForStmt, FunctionDef, IfStmt, IrProgram,
    LogicalOp, LoopKind, LoopStmt, ParamExpansionOp, PipelineStmt, Redirect, RedirectKind, Stmt,
    TestExpr, TestStmt, UnaryTestOp, VarQualifier, Word, WordPart,
};
use proc_macro2::TokenStream;
use quote::{format_ident, quote};

pub use error::CodegenError;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VarType {
    OwnedString,
    OwnedArray,
    StrSlice,
}

#[derive(Debug, Clone)]
struct VarBinding {
    ident: syn::Ident,
    ty: VarType,
    readonly: bool,
}

#[derive(Debug, Clone, Default)]
struct Scope {
    vars: HashMap<String, VarBinding>,
    used_idents: HashSet<String>,
    mut_ref_vars: HashSet<String>,
    readonly_ref_vars: HashSet<String>,
    in_function: bool,
    in_source: bool,
    unguarded: bool,
    return_is_bool: bool,
    has_namerefs: bool,
    int_vars_in_program: HashSet<String>,
    local_vars: HashSet<String>,
    source_name: String,
    functions: HashMap<String, syn::Ident>,
    redefined_functions: HashSet<String>,
}

impl Scope {
    fn new(in_function: bool) -> Self {
        Self::with_source(in_function, "<inline>")
    }

    fn with_source(in_function: bool, source_name: &str) -> Self {
        Self {
            vars: HashMap::new(),
            used_idents: HashSet::new(),
            mut_ref_vars: HashSet::new(),
            readonly_ref_vars: HashSet::new(),
            in_function,
            in_source: false,
            unguarded: false,
            return_is_bool: false,
            has_namerefs: true,
            int_vars_in_program: HashSet::new(),
            local_vars: HashSet::new(),
            source_name: source_name.to_owned(),
            functions: HashMap::new(),
            redefined_functions: HashSet::new(),
        }
    }

    fn from_ctx(ctx: &CodegenCtx, in_function: bool) -> Self {
        Self {
            vars: HashMap::new(),
            used_idents: HashSet::new(),
            mut_ref_vars: HashSet::new(),
            readonly_ref_vars: HashSet::new(),
            in_function,
            in_source: false,
            unguarded: false,
            return_is_bool: false,
            has_namerefs: ctx.has_namerefs,
            int_vars_in_program: ctx.int_vars_in_program.clone(),
            local_vars: HashSet::new(),
            source_name: ctx.source_name.clone(),
            functions: ctx.functions.clone(),
            redefined_functions: ctx.redefined_functions.clone(),
        }
    }

    fn declare(&mut self, bash_name: &str, ty: VarType) -> syn::Ident {
        if let Some(existing) = self.vars.get_mut(bash_name) {
            existing.ty = ty;
            return existing.ident.clone();
        }
        let base = to_snake_ident_base(bash_name);
        let mut candidate = base.clone();
        let mut suffix = 2usize;
        while self.used_idents.contains(&candidate) {
            candidate = format!("{base}_{suffix}");
            suffix += 1;
        }
        self.used_idents.insert(candidate.clone());
        let ident = safe_ident(&candidate);
        self.vars.insert(
            bash_name.to_owned(),
            VarBinding {
                ident: ident.clone(),
                ty,
                readonly: false,
            },
        );
        ident
    }

    fn mark_readonly(&mut self, bash_name: &str) {
        if let Some(existing) = self.vars.get_mut(bash_name) {
            existing.readonly = true;
        }
    }

    fn get(&self, bash_name: &str) -> Option<&VarBinding> {
        self.vars.get(bash_name)
    }
}

struct CodegenCtx {
    functions: HashMap<String, syn::Ident>,
    redefined_functions: HashSet<String>,
    fn_def_idents: HashMap<(String, Option<bash2rust_ir::SourceSpan>), syn::Ident>,
    all_functions: Vec<(syn::Ident, FunctionDef)>,
    source_name: String,
    has_namerefs: bool,
    int_vars_in_program: HashSet<String>,
    allow_outline: bool,
    outline_counter: std::cell::Cell<usize>,
    outlined_fns: std::cell::RefCell<Vec<TokenStream>>,
}

impl CodegenCtx {
    fn empty() -> Self {
        Self {
            functions: HashMap::new(),
            redefined_functions: HashSet::new(),
            fn_def_idents: HashMap::new(),
            all_functions: Vec::new(),
            source_name: String::from("<inline>"),
            has_namerefs: true,
            int_vars_in_program: HashSet::new(),
            allow_outline: false,
            outline_counter: std::cell::Cell::new(0),
            outlined_fns: std::cell::RefCell::new(Vec::new()),
        }
    }

    fn subshell_from_scope(scope: &Scope) -> Self {
        Self {
            functions: scope.functions.clone(),
            redefined_functions: scope.redefined_functions.clone(),
            fn_def_idents: HashMap::new(),
            all_functions: Vec::new(),
            source_name: scope.source_name.clone(),
            has_namerefs: scope.has_namerefs,
            int_vars_in_program: scope.int_vars_in_program.clone(),
            allow_outline: false,
            outline_counter: std::cell::Cell::new(0),
            outlined_fns: std::cell::RefCell::new(Vec::new()),
        }
    }

    fn from_program(program: &IrProgram) -> Self {
        let mut functions = HashMap::new();
        let mut redefined_functions = HashSet::new();
        let mut fn_def_idents = HashMap::new();
        let mut all_functions = Vec::new();
        let mut used = HashSet::new();
        collect_functions_in_stmts(
            &program.statements,
            &mut functions,
            &mut redefined_functions,
            &mut fn_def_idents,
            &mut all_functions,
            &mut used,
        );
        let has_namerefs = stmts_use_namerefs(&program.statements);
        let mut int_vars_in_program = HashSet::new();
        collect_int_vars_in_stmts(&program.statements, &mut int_vars_in_program);
        Self {
            functions,
            redefined_functions,
            fn_def_idents,
            all_functions,
            source_name: program.source.clone(),
            has_namerefs,
            int_vars_in_program,
            allow_outline: true,
            outline_counter: std::cell::Cell::new(0),
            outlined_fns: std::cell::RefCell::new(Vec::new()),
        }
    }
}

fn collect_int_vars_in_stmts(stmts: &[Stmt], out: &mut HashSet<String>) {
    for stmt in stmts {
        match stmt {
            Stmt::Command(c) => {
                let cmd_name = c.name.as_ref().map(|w| w.raw.as_str()).unwrap_or("");
                if matches!(cmd_name, "declare" | "local" | "typeset")
                    && c.args.iter().any(|a| {
                        a.raw.starts_with('-') && !a.raw.contains('=') && a.raw.contains('i')
                    })
                {
                    for arg in &c.args {
                        if arg.raw.starts_with('-') || arg.raw.starts_with('+') {
                            continue;
                        }
                        let lhs = arg.raw.split('=').next().unwrap_or("");
                        let name = lhs.strip_suffix('+').unwrap_or(lhs);
                        if !name.is_empty()
                            && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
                        {
                            out.insert(name.to_owned());
                        }
                    }
                }
            }
            Stmt::If(i) => {
                collect_int_vars_in_stmts(&i.condition.statements, out);
                collect_int_vars_in_stmts(&i.then_branch.statements, out);
                for b in &i.elif_branches {
                    collect_int_vars_in_stmts(&b.condition.statements, out);
                    collect_int_vars_in_stmts(&b.body.statements, out);
                }
                if let Some(e) = &i.else_branch {
                    collect_int_vars_in_stmts(&e.statements, out);
                }
            }
            Stmt::Case(c) => {
                for item in &c.items {
                    collect_int_vars_in_stmts(&item.body.statements, out);
                }
            }
            Stmt::For(f) => collect_int_vars_in_stmts(&f.body.statements, out),
            Stmt::ArithFor(f) => collect_int_vars_in_stmts(&f.body.statements, out),
            Stmt::Loop(l) => {
                collect_int_vars_in_stmts(&l.condition.statements, out);
                collect_int_vars_in_stmts(&l.body.statements, out);
            }
            Stmt::Block(b) => collect_int_vars_in_stmts(&b.statements, out),
            Stmt::AndOr(ao) => {
                collect_int_vars_in_stmts(std::slice::from_ref(ao.first.as_ref()), out);
                for r in &ao.rest {
                    collect_int_vars_in_stmts(std::slice::from_ref(&r.rhs), out);
                }
            }
            Stmt::Pipeline(p) => collect_int_vars_in_stmts(&p.commands, out),
            Stmt::Source { body: Some(b), .. } => collect_int_vars_in_stmts(&b.statements, out),
            _ => {}
        }
    }
}

fn var_assign_lhs(scope: &Scope, bash_name: &str, ident: &syn::Ident) -> TokenStream {
    if scope.mut_ref_vars.contains(bash_name) {
        quote! { *#ident }
    } else {
        quote! { #ident }
    }
}

fn emit_local_var_pre_sync(scope: &Scope, bash_name: &str, expr: TokenStream) -> TokenStream {
    if scope.in_function && scope.local_vars.contains(bash_name) {
        if scope.int_vars_in_program.contains(bash_name) {
            quote! { let _ = __shell.set_local_var_eval(#bash_name, (#expr).to_string()); }
        } else {
            quote! { __shell.set_local_var(#bash_name, #expr); }
        }
    } else {
        quote! { __shell.set_var(#bash_name, #expr); }
    }
}

fn emit_local_array_pre_sync(scope: &Scope, bash_name: &str, expr: TokenStream) -> TokenStream {
    if scope.in_function && scope.local_vars.contains(bash_name) {
        quote! { __shell.set_local_array(#bash_name, #expr); }
    } else {
        quote! { __shell.set_array(#bash_name, #expr); }
    }
}

fn emit_local_vars_sync(scope: &Scope) -> (Vec<TokenStream>, Vec<TokenStream>) {
    let mut entries: Vec<(&String, &VarBinding)> = scope.vars.iter().collect();
    entries.sort_by_key(|(name, _)| *name);
    let mut pre_sync = Vec::new();
    let mut post_sync = Vec::new();
    for (bash_name, binding) in entries {
        if binding.readonly {
            continue;
        }
        let ident = &binding.ident;
        let lhs_assign = var_assign_lhs(scope, bash_name, ident);
        match binding.ty {
            VarType::OwnedString => {
                if scope.in_function {
                    pre_sync.push(emit_local_var_pre_sync(
                        scope,
                        bash_name,
                        quote! { #ident.clone() },
                    ));
                }
                post_sync.push(quote! {
                    if let Some(__v) = __shell.get_var(#bash_name) {
                        #lhs_assign = __v.to_owned();
                    }
                });
            }
            VarType::OwnedArray => {
                if scope.in_function {
                    pre_sync.push(emit_local_array_pre_sync(
                        scope,
                        bash_name,
                        quote! { #ident.clone() },
                    ));
                }
                post_sync.push(quote! {
                    #lhs_assign = __shell.get_array(#bash_name).to_vec();
                });
            }
            VarType::StrSlice => {
                pre_sync.push(emit_local_var_pre_sync(scope, bash_name, quote! { #ident }));
            }
        }
    }
    (pre_sync, post_sync)
}

fn emit_read_vars_sync(scope: &Scope, cmd_name: &str, args: &[Word]) -> TokenStream {
    if cmd_name != "read" || scope.vars.is_empty() {
        return quote! {};
    }
    let mut syncs = Vec::new();
    let mut i = 0usize;
    let mut end_of_opts = false;
    while i < args.len() {
        let raw = args[i].raw.as_str();
        let unquoted = unquote_bash_word(raw);
        if !end_of_opts && unquoted == "--" {
            end_of_opts = true;
            i += 1;
            continue;
        }
        if !end_of_opts && unquoted.starts_with('-') && unquoted.len() > 1 {
            if matches!(unquoted.as_str(), "-p" | "-d" | "-n" | "-N" | "-t" | "-u") {
                i += 2;
                continue;
            }
            if unquoted == "-a" {
                if let Some(arr_arg) = args.get(i + 1) {
                    let arr_name = unquote_bash_word(&arr_arg.raw);
                    if let Some(binding) = scope.get(&arr_name) {
                        if !binding.readonly && binding.ty == VarType::OwnedArray {
                            let lhs_assign = var_assign_lhs(scope, &arr_name, &binding.ident);
                            syncs.push(quote! {
                                #lhs_assign = __shell.get_array(#arr_name).to_vec();
                            });
                        }
                    }
                }
                i += 2;
                continue;
            }
            i += 1;
            continue;
        }
        let base_name = unquoted.split('[').next().unwrap_or(&unquoted);
        if let Some(binding) = scope.get(base_name) {
            if !binding.readonly {
                let lhs_assign = var_assign_lhs(scope, base_name, &binding.ident);
                match binding.ty {
                    VarType::OwnedString => syncs.push(quote! {
                        if let Some(__rv) = __shell.get_var(#base_name) {
                            #lhs_assign = __rv.to_owned();
                        }
                    }),
                    VarType::OwnedArray => syncs.push(quote! {
                        #lhs_assign = __shell.get_array(#base_name).to_vec();
                    }),
                    VarType::StrSlice => {}
                }
            }
        }
        i += 1;
    }
    quote! { #(#syncs)* }
}

fn visit_param_op_words(op: &ParamExpansionOp, visit: &mut impl FnMut(&Word)) {
    match op {
        ParamExpansionOp::UseDefault { default, .. }
        | ParamExpansionOp::AssignDefault { default, .. } => visit(default),
        ParamExpansionOp::UseAlt { alt, .. } => visit(alt),
        ParamExpansionOp::ArrayElement { index } => visit(index),
        ParamExpansionOp::ArrayElemTrim { index, pattern, .. } => {
            visit(index);
            visit(pattern);
        }
        ParamExpansionOp::ArrayElemReplace {
            index,
            pattern,
            replacement,
            ..
        } => {
            visit(index);
            visit(pattern);
            visit(replacement);
        }
        ParamExpansionOp::ArrayElemSubstring {
            index,
            offset,
            length,
        } => {
            visit(index);
            visit(offset);
            if let Some(len) = length {
                visit(len);
            }
        }
        ParamExpansionOp::ArrayReplace {
            pattern,
            replacement,
            ..
        }
        | ParamExpansionOp::Replace {
            pattern,
            replacement,
            ..
        } => {
            visit(pattern);
            visit(replacement);
        }
        ParamExpansionOp::ArraySlice { offset, length }
        | ParamExpansionOp::Substring { offset, length } => {
            visit(offset);
            if let Some(len) = length {
                visit(len);
            }
        }
        ParamExpansionOp::Trim { pattern, .. } => visit(pattern),
        ParamExpansionOp::CaseModify { pattern, .. } => {
            if let Some(pat) = pattern {
                visit(pat);
            }
        }
        ParamExpansionOp::Length
        | ParamExpansionOp::ArrayAll
        | ParamExpansionOp::ArrayAllIfSet
        | ParamExpansionOp::ArrayKeys
        | ParamExpansionOp::Indirect => {}
    }
}

fn visit_test_expr_words(expr: &TestExpr, visit: &mut impl FnMut(&Word)) {
    match expr {
        TestExpr::FileTest { path, .. } => visit(path),
        TestExpr::Unary { operand, .. } => visit(operand),
        TestExpr::Binary { lhs, rhs, .. } => {
            visit(lhs);
            visit(rhs);
        }
        TestExpr::Not(inner) => visit_test_expr_words(inner, visit),
        TestExpr::And(a, b) | TestExpr::Or(a, b) => {
            visit_test_expr_words(a, visit);
            visit_test_expr_words(b, visit);
        }
    }
}

fn word_uses_namerefs(word: &Word) -> bool {
    word.parts.iter().any(|part| match part {
        WordPart::CommandSubst(stmt) | WordPart::ProcessSubst { stmt, .. } => {
            stmt_uses_namerefs(stmt)
        }
        WordPart::ParamExpansion { op, .. } => {
            let mut found = false;
            visit_param_op_words(op, &mut |w| {
                if word_uses_namerefs(w) {
                    found = true;
                }
            });
            found
        }
        WordPart::Literal(_) | WordPart::VarRef(_) | WordPart::ArithExpansion(_) => false,
    })
}

fn stmts_use_namerefs(stmts: &[Stmt]) -> bool {
    stmts.iter().any(stmt_uses_namerefs)
}

fn block_uses_namerefs(block: &Block) -> bool {
    stmts_use_namerefs(&block.statements) || redirects_use_namerefs(&block.redirects)
}

fn redirects_use_namerefs(redirects: &[Redirect]) -> bool {
    redirects.iter().any(|r| {
        word_uses_namerefs(&r.target) || r.proc_subst.as_deref().is_some_and(stmt_uses_namerefs)
    })
}

fn assign_uses_namerefs(a: &Assignment) -> bool {
    match &a.value {
        AssignValue::Scalar(w) => word_uses_namerefs(w),
        AssignValue::Array(items) => items.iter().any(|item| {
            item.key.as_ref().is_some_and(word_uses_namerefs) || word_uses_namerefs(&item.value)
        }),
    }
}

fn stmt_uses_namerefs(stmt: &Stmt) -> bool {
    match stmt {
        Stmt::Assign(a) => assign_uses_namerefs(a),
        Stmt::Command(c) => {
            let cmd_name = c.name.as_ref().map(|w| w.raw.as_str()).unwrap_or("");
            let is_decl = matches!(cmd_name, "declare" | "local" | "typeset")
                && c.args.iter().any(|a| {
                    (a.raw.starts_with('-') && !a.raw.contains('=') && a.raw.contains('n'))
                        || (a.raw.starts_with('$') && !a.raw.contains('='))
                });
            let is_eval_decl = cmd_name == "eval"
                && c.args.iter().any(|a| {
                    a.raw.contains("declare")
                        || a.raw.contains("local")
                        || a.raw.contains("typeset")
                        || a.raw.contains("-n")
                });
            is_decl
                || is_eval_decl
                || c.name.as_ref().is_some_and(word_uses_namerefs)
                || c.args.iter().any(word_uses_namerefs)
                || c.env_assignments.iter().any(assign_uses_namerefs)
                || redirects_use_namerefs(&c.redirects)
        }
        Stmt::Function(f) => block_uses_namerefs(&f.body),
        Stmt::If(i) => {
            block_uses_namerefs(&i.condition)
                || block_uses_namerefs(&i.then_branch)
                || i.elif_branches
                    .iter()
                    .any(|b| block_uses_namerefs(&b.condition) || block_uses_namerefs(&b.body))
                || i.else_branch.as_ref().is_some_and(block_uses_namerefs)
        }
        Stmt::Case(c) => {
            word_uses_namerefs(&c.value)
                || c.items.iter().any(|item| {
                    item.patterns.iter().any(word_uses_namerefs) || block_uses_namerefs(&item.body)
                })
        }
        Stmt::For(f) => {
            f.values
                .as_ref()
                .is_some_and(|vals| vals.iter().any(word_uses_namerefs))
                || block_uses_namerefs(&f.body)
        }
        Stmt::ArithFor(f) => block_uses_namerefs(&f.body),
        Stmt::Loop(l) => {
            block_uses_namerefs(&l.condition)
                || block_uses_namerefs(&l.body)
                || redirects_use_namerefs(&l.redirects)
        }
        Stmt::Block(b) => block_uses_namerefs(b),
        Stmt::AndOr(ao) => {
            stmt_uses_namerefs(&ao.first) || ao.rest.iter().any(|r| stmt_uses_namerefs(&r.rhs))
        }
        Stmt::Pipeline(p) => p.commands.iter().any(stmt_uses_namerefs),
        Stmt::Background(bg) => stmt_uses_namerefs(&bg.inner),
        Stmt::Test(t) => {
            let mut found = false;
            visit_test_expr_words(&t.expr, &mut |w| {
                if word_uses_namerefs(w) {
                    found = true;
                }
            });
            found
        }
        Stmt::Return { code, .. } => code.as_ref().is_some_and(word_uses_namerefs),
        Stmt::Source {
            path, args, body, ..
        } => {
            word_uses_namerefs(path)
                || args.iter().any(word_uses_namerefs)
                || body.as_ref().is_some_and(block_uses_namerefs)
        }
        Stmt::Arith(_) | Stmt::Unsupported { .. } | Stmt::RawRust { .. } => false,
    }
}

fn collect_arith_idents(expr: &str, out: &mut HashSet<String>, capture_all: &mut bool) {
    if expr.contains('$') {
        *capture_all = true;
    }
    let bytes = expr.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_alphabetic() || b == b'_' {
            let start = i;
            i += 1;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            out.insert(expr[start..i].to_owned());
        } else {
            i += 1;
        }
    }
}

fn collect_referenced_vars_in_word(word: &Word, out: &mut HashSet<String>, capture_all: &mut bool) {
    for part in &word.parts {
        match part {
            WordPart::Literal(_) => {}
            WordPart::VarRef(name) => {
                out.insert(name.clone());
            }
            WordPart::CommandSubst(stmt) | WordPart::ProcessSubst { stmt, .. } => {
                collect_referenced_vars_in_stmt(stmt, out, capture_all);
            }
            WordPart::ArithExpansion(raw) => {
                collect_arith_idents(raw, out, capture_all);
            }
            WordPart::ParamExpansion { name, op } => {
                out.insert(name.clone());
                if let Some(arr_name) = name
                    .strip_suffix("[@]")
                    .or_else(|| name.strip_suffix("[*]"))
                {
                    out.insert(arr_name.to_owned());
                }
                match op {
                    ParamExpansionOp::ArrayElement { index }
                    | ParamExpansionOp::ArrayElemTrim { index, .. }
                    | ParamExpansionOp::ArrayElemReplace { index, .. } => {
                        collect_arith_idents(&index.raw, out, capture_all);
                    }
                    ParamExpansionOp::ArrayElemSubstring {
                        index,
                        offset,
                        length,
                    } => {
                        collect_arith_idents(&index.raw, out, capture_all);
                        collect_arith_idents(&offset.raw, out, capture_all);
                        if let Some(len) = length {
                            collect_arith_idents(&len.raw, out, capture_all);
                        }
                    }
                    ParamExpansionOp::ArraySlice { offset, length }
                    | ParamExpansionOp::Substring { offset, length } => {
                        collect_arith_idents(&offset.raw, out, capture_all);
                        if let Some(len) = length {
                            collect_arith_idents(&len.raw, out, capture_all);
                        }
                    }
                    _ => {}
                }
                visit_param_op_words(op, &mut |w| {
                    collect_referenced_vars_in_word(w, out, capture_all);
                });
            }
        }
    }
}

fn collect_referenced_vars_in_assign(
    a: &Assignment,
    out: &mut HashSet<String>,
    capture_all: &mut bool,
) {
    match &a.target {
        AssignTarget::Variable { name } => {
            out.insert(name.clone());
        }
        AssignTarget::ArrayElement { name, index } => {
            out.insert(name.clone());
            collect_arith_idents(index, out, capture_all);
        }
    }
    match &a.value {
        AssignValue::Scalar(w) => collect_referenced_vars_in_word(w, out, capture_all),
        AssignValue::Array(items) => {
            for item in items {
                if let Some(k) = &item.key {
                    collect_referenced_vars_in_word(k, out, capture_all);
                }
                collect_referenced_vars_in_word(&item.value, out, capture_all);
            }
        }
    }
}

fn collect_referenced_vars_in_redirects(
    redirects: &[Redirect],
    out: &mut HashSet<String>,
    capture_all: &mut bool,
) {
    for r in redirects {
        collect_referenced_vars_in_word(&r.target, out, capture_all);
        if let Some(ps) = &r.proc_subst {
            collect_referenced_vars_in_stmt(ps, out, capture_all);
        }
    }
}

fn collect_referenced_vars_in_block(
    block: &Block,
    out: &mut HashSet<String>,
    capture_all: &mut bool,
) {
    for s in &block.statements {
        collect_referenced_vars_in_stmt(s, out, capture_all);
    }
    collect_referenced_vars_in_redirects(&block.redirects, out, capture_all);
}

fn collect_referenced_vars_in_stmts(
    stmts: &[&Stmt],
    out: &mut HashSet<String>,
    capture_all: &mut bool,
) {
    for stmt in stmts {
        collect_referenced_vars_in_stmt(stmt, out, capture_all);
    }
}

fn collect_referenced_vars_in_stmt(stmt: &Stmt, out: &mut HashSet<String>, capture_all: &mut bool) {
    match stmt {
        Stmt::Assign(a) => collect_referenced_vars_in_assign(a, out, capture_all),
        Stmt::Command(c) => {
            let cmd_name = c.name.as_ref().map(|w| w.raw.as_str()).unwrap_or("");
            if matches!(cmd_name, "eval" | "source" | ".") {
                *capture_all = true;
            }
            if matches!(cmd_name, "unset" | "read") {
                for arg in &c.args {
                    let vn = unquote_bash_word(&arg.raw);
                    if !vn.starts_with('-') {
                        let base = vn.split('[').next().unwrap_or(&vn);
                        out.insert(base.to_owned());
                    }
                }
            }
            if cmd_name == "printf" && c.args.len() >= 2 && c.args[0].raw == "-v" {
                out.insert(unquote_bash_word(&c.args[1].raw));
            }
            if let Some(name) = &c.name {
                collect_referenced_vars_in_word(name, out, capture_all);
            }
            for arg in &c.args {
                collect_referenced_vars_in_word(arg, out, capture_all);
            }
            for assign in &c.env_assignments {
                collect_referenced_vars_in_assign(assign, out, capture_all);
            }
            collect_referenced_vars_in_redirects(&c.redirects, out, capture_all);
        }
        Stmt::If(i) => {
            collect_referenced_vars_in_block(&i.condition, out, capture_all);
            collect_referenced_vars_in_block(&i.then_branch, out, capture_all);
            for b in &i.elif_branches {
                collect_referenced_vars_in_block(&b.condition, out, capture_all);
                collect_referenced_vars_in_block(&b.body, out, capture_all);
            }
            if let Some(e) = &i.else_branch {
                collect_referenced_vars_in_block(e, out, capture_all);
            }
        }
        Stmt::Case(c) => {
            collect_referenced_vars_in_word(&c.value, out, capture_all);
            for item in &c.items {
                for p in &item.patterns {
                    collect_referenced_vars_in_word(p, out, capture_all);
                }
                collect_referenced_vars_in_block(&item.body, out, capture_all);
            }
        }
        Stmt::For(f) => {
            out.insert(f.variable.clone());
            if let Some(vals) = &f.values {
                for w in vals {
                    collect_referenced_vars_in_word(w, out, capture_all);
                }
            }
            collect_referenced_vars_in_block(&f.body, out, capture_all);
        }
        Stmt::ArithFor(f) => {
            if let Some(a) = &f.initializer {
                collect_arith_idents(&a.raw, out, capture_all);
            }
            if let Some(a) = &f.condition {
                collect_arith_idents(&a.raw, out, capture_all);
            }
            if let Some(a) = &f.updater {
                collect_arith_idents(&a.raw, out, capture_all);
            }
            collect_referenced_vars_in_block(&f.body, out, capture_all);
        }
        Stmt::Arith(a) => collect_arith_idents(&a.raw, out, capture_all),
        Stmt::Loop(l) => {
            collect_referenced_vars_in_block(&l.condition, out, capture_all);
            collect_referenced_vars_in_block(&l.body, out, capture_all);
            collect_referenced_vars_in_redirects(&l.redirects, out, capture_all);
        }
        Stmt::Block(b) => {
            if b.is_subshell {
                *capture_all = true;
            }
            collect_referenced_vars_in_block(b, out, capture_all);
        }
        Stmt::Test(t) => {
            visit_test_expr_words(&t.expr, &mut |w| {
                collect_referenced_vars_in_word(w, out, capture_all);
            });
        }
        Stmt::AndOr(ao) => {
            collect_referenced_vars_in_stmt(&ao.first, out, capture_all);
            for r in &ao.rest {
                collect_referenced_vars_in_stmt(&r.rhs, out, capture_all);
            }
        }
        Stmt::Pipeline(p) => {
            for c in &p.commands {
                collect_referenced_vars_in_stmt(c, out, capture_all);
            }
        }
        Stmt::Background(bg) => {
            *capture_all = true;
            collect_referenced_vars_in_stmt(&bg.inner, out, capture_all);
        }
        Stmt::Return { code, .. } => {
            if let Some(w) = code {
                collect_referenced_vars_in_word(w, out, capture_all);
            }
        }
        Stmt::Source {
            path, args, body, ..
        } => {
            if body.is_none() {
                *capture_all = true;
            }
            collect_referenced_vars_in_word(path, out, capture_all);
            for arg in args {
                collect_referenced_vars_in_word(arg, out, capture_all);
            }
            if let Some(b) = body {
                collect_referenced_vars_in_block(b, out, capture_all);
            }
        }
        Stmt::Function(_) | Stmt::Unsupported { .. } | Stmt::RawRust { .. } => {}
    }
}

fn collect_functions_in_stmts(
    stmts: &[Stmt],
    functions: &mut HashMap<String, syn::Ident>,
    redefined_functions: &mut HashSet<String>,
    fn_def_idents: &mut HashMap<(String, Option<bash2rust_ir::SourceSpan>), syn::Ident>,
    all_functions: &mut Vec<(syn::Ident, FunctionDef)>,
    used: &mut HashSet<String>,
) {
    for stmt in stmts {
        collect_functions_in_stmt(
            stmt,
            functions,
            redefined_functions,
            fn_def_idents,
            all_functions,
            used,
        );
    }
}

fn collect_functions_in_stmt(
    stmt: &Stmt,
    functions: &mut HashMap<String, syn::Ident>,
    redefined_functions: &mut HashSet<String>,
    fn_def_idents: &mut HashMap<(String, Option<bash2rust_ir::SourceSpan>), syn::Ident>,
    all_functions: &mut Vec<(syn::Ident, FunctionDef)>,
    used: &mut HashSet<String>,
) {
    match stmt {
        Stmt::Function(func) => {
            let base = to_snake_ident_base(&func.name);
            let mut candidate = base.clone();
            let mut suffix = 2usize;
            while used.contains(&candidate) || candidate == "main" {
                candidate = format!("{base}_{suffix}");
                suffix += 1;
            }
            used.insert(candidate.clone());
            let ident = safe_ident(&candidate);
            if functions.contains_key(&func.name) {
                redefined_functions.insert(func.name.clone());
            } else {
                functions.insert(func.name.clone(), ident.clone());
            }
            fn_def_idents.insert((func.name.clone(), func.span), ident.clone());
            all_functions.push((ident, func.clone()));
            collect_functions_in_stmts(
                &func.body.statements,
                functions,
                redefined_functions,
                fn_def_idents,
                all_functions,
                used,
            );
        }
        Stmt::If(i) => {
            collect_functions_in_stmts(
                &i.condition.statements,
                functions,
                redefined_functions,
                fn_def_idents,
                all_functions,
                used,
            );
            collect_functions_in_stmts(
                &i.then_branch.statements,
                functions,
                redefined_functions,
                fn_def_idents,
                all_functions,
                used,
            );
            for b in &i.elif_branches {
                collect_functions_in_stmts(
                    &b.condition.statements,
                    functions,
                    redefined_functions,
                    fn_def_idents,
                    all_functions,
                    used,
                );
                collect_functions_in_stmts(
                    &b.body.statements,
                    functions,
                    redefined_functions,
                    fn_def_idents,
                    all_functions,
                    used,
                );
            }
            if let Some(e) = &i.else_branch {
                collect_functions_in_stmts(
                    &e.statements,
                    functions,
                    redefined_functions,
                    fn_def_idents,
                    all_functions,
                    used,
                );
            }
        }
        Stmt::Case(c) => {
            for item in &c.items {
                collect_functions_in_stmts(
                    &item.body.statements,
                    functions,
                    redefined_functions,
                    fn_def_idents,
                    all_functions,
                    used,
                );
            }
        }
        Stmt::For(f) => {
            collect_functions_in_stmts(
                &f.body.statements,
                functions,
                redefined_functions,
                fn_def_idents,
                all_functions,
                used,
            );
        }
        Stmt::ArithFor(f) => {
            collect_functions_in_stmts(
                &f.body.statements,
                functions,
                redefined_functions,
                fn_def_idents,
                all_functions,
                used,
            );
        }
        Stmt::Loop(l) => {
            collect_functions_in_stmts(
                &l.condition.statements,
                functions,
                redefined_functions,
                fn_def_idents,
                all_functions,
                used,
            );
            collect_functions_in_stmts(
                &l.body.statements,
                functions,
                redefined_functions,
                fn_def_idents,
                all_functions,
                used,
            );
        }
        Stmt::Block(b) => {
            collect_functions_in_stmts(
                &b.statements,
                functions,
                redefined_functions,
                fn_def_idents,
                all_functions,
                used,
            );
        }
        Stmt::Source { body: Some(b), .. } => {
            collect_functions_in_stmts(
                &b.statements,
                functions,
                redefined_functions,
                fn_def_idents,
                all_functions,
                used,
            );
        }
        Stmt::AndOr(ao) => {
            collect_functions_in_stmt(
                &ao.first,
                functions,
                redefined_functions,
                fn_def_idents,
                all_functions,
                used,
            );
            for r in &ao.rest {
                collect_functions_in_stmt(
                    &r.rhs,
                    functions,
                    redefined_functions,
                    fn_def_idents,
                    all_functions,
                    used,
                );
            }
        }
        Stmt::Pipeline(p) => {
            collect_functions_in_stmts(
                &p.commands,
                functions,
                redefined_functions,
                fn_def_idents,
                all_functions,
                used,
            );
        }
        Stmt::Background(bg) => {
            collect_functions_in_stmts(
                std::slice::from_ref(bg.inner.as_ref()),
                functions,
                redefined_functions,
                fn_def_idents,
                all_functions,
                used,
            );
        }
        _ => {}
    }
}

/// Parses an AI-generated Rust snippet into [`syn::Stmt`]s.
///
/// Accepts either a full `fn main() { ... }` file (unwrapping its body statements while
/// preserving sibling items such as `use` imports) or bare statements parsed inside `{ ... }`.
pub fn parse_rust_snippet(code: &str) -> Result<Vec<syn::Stmt>, CodegenError> {
    if let Ok(file) = syn::parse_file(code) {
        if file
            .items
            .iter()
            .any(|item| matches!(item, syn::Item::Fn(f) if f.sig.ident == "main"))
        {
            let mut stmts = Vec::new();
            for item in file.items {
                match item {
                    syn::Item::Fn(item_fn) if item_fn.sig.ident == "main" => {
                        stmts.extend(item_fn.block.stmts);
                    }
                    other => stmts.push(syn::Stmt::Item(other)),
                }
            }
            return Ok(stmts);
        }
    }

    let wrapped = format!("{{ {code} }}");
    match syn::parse_str::<syn::Block>(&wrapped) {
        Ok(block) => Ok(block.stmts),
        Err(err) => Err(CodegenError::InvalidAiRust {
            message: err.to_string(),
            code: code.to_owned(),
        }),
    }
}

fn validate_raw_rust_in_block(block: &Block) -> Result<(), CodegenError> {
    for stmt in &block.statements {
        validate_raw_rust_in_stmt(stmt)?;
    }
    Ok(())
}

fn validate_raw_rust_in_stmt(stmt: &Stmt) -> Result<(), CodegenError> {
    match stmt {
        Stmt::RawRust { code, .. } => {
            let _ = parse_rust_snippet(code)?;
            Ok(())
        }
        Stmt::If(i) => {
            validate_raw_rust_in_block(&i.condition)?;
            validate_raw_rust_in_block(&i.then_branch)?;
            for b in &i.elif_branches {
                validate_raw_rust_in_block(&b.condition)?;
                validate_raw_rust_in_block(&b.body)?;
            }
            if let Some(e) = &i.else_branch {
                validate_raw_rust_in_block(e)?;
            }
            Ok(())
        }
        Stmt::For(f) => validate_raw_rust_in_block(&f.body),
        Stmt::ArithFor(f) => validate_raw_rust_in_block(&f.body),
        Stmt::Loop(l) => {
            validate_raw_rust_in_block(&l.condition)?;
            validate_raw_rust_in_block(&l.body)
        }
        Stmt::Function(f) => validate_raw_rust_in_block(&f.body),
        Stmt::Block(b) => validate_raw_rust_in_block(b),
        Stmt::Source { body: Some(b), .. } => validate_raw_rust_in_block(b),
        Stmt::Source { body: None, .. } => Ok(()),
        Stmt::Case(c) => {
            for item in &c.items {
                validate_raw_rust_in_block(&item.body)?;
            }
            Ok(())
        }
        Stmt::AndOr(ao) => {
            validate_raw_rust_in_stmt(&ao.first)?;
            for item in &ao.rest {
                validate_raw_rust_in_stmt(&item.rhs)?;
            }
            Ok(())
        }
        Stmt::Pipeline(p) => {
            for c in &p.commands {
                validate_raw_rust_in_stmt(c)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

/// Emits a valid Rust `fn main() -> Result<(), Box<dyn std::error::Error>>` [`TokenStream`]
/// along with any hoisted top-level Bash function definitions.
pub fn emit_program_tokens(program: &IrProgram) -> Result<TokenStream, CodegenError> {
    for stmt in &program.statements {
        validate_raw_rust_in_stmt(stmt)?;
    }

    let ctx = CodegenCtx::from_program(program);
    let mut fn_items = Vec::new();
    for (fn_ident, func) in &ctx.all_functions {
        fn_items.push(emit_function_def(&ctx, fn_ident, func));
    }
    let outlined_items = ctx.outlined_fns.borrow().clone();
    let mut main_stmts = Vec::new();
    let mut main_scope = Scope::from_ctx(&ctx, false);

    let mut nested_assigns = Vec::new();
    for stmt in &program.statements {
        if !matches!(stmt, Stmt::Function(_) | Stmt::Assign(_)) {
            collect_stmt_assigns(stmt, &mut nested_assigns);
        }
    }
    let mut hoisted_main = Vec::new();
    for (name, is_array) in nested_assigns {
        if main_scope.get(&name).is_none() {
            let ty = if is_array {
                VarType::OwnedArray
            } else {
                VarType::OwnedString
            };
            let ident = main_scope.declare(&name, ty);
            if is_array {
                hoisted_main.push(quote! { let mut #ident: Vec<String> = Vec::new(); });
            } else if name == "IFS" {
                hoisted_main.push(quote! { let mut #ident = String::from(" \t\n"); });
            } else {
                hoisted_main.push(quote! { let mut #ident = String::new(); });
            }
        }
    }

    for stmt in &program.statements {
        if !matches!(stmt, Stmt::Function(_)) {
            main_stmts.push(emit_stmt(&ctx, &mut main_scope, stmt));
        }
    }

    let mut dynamic_arms: Vec<TokenStream> = Vec::new();
    let mut seen_arm_names: HashSet<String> = HashSet::new();
    for (bash_name, fn_ident) in &ctx.functions {
        if seen_arm_names.insert(bash_name.clone()) {
            dynamic_arms.push(quote! {
                #bash_name => {
                    #fn_ident(__shell, args)?;
                    return Ok(Some(__shell.last_status));
                }
            });
        }
    }
    for (fn_ident, _) in &ctx.all_functions {
        let impl_key = fn_ident.to_string();
        if seen_arm_names.insert(impl_key.clone()) {
            dynamic_arms.push(quote! {
                #impl_key => {
                    #fn_ident(__shell, args)?;
                    return Ok(Some(__shell.last_status));
                }
            });
        }
    }

    let fn_names: Vec<&String> = ctx.functions.keys().collect();
    Ok(quote! {
        #(#fn_items)*
        #(#outlined_items)*

        #[allow(dead_code)]
        fn __dispatch_dynamic_fn(
            __shell: &mut bash2rust_runtime::ShellState,
            prog: &str,
            args: &[&str],
        ) -> Result<Option<i32>, Box<dyn std::error::Error>> {
            if let Some(__ov) = __shell.get_fn_override(prog).map(str::to_owned) {
                match __ov.as_str() {
                    #(#dynamic_arms)*
                    _ => {}
                }
            }
            if let Some(__res) = __shell.call_sourced_fn(prog, args) {
                return Ok(Some(__res?));
            }
            match prog {
                #(#dynamic_arms)*
                _ => Ok(None),
            }
        }

        fn main() -> Result<(), Box<dyn std::error::Error>> {
            let mut __shell = bash2rust_runtime::ShellState::default();
            __shell.set_fn_dispatcher(__dispatch_dynamic_fn);
            __shell.register_functions(&[#(#fn_names),*]);
            let _ = &mut __shell;
            let __cli_args: Vec<String> = std::env::args().skip(1).collect();
            #[allow(unused_mut)]
            let mut __pos_storage: Vec<String> = Vec::new();
            let _ = &__pos_storage;
            #[allow(unused_mut)]
            let mut args: Vec<&str> = __cli_args.iter().map(String::as_str).collect();
            let _ = &args;
            __shell.set_positional_args(&args);
            #(#hoisted_main)*
            #(#main_stmts)*
            __shell.run_exit_trap();
            if __shell.last_status != 0 {
                std::process::exit(__shell.last_status);
            }
            Ok(())
        }
    })
}

/// Emits and validates a [`syn::File`] for the given [`IrProgram`].
pub fn emit_program_file(program: &IrProgram) -> Result<syn::File, CodegenError> {
    let tokens = emit_program_tokens(program)?;
    Ok(syn::parse2::<syn::File>(tokens)?)
}

/// Generates formatted Rust source code for the given [`IrProgram`].
pub fn generate_rust(program: &IrProgram) -> Result<String, CodegenError> {
    let file = emit_program_file(program)?;
    Ok(prettyplease::unparse(&file))
}

/// Emits a [`Block`] of statements as a [`TokenStream`].
pub fn emit_block(block: &Block) -> TokenStream {
    let ctx = CodegenCtx::empty();
    let mut scope = Scope::with_source(false, &ctx.source_name);
    emit_block_with(&ctx, &mut scope, block)
}

fn emit_block_with(ctx: &CodegenCtx, scope: &mut Scope, block: &Block) -> TokenStream {
    let stmts: Vec<TokenStream> = block
        .statements
        .iter()
        .map(|s| emit_stmt(ctx, scope, s))
        .collect();
    quote! { #(#stmts)* }
}

/// Emits a single IR [`Stmt`] as a [`TokenStream`].
pub fn emit_stmt_standalone(stmt: &Stmt) -> TokenStream {
    let ctx = CodegenCtx::empty();
    let mut scope = Scope::with_source(false, &ctx.source_name);
    emit_stmt(&ctx, &mut scope, stmt)
}

fn emit_stmt(ctx: &CodegenCtx, scope: &mut Scope, stmt: &Stmt) -> TokenStream {
    match stmt {
        Stmt::Assign(assign) => emit_assignment_with(scope, assign),
        Stmt::If(if_stmt) => emit_if_stmt_with(ctx, scope, if_stmt),
        Stmt::Case(case_stmt) => emit_case_stmt_with(ctx, scope, case_stmt),
        Stmt::For(for_stmt) => emit_for_stmt_with(ctx, scope, for_stmt),
        Stmt::ArithFor(arith_for) => emit_arith_for_stmt_with(ctx, scope, arith_for),
        Stmt::Arith(arith) => emit_arith_stmt(scope, arith),
        Stmt::Loop(loop_stmt) => emit_loop_stmt_with(ctx, scope, loop_stmt),
        Stmt::Function(func) => {
            if ctx.redefined_functions.contains(&func.name) {
                if let Some(ident) = ctx.fn_def_idents.get(&(func.name.clone(), func.span)) {
                    let bash_name = &func.name;
                    let impl_name = ident.to_string();
                    return quote! {
                        __shell.set_fn_override(#bash_name, #impl_name);
                    };
                }
            }
            quote! {}
        }
        Stmt::Return { code, .. } => emit_return_stmt(scope, code.as_ref()),
        Stmt::Source {
            path, args, body, ..
        } => {
            if let Some(inc_block) = body {
                let mut hoisted_assigns = Vec::new();
                if !scope.in_function {
                    collect_block_assigns(inc_block, &mut hoisted_assigns);
                }
                let mut hoisted = Vec::new();
                for (name, is_array) in hoisted_assigns {
                    if scope.get(&name).is_none() {
                        if is_array {
                            let ident = scope.declare(&name, VarType::OwnedArray);
                            hoisted.push(quote! {
                                let mut #ident: Vec<String> = Vec::new();
                            });
                        } else {
                            let ident = scope.declare(&name, VarType::OwnedString);
                            hoisted.push(quote! {
                                let mut #ident = String::new();
                            });
                        }
                    }
                }
                let saved_in_source = scope.in_source;
                let saved_ret_bool = scope.return_is_bool;
                scope.in_source = true;
                scope.return_is_bool = false;
                let inner = emit_block_with(ctx, scope, inc_block);
                scope.in_source = saved_in_source;
                scope.return_is_bool = saved_ret_bool;
                let errexit_stmt = if scope.unguarded {
                    quote! {}
                } else {
                    quote! { __shell.check_errexit()?; }
                };
                if args.is_empty() {
                    quote! {
                        #(#hoisted)*
                        {
                            let __src_res = (|| -> Result<(), Box<dyn std::error::Error>> {
                                #inner
                                Ok(())
                            })();
                            __src_res?;
                            #errexit_stmt
                        }
                    }
                } else {
                    let (args_setup, args_slice) = emit_command_args_setup(scope, args);
                    quote! {
                        #(#hoisted)*
                        {
                            #args_setup
                            let __saved_pos = __shell.positional_args.clone();
                            let __saved_local_args = args;
                            let mut args: Vec<&str> = (#args_slice).to_vec();
                            let _ = &args;
                            __shell.set_positional_args(&args);
                            let __src_res = (|| -> Result<(), Box<dyn std::error::Error>> {
                                #inner
                                Ok(())
                            })();
                            args = __saved_local_args;
                            let _ = &args;
                            __shell.set_positional_args(&args);
                            __shell.positional_args = __saved_pos;
                            __src_res?;
                            #errexit_stmt
                        }
                    }
                }
            } else {
                let path_expr = emit_word_string_expr(scope, path);
                let (args_setup, args_slice) = emit_command_args_setup(scope, args);
                let (pre_sync, post_sync) = emit_local_vars_sync(scope);
                let errexit_stmt = if scope.unguarded {
                    quote! {}
                } else {
                    quote! { __shell.check_errexit()?; }
                };
                quote! {
                    {
                        let __src_path = #path_expr;
                        #args_setup
                        #(#pre_sync)*
                        let _ = __shell.source_file(&__src_path, #args_slice)?;
                        #(#post_sync)*
                        #errexit_stmt
                    }
                }
            }
        }
        Stmt::Block(block) => {
            if block.is_subshell {
                let mut sub_scope = scope.clone();
                sub_scope.return_is_bool = false;
                sub_scope.mut_ref_vars.clear();
                sub_scope.readonly_ref_vars.clear();
                let inner = emit_block_with(ctx, &mut sub_scope, block);
                let shadows: Vec<TokenStream> = scope
                    .vars
                    .values()
                    .map(|b| {
                        let ident = &b.ident;
                        match b.ty {
                            VarType::OwnedString | VarType::OwnedArray => {
                                quote! { let mut #ident = #ident.clone(); }
                            }
                            VarType::StrSlice => {
                                quote! { let #ident = #ident; }
                            }
                        }
                    })
                    .collect();
                let has_stdin_redir = block.redirects.iter().any(|r| {
                    r.fd == Some(0)
                        || (r.fd.is_none()
                            && matches!(
                                r.kind,
                                RedirectKind::Input
                                    | RedirectKind::HereDoc { .. }
                                    | RedirectKind::HereString
                                    | RedirectKind::InputProcSubst
                            ))
                });
                let (save_stdin, restore_stdin) = if has_stdin_redir {
                    (
                        quote! { let __saved_stdin = __shell.take_stdin_state(); },
                        quote! { __shell.set_stdin_state(__saved_stdin); },
                    )
                } else {
                    (quote! {}, quote! {})
                };
                let (pre_redir, post_redir) = if block.redirects.is_empty() {
                    (quote! {}, quote! {})
                } else {
                    let (redir_bindings, redir_specs_in) =
                        emit_redirect_specs_with_bindings(scope, &block.redirects);
                    let redir_specs_out = redir_specs_in.clone();
                    (
                        quote! {
                            #(#redir_bindings)*
                            __shell.push_stdin_from_redirects(&[#(#redir_specs_in),*])?;
                            __shell.push_stdout_capture();
                        },
                        quote! {
                            let __captured = __shell.pop_stdout_capture_raw();
                            __shell.apply_captured_redirects(&__captured, &[#(#redir_specs_out),*])?;
                        },
                    )
                };
                let errexit_after = if scope.unguarded {
                    quote! {}
                } else {
                    quote! { __shell.check_errexit()?; }
                };
                quote! {
                    {
                        let __saved_cwd = std::env::current_dir().ok();
                        let __saved_vars = __shell.vars_snapshot();
                        #save_stdin
                        let __saved_opts = (
                            __shell.errexit,
                            __shell.nounset,
                            __shell.pipefail,
                            __shell.ifs.clone(),
                        );
                        #pre_redir
                        __shell.enter_subshell();
                        let __sub_res = (|| -> Result<(), Box<dyn std::error::Error>> {
                            #(#shadows)*
                            #inner
                            Ok(())
                        })();
                        __shell.leave_subshell();
                        __shell.restore_vars(__saved_vars);
                        __shell.errexit = __saved_opts.0;
                        __shell.nounset = __saved_opts.1;
                        __shell.pipefail = __saved_opts.2;
                        __shell.ifs = __saved_opts.3;
                        if let Some(__d) = __saved_cwd {
                            let _ = std::env::set_current_dir(__d);
                        }
                        #post_redir
                        #restore_stdin
                        if let Err(__e) = __sub_res {
                            if let Some(bash2rust_runtime::RuntimeError::SubshellExit(__code)) =
                                __e.downcast_ref::<bash2rust_runtime::RuntimeError>()
                            {
                                __shell.set_status(*__code);
                            } else {
                                return Err(__e);
                            }
                        }
                        #errexit_after
                    }
                }
            } else {
                let inner = emit_block_with(ctx, scope, block);
                if block.redirects.is_empty() {
                    quote! { { #inner } }
                } else {
                    let (redir_bindings, redir_specs_in) =
                        emit_redirect_specs_with_bindings(scope, &block.redirects);
                    let redir_specs_out = redir_specs_in.clone();
                    quote! {
                        {
                            #(#redir_bindings)*
                            __shell.push_stdin_from_redirects(&[#(#redir_specs_in),*])?;
                            __shell.push_stdout_capture();
                            #inner
                            let __captured = __shell.pop_stdout_capture_raw();
                            __shell.apply_captured_redirects(&__captured, &[#(#redir_specs_out),*])?;
                        }
                    }
                }
            }
        }
        Stmt::Command(cmd) => emit_command_call(ctx, scope, cmd),
        Stmt::Test(test_stmt) => emit_test_stmt(scope, test_stmt),
        Stmt::AndOr(and_or) => emit_and_or_stmt(ctx, scope, and_or),
        Stmt::Pipeline(pipeline) => emit_pipeline_stmt(ctx, scope, pipeline),
        Stmt::Background(bg) => emit_background_stmt(ctx, scope, &bg.inner),
        Stmt::Unsupported { construct, raw, .. } => {
            quote! {
                let _ = (#construct, #raw);
            }
        }
        Stmt::RawRust { code, .. } => match parse_rust_snippet(code) {
            Ok(stmts) => quote! { #(#stmts)* },
            Err(_) => quote! {},
        },
    }
}

fn emit_background_stmt(ctx: &CodegenCtx, scope: &mut Scope, inner: &Stmt) -> TokenStream {
    let mut sub_scope = scope.clone();
    sub_scope.return_is_bool = false;
    sub_scope.unguarded = true;
    sub_scope.mut_ref_vars.clear();
    sub_scope.readonly_ref_vars.clear();

    let (pre_sync, _) = emit_local_vars_sync(scope);
    let shadows: Vec<TokenStream> = scope
        .vars
        .values()
        .map(|b| {
            let ident = &b.ident;
            match b.ty {
                VarType::OwnedString | VarType::OwnedArray => {
                    quote! { let mut #ident = #ident.clone(); }
                }
                VarType::StrSlice => quote! { let #ident = #ident; },
            }
        })
        .collect();
    let inner_tokens = emit_stmt(ctx, &mut sub_scope, inner);
    quote! {
        {
            #(#pre_sync)*
            __shell.spawn_background(|__shell| {
                #(#shadows)*
                #inner_tokens
                Ok(())
            })?;
        }
    }
}

fn emit_return_stmt(scope: &Scope, code: Option<&Word>) -> TokenStream {
    let ret_val = if scope.return_is_bool {
        quote! { true }
    } else {
        quote! { () }
    };
    if scope.in_function || scope.in_source {
        match code {
            None => quote! { return Ok(#ret_val); },
            Some(w) => {
                let s = emit_word_string_expr(scope, w);
                quote! {
                    {
                        let __rc = (#s).trim().parse::<i32>().unwrap_or(0);
                        __shell.set_status(__rc);
                        return Ok(#ret_val);
                    }
                }
            }
        }
    } else {
        match code {
            None => quote! { std::process::exit(__shell.last_status); },
            Some(w) => {
                let s = emit_word_string_expr(scope, w);
                quote! {
                    {
                        let __rc = (#s).trim().parse::<i32>().unwrap_or(0);
                        std::process::exit(__rc);
                    }
                }
            }
        }
    }
}

fn stmt_cost(stmt: &Stmt) -> usize {
    match stmt {
        Stmt::If(i) => {
            1 + block_cost(&i.condition)
                + block_cost(&i.then_branch)
                + i.elif_branches
                    .iter()
                    .map(|b| block_cost(&b.condition) + block_cost(&b.body))
                    .sum::<usize>()
                + i.else_branch.as_ref().map_or(0, block_cost)
        }
        Stmt::Case(c) => 1 + c.items.iter().map(|it| block_cost(&it.body)).sum::<usize>(),
        Stmt::For(f) => 1 + block_cost(&f.body),
        Stmt::ArithFor(f) => 1 + block_cost(&f.body),
        Stmt::Loop(l) => 1 + block_cost(&l.condition) + block_cost(&l.body),
        Stmt::Block(b) => 1 + block_cost(b),
        Stmt::AndOr(ao) => {
            1 + stmt_cost(&ao.first) + ao.rest.iter().map(|r| stmt_cost(&r.rhs)).sum::<usize>()
        }
        Stmt::Pipeline(p) => 1 + p.commands.iter().map(stmt_cost).sum::<usize>(),
        _ => 1,
    }
}

fn block_cost(block: &Block) -> usize {
    block.statements.iter().map(stmt_cost).sum()
}

fn stmt_has_uncontained_jump_or_pos_mut(stmt: &Stmt, loop_depth: usize) -> bool {
    match stmt {
        Stmt::Command(cmd) => {
            if let Some(name) = &cmd.name {
                if matches!(name.raw.as_str(), "shift" | "set" | "source" | ".") {
                    return true;
                }
                if loop_depth == 0 && matches!(name.raw.as_str(), "break" | "continue") {
                    return true;
                }
            }
            false
        }
        Stmt::Source { .. } => true,
        Stmt::If(i) => {
            i.condition
                .statements
                .iter()
                .any(|s| stmt_has_uncontained_jump_or_pos_mut(s, loop_depth))
                || i.then_branch
                    .statements
                    .iter()
                    .any(|s| stmt_has_uncontained_jump_or_pos_mut(s, loop_depth))
                || i.elif_branches.iter().any(|b| {
                    b.condition
                        .statements
                        .iter()
                        .any(|s| stmt_has_uncontained_jump_or_pos_mut(s, loop_depth))
                        || b.body
                            .statements
                            .iter()
                            .any(|s| stmt_has_uncontained_jump_or_pos_mut(s, loop_depth))
                })
                || i.else_branch.as_ref().is_some_and(|e| {
                    e.statements
                        .iter()
                        .any(|s| stmt_has_uncontained_jump_or_pos_mut(s, loop_depth))
                })
        }
        Stmt::Case(c) => c.items.iter().any(|it| {
            it.body
                .statements
                .iter()
                .any(|s| stmt_has_uncontained_jump_or_pos_mut(s, loop_depth))
        }),
        Stmt::For(f) => f
            .body
            .statements
            .iter()
            .any(|s| stmt_has_uncontained_jump_or_pos_mut(s, loop_depth + 1)),
        Stmt::ArithFor(f) => f
            .body
            .statements
            .iter()
            .any(|s| stmt_has_uncontained_jump_or_pos_mut(s, loop_depth + 1)),
        Stmt::Loop(l) => {
            l.condition
                .statements
                .iter()
                .any(|s| stmt_has_uncontained_jump_or_pos_mut(s, loop_depth + 1))
                || l.body
                    .statements
                    .iter()
                    .any(|s| stmt_has_uncontained_jump_or_pos_mut(s, loop_depth + 1))
        }
        Stmt::Block(b) => b
            .statements
            .iter()
            .any(|s| stmt_has_uncontained_jump_or_pos_mut(s, loop_depth)),
        Stmt::AndOr(ao) => {
            stmt_has_uncontained_jump_or_pos_mut(&ao.first, loop_depth)
                || ao
                    .rest
                    .iter()
                    .any(|r| stmt_has_uncontained_jump_or_pos_mut(&r.rhs, loop_depth))
        }
        Stmt::Pipeline(p) => p
            .commands
            .iter()
            .any(|c| stmt_has_uncontained_jump_or_pos_mut(c, loop_depth)),
        _ => false,
    }
}

fn prepare_outline_capture(
    scope: &Scope,
    stmts: &[&Stmt],
) -> (Scope, Vec<TokenStream>, Vec<TokenStream>, Vec<TokenStream>) {
    let mut referenced = HashSet::new();
    let mut capture_all = false;
    collect_referenced_vars_in_stmts(stmts, &mut referenced, &mut capture_all);

    let mut captured: Vec<(&String, &VarBinding)> = scope
        .vars
        .iter()
        .filter(|(name, _)| capture_all || referenced.contains(name.as_str()))
        .collect();
    captured.sort_by_key(|(a, _)| *a);

    let mut sub_scope = scope.clone();
    sub_scope.return_is_bool = true;

    let mut param_decls = Vec::new();
    let mut param_silence = Vec::new();
    let mut call_args = Vec::new();

    for (bash_name, binding) in captured {
        let ident = &binding.ident;
        param_silence.push(quote! { let _ = &#ident; });
        match (binding.ty, binding.readonly) {
            (VarType::OwnedString, false) => {
                sub_scope.mut_ref_vars.insert(bash_name.clone());
                sub_scope.readonly_ref_vars.remove(bash_name);
                param_decls.push(quote! { #ident: &mut String });
                if scope.mut_ref_vars.contains(bash_name) {
                    call_args.push(quote! { &mut *#ident });
                } else {
                    call_args.push(quote! { &mut #ident });
                }
            }
            (VarType::OwnedArray, false) => {
                sub_scope.mut_ref_vars.insert(bash_name.clone());
                sub_scope.readonly_ref_vars.remove(bash_name);
                param_decls.push(quote! { #ident: &mut Vec<String> });
                if scope.mut_ref_vars.contains(bash_name) {
                    call_args.push(quote! { &mut *#ident });
                } else {
                    call_args.push(quote! { &mut #ident });
                }
            }
            (VarType::OwnedString, true) => {
                sub_scope.mut_ref_vars.remove(bash_name);
                sub_scope.readonly_ref_vars.insert(bash_name.clone());
                param_decls.push(quote! { #ident: &String });
                if scope.readonly_ref_vars.contains(bash_name) {
                    call_args.push(quote! { &*#ident });
                } else {
                    call_args.push(quote! { &#ident });
                }
            }
            (VarType::OwnedArray, true) => {
                sub_scope.mut_ref_vars.remove(bash_name);
                sub_scope.readonly_ref_vars.insert(bash_name.clone());
                param_decls.push(quote! { #ident: &Vec<String> });
                if scope.readonly_ref_vars.contains(bash_name) {
                    call_args.push(quote! { &*#ident });
                } else {
                    call_args.push(quote! { &#ident });
                }
            }
            (VarType::StrSlice, _) => {
                sub_scope.mut_ref_vars.remove(bash_name);
                sub_scope.readonly_ref_vars.remove(bash_name);
                param_decls.push(quote! { #ident: &str });
                call_args.push(quote! { #ident });
            }
        }
    }

    (sub_scope, param_decls, param_silence, call_args)
}

fn outline_stmts_with(
    ctx: &CodegenCtx,
    scope: &Scope,
    stmts: &[&Stmt],
    emit_body: impl FnOnce(&mut Scope) -> TokenStream,
) -> TokenStream {
    let (mut sub_scope, param_decls, param_silence, call_args) =
        prepare_outline_capture(scope, stmts);
    let helper_body = emit_body(&mut sub_scope);

    let id = ctx.outline_counter.get();
    ctx.outline_counter.set(id + 1);
    let helper_ident = format_ident!("__bash2rust_outline_{id}");
    ctx.outlined_fns.borrow_mut().push(quote! {
        fn #helper_ident(
            __shell: &mut bash2rust_runtime::ShellState,
            args: &[&str]
            #(, #param_decls)*
        ) -> Result<bool, Box<dyn std::error::Error>> {
            let _ = &args;
            #(#param_silence)*
            #helper_body
            Ok(false)
        }
    });
    let args_arg = if scope.return_is_bool {
        quote! { args }
    } else {
        quote! { &args }
    };
    let ret_val = if scope.return_is_bool {
        quote! { true }
    } else {
        quote! { () }
    };
    quote! {
        if #helper_ident(__shell, #args_arg #(, #call_args)*)? {
            return Ok(#ret_val);
        }
    }
}

fn maybe_outline_block(
    ctx: &CodegenCtx,
    scope: &Scope,
    block: &Block,
    threshold: usize,
) -> Option<TokenStream> {
    if !ctx.allow_outline
        || !scope.in_function
        || scope.in_source
        || scope.unguarded
        || block_cost(block) < threshold
        || block
            .statements
            .iter()
            .any(|s| stmt_has_uncontained_jump_or_pos_mut(s, 0))
    {
        return None;
    }
    let stmt_refs: Vec<&Stmt> = block.statements.iter().collect();
    Some(outline_stmts_with(ctx, scope, &stmt_refs, |sub_scope| {
        if block_cost(block) >= 80 {
            emit_block_or_chunked(ctx, sub_scope, block)
        } else {
            emit_block_with(ctx, sub_scope, block)
        }
    }))
}

fn emit_block_or_chunked(ctx: &CodegenCtx, scope: &mut Scope, block: &Block) -> TokenStream {
    if !ctx.allow_outline
        || !scope.in_function
        || scope.in_source
        || scope.unguarded
        || block_cost(block) < 80
    {
        return emit_block_with(ctx, scope, block);
    }

    let mut out = Vec::new();
    let mut chunk: Vec<&Stmt> = Vec::new();
    let mut chunk_cost = 0usize;

    let flush_chunk = |out: &mut Vec<TokenStream>,
                       chunk: &mut Vec<&Stmt>,
                       chunk_cost: &mut usize,
                       scope: &mut Scope| {
        if chunk.is_empty() {
            return;
        }
        if *chunk_cost >= 40 {
            out.push(outline_stmts_with(ctx, scope, chunk, |sub_scope| {
                let stmts: Vec<TokenStream> =
                    chunk.iter().map(|s| emit_stmt(ctx, sub_scope, s)).collect();
                quote! { #(#stmts)* }
            }));
        } else {
            for s in chunk.iter() {
                out.push(emit_stmt(ctx, scope, s));
            }
        }
        chunk.clear();
        *chunk_cost = 0;
    };

    for s in &block.statements {
        let sc = stmt_cost(s);
        let is_big_branching = matches!(s, Stmt::If(_) | Stmt::Case(_)) && sc >= 80;
        let cant_outline = stmt_has_uncontained_jump_or_pos_mut(s, 0);
        if is_big_branching || cant_outline {
            flush_chunk(&mut out, &mut chunk, &mut chunk_cost, scope);
            out.push(emit_stmt(ctx, scope, s));
            continue;
        }
        chunk.push(s);
        chunk_cost += sc;
        if chunk_cost >= 45 {
            flush_chunk(&mut out, &mut chunk, &mut chunk_cost, scope);
        }
    }
    flush_chunk(&mut out, &mut chunk, &mut chunk_cost, scope);

    quote! { #(#out)* }
}

fn emit_function_def(ctx: &CodegenCtx, fn_ident: &syn::Ident, func: &FunctionDef) -> TokenStream {
    let mut fn_scope = Scope::from_ctx(ctx, true);
    collect_int_vars_in_stmts(&func.body.statements, &mut fn_scope.int_vars_in_program);
    let mut all_fn_locals = Vec::new();
    for stmt in &func.body.statements {
        collect_stmt_local_assigns(stmt, &mut all_fn_locals);
    }
    for (name, _) in &all_fn_locals {
        fn_scope.local_vars.insert(name.clone());
    }
    let will_chunk = ctx.allow_outline && block_cost(&func.body) >= 80;
    let mut local_nested = Vec::new();
    for stmt in &func.body.statements {
        if will_chunk || !matches!(stmt, Stmt::Assign(_)) {
            collect_stmt_local_assigns(stmt, &mut local_nested);
        }
    }
    let mut hoisted_fn = Vec::new();
    for (name, is_array) in local_nested {
        if fn_scope.get(&name).is_none() {
            let ty = if is_array {
                VarType::OwnedArray
            } else {
                VarType::OwnedString
            };
            let ident = fn_scope.declare(&name, ty);
            if is_array {
                hoisted_fn.push(quote! { let mut #ident: Vec<String> = Vec::new(); });
            } else {
                hoisted_fn.push(quote! { let mut #ident = String::new(); });
            }
        }
    }
    let body = emit_block_or_chunked(ctx, &mut fn_scope, &func.body);
    let (save_ifs, restore_ifs) = if fn_scope.vars.contains_key("IFS") {
        (
            quote! { let __saved_fn_ifs = __shell.ifs.clone(); },
            quote! { __shell.ifs = __saved_fn_ifs; },
        )
    } else {
        (quote! {}, quote! {})
    };

    let fn_name_lit = func.name.clone();
    quote! {
        fn #fn_ident(__shell: &mut bash2rust_runtime::ShellState, __raw_args: &[&str]) -> Result<(), Box<dyn std::error::Error>> {
            let _ = &mut *__shell;
            __shell.set_positional_args(__raw_args);
            __shell.push_func_with_args(#fn_name_lit, __raw_args);
            #save_ifs
            let __fn_res: Result<(), Box<dyn std::error::Error>> = (|| {
                #[allow(unused_mut)]
                let mut __pos_storage: Vec<String> = Vec::new();
                let _ = &__pos_storage;
                #[allow(unused_mut)]
                let mut args: Vec<&str> = __raw_args.to_vec();
                let _ = &args;
                #(#hoisted_fn)*
                #body
                Ok(())
            })();
            #restore_ifs
            __shell.pop_func();
            __fn_res
        }
    }
}

fn is_positional_var(name: &str) -> bool {
    matches!(name, "@" | "*" | "#")
        || (!name.is_empty() && name.chars().all(|c| c.is_ascii_digit()))
}

/// Emits a Rust variable binding, mutation, or environment export for an [`Assignment`].
pub fn emit_assignment(assign: &Assignment) -> TokenStream {
    let mut scope = Scope::new(false);
    emit_assignment_with(&mut scope, assign)
}

fn word_has_command_subst(word: &Word) -> bool {
    word.parts.iter().any(|p| match p {
        WordPart::CommandSubst(_) | WordPart::ProcessSubst { .. } => true,
        WordPart::ParamExpansion {
            op: ParamExpansionOp::UseDefault { default, .. },
            ..
        } => word_has_command_subst(default),
        _ => false,
    })
}

fn assign_has_command_subst(val: &AssignValue) -> bool {
    match val {
        AssignValue::Scalar(w) => word_has_command_subst(w),
        AssignValue::Array(items) => items.iter().any(|i| word_has_command_subst(&i.value)),
    }
}

fn emit_assignment_with(scope: &mut Scope, assign: &Assignment) -> TokenStream {
    let body = emit_assignment_with_inner(scope, assign);
    let nameref_sync = if !scope.in_function && scope.has_namerefs {
        let post_sync = emit_post_call_sync(scope);
        if post_sync.is_empty() {
            quote! {}
        } else {
            quote! {
                if __shell.has_namerefs() {
                    #post_sync
                }
            }
        }
    } else {
        quote! {}
    };
    if assign_has_command_subst(&assign.value) {
        if scope.unguarded {
            quote! {
                #body
                #nameref_sync
            }
        } else {
            quote! {
                #body
                #nameref_sync
                __shell.check_errexit()?;
            }
        }
    } else {
        quote! {
            #body
            #nameref_sync
            __shell.set_status(0);
        }
    }
}

fn emit_assignment_with_inner(scope: &mut Scope, assign: &Assignment) -> TokenStream {
    let val_expr = match &assign.value {
        AssignValue::Scalar(word) => emit_word_string_expr(scope, word),
        AssignValue::Array(items) => {
            let words: Vec<Word> = items.iter().map(|item| item.value.clone()).collect();
            if words.iter().any(word_needs_expansion) {
                let expand_stmts = emit_expanded_word_vec(scope, &words, quote! { __arr_expanded });
                quote! {
                    {
                        #expand_stmts
                        __arr_expanded
                    }
                }
            } else {
                let elems: Vec<TokenStream> = words
                    .iter()
                    .map(|w| emit_word_string_expr(scope, w))
                    .collect();
                quote! { vec![#(#elems),*] }
            }
        }
    };
    let is_array_val = matches!(assign.value, AssignValue::Array(_));

    match &assign.target {
        AssignTarget::Variable { name } => {
            if assign.qualifier == VarQualifier::Local && scope.in_function {
                scope.local_vars.insert(name.clone());
            }
            let use_global_shell = scope.in_function
                && assign.qualifier != VarQualifier::Local
                && scope.get(name).is_none();

            if use_global_shell {
                let ifs_update = if name == "IFS" {
                    quote! { __shell.ifs = __shell.get_var("IFS").map(str::to_owned); }
                } else {
                    quote! {}
                };
                return if assign.append {
                    match &assign.value {
                        AssignValue::Scalar(word) => {
                            let s_expr = emit_word_string_expr(scope, word);
                            quote! {
                                {
                                    let __s = #s_expr;
                                    __shell.append_var(#name, &__s);
                                    #ifs_update
                                }
                            }
                        }
                        AssignValue::Array(_) => quote! {
                            {
                                let __arr_val = #val_expr;
                                __shell.append_array(#name, __arr_val);
                            }
                        },
                    }
                } else {
                    match assign.qualifier {
                        VarQualifier::Export => {
                            if is_array_val {
                                quote! {
                                    {
                                        let __arr_val = #val_expr;
                                        __shell.set_array(#name, __arr_val);
                                    }
                                }
                            } else {
                                quote! {
                                    {
                                        let __val = #val_expr;
                                        __shell.set_var(#name, __val);
                                        if let Some(__v) = __shell.get_var(#name) {
                                            std::env::set_var(#name, __v);
                                        }
                                        #ifs_update
                                    }
                                }
                            }
                        }
                        VarQualifier::Global | VarQualifier::Local | VarQualifier::Readonly => {
                            if is_array_val {
                                quote! {
                                    {
                                        let __arr_val = #val_expr;
                                        __shell.set_array(#name, __arr_val);
                                    }
                                }
                            } else {
                                quote! {
                                    {
                                        let __val = #val_expr;
                                        __shell.set_var(#name, __val);
                                        #ifs_update
                                    }
                                }
                            }
                        }
                    }
                };
            }

            let target_ty = if is_array_val {
                VarType::OwnedArray
            } else {
                VarType::OwnedString
            };
            let already_owned = scope.get(name).is_some_and(|b| b.ty == target_ty);
            let ident = scope.declare(name, target_ty);
            let ifs_update = if name == "IFS" {
                quote! { __shell.ifs = Some(#ident.clone()); }
            } else {
                quote! {}
            };
            let shell_sync = if !scope.in_function {
                if is_array_val {
                    quote! { __shell.set_array(#name, #ident.clone()); }
                } else {
                    quote! { __shell.set_var(#name, #ident.clone()); }
                }
            } else {
                quote! {}
            };

            if assign.append {
                let was_str_slice = scope.get(name).is_some_and(|b| b.ty == VarType::StrSlice);
                let lhs_assign = var_assign_lhs(scope, name, &ident);
                let init_owned = if already_owned {
                    quote! {}
                } else {
                    scope.mut_ref_vars.remove(name);
                    scope.readonly_ref_vars.remove(name);
                    if was_str_slice {
                        quote! { let mut #ident = #ident.to_owned(); }
                    } else {
                        quote! { let mut #ident = String::new(); }
                    }
                };
                match &assign.value {
                    AssignValue::Scalar(word) => {
                        let s_expr = if word.parts.is_empty() {
                            let unquoted = unquote_bash_word(&word.raw);
                            quote! { #unquoted }
                        } else {
                            let se = emit_word_string_expr(scope, word);
                            quote! { #se }
                        };
                        if scope.int_vars_in_program.contains(name) {
                            let append_lhs = if already_owned {
                                lhs_assign
                            } else {
                                quote! { #ident }
                            };
                            let append_fn =
                                if scope.in_function && assign.qualifier == VarQualifier::Local {
                                    quote! { append_local_var_eval }
                                } else {
                                    quote! { append_var_eval }
                                };
                            quote! {
                                #init_owned
                                {
                                    let __append_val = #s_expr;
                                    #append_lhs = __shell.#append_fn(#name, #ident.as_str(), &__append_val);
                                }
                                #ifs_update
                            }
                        } else {
                            quote! {
                                #init_owned
                                {
                                    let __append_val = #s_expr;
                                    #ident.push_str(&__append_val);
                                }
                                #shell_sync
                                #ifs_update
                            }
                        }
                    }
                    AssignValue::Array(items) => {
                        let elems: Vec<TokenStream> = items
                            .iter()
                            .map(|item| emit_word_string_expr(scope, &item.value))
                            .collect();
                        quote! {
                            #init_owned
                            #ident.extend([#(#elems),*]);
                            #shell_sync
                        }
                    }
                }
            } else {
                let lhs_assign = var_assign_lhs(scope, name, &ident);
                let is_int_scalar = !is_array_val && scope.int_vars_in_program.contains(name);
                let eval_block = if is_int_scalar {
                    let set_fn = if scope.in_function && assign.qualifier == VarQualifier::Local {
                        quote! { set_local_var_eval }
                    } else {
                        quote! { set_var_eval }
                    };
                    quote! {
                        {
                            let __int_raw = #val_expr;
                            __shell.#set_fn(#name, __int_raw)
                        }
                    }
                } else {
                    val_expr
                };
                let effective_shell_sync = if is_int_scalar {
                    quote! {}
                } else {
                    shell_sync
                };
                let ty_ann = if matches!(&assign.value, AssignValue::Array(items) if items.is_empty())
                {
                    quote! { : Vec<String> }
                } else {
                    quote! {}
                };
                match assign.qualifier {
                    VarQualifier::Readonly => {
                        scope.mark_readonly(name);
                        scope.mut_ref_vars.remove(name);
                        scope.readonly_ref_vars.remove(name);
                        quote! {
                            let #ident #ty_ann = #eval_block;
                            #effective_shell_sync
                            #ifs_update
                        }
                    }
                    VarQualifier::Export => {
                        if already_owned {
                            quote! {
                                #lhs_assign = #eval_block;
                                std::env::set_var(#name, #ident.as_str());
                                #effective_shell_sync
                                #ifs_update
                            }
                        } else {
                            scope.mut_ref_vars.remove(name);
                            scope.readonly_ref_vars.remove(name);
                            quote! {
                                let mut #ident #ty_ann = #eval_block;
                                std::env::set_var(#name, #ident.as_str());
                                #effective_shell_sync
                                #ifs_update
                            }
                        }
                    }
                    VarQualifier::Global | VarQualifier::Local => {
                        if already_owned {
                            quote! {
                                #lhs_assign = #eval_block;
                                #effective_shell_sync
                                #ifs_update
                            }
                        } else {
                            scope.mut_ref_vars.remove(name);
                            scope.readonly_ref_vars.remove(name);
                            quote! {
                                let mut #ident #ty_ann = #eval_block;
                                #effective_shell_sync
                                #ifs_update
                            }
                        }
                    }
                }
            }
        }
        AssignTarget::ArrayElement { name, index } => {
            let assoc_key_expr = emit_assoc_key_expr(scope, index);
            if scope.in_function && scope.get(name).is_none() {
                if let Ok(idx) = index.trim().parse::<usize>() {
                    let assoc_op = if assign.append {
                        quote! { __shell.append_assoc_elem(#name, __key, &__val); }
                    } else {
                        quote! { __shell.set_assoc_elem(#name, __key, __val); }
                    };
                    let arr_op = if assign.append {
                        quote! { __shell.append_array_elem(#name, #idx, &__val); }
                    } else {
                        quote! { __shell.set_array_elem(#name, #idx, __val); }
                    };
                    return quote! {
                        {
                            let __val = #val_expr;
                            if __shell.is_assoc_array(#name) {
                                let __key = #assoc_key_expr;
                                #assoc_op
                            } else {
                                #arr_op
                            }
                        }
                    };
                }
                let idx_i64 = emit_arith_eval_i64(scope, index);
                let assoc_op = if assign.append {
                    quote! { __shell.append_assoc_elem(#name, __key, &__val); }
                } else {
                    quote! { __shell.set_assoc_elem(#name, __key, __val); }
                };
                let arr_op = if assign.append {
                    quote! { __shell.append_array_elem(#name, __idx, &__val); }
                } else {
                    quote! { __shell.set_array_elem(#name, __idx, __val); }
                };
                return quote! {
                    {
                        let __val = #val_expr;
                        if __shell.is_assoc_array(#name) {
                            let __key = #assoc_key_expr;
                            #assoc_op
                        } else {
                            let __idx = (#idx_i64).max(0) as usize;
                            #arr_op
                        }
                    }
                };
            }
            let already_owned = scope.get(name).is_some_and(|b| b.ty == VarType::OwnedArray);
            let ident = scope.declare(name, VarType::OwnedArray);
            let decl_stmt = if already_owned {
                quote! {}
            } else {
                scope.mut_ref_vars.remove(name);
                scope.readonly_ref_vars.remove(name);
                quote! { let mut #ident: Vec<String> = Vec::new(); }
            };
            let shell_sync = if !scope.in_function {
                quote! { __shell.set_array(#name, #ident.clone()); }
            } else {
                quote! {}
            };
            let assoc_op = if assign.append {
                quote! { __shell.append_assoc_elem(#name, __key, &__val); }
            } else {
                quote! { __shell.set_assoc_elem(#name, __key, __val); }
            };
            if let Ok(idx) = index.trim().parse::<usize>() {
                let idx_lit = syn::Index::from(idx);
                let vec_write = if assign.append {
                    quote! {
                        let __append_val = #val_expr;
                        #ident[#idx_lit].push_str(&__append_val);
                    }
                } else {
                    quote! { #ident[#idx_lit] = #val_expr; }
                };
                quote! {
                    #decl_stmt
                    if __shell.is_assoc_array(#name) {
                        let __key = #assoc_key_expr;
                        let __val = #val_expr;
                        #assoc_op
                    } else {
                        if #idx >= #ident.len() {
                            #ident.resize(#idx + 1, String::new());
                        }
                        #vec_write
                        #shell_sync
                    }
                }
            } else {
                let idx_i64 = emit_arith_eval_i64(scope, index);
                let vec_write = if assign.append {
                    quote! {
                        let __append_val = #val_expr;
                        #ident[__idx].push_str(&__append_val);
                    }
                } else {
                    quote! { #ident[__idx] = #val_expr; }
                };
                quote! {
                    #decl_stmt
                    if __shell.is_assoc_array(#name) {
                        let __key = #assoc_key_expr;
                        let __val = #val_expr;
                        #assoc_op
                    } else {
                        let __idx = (#idx_i64).max(0) as usize;
                        if __idx >= #ident.len() {
                            #ident.resize(__idx + 1, String::new());
                        }
                        #vec_write
                        #shell_sync
                    }
                }
            }
        }
    }
}

/// Emits a Rust `if` / `else if` / `else` statement for an [`IfStmt`].
pub fn emit_if_stmt(if_stmt: &IfStmt) -> TokenStream {
    let ctx = CodegenCtx::empty();
    let mut scope = Scope::with_source(false, &ctx.source_name);
    emit_if_stmt_with(&ctx, &mut scope, if_stmt)
}

fn emit_if_stmt_with(ctx: &CodegenCtx, scope: &mut Scope, if_stmt: &IfStmt) -> TokenStream {
    // Hoist variables assigned inside if/elif/else branches so they remain in scope after `if`.
    let mut hoisted = Vec::new();
    let mut branch_assigns = Vec::new();
    if scope.in_function {
        for s in &if_stmt.then_branch.statements {
            collect_stmt_local_assigns(s, &mut branch_assigns);
        }
        for branch in &if_stmt.elif_branches {
            for s in &branch.body.statements {
                collect_stmt_local_assigns(s, &mut branch_assigns);
            }
        }
        if let Some(else_block) = &if_stmt.else_branch {
            for s in &else_block.statements {
                collect_stmt_local_assigns(s, &mut branch_assigns);
            }
        }
    } else {
        collect_block_assigns(&if_stmt.then_branch, &mut branch_assigns);
        for branch in &if_stmt.elif_branches {
            collect_block_assigns(&branch.body, &mut branch_assigns);
        }
        if let Some(else_block) = &if_stmt.else_branch {
            collect_block_assigns(else_block, &mut branch_assigns);
        }
    }
    for (name, is_array) in branch_assigns {
        if scope.get(&name).is_none() {
            let ident = scope.declare(&name, VarType::OwnedString);
            if is_array {
                hoisted.push(quote! { let mut #ident: Vec<String> = Vec::new(); });
            } else {
                hoisted.push(quote! { let mut #ident = String::new(); });
            }
        }
    }

    let cond = emit_condition_expr(ctx, scope, &if_stmt.condition);
    let then_body =
        maybe_outline_block(ctx, scope, &if_stmt.then_branch, 40).unwrap_or_else(|| {
            let mut then_scope = scope.clone();
            emit_block_with(ctx, &mut then_scope, &if_stmt.then_branch)
        });

    let elif_tokens: Vec<TokenStream> = if_stmt
        .elif_branches
        .iter()
        .map(|branch| {
            let elif_cond = emit_condition_expr(ctx, scope, &branch.condition);
            let elif_body =
                maybe_outline_block(ctx, scope, &branch.body, 40).unwrap_or_else(|| {
                    let mut elif_scope = scope.clone();
                    emit_block_with(ctx, &mut elif_scope, &branch.body)
                });
            quote! {
                else if #elif_cond {
                    #elif_body
                }
            }
        })
        .collect();

    let else_tokens = if let Some(else_block) = &if_stmt.else_branch {
        let else_body = maybe_outline_block(ctx, scope, else_block, 40).unwrap_or_else(|| {
            let mut else_scope = scope.clone();
            emit_block_with(ctx, &mut else_scope, else_block)
        });
        quote! {
            else {
                #else_body
            }
        }
    } else {
        quote! {
            else {
                __shell.set_status(0);
            }
        }
    };

    quote! {
        #(#hoisted)*
        if #cond {
            #then_body
        } #(#elif_tokens)* #else_tokens
    }
}

fn emit_case_stmt_with(ctx: &CodegenCtx, scope: &mut Scope, case_stmt: &CaseStmt) -> TokenStream {
    let mut hoisted = Vec::new();
    let mut branch_assigns = Vec::new();
    if scope.in_function {
        for item in &case_stmt.items {
            for s in &item.body.statements {
                collect_stmt_local_assigns(s, &mut branch_assigns);
            }
        }
    } else {
        for item in &case_stmt.items {
            collect_block_assigns(&item.body, &mut branch_assigns);
        }
    }
    for (name, is_array) in branch_assigns {
        if scope.get(&name).is_none() {
            let ident = scope.declare(&name, VarType::OwnedString);
            if is_array {
                hoisted.push(quote! { let mut #ident: Vec<String> = Vec::new(); });
            } else {
                hoisted.push(quote! { let mut #ident = String::new(); });
            }
        }
    }

    if case_stmt.items.is_empty() {
        let val_expr = emit_word_string_expr(scope, &case_stmt.value);
        return quote! {
            #(#hoisted)*
            let _ = #val_expr;
        };
    }

    let val_expr = emit_word_string_expr(scope, &case_stmt.value);
    let mut branches = Vec::new();
    for (idx, item) in case_stmt.items.iter().enumerate() {
        let body = maybe_outline_block(ctx, scope, &item.body, 40).unwrap_or_else(|| {
            let mut branch_scope = scope.clone();
            emit_block_with(ctx, &mut branch_scope, &item.body)
        });
        let is_wildcard = item.patterns.iter().any(|p| p.raw == "*" && !p.has_quotes);

        if is_wildcard {
            if idx == 0 {
                return quote! {
                    #(#hoisted)*
                    let __case_val = #val_expr;
                    let _ = &__case_val;
                    #body
                };
            }
            branches.push(quote! {
                else {
                    #body
                }
            });
            break;
        }

        let pat_checks: Vec<TokenStream> = item
            .patterns
            .iter()
            .map(|pat| {
                let pat_expr = emit_word_str_expr(scope, pat);
                quote! { bash2rust_runtime::pattern_match(#pat_expr, &__case_val) }
            })
            .collect();
        let cond = if pat_checks.is_empty() {
            quote! { false }
        } else {
            quote! { #(#pat_checks)||* }
        };

        if idx == 0 {
            branches.push(quote! {
                if #cond {
                    #body
                }
            });
        } else {
            branches.push(quote! {
                else if #cond {
                    #body
                }
            });
        }
    }

    quote! {
        #(#hoisted)*
        {
            let __case_val = #val_expr;
            #(#branches)*
        }
    }
}

fn collect_block_assigns(block: &Block, out: &mut Vec<(String, bool)>) {
    for stmt in &block.statements {
        collect_stmt_assigns(stmt, out);
    }
}

fn collect_stmt_assigns(stmt: &Stmt, out: &mut Vec<(String, bool)>) {
    match stmt {
        Stmt::Assign(a) => {
            if let AssignTarget::Variable { name } = &a.target {
                let is_array = matches!(a.value, AssignValue::Array(_));
                out.push((name.clone(), is_array));
            }
        }
        Stmt::If(i) => {
            collect_block_assigns(&i.then_branch, out);
            for b in &i.elif_branches {
                collect_block_assigns(&b.body, out);
            }
            if let Some(e) = &i.else_branch {
                collect_block_assigns(e, out);
            }
        }
        Stmt::Case(c) => {
            for item in &c.items {
                collect_block_assigns(&item.body, out);
            }
        }
        Stmt::For(f) => collect_block_assigns(&f.body, out),
        Stmt::ArithFor(f) => collect_block_assigns(&f.body, out),
        Stmt::Loop(l) => {
            collect_block_assigns(&l.condition, out);
            collect_block_assigns(&l.body, out);
        }
        Stmt::Block(b) => collect_block_assigns(b, out),
        Stmt::AndOr(ao) => {
            collect_stmt_assigns(&ao.first, out);
            for r in &ao.rest {
                collect_stmt_assigns(&r.rhs, out);
            }
        }
        Stmt::Pipeline(p) => {
            for c in &p.commands {
                collect_stmt_assigns(c, out);
            }
        }
        _ => {}
    }
}

fn collect_stmt_local_assigns(stmt: &Stmt, out: &mut Vec<(String, bool)>) {
    match stmt {
        Stmt::Assign(a) if a.qualifier == VarQualifier::Local => {
            if let AssignTarget::Variable { name } = &a.target {
                let is_array = matches!(a.value, AssignValue::Array(_));
                out.push((name.clone(), is_array));
            }
        }
        Stmt::If(i) => {
            for s in &i.then_branch.statements {
                collect_stmt_local_assigns(s, out);
            }
            for b in &i.elif_branches {
                for s in &b.body.statements {
                    collect_stmt_local_assigns(s, out);
                }
            }
            if let Some(e) = &i.else_branch {
                for s in &e.statements {
                    collect_stmt_local_assigns(s, out);
                }
            }
        }
        Stmt::Case(c) => {
            for item in &c.items {
                for s in &item.body.statements {
                    collect_stmt_local_assigns(s, out);
                }
            }
        }
        Stmt::For(f) => {
            for s in &f.body.statements {
                collect_stmt_local_assigns(s, out);
            }
        }
        Stmt::ArithFor(f) => {
            for s in &f.body.statements {
                collect_stmt_local_assigns(s, out);
            }
        }
        Stmt::Loop(l) => {
            for s in &l.body.statements {
                collect_stmt_local_assigns(s, out);
            }
        }
        Stmt::Block(b) => {
            for s in &b.statements {
                collect_stmt_local_assigns(s, out);
            }
        }
        Stmt::AndOr(ao) => {
            collect_stmt_local_assigns(&ao.first, out);
            for r in &ao.rest {
                collect_stmt_local_assigns(&r.rhs, out);
            }
        }
        _ => {}
    }
}

/// Emits a Rust `for` loop for a [`ForStmt`].
pub fn emit_for_stmt(for_stmt: &ForStmt) -> TokenStream {
    let ctx = CodegenCtx::empty();
    let mut scope = Scope::with_source(false, &ctx.source_name);
    emit_for_stmt_with(&ctx, &mut scope, for_stmt)
}

fn emit_for_stmt_with(ctx: &CodegenCtx, scope: &mut Scope, for_stmt: &ForStmt) -> TokenStream {
    let mut body_scope = scope.clone();
    let mut body_assigns = Vec::new();
    collect_block_assigns(&for_stmt.body, &mut body_assigns);
    let var_mutated_in_body = body_assigns
        .iter()
        .any(|(n, is_arr)| !is_arr && n == &for_stmt.variable);
    let var_ty = if for_stmt.values.is_some() && !var_mutated_in_body {
        VarType::StrSlice
    } else {
        VarType::OwnedString
    };
    let var_ident = body_scope.declare(&for_stmt.variable, var_ty);
    body_scope.mut_ref_vars.remove(&for_stmt.variable);
    body_scope.readonly_ref_vars.remove(&for_stmt.variable);
    let body = emit_block_with(ctx, &mut body_scope, &for_stmt.body);

    let (iter_ident, own_binding) = if for_stmt.values.is_some() && var_mutated_in_body {
        let var_str = var_ident.to_string();
        let trimmed = var_str.trim_start_matches('_');
        let suffix = if trimmed.is_empty() { "v" } else { trimmed };
        let raw_ident = format_ident!("__for_item_{suffix}");
        (
            raw_ident.clone(),
            quote! { let mut #var_ident = String::from(#raw_ident); },
        )
    } else {
        (var_ident.clone(), quote! {})
    };

    match &for_stmt.values {
        Some(words) if words.iter().any(word_needs_expansion) => {
            let expand_stmts = emit_expanded_word_vec(scope, words, quote! { __items });
            quote! {
                {
                    #expand_stmts
                    for #iter_ident in __items.iter().map(String::as_str) {
                        #own_binding
                        #body
                    }
                }
            }
        }
        Some(words) => {
            let items: Vec<TokenStream> =
                words.iter().map(|w| emit_word_str_expr(scope, w)).collect();
            quote! {
                for #iter_ident in [#(#items),*] {
                    #own_binding
                    #body
                }
            }
        }
        None => quote! {
            for #var_ident in std::env::args().skip(1) {
                #body
            }
        },
    }
}

/// Emits a Rust loop block for an [`ArithForStmt`].
pub fn emit_arith_for_stmt(arith: &ArithForStmt) -> TokenStream {
    let ctx = CodegenCtx::empty();
    let mut scope = Scope::with_source(false, &ctx.source_name);
    emit_arith_for_stmt_with(&ctx, &mut scope, arith)
}

fn emit_arith_for_stmt_with(
    ctx: &CodegenCtx,
    scope: &mut Scope,
    arith: &ArithForStmt,
) -> TokenStream {
    let init_stmt = arith
        .initializer
        .as_ref()
        .map(|a| {
            let e = emit_arith_eval_i64(scope, &a.raw);
            quote! { let _ = #e; }
        })
        .unwrap_or_default();

    let cond_expr = arith
        .condition
        .as_ref()
        .map(|a| {
            let e = emit_arith_eval_i64(scope, &a.raw);
            quote! { (#e) != 0 }
        })
        .unwrap_or_else(|| quote! { true });

    let step_stmt = arith
        .updater
        .as_ref()
        .map(|a| {
            let e = emit_arith_eval_i64(scope, &a.raw);
            quote! { let _ = #e; }
        })
        .unwrap_or_default();

    let mut body_scope = scope.clone();
    let body = emit_block_with(ctx, &mut body_scope, &arith.body);

    if arith.updater.is_some() {
        quote! {
            {
                #init_stmt
                let mut __first_iter = true;
                while {
                    if __first_iter {
                        __first_iter = false;
                    } else {
                        #step_stmt
                    };
                    #cond_expr
                } {
                    #body
                }
            }
        }
    } else {
        quote! {
            {
                #init_stmt
                while #cond_expr {
                    #body
                }
            }
        }
    }
}

fn emit_arith_stmt(scope: &mut Scope, arith: &bash2rust_ir::ArithExpr) -> TokenStream {
    let eval_expr = emit_arith_eval_i64(scope, &arith.raw);
    quote! {
        {
            let __arith_val = #eval_expr;
            __shell.set_status(if __arith_val != 0 { 0 } else { 1 });
        }
    }
}

/// Emits a Rust `while` loop for a [`LoopStmt`] (`while` or `until`).
pub fn emit_loop_stmt(loop_stmt: &LoopStmt) -> TokenStream {
    let ctx = CodegenCtx::empty();
    let mut scope = Scope::with_source(false, &ctx.source_name);
    emit_loop_stmt_with(&ctx, &mut scope, loop_stmt)
}

fn emit_loop_stmt_with(ctx: &CodegenCtx, scope: &mut Scope, loop_stmt: &LoopStmt) -> TokenStream {
    let cond = emit_condition_expr(ctx, scope, &loop_stmt.condition);
    let mut body_scope = scope.clone();
    let body = emit_block_with(ctx, &mut body_scope, &loop_stmt.body);

    let loop_tokens = match loop_stmt.loop_kind {
        LoopKind::While => quote! {
            {
                let mut __loop_status: i32 = 0;
                while #cond {
                    #body
                    __loop_status = __shell.last_status;
                }
                __shell.set_status(__loop_status);
            }
        },
        LoopKind::Until => quote! {
            {
                let mut __loop_status: i32 = 0;
                while !(#cond) {
                    #body
                    __loop_status = __shell.last_status;
                }
                __shell.set_status(__loop_status);
            }
        },
    };

    let has_stdin_redir = loop_stmt.redirects.iter().any(|r| {
        r.fd == Some(0)
            || (r.fd.is_none()
                && matches!(
                    r.kind,
                    RedirectKind::Input
                        | RedirectKind::ReadWrite
                        | RedirectKind::HereDoc { .. }
                        | RedirectKind::HereString
                        | RedirectKind::InputProcSubst
                        | RedirectKind::DupInput { .. }
                ))
    });
    if !has_stdin_redir {
        loop_tokens
    } else {
        let (redir_bindings, redir_specs) =
            emit_redirect_specs_with_bindings(scope, &loop_stmt.redirects);
        quote! {
            {
                #(#redir_bindings)*
                let __outer_stdin = __shell.take_stdin_state();
                __shell.push_stdin_from_redirects(&[#(#redir_specs),*])?;
                #loop_tokens
                __shell.set_stdin_state(__outer_stdin);
            }
        }
    }
}

fn emit_test_stmt(scope: &Scope, test_stmt: &TestStmt) -> TokenStream {
    let expr = emit_test_expr_with(scope, &test_stmt.expr);
    quote! {
        {
            let __t = #expr;
            __shell.set_status(if __t { 0 } else { 1 });
        }
    }
}

/// Emits a Rust `bool` expression for a [`TestExpr`].
pub fn emit_test_expr(expr: &TestExpr) -> TokenStream {
    let scope = Scope::new(false);
    emit_test_expr_with(&scope, expr)
}

fn emit_test_expr_with(scope: &Scope, expr: &TestExpr) -> TokenStream {
    match expr {
        TestExpr::FileTest { op, path } => {
            let path_expr = emit_word_str_expr(scope, path);
            match op {
                FileTestOp::Dir => quote! { std::path::Path::new(#path_expr).is_dir() },
                FileTestOp::File => quote! { std::path::Path::new(#path_expr).is_file() },
                FileTestOp::Exists => quote! { std::path::Path::new(#path_expr).exists() },
                FileTestOp::Readable => quote! { bash2rust_runtime::test_readable(#path_expr) },
                FileTestOp::Writable => quote! { bash2rust_runtime::test_writable(#path_expr) },
                FileTestOp::NonEmptyFile => {
                    quote! { bash2rust_runtime::test_non_empty_file(#path_expr) }
                }
                FileTestOp::Symlink => quote! { bash2rust_runtime::test_symlink(#path_expr) },
                FileTestOp::BlockDevice => {
                    quote! { bash2rust_runtime::test_block_device(#path_expr) }
                }
                FileTestOp::CharDevice => {
                    quote! { bash2rust_runtime::test_char_device(#path_expr) }
                }
                FileTestOp::Executable => quote! { bash2rust_runtime::test_executable(#path_expr) },
                FileTestOp::FdIsTerminal => {
                    quote! { bash2rust_runtime::test_fd_terminal(#path_expr) }
                }
                FileTestOp::OwnedByEffectiveUser => {
                    quote! { bash2rust_runtime::test_owned_by_euid(#path_expr) }
                }
            }
        }
        TestExpr::Unary { op, operand } => {
            let op_expr = emit_word_str_expr(scope, operand);
            match op {
                UnaryTestOp::StrEmpty => quote! { (#op_expr).is_empty() },
                UnaryTestOp::StrNonEmpty => quote! { !(#op_expr).is_empty() },
            }
        }
        TestExpr::Binary { op, lhs, rhs } => {
            if matches!(*op, BinaryTestOp::RegexMatch | BinaryTestOp::StrContains) {
                let lhs_str = emit_word_string_expr(scope, lhs);
                let rhs_str = emit_word_string_expr(scope, rhs);
                let method = if *op == BinaryTestOp::RegexMatch {
                    quote! { test_regex_match }
                } else {
                    quote! { test_str_contains }
                };
                return quote! {{
                    let __re_lhs = #lhs_str;
                    let __re_rhs = #rhs_str;
                    __shell.#method(&__re_lhs, &__re_rhs)
                }};
            }
            let lhs_expr = emit_word_str_expr(scope, lhs);
            let rhs_expr = emit_word_str_expr(scope, rhs);
            match op {
                BinaryTestOp::StrEq => quote! { (#lhs_expr) == (#rhs_expr) },
                BinaryTestOp::StrNe => quote! { (#lhs_expr) != (#rhs_expr) },
                BinaryTestOp::StrLt => quote! { (#lhs_expr) < (#rhs_expr) },
                BinaryTestOp::StrGt => quote! { (#lhs_expr) > (#rhs_expr) },
                BinaryTestOp::IntEq => {
                    quote! { bash2rust_runtime::test_int_eq(#lhs_expr, #rhs_expr) }
                }
                BinaryTestOp::IntNe => {
                    quote! { bash2rust_runtime::test_int_ne(#lhs_expr, #rhs_expr) }
                }
                BinaryTestOp::IntLt => {
                    quote! { bash2rust_runtime::test_int_lt(#lhs_expr, #rhs_expr) }
                }
                BinaryTestOp::IntLe => {
                    quote! { bash2rust_runtime::test_int_le(#lhs_expr, #rhs_expr) }
                }
                BinaryTestOp::IntGt => {
                    quote! { bash2rust_runtime::test_int_gt(#lhs_expr, #rhs_expr) }
                }
                BinaryTestOp::IntGe => {
                    quote! { bash2rust_runtime::test_int_ge(#lhs_expr, #rhs_expr) }
                }
                BinaryTestOp::RegexMatch | BinaryTestOp::StrContains => unreachable!(),
                BinaryTestOp::PatternMatch => {
                    let pat_expr = emit_word_pattern_expr(scope, rhs);
                    quote! { bash2rust_runtime::pattern_match(#pat_expr, #lhs_expr) }
                }
            }
        }
        TestExpr::Not(inner) => {
            let inner_expr = emit_test_expr_with(scope, inner);
            quote! { !(#inner_expr) }
        }
        TestExpr::And(lhs, rhs) => {
            let lhs_expr = emit_test_expr_with(scope, lhs);
            let rhs_expr = emit_test_expr_with(scope, rhs);
            quote! { (#lhs_expr) && (#rhs_expr) }
        }
        TestExpr::Or(lhs, rhs) => {
            let lhs_expr = emit_test_expr_with(scope, lhs);
            let rhs_expr = emit_test_expr_with(scope, rhs);
            quote! { (#lhs_expr) || (#rhs_expr) }
        }
    }
}

fn emit_cmd_env_assignment(scope: &mut Scope, a: &Assignment) -> TokenStream {
    if let AssignTarget::Variable { name } = &a.target {
        if name == "IFS" {
            if let AssignValue::Scalar(w) = &a.value {
                let val_expr = emit_word_string_expr(scope, w);
                return quote! { __shell.ifs = Some(#val_expr); };
            }
        }
        if name == "TZ" {
            if let AssignValue::Scalar(w) = &a.value {
                let val_expr = emit_word_string_expr(scope, w);
                return quote! {
                    let __tz_val = #val_expr;
                    __shell.set_var("TZ", __tz_val.clone());
                    unsafe { std::env::set_var("TZ", &__tz_val); }
                };
            }
        }
    }
    emit_assignment_with(scope, a)
}

fn word_has_proc_subst(word: &Word) -> bool {
    word.parts
        .iter()
        .any(|p| matches!(p, WordPart::ProcessSubst { .. }))
}

fn emit_command_call(ctx: &CodegenCtx, scope: &mut Scope, cmd: &CommandCall) -> TokenStream {
    let has_ps = cmd.args.iter().any(word_has_proc_subst);
    let body = emit_command_call_inner(ctx, scope, cmd);
    if has_ps {
        quote! {
            {
                let __ps_mark = __shell.proc_subst_mark();
                #body
                __shell.cleanup_proc_subst(__ps_mark);
            }
        }
    } else {
        body
    }
}

fn emit_command_call_inner(ctx: &CodegenCtx, scope: &mut Scope, cmd: &CommandCall) -> TokenStream {
    let env_stmts: Vec<TokenStream> = cmd
        .env_assignments
        .iter()
        .map(|a| emit_cmd_env_assignment(scope, a))
        .collect();
    let Some(name_word) = &cmd.name else {
        if cmd.redirects.is_empty() {
            return quote! { #(#env_stmts)* };
        }
        let (redir_bindings, redir_specs) =
            emit_redirect_specs_with_bindings(scope, &cmd.redirects);
        return quote! {
            {
                #(#env_stmts)*
                #(#redir_bindings)*
                __shell.apply_captured_redirects(&[], &[#(#redir_specs),*])?;
                __shell.set_status(0);
            }
        };
    };

    // Shell `eval` builtin: sync in-scope bindings, evaluate joined args, and sync back.
    if name_word.raw == "eval" {
        let (args_setup, args_slice) = emit_command_args_setup(scope, &cmd.args);
        let (pre_sync, post_sync) = emit_local_vars_sync(scope);
        let errexit_stmt = if scope.unguarded {
            quote! {}
        } else {
            quote! { __shell.check_errexit()?; }
        };
        if cmd.redirects.is_empty() {
            return quote! {
                {
                    #(#env_stmts)*
                    #args_setup
                    let __eval_src = (#args_slice).join(" ");
                    #(#pre_sync)*
                    let _ = __shell.eval_bash_str(&__eval_src)?;
                    #(#post_sync)*
                    #errexit_stmt
                }
            };
        }
        let (redir_bindings, redir_specs) =
            emit_redirect_specs_with_bindings(scope, &cmd.redirects);
        return quote! {
            {
                #(#env_stmts)*
                #args_setup
                let __eval_src = (#args_slice).join(" ");
                #(#pre_sync)*
                #(#redir_bindings)*
                let _ = __shell.eval_bash_str_with_redirects(&__eval_src, &[#(#redir_specs),*])?;
                #(#post_sync)*
                #errexit_stmt
            }
        };
    }

    // Shell `set` builtin (e.g. `set -euo pipefail`, `set -f`, `set -- $*`).
    if name_word.raw == "set" && cmd.redirects.is_empty() {
        let (set_setup, set_slice) = emit_command_args_setup(scope, &cmd.args);
        return quote! {
            {
                #set_setup
                if __shell.apply_set_flags(#set_slice) {
                    __pos_storage = __shell.positional_args.clone();
                    args = __pos_storage.iter().map(String::as_str).collect();
                }
            }
        };
    }

    // Shell `unset` builtin (e.g. `unset IFS`, `unset -v prin`, or `unset var`).
    if name_word.raw == "unset" && cmd.redirects.is_empty() {
        let mut unset_stmts = Vec::new();
        for arg in &cmd.args {
            let var_name = unquote_bash_word(&arg.raw);
            if var_name.starts_with('-') {
                continue;
            }
            if var_name == "IFS" {
                unset_stmts.push(quote! { __shell.unset_var("IFS"); });
            } else if let Some(binding) = scope.get(&var_name) {
                let ident = binding.ident.clone();
                if binding.readonly {
                    unset_stmts.push(quote! { __shell.unset_var(#var_name); });
                } else {
                    match binding.ty {
                        VarType::OwnedString => {
                            unset_stmts.push(quote! {
                                #ident.clear();
                                __shell.unset_var(#var_name);
                            });
                        }
                        VarType::OwnedArray => {
                            unset_stmts.push(quote! {
                                #ident.clear();
                                __shell.unset_var(#var_name);
                            });
                        }
                        VarType::StrSlice => {
                            unset_stmts.push(quote! { __shell.unset_var(#var_name); });
                        }
                    }
                }
            } else {
                unset_stmts.push(quote! { __shell.unset_var(#var_name); });
            }
        }
        return quote! { #(#unset_stmts)* };
    }

    // Shell `exit [n]` builtin when not inside `$(...)` or a function.
    if name_word.raw == "exit" && cmd.redirects.is_empty() && !scope.in_function {
        let code_expr = cmd
            .args
            .first()
            .map(|w| {
                let s = emit_word_string_expr(scope, w);
                quote! { (#s).trim().parse::<i32>().unwrap_or(0) }
            })
            .unwrap_or_else(|| quote! { __shell.last_status });
        return quote! {
            {
                let __exit_code = #code_expr;
                if __shell.in_subshell() {
                    return Err(Box::new(bash2rust_runtime::RuntimeError::SubshellExit(
                        __exit_code,
                    )));
                }
                __shell.run_exit_trap();
                std::process::exit(__exit_code);
            }
        };
    }

    // Shell `break` / `continue` builtins.
    if name_word.raw == "break" && cmd.redirects.is_empty() && cmd.args.is_empty() {
        return quote! { break; };
    }
    if name_word.raw == "continue" && cmd.redirects.is_empty() && cmd.args.is_empty() {
        return quote! { continue; };
    }

    // Shell `shift [n]` builtin mutates local `args` and syncs `__shell`.
    if name_word.raw == "shift" && cmd.redirects.is_empty() {
        let errexit_stmt = if scope.unguarded {
            quote! {}
        } else {
            quote! { __shell.check_errexit()?; }
        };
        let shift_stmt = emit_shift_stmt(scope, &cmd.args);
        return quote! {
            {
                #shift_stmt
                #errexit_stmt
            }
        };
    }

    // `command <name> ...` (without flags like `-v`/`-V`) and `builtin <name> ...` bypass defined Bash functions.
    let (effective_name, effective_args, bypass_fns) =
        if matches!(name_word.raw.as_str(), "command" | "builtin")
            && !cmd.args.is_empty()
            && !cmd.args[0].raw.starts_with('-')
        {
            (&cmd.args[0], &cmd.args[1..], true)
        } else {
            (name_word, cmd.args.as_slice(), false)
        };

    let (args_setup, args_slice) = emit_command_args_setup(scope, effective_args);

    let errexit_stmt = if scope.unguarded {
        quote! {}
    } else {
        quote! { __shell.check_errexit()?; }
    };

    // Direct call to a hoisted Bash function if defined in this script (including redirects).
    if !bypass_fns && !ctx.redefined_functions.contains(&effective_name.raw) {
        if let Some(fn_ident) = ctx.functions.get(&effective_name.raw) {
            let call_block =
                emit_direct_fn_call(scope, fn_ident, &args_setup, &args_slice, &cmd.redirects);
            return quote! {
                {
                    #call_block
                    #errexit_stmt
                }
            };
        }
    }

    let (prog_setup, prog_ref, args_setup, args_slice, can_be_empty_noop) =
        emit_cmd_prog_and_args_setup(scope, effective_name, effective_args);

    let is_dynamic_cmd = is_quoted_all_args(effective_name)
        || word_has_dynamic_parts(effective_name)
        || (!bypass_fns && ctx.redefined_functions.contains(&effective_name.raw));
    let shell_arg = if scope.in_function {
        quote! { __shell }
    } else {
        quote! { &mut __shell }
    };
    let post_sync = emit_post_call_sync(scope);

    let printf_v_sync = if effective_name.raw == "printf"
        && effective_args.len() >= 2
        && effective_args[0].raw == "-v"
    {
        let target_name = unquote_bash_word(&effective_args[1].raw);
        if let Some(binding) = scope.get(&target_name) {
            if binding.ty == VarType::OwnedString && !binding.readonly {
                let lhs_assign = var_assign_lhs(scope, &target_name, &binding.ident);
                quote! {
                    if let Some(__pv) = __shell.get_var(#target_name) {
                        #lhs_assign = __pv.to_owned();
                    }
                }
            } else {
                quote! {}
            }
        } else {
            quote! {}
        }
    } else {
        quote! {}
    };

    let (src_pre_sync, src_post_sync) = if matches!(effective_name.raw.as_str(), "source" | ".") {
        emit_local_vars_sync(scope)
    } else {
        (Vec::new(), Vec::new())
    };
    let read_sync = emit_read_vars_sync(scope, &effective_name.raw, effective_args);

    let call = if cmd.redirects.is_empty() {
        let dyn_dispatch = if is_dynamic_cmd && !bypass_fns {
            quote! {
                if __dispatch_dynamic_fn(#shell_arg, #prog_ref, #args_slice)?.is_some() {
                    #post_sync
                } else {
                    #(#src_pre_sync)*
                    let _ = __shell.run_command(#prog_ref, #args_slice)?;
                    #(#src_post_sync)*
                }
            }
        } else {
            quote! {
                #(#src_pre_sync)*
                let _ = __shell.run_command(#prog_ref, #args_slice)?;
                #(#src_post_sync)*
            }
        };
        let guarded_dispatch = if can_be_empty_noop {
            quote! {
                if #prog_ref.is_empty() {
                    __shell.set_status(0);
                } else {
                    #dyn_dispatch
                }
            }
        } else {
            dyn_dispatch
        };
        quote! {
            {
                #prog_setup
                #args_setup
                #guarded_dispatch
                #printf_v_sync
                #read_sync
                #errexit_stmt
            }
        }
    } else {
        let (redir_bindings, redir_specs) =
            emit_redirect_specs_with_bindings(scope, &cmd.redirects);
        let redir_specs_in = redir_specs.clone();
        let redir_specs_out = redir_specs.clone();
        let run_ext_redir = quote! {
            #(#src_pre_sync)*
            let _ = __shell.run_command_with_redirects(
                #prog_ref,
                #args_slice,
                &[],
                &[#(#redir_specs),*],
            )?;
            #(#src_post_sync)*
        };
        let run_redir = if is_dynamic_cmd && !bypass_fns {
            quote! {
                let __saved_dyn_stdin = __shell.peek_stdin_state();
                __shell.push_stdin_from_redirects(&[#(#redir_specs_in),*])?;
                __shell.push_stdout_capture();
                __shell.push_stderr_capture();
                if __dispatch_dynamic_fn(#shell_arg, #prog_ref, #args_slice)?.is_some() {
                    let __dyn_out = __shell.pop_stdout_capture_raw();
                    let __dyn_err = __shell.pop_stderr_capture_raw();
                    __shell.set_stdin_state(__saved_dyn_stdin);
                    __shell.apply_captured_stdio_redirects(&__dyn_out, &__dyn_err, &[#(#redir_specs_out),*])?;
                    #post_sync
                } else {
                    let _ = __shell.pop_stdout_capture_raw();
                    let _ = __shell.pop_stderr_capture_raw();
                    __shell.set_stdin_state(__saved_dyn_stdin);
                    #run_ext_redir
                }
            }
        } else {
            run_ext_redir
        };
        let guarded_redir = if can_be_empty_noop {
            let (_, redir_specs_empty) = emit_redirect_specs_with_bindings(scope, &cmd.redirects);
            quote! {
                if #prog_ref.is_empty() {
                    __shell.apply_captured_redirects(&[], &[#(#redir_specs_empty),*])?;
                    __shell.set_status(0);
                } else {
                    #run_redir
                }
            }
        } else {
            run_redir
        };
        quote! {
            {
                #prog_setup
                #args_setup
                #(#redir_bindings)*
                #guarded_redir
                #printf_v_sync
                #read_sync
                #errexit_stmt
            }
        }
    };

    if env_stmts.is_empty() {
        call
    } else {
        let has_tz = cmd
            .env_assignments
            .iter()
            .any(|a| matches!(&a.target, AssignTarget::Variable { name } if name == "TZ"));
        let (tz_save, tz_restore) = if has_tz {
            (
                quote! { let __saved_tz = std::env::var("TZ").ok(); },
                quote! {
                    match __saved_tz {
                        Some(v) => unsafe { std::env::set_var("TZ", v); },
                        None => unsafe { std::env::remove_var("TZ"); },
                    }
                },
            )
        } else {
            (quote! {}, quote! {})
        };
        quote! {
            {
                let __saved_ifs = __shell.ifs.clone();
                #tz_save
                #(#env_stmts)*
                #call
                __shell.ifs = __saved_ifs;
                #tz_restore
            }
        }
    }
}

fn emit_redirect_specs_with_bindings(
    scope: &Scope,
    redirects: &[Redirect],
) -> (Vec<TokenStream>, Vec<TokenStream>) {
    let mut bindings = Vec::new();
    let mut specs = Vec::with_capacity(redirects.len());
    for (idx, redir) in redirects.iter().enumerate() {
        let default_fd = match redir.kind {
            RedirectKind::Input
            | RedirectKind::ReadWrite
            | RedirectKind::HereString
            | RedirectKind::HereDoc { .. }
            | RedirectKind::InputProcSubst
            | RedirectKind::ReadWriteProcSubst
            | RedirectKind::DupInput { .. } => 0u32,
            RedirectKind::OutputTruncate
            | RedirectKind::OutputAppend
            | RedirectKind::DupOutput { .. }
            | RedirectKind::CloseFd => 1u32,
        };
        let fd = redir.fd.unwrap_or(default_fd);
        let mut emit_path_target = || -> TokenStream {
            if redir.target.parts.iter().any(|p| {
                matches!(
                    p,
                    WordPart::CommandSubst(_)
                        | WordPart::ProcessSubst { .. }
                        | WordPart::ArithExpansion(_)
                        | WordPart::ParamExpansion { .. }
                )
            }) {
                let s_expr = emit_word_string_expr(scope, &redir.target);
                let target_ident = format_ident!("__redir_target_{idx}");
                bindings.push(quote! { let #target_ident = #s_expr; });
                quote! { #target_ident.as_str() }
            } else {
                emit_word_str_expr(scope, &redir.target)
            }
        };
        let mode = match redir.kind {
            RedirectKind::OutputTruncate => {
                let target_expr = emit_path_target();
                quote! { bash2rust_runtime::RedirectMode::OutputTruncate(#target_expr) }
            }
            RedirectKind::OutputAppend => {
                let target_expr = emit_path_target();
                quote! { bash2rust_runtime::RedirectMode::OutputAppend(#target_expr) }
            }
            RedirectKind::Input => {
                let target_expr = emit_path_target();
                quote! { bash2rust_runtime::RedirectMode::Input(#target_expr) }
            }
            RedirectKind::ReadWrite => {
                let target_expr = emit_path_target();
                quote! { bash2rust_runtime::RedirectMode::ReadWrite(#target_expr) }
            }
            RedirectKind::HereString => {
                let s_expr = emit_word_string_expr(scope, &redir.target);
                let buf_ident = format_ident!("__redir_buf_{idx}");
                bindings.push(quote! { let #buf_ident = format!("{}\n", #s_expr); });
                quote! { bash2rust_runtime::RedirectMode::InputBytes(#buf_ident.as_bytes()) }
            }
            RedirectKind::HereDoc { .. } => {
                let s_expr = emit_word_string_expr(scope, &redir.target);
                let buf_ident = format_ident!("__redir_buf_{idx}");
                bindings.push(quote! { let #buf_ident = #s_expr; });
                quote! { bash2rust_runtime::RedirectMode::InputBytes(#buf_ident.as_bytes()) }
            }
            RedirectKind::ReadWriteProcSubst => {
                quote! { bash2rust_runtime::RedirectMode::ReadWriteProcSubst }
            }
            RedirectKind::InputProcSubst => {
                let buf_ident = format_ident!("__redir_buf_{idx}");
                if let Some(inner_stmt) = &redir.proc_subst {
                    let subst_expr =
                        emit_command_subst_raw_bytes_expr(scope, inner_stmt, &redir.target.raw);
                    bindings.push(quote! { let #buf_ident = #subst_expr; });
                } else {
                    bindings.push(quote! { let #buf_ident = Vec::<u8>::new(); });
                }
                quote! { bash2rust_runtime::RedirectMode::InputBytes(#buf_ident.as_slice()) }
            }
            RedirectKind::DupInput { target_fd } => {
                quote! { bash2rust_runtime::RedirectMode::DupInput { target_fd: #target_fd } }
            }
            RedirectKind::DupOutput { target_fd } => {
                if fd == 1 && target_fd == 2 {
                    quote! { bash2rust_runtime::RedirectMode::DupStdoutToStderr }
                } else {
                    quote! { bash2rust_runtime::RedirectMode::DupOutput { target_fd: #target_fd } }
                }
            }
            RedirectKind::CloseFd => {
                quote! { bash2rust_runtime::RedirectMode::CloseFd }
            }
        };
        specs.push(quote! {
            bash2rust_runtime::RedirectSpec {
                fd: #fd,
                mode: #mode,
            }
        });
    }
    (bindings, specs)
}

fn emit_and_or_stmt(ctx: &CodegenCtx, scope: &mut Scope, and_or: &AndOrStmt) -> TokenStream {
    let expr = emit_and_or_bool(ctx, scope, and_or);
    quote! {
        {
            let __ao_ok = #expr;
            __shell.set_status(if __ao_ok { 0 } else { 1 });
        }
    }
}

fn emit_and_or_bool(ctx: &CodegenCtx, scope: &mut Scope, and_or: &AndOrStmt) -> TokenStream {
    let mut lhs_scope = scope.clone();
    lhs_scope.unguarded = true;
    let mut expr = emit_bool_stmt(ctx, &mut lhs_scope, &and_or.first);
    let len = and_or.rest.len();
    for (idx, item) in and_or.rest.iter().enumerate() {
        let is_last = idx + 1 == len;
        let rhs = if is_last {
            emit_bool_stmt(ctx, scope, &item.rhs)
        } else {
            let mut mid_scope = scope.clone();
            mid_scope.unguarded = true;
            emit_bool_stmt(ctx, &mut mid_scope, &item.rhs)
        };
        expr = match item.op {
            LogicalOp::And => quote! { (#expr) && (#rhs) },
            LogicalOp::Or => quote! { (#expr) || (#rhs) },
        };
    }
    expr
}

fn emit_bool_stmt(ctx: &CodegenCtx, scope: &mut Scope, stmt: &Stmt) -> TokenStream {
    let has_ps = matches!(stmt, Stmt::Command(cmd) if cmd.args.iter().any(word_has_proc_subst));
    let inner = emit_bool_stmt_inner(ctx, scope, stmt);
    if has_ps {
        quote! {
            {
                let __ps_mark = __shell.proc_subst_mark();
                let __ps_ok = #inner;
                __shell.cleanup_proc_subst(__ps_mark);
                __ps_ok
            }
        }
    } else {
        inner
    }
}

fn emit_bool_stmt_inner(ctx: &CodegenCtx, scope: &mut Scope, stmt: &Stmt) -> TokenStream {
    match stmt {
        Stmt::Command(cmd)
            if cmd
                .name
                .as_ref()
                .is_some_and(|w| matches!(w.raw.as_str(), "break" | "continue"))
                && cmd.redirects.is_empty()
                && cmd.args.is_empty() =>
        {
            if cmd.name.as_ref().unwrap().raw == "break" {
                quote! { { #[allow(unreachable_code)] { break; true } } }
            } else {
                quote! { { #[allow(unreachable_code)] { continue; true } } }
            }
        }
        Stmt::Test(test_stmt) => emit_test_expr_with(scope, &test_stmt.expr),
        Stmt::AndOr(and_or) => emit_and_or_bool(ctx, scope, and_or),
        Stmt::Arith(arith) => {
            let eval_expr = emit_arith_eval_i64(scope, &arith.raw);
            quote! {
                {
                    let __arith_val = #eval_expr;
                    __shell.set_status(if __arith_val != 0 { 0 } else { 1 });
                    __arith_val != 0
                }
            }
        }
        Stmt::Command(cmd) => {
            if let Some(name_word) = &cmd.name {
                if name_word.raw == "shift" && cmd.redirects.is_empty() {
                    let shift_stmt = emit_shift_stmt(scope, &cmd.args);
                    return quote! {
                        {
                            #shift_stmt
                            __shell.last_status == 0
                        }
                    };
                }

                let (effective_name, effective_args, bypass_fns) =
                    if matches!(name_word.raw.as_str(), "command" | "builtin")
                        && !cmd.args.is_empty()
                        && !cmd.args[0].raw.starts_with('-')
                    {
                        (&cmd.args[0], &cmd.args[1..], true)
                    } else {
                        (name_word, cmd.args.as_slice(), false)
                    };

                let (args_setup, args_slice) = emit_command_args_setup(scope, effective_args);

                if !bypass_fns && !ctx.redefined_functions.contains(&effective_name.raw) {
                    if let Some(fn_ident) = ctx.functions.get(&effective_name.raw) {
                        let call_block = emit_direct_fn_call(
                            scope,
                            fn_ident,
                            &args_setup,
                            &args_slice,
                            &cmd.redirects,
                        );
                        return quote! {
                            {
                                #call_block
                                __shell.last_status == 0
                            }
                        };
                    }
                }

                let (prog_setup, prog_ref, args_setup, args_slice, can_be_empty_noop) =
                    emit_cmd_prog_and_args_setup(scope, effective_name, effective_args);

                let env_stmts: Vec<TokenStream> = cmd
                    .env_assignments
                    .iter()
                    .map(|a| emit_cmd_env_assignment(scope, a))
                    .collect();

                let is_dynamic_cmd = is_quoted_all_args(effective_name)
                    || word_has_dynamic_parts(effective_name)
                    || (!bypass_fns && ctx.redefined_functions.contains(&effective_name.raw));
                let shell_arg = if scope.in_function {
                    quote! { __shell }
                } else {
                    quote! { &mut __shell }
                };
                let post_sync = emit_post_call_sync(scope);
                let (src_pre_sync, src_post_sync) =
                    if matches!(effective_name.raw.as_str(), "source" | ".") {
                        emit_local_vars_sync(scope)
                    } else {
                        (Vec::new(), Vec::new())
                    };
                let read_sync = emit_read_vars_sync(scope, &effective_name.raw, effective_args);
                let has_extra_sync = !src_pre_sync.is_empty() || !read_sync.is_empty();

                let inner_bool = if cmd.redirects.is_empty() {
                    let core_bool = if is_dynamic_cmd && !bypass_fns {
                        quote! {
                            if let Some(__rc) = __dispatch_dynamic_fn(#shell_arg, #prog_ref, #args_slice)? {
                                #post_sync
                                __rc == 0
                            } else {
                                __shell.run_command(#prog_ref, #args_slice).is_ok_and(|__rc| __rc == 0)
                            }
                        }
                    } else if has_extra_sync {
                        quote! {
                            {
                                #(#src_pre_sync)*
                                let __cmd_res = __shell.run_command(#prog_ref, #args_slice);
                                #(#src_post_sync)*
                                #read_sync
                                __cmd_res.is_ok_and(|__rc| __rc == 0)
                            }
                        }
                    } else {
                        quote! {
                            __shell.run_command(#prog_ref, #args_slice).is_ok_and(|__rc| __rc == 0)
                        }
                    };
                    if can_be_empty_noop {
                        quote! {
                            {
                                #prog_setup
                                #args_setup
                                if #prog_ref.is_empty() {
                                    __shell.set_status(0);
                                    true
                                } else {
                                    #core_bool
                                }
                            }
                        }
                    } else if prog_setup.is_empty()
                        && args_setup.is_empty()
                        && !(is_dynamic_cmd && !bypass_fns)
                    {
                        core_bool
                    } else {
                        quote! {
                            {
                                #prog_setup
                                #args_setup
                                #core_bool
                            }
                        }
                    }
                } else {
                    let (redir_bindings, redirect_specs) =
                        emit_redirect_specs_with_bindings(scope, &cmd.redirects);
                    let redirect_specs_in = redirect_specs.clone();
                    let redirect_specs_out = redirect_specs.clone();
                    let run_ext_redir = if has_extra_sync {
                        quote! {
                            #(#src_pre_sync)*
                            let __cmd_res = __shell
                                .run_command_with_redirects(#prog_ref, #args_slice, &[], &[#(#redirect_specs),*]);
                            #(#src_post_sync)*
                            #read_sync
                            __cmd_res.is_ok_and(|__rc| __rc == 0)
                        }
                    } else {
                        quote! {
                            __shell
                                .run_command_with_redirects(#prog_ref, #args_slice, &[], &[#(#redirect_specs),*])
                                .is_ok_and(|__rc| __rc == 0)
                        }
                    };
                    let run_redir = if is_dynamic_cmd && !bypass_fns {
                        quote! {
                            let __saved_dyn_stdin = __shell.peek_stdin_state();
                            __shell.push_stdin_from_redirects(&[#(#redirect_specs_in),*])?;
                            __shell.push_stdout_capture();
                            __shell.push_stderr_capture();
                            if let Some(__rc) = __dispatch_dynamic_fn(#shell_arg, #prog_ref, #args_slice)? {
                                let __dyn_out = __shell.pop_stdout_capture_raw();
                                let __dyn_err = __shell.pop_stderr_capture_raw();
                                __shell.set_stdin_state(__saved_dyn_stdin);
                                __shell.apply_captured_stdio_redirects(&__dyn_out, &__dyn_err, &[#(#redirect_specs_out),*])?;
                                #post_sync
                                __rc == 0
                            } else {
                                let _ = __shell.pop_stdout_capture_raw();
                                let _ = __shell.pop_stderr_capture_raw();
                                __shell.set_stdin_state(__saved_dyn_stdin);
                                #run_ext_redir
                            }
                        }
                    } else {
                        run_ext_redir
                    };
                    if can_be_empty_noop {
                        let (_, redirect_specs_empty) =
                            emit_redirect_specs_with_bindings(scope, &cmd.redirects);
                        quote! {
                            {
                                #prog_setup
                                #args_setup
                                #(#redir_bindings)*
                                if #prog_ref.is_empty() {
                                    let _ = __shell.apply_captured_redirects(&[], &[#(#redirect_specs_empty),*]);
                                    __shell.set_status(0);
                                    true
                                } else {
                                    #run_redir
                                }
                            }
                        }
                    } else {
                        quote! {
                            {
                                #prog_setup
                                #args_setup
                                #(#redir_bindings)*
                                #run_redir
                            }
                        }
                    }
                };
                if env_stmts.is_empty() {
                    inner_bool
                } else {
                    quote! {
                        {
                            let __saved_ifs = __shell.ifs.clone();
                            #(#env_stmts)*
                            let __bool_res = #inner_bool;
                            __shell.ifs = __saved_ifs;
                            __bool_res
                        }
                    }
                }
            } else {
                quote! { true }
            }
        }
        Stmt::Pipeline(pipeline) => emit_pipeline_bool(ctx, scope, pipeline),
        Stmt::Background(bg) => {
            let s = emit_background_stmt(ctx, scope, &bg.inner);
            quote! {
                {
                    #s
                    __shell.last_status == 0
                }
            }
        }
        Stmt::Assign(a) => {
            let s = emit_assignment_with(scope, a);
            quote! {
                {
                    #s
                    __shell.last_status == 0
                }
            }
        }
        other => {
            let mut sub_scope = scope.clone();
            sub_scope.unguarded = true;
            let s = emit_stmt(ctx, &mut sub_scope, other);
            quote! {
                {
                    #s
                    __shell.last_status == 0
                }
            }
        }
    }
}

fn emit_post_call_sync(scope: &Scope) -> TokenStream {
    if scope.in_function {
        return quote! {};
    }
    let syncs: Vec<TokenStream> = scope
        .vars
        .iter()
        .filter_map(|(bash_name, binding)| {
            if binding.readonly {
                return None;
            }
            let lhs_assign = var_assign_lhs(scope, bash_name, &binding.ident);
            match binding.ty {
                VarType::OwnedString => Some(quote! {
                    if let Some(__v) = __shell.get_var(#bash_name) {
                        #lhs_assign = __v.to_owned();
                    }
                }),
                VarType::OwnedArray => Some(quote! {
                    let __arr = __shell.get_array(#bash_name);
                    if !__arr.is_empty() {
                        #lhs_assign = __arr.to_vec();
                    }
                }),
                VarType::StrSlice => None,
            }
        })
        .collect();
    quote! { #(#syncs)* }
}

fn emit_pipeline_stmt(ctx: &CodegenCtx, scope: &mut Scope, pipeline: &PipelineStmt) -> TokenStream {
    let errexit_stmt = if scope.unguarded {
        quote! {}
    } else {
        quote! { __shell.check_errexit()?; }
    };

    if !pipeline_calls_defined_fn(&ctx.functions, pipeline) {
        if let Some(stages) = collect_pipeline_stages(scope, pipeline) {
            if pipeline.negated {
                return quote! {
                    let __rc = __shell.run_pipeline_inherit_status(&[#(#stages),*], __shell.pipefail)?;
                    __shell.set_status(if __rc == 0 { 1 } else { 0 });
                };
            }
            return quote! {
                let __rc = __shell.run_pipeline_inherit_status(&[#(#stages),*], __shell.pipefail)?;
                __shell.set_status(__rc);
                #errexit_stmt
            };
        }
    }

    let stage_stmts = emit_in_process_pipeline_stages(ctx, scope, pipeline);
    if pipeline.negated {
        quote! {
            {
                #stage_stmts
                __shell.set_status(if __pipe_rc == 0 { 1 } else { 0 });
            }
        }
    } else {
        quote! {
            {
                #stage_stmts
                __shell.set_status(__pipe_rc);
                #errexit_stmt
            }
        }
    }
}

fn emit_pipeline_bool(ctx: &CodegenCtx, scope: &mut Scope, pipeline: &PipelineStmt) -> TokenStream {
    if pipeline.commands.len() == 1 {
        let inner = emit_bool_stmt(ctx, scope, &pipeline.commands[0]);
        return if pipeline.negated {
            quote! {
                {
                    let __b = #inner;
                    let __neg = !__b;
                    __shell.set_status(if __neg { 0 } else { 1 });
                    __neg
                }
            }
        } else {
            inner
        };
    }

    if !pipeline_calls_defined_fn(&ctx.functions, pipeline) {
        if let Some(stages) = collect_pipeline_stages(scope, pipeline) {
            if pipeline.negated {
                return quote! {
                    !__shell
                        .run_pipeline_inherit_status(&[#(#stages),*], __shell.pipefail)
                        .is_ok_and(|__rc| __rc == 0)
                };
            }
            return quote! {
                __shell
                    .run_pipeline_inherit_status(&[#(#stages),*], __shell.pipefail)
                    .is_ok_and(|__rc| __rc == 0)
            };
        }
    }

    let stage_stmts = emit_in_process_pipeline_stages(ctx, scope, pipeline);
    if pipeline.negated {
        quote! {
            {
                #stage_stmts
                let __final_rc = if __pipe_rc == 0 { 1 } else { 0 };
                __shell.set_status(__final_rc);
                __final_rc == 0
            }
        }
    } else {
        quote! {
            {
                #stage_stmts
                __shell.set_status(__pipe_rc);
                __pipe_rc == 0
            }
        }
    }
}

fn emit_in_process_pipeline_stages(
    ctx: &CodegenCtx,
    scope: &mut Scope,
    pipeline: &PipelineStmt,
) -> TokenStream {
    let len = pipeline.commands.len();
    let mut stmts = vec![
        quote! { let __saved_pipe_stdin = __shell.peek_stdin_state(); },
        quote! { let mut __pipe_buf: Vec<u8> = Vec::new(); },
        quote! { let mut __pipe_rc: i32 = 0; },
    ];
    let mut stage_scope = scope.clone();
    stage_scope.unguarded = true;

    for (idx, cmd_stmt) in pipeline.commands.iter().enumerate() {
        let is_first = idx == 0;
        let is_last = idx + 1 == len;
        if !is_first {
            stmts.push(quote! { __shell.push_stdin_override(std::mem::take(&mut __pipe_buf)); });
        }
        if !is_last {
            stmts.push(quote! { __shell.push_stdout_capture(); });
        }
        let body = emit_stmt(ctx, &mut stage_scope, cmd_stmt);
        stmts.push(body);
        stmts.push(quote! { __shell.update_pipeline_rc(&mut __pipe_rc); });
        if !is_last {
            stmts.push(quote! { __pipe_buf = __shell.pop_stdout_capture_raw(); });
        }
    }
    stmts.push(quote! { __shell.set_stdin_state(__saved_pipe_stdin); });
    quote! { #(#stmts)* }
}

fn collect_pipeline_stages(scope: &Scope, pipeline: &PipelineStmt) -> Option<Vec<TokenStream>> {
    let mut stages = Vec::with_capacity(pipeline.commands.len());
    for cmd_stmt in &pipeline.commands {
        let Stmt::Command(cmd) = cmd_stmt else {
            return None;
        };
        if !cmd.redirects.is_empty() || !cmd.env_assignments.is_empty() {
            return None;
        }
        let name_word = cmd.name.as_ref()?;
        if word_needs_splitting(name_word)
            || word_needs_globbing(name_word)
            || is_quoted_all_args(name_word)
            || word_has_dynamic_parts(name_word)
            || cmd.args.iter().any(|w| {
                word_needs_expansion(w) || word_has_command_subst(w) || word_has_proc_subst(w)
            })
        {
            return None;
        }
        let prog = emit_word_str_expr(scope, name_word);
        let args: Vec<TokenStream> = cmd
            .args
            .iter()
            .map(|w| emit_word_str_expr(scope, w))
            .collect();
        stages.push(quote! { (#prog, &[#(#args),*] as &[&str]) });
    }
    Some(stages)
}

fn emit_condition_expr(ctx: &CodegenCtx, scope: &mut Scope, block: &Block) -> TokenStream {
    if block.statements.is_empty() {
        return quote! { true };
    }
    let mut cond_scope = scope.clone();
    cond_scope.unguarded = true;
    if block.statements.len() == 1 {
        return emit_bool_stmt(ctx, &mut cond_scope, &block.statements[0]);
    }
    let stmts = emit_block_with(ctx, &mut cond_scope, block);
    quote! {
        {
            #stmts
            true
        }
    }
}

fn emit_word_string_expr(scope: &Scope, word: &Word) -> TokenStream {
    let line = word.span.map(|s| s.start.line).unwrap_or(1);
    if word.parts.is_empty() {
        let unquoted = unquote_bash_word(&word.raw);
        return quote! { String::from(#unquoted) };
    }

    if word.parts.len() == 1 {
        match &word.parts[0] {
            WordPart::Literal(lit) => return quote! { String::from(#lit) },
            WordPart::VarRef(name) => return emit_var_string_expr(scope, name, line),
            WordPart::CommandSubst(stmt) => return emit_command_subst_expr(scope, stmt, &word.raw),
            WordPart::ProcessSubst { read, stmt } => {
                if *read {
                    let bytes_expr = emit_command_subst_raw_bytes_expr(scope, stmt, &word.raw);
                    return quote! {
                        {
                            let __ps_bytes = #bytes_expr;
                            __shell.create_proc_subst_file(&__ps_bytes)?
                        }
                    };
                }
                return quote! { String::from("/dev/null") };
            }
            WordPart::ArithExpansion(expr) => {
                let eval_i64 = emit_arith_eval_i64(scope, expr);
                return quote! { (#eval_i64).to_string() };
            }
            WordPart::ParamExpansion { name, op } => {
                return emit_param_expansion_expr(scope, name, op, line);
            }
        }
    }

    let has_complex_part = word.parts.iter().any(|p| {
        matches!(
            p,
            WordPart::CommandSubst(_)
                | WordPart::ProcessSubst { .. }
                | WordPart::ArithExpansion(_)
                | WordPart::ParamExpansion { .. }
        )
    });

    let mut fmt_str = String::new();
    let mut fmt_args = Vec::new();
    let mut pre_bindings = Vec::new();
    for (idx, part) in word.parts.iter().enumerate() {
        let expr = match part {
            WordPart::Literal(lit) => {
                for ch in lit.chars() {
                    match ch {
                        '{' => fmt_str.push_str("{{"),
                        '}' => fmt_str.push_str("}}"),
                        _ => fmt_str.push(ch),
                    }
                }
                continue;
            }
            WordPart::VarRef(name) => {
                fmt_str.push_str("{}");
                let e = emit_var_fmt_expr(scope, name, line);
                if has_complex_part {
                    quote! { (#e).to_string() }
                } else {
                    e
                }
            }
            WordPart::CommandSubst(stmt) => {
                fmt_str.push_str("{}");
                emit_command_subst_expr(scope, stmt, &word.raw)
            }
            WordPart::ProcessSubst { read, stmt } => {
                fmt_str.push_str("{}");
                if *read {
                    let bytes_expr = emit_command_subst_raw_bytes_expr(scope, stmt, &word.raw);
                    quote! {
                        {
                            let __ps_bytes = #bytes_expr;
                            __shell.create_proc_subst_file(&__ps_bytes)?
                        }
                    }
                } else {
                    quote! { String::from("/dev/null") }
                }
            }
            WordPart::ArithExpansion(expr) => {
                fmt_str.push_str("{}");
                emit_arith_eval_i64(scope, expr)
            }
            WordPart::ParamExpansion { name, op } => {
                fmt_str.push_str("{}");
                emit_param_expansion_expr(scope, name, op, line)
            }
        };
        if has_complex_part {
            let tmp = format_ident!("__fmt_arg_{idx}");
            pre_bindings.push(quote! { let #tmp = #expr; });
            fmt_args.push(quote! { #tmp });
        } else {
            fmt_args.push(expr);
        }
    }

    if pre_bindings.is_empty() {
        quote! {
            format!(#fmt_str, #(#fmt_args),*)
        }
    } else {
        quote! {{
            #(#pre_bindings)*
            format!(#fmt_str, #(#fmt_args),*)
        }}
    }
}

fn escape_glob_literal(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        if matches!(ch, '*' | '?' | '[' | ']' | '\\') {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

fn emit_word_pattern_expr(scope: &Scope, word: &Word) -> TokenStream {
    if word.parts.is_empty() {
        return emit_word_str_expr(scope, word);
    }
    let mut escaped_word = word.clone();
    for (idx, part) in escaped_word.parts.iter_mut().enumerate() {
        if word.part_quoted.get(idx).copied().unwrap_or(false) {
            if let WordPart::Literal(lit) = part {
                *lit = escape_glob_literal(lit);
            }
        }
    }
    emit_word_str_expr(scope, &escaped_word)
}

fn emit_word_str_expr(scope: &Scope, word: &Word) -> TokenStream {
    let line = word.span.map(|s| s.start.line).unwrap_or(1);
    if word.parts.is_empty() {
        let unquoted = unquote_bash_word(&word.raw);
        return quote! { #unquoted };
    }

    if word.parts.len() == 1 {
        if let WordPart::VarRef(name) = &word.parts[0] {
            return emit_var_str_expr(scope, name, line);
        }
    }

    let string_expr = emit_word_string_expr(scope, word);
    quote! { (#string_expr).as_str() }
}

fn emit_var_string_expr(scope: &Scope, name: &str, line: usize) -> TokenStream {
    if name == "?" {
        return quote! { __shell.status_string() };
    }
    if is_positional_var(name) {
        return emit_positional_string_expr(scope, name);
    }
    if let Some(binding) = scope.get(name) {
        let ident = &binding.ident;
        match binding.ty {
            VarType::OwnedString => quote! { #ident.clone() },
            VarType::OwnedArray => quote! { #ident.first().cloned().unwrap_or_default() },
            VarType::StrSlice => quote! { String::from(#ident) },
        }
    } else {
        let src = &scope.source_name;
        quote! { __shell.get_var_or_env_checked(#name, #src, #line) }
    }
}

fn emit_var_fmt_expr(scope: &Scope, name: &str, line: usize) -> TokenStream {
    if name == "?" {
        return quote! { __shell.last_status };
    }
    if is_positional_var(name) {
        return emit_positional_str_expr(scope, name);
    }
    if let Some(binding) = scope.get(name) {
        let ident = &binding.ident;
        match binding.ty {
            VarType::OwnedArray => quote! { #ident.first().map(String::as_str).unwrap_or("") },
            VarType::OwnedString | VarType::StrSlice => quote! { #ident },
        }
    } else {
        let src = &scope.source_name;
        quote! { __shell.get_var_or_env_checked(#name, #src, #line) }
    }
}

fn emit_var_str_expr(scope: &Scope, name: &str, line: usize) -> TokenStream {
    if name == "?" {
        return quote! { __shell.status_string().as_str() };
    }
    if is_positional_var(name) {
        return emit_positional_str_expr(scope, name);
    }
    if let Some(binding) = scope.get(name) {
        let ident = &binding.ident;
        match binding.ty {
            VarType::OwnedString => quote! { #ident.as_str() },
            VarType::OwnedArray => quote! { #ident.first().map(String::as_str).unwrap_or("") },
            VarType::StrSlice => quote! { #ident },
        }
    } else {
        let src = &scope.source_name;
        quote! { __shell.get_var_or_env_checked(#name, #src, #line).as_str() }
    }
}

fn emit_positional_str_expr(scope: &Scope, name: &str) -> TokenStream {
    if name == "@" {
        return quote! { args.join(" ").as_str() };
    }
    if name == "*" {
        return quote! { __shell.join_positional_args(&args).as_str() };
    }
    if let Ok(idx_1based) = name.parse::<usize>() {
        if idx_1based >= 1 {
            let idx0 = idx_1based - 1;
            return quote! { args.get(#idx0).copied().unwrap_or("") };
        }
    }
    let expr = emit_positional_string_expr(scope, name);
    quote! { (#expr).as_str() }
}

fn emit_positional_string_expr(_scope: &Scope, name: &str) -> TokenStream {
    if name == "#" {
        return quote! { args.len().to_string() };
    }
    if name == "@" {
        return quote! { args.join(" ") };
    }
    if name == "*" {
        return quote! { __shell.join_positional_args(&args) };
    }
    if let Ok(idx_1based) = name.parse::<usize>() {
        if idx_1based >= 1 {
            let idx0 = idx_1based - 1;
            return quote! { String::from(args.get(#idx0).copied().unwrap_or("")) };
        }
        return quote! { std::env::args().next().unwrap_or_default() };
    }
    quote! { bash2rust_runtime::get_env(#name) }
}

fn stmt_calls_defined_fn(functions: &HashMap<String, syn::Ident>, stmt: &Stmt) -> bool {
    match stmt {
        Stmt::Command(cmd) => {
            if let Some(name_word) = &cmd.name {
                if !matches!(name_word.raw.as_str(), "command" | "builtin")
                    && functions.contains_key(&name_word.raw)
                {
                    return true;
                }
            }
            false
        }
        Stmt::Pipeline(p) => pipeline_calls_defined_fn(functions, p),
        Stmt::AndOr(ao) => {
            stmt_calls_defined_fn(functions, &ao.first)
                || ao
                    .rest
                    .iter()
                    .any(|r| stmt_calls_defined_fn(functions, &r.rhs))
        }
        Stmt::Block(b) => b
            .statements
            .iter()
            .any(|s| stmt_calls_defined_fn(functions, s)),
        Stmt::If(i) => {
            i.then_branch
                .statements
                .iter()
                .any(|s| stmt_calls_defined_fn(functions, s))
                || i.elif_branches.iter().any(|b| {
                    b.body
                        .statements
                        .iter()
                        .any(|s| stmt_calls_defined_fn(functions, s))
                })
                || i.else_branch.as_ref().is_some_and(|e| {
                    e.statements
                        .iter()
                        .any(|s| stmt_calls_defined_fn(functions, s))
                })
        }
        Stmt::Case(c) => c.items.iter().any(|item| {
            item.body
                .statements
                .iter()
                .any(|s| stmt_calls_defined_fn(functions, s))
        }),
        Stmt::For(f) => f
            .body
            .statements
            .iter()
            .any(|s| stmt_calls_defined_fn(functions, s)),
        Stmt::ArithFor(f) => f
            .body
            .statements
            .iter()
            .any(|s| stmt_calls_defined_fn(functions, s)),
        Stmt::Loop(l) => l
            .body
            .statements
            .iter()
            .any(|s| stmt_calls_defined_fn(functions, s)),
        _ => false,
    }
}

fn pipeline_calls_defined_fn(
    functions: &HashMap<String, syn::Ident>,
    pipeline: &PipelineStmt,
) -> bool {
    pipeline.commands.iter().any(|c| {
        stmt_uses_in_process_capture(functions, c)
            || matches!(c, Stmt::Command(cmd) if !cmd.redirects.is_empty())
    })
}

fn stmt_uses_in_process_capture(functions: &HashMap<String, syn::Ident>, stmt: &Stmt) -> bool {
    stmt_calls_defined_fn(functions, stmt)
        || match stmt {
            Stmt::Command(cmd) => cmd.name.as_ref().is_some_and(|w| {
                matches!(
                    w.raw.as_str(),
                    "command"
                        | "type"
                        | "umask"
                        | "pwd"
                        | "echo"
                        | "cd"
                        | "true"
                        | "false"
                        | ":"
                        | "let"
                        | "declare"
                        | "typeset"
                        | "shopt"
                        | "eval"
                        | "source"
                        | "."
                ) || (w.raw == "printf"
                    && cmd
                        .args
                        .iter()
                        .any(|a| a.raw == "-v" || a.raw.contains("%(")))
            }),
            Stmt::Block(b) => b
                .statements
                .iter()
                .any(|s| stmt_uses_in_process_capture(functions, s)),
            Stmt::AndOr(ao) => {
                stmt_uses_in_process_capture(functions, &ao.first)
                    || ao
                        .rest
                        .iter()
                        .any(|r| stmt_uses_in_process_capture(functions, &r.rhs))
            }
            Stmt::Pipeline(p) => p
                .commands
                .iter()
                .any(|c| stmt_uses_in_process_capture(functions, c)),
            _ => false,
        }
}

#[derive(Clone, Copy)]
enum SubstCaptureKind {
    TrimmedString,
    RawBytes,
}

fn emit_in_process_subst_block_kind(
    scope: &Scope,
    stmt: &Stmt,
    kind: SubstCaptureKind,
) -> TokenStream {
    let ctx = CodegenCtx::subshell_from_scope(scope);
    let mut subst_scope = scope.clone();
    subst_scope.unguarded = true;
    let body = emit_stmt(&ctx, &mut subst_scope, stmt);
    let pop_expr = match kind {
        SubstCaptureKind::RawBytes => quote! { __shell.pop_stdout_capture_raw() },
        SubstCaptureKind::TrimmedString => quote! { __shell.pop_stdout_capture() },
    };
    quote! {
        {
            let __saved_cwd = std::env::current_dir().ok();
            let __saved_vars = __shell.vars_snapshot();
            __shell.push_stdout_capture();
            #body
            let __out = #pop_expr;
            __shell.restore_vars(__saved_vars);
            if let Some(__d) = __saved_cwd {
                let _ = std::env::set_current_dir(__d);
            }
            __out
        }
    }
}

fn emit_in_process_subst_block(scope: &Scope, stmt: &Stmt, raw: bool) -> TokenStream {
    if raw {
        let block = emit_in_process_subst_block_kind(scope, stmt, SubstCaptureKind::RawBytes);
        quote! { String::from_utf8_lossy(&#block).into_owned() }
    } else {
        emit_in_process_subst_block_kind(scope, stmt, SubstCaptureKind::TrimmedString)
    }
}

fn emit_command_subst_raw_bytes_expr(
    scope: &Scope,
    stmt: &Stmt,
    fallback_raw: &str,
) -> TokenStream {
    if stmt_uses_in_process_capture(&scope.functions, stmt) {
        return emit_in_process_subst_block_kind(scope, stmt, SubstCaptureKind::RawBytes);
    }

    if let Stmt::Command(cmd) = stmt {
        if let Some(name_word) = &cmd.name {
            if !word_needs_splitting(name_word)
                && !word_needs_globbing(name_word)
                && !is_quoted_all_args(name_word)
                && !word_has_dynamic_parts(name_word)
                && !cmd.args.iter().any(word_needs_expansion)
                && cmd.redirects.is_empty()
            {
                let prog = emit_word_str_expr(scope, name_word);
                let args: Vec<TokenStream> = cmd
                    .args
                    .iter()
                    .map(|w| emit_word_str_expr(scope, w))
                    .collect();
                return quote! { bash2rust_runtime::command_subst_raw_bytes(#prog, &[#(#args),*])?.0 };
            }
            return emit_in_process_subst_block_kind(scope, stmt, SubstCaptureKind::RawBytes);
        }
    }
    let str_expr = emit_command_subst_expr(scope, stmt, fallback_raw);
    quote! { (#str_expr).into_bytes() }
}

fn emit_command_subst_expr(scope: &Scope, stmt: &Stmt, fallback_raw: &str) -> TokenStream {
    if stmt_uses_in_process_capture(&scope.functions, stmt) {
        return emit_in_process_subst_block(scope, stmt, false);
    }

    match stmt {
        Stmt::Command(cmd) => {
            if cmd.name.is_none() {
                if let Some(redir) = cmd.redirects.iter().find(|r| r.kind == RedirectKind::Input) {
                    let path_expr = emit_word_str_expr(scope, &redir.target);
                    return quote! {
                        std::fs::read_to_string(#path_expr)
                            .unwrap_or_default()
                            .trim_end_matches(['\r', '\n'])
                            .to_owned()
                    };
                }
            }
            if let Some(name_word) = &cmd.name {
                let (prog_setup, prog_ref, args_setup, args_slice, can_be_empty_noop) =
                    emit_cmd_prog_and_args_setup(scope, name_word, &cmd.args);
                if !cmd.redirects.is_empty() || is_quoted_all_args(name_word) {
                    let (redir_bindings, redir_specs) =
                        emit_redirect_specs_with_bindings(scope, &cmd.redirects);
                    let run_subst = quote! {
                        __shell.command_subst_with_redirects(#prog_ref, #args_slice, &[#(#redir_specs),*])?
                    };
                    let guarded = if can_be_empty_noop {
                        quote! {
                            if #prog_ref.is_empty() {
                                __shell.set_status(0);
                                String::new()
                            } else {
                                #run_subst
                            }
                        }
                    } else {
                        run_subst
                    };
                    return quote! {
                        {
                            #prog_setup
                            #args_setup
                            #(#redir_bindings)*
                            #guarded
                        }
                    };
                }
                if word_has_dynamic_parts(name_word) {
                    let shell_arg = if scope.in_function {
                        quote! { __shell }
                    } else {
                        quote! { &mut __shell }
                    };
                    let post_sync = emit_post_call_sync(scope);
                    let run_dyn = quote! {
                        __shell.push_stdout_capture();
                        if __dispatch_dynamic_fn(#shell_arg, #prog_ref, #args_slice)?.is_some() {
                            #post_sync
                            __shell.pop_stdout_capture()
                        } else {
                            let _ = __shell.pop_stdout_capture_raw();
                            __shell.command_subst_with_redirects(#prog_ref, #args_slice, &[])?
                        }
                    };
                    let guarded = if can_be_empty_noop {
                        quote! {
                            if #prog_ref.is_empty() {
                                __shell.set_status(0);
                                String::new()
                            } else {
                                #run_dyn
                            }
                        }
                    } else {
                        run_dyn
                    };
                    return quote! {
                        {
                            #prog_setup
                            #args_setup
                            #guarded
                        }
                    };
                }
                return quote! {
                    {
                        #prog_setup
                        #args_setup
                        __shell.command_subst_with_redirects(#prog_ref, #args_slice, &[])?
                    }
                };
            }
        }
        Stmt::Pipeline(pipeline) => {
            if !pipeline_calls_defined_fn(&scope.functions, pipeline) {
                if let Some(stages) = collect_pipeline_stages(scope, pipeline) {
                    return quote! { __shell.run_pipeline_subst(&[#(#stages),*])? };
                }
            }
            let ctx = CodegenCtx::subshell_from_scope(scope);
            let mut subst_scope = scope.clone();
            subst_scope.unguarded = true;
            let body = emit_stmt(&ctx, &mut subst_scope, stmt);
            return quote! {
                {
                    let __saved_cwd = std::env::current_dir().ok();
                    __shell.push_stdout_capture();
                    #body
                    let __sub_out = __shell.pop_stdout_capture();
                    if let Some(__d) = __saved_cwd {
                        let _ = std::env::set_current_dir(__d);
                    }
                    __sub_out
                }
            };
        }
        Stmt::Block(block) => {
            return emit_block_command_subst_expr(scope, block);
        }
        Stmt::AndOr(_)
        | Stmt::If(_)
        | Stmt::Case(_)
        | Stmt::For(_)
        | Stmt::ArithFor(_)
        | Stmt::Loop(_)
        | Stmt::Test(_) => {
            let ctx = CodegenCtx::subshell_from_scope(scope);
            let mut subst_scope = scope.clone();
            subst_scope.unguarded = true;
            let body = emit_stmt(&ctx, &mut subst_scope, stmt);
            return quote! {
                {
                    let __saved_cwd = std::env::current_dir().ok();
                    __shell.push_stdout_capture();
                    #body
                    let __sub_out = __shell.pop_stdout_capture();
                    if let Some(__d) = __saved_cwd {
                        let _ = std::env::set_current_dir(__d);
                    }
                    __sub_out
                }
            };
        }
        _ => {}
    }
    quote! { String::from(#fallback_raw) }
}

fn emit_block_command_subst_expr(scope: &Scope, block: &Block) -> TokenStream {
    let mut inner_stmts = Vec::new();
    let mut ends_with_break = false;
    for s in &block.statements {
        match s {
            Stmt::Command(cmd) if cmd.name.as_ref().is_some_and(|w| w.raw == "exit") => {
                let code_expr = cmd
                    .args
                    .first()
                    .map(|w| {
                        let s = emit_word_str_expr(scope, w);
                        quote! { #s.trim().parse::<i32>().unwrap_or(0) }
                    })
                    .unwrap_or_else(|| quote! { 0i32 });
                inner_stmts.push(quote! {
                    __subst_rc = #code_expr;
                    break;
                });
                ends_with_break = true;
            }
            Stmt::Command(cmd) => {
                if let Some(name_word) = &cmd.name {
                    let prog = emit_word_str_expr(scope, name_word);
                    let args: Vec<TokenStream> = cmd
                        .args
                        .iter()
                        .map(|w| emit_word_str_expr(scope, w))
                        .collect();
                    inner_stmts.push(quote! {
                        let (__out, __rc) = bash2rust_runtime::command_subst_raw(#prog, &[#(#args),*])?;
                        __subst_out.push_str(&__out);
                        __subst_rc = __rc;
                    });
                    ends_with_break = false;
                }
            }
            Stmt::Pipeline(pipeline) => {
                if let Some(stages) = collect_pipeline_stages(scope, pipeline) {
                    inner_stmts.push(quote! {
                        let (__out, __rc) = bash2rust_runtime::run_pipeline_subst_with_status(&[#(#stages),*])?;
                        __subst_out.push_str(&__out);
                        __subst_rc = __rc;
                    });
                    ends_with_break = false;
                }
            }
            _ => {}
        }
    }

    let trailing_break = if ends_with_break {
        quote! {}
    } else {
        quote! { break; }
    };

    quote! {
        {
            let mut __subst_out = String::new();
            let mut __subst_rc: i32 = 0;
            loop {
                #(#inner_stmts)*
                #trailing_break
            }
            __shell.set_status(__subst_rc);
            __subst_out.trim_end_matches(['\r', '\n']).to_owned()
        }
    }
}

fn emit_param_target_str_expr(scope: &Scope, name: &str, line: usize) -> TokenStream {
    if let Some(binding) = scope.get(name) {
        let ident = &binding.ident;
        match binding.ty {
            VarType::OwnedString => quote! { #ident.clone() },
            VarType::StrSlice => quote! { String::from(#ident) },
            VarType::OwnedArray => quote! { #ident.first().cloned().unwrap_or_default() },
        }
    } else if is_positional_var(name) {
        emit_positional_string_expr(scope, name)
    } else {
        let src = &scope.source_name;
        quote! { __shell.get_var_or_env_checked(#name, #src, #line) }
    }
}

fn emit_param_replace_runtime_call(
    val_expr: TokenStream,
    pat_ident: TokenStream,
    repl_ident: TokenStream,
    replace_all: bool,
    anchor: bash2rust_ir::ReplaceAnchor,
) -> TokenStream {
    match anchor {
        bash2rust_ir::ReplaceAnchor::None => quote! {
            bash2rust_runtime::param_replace(
                #val_expr,
                #pat_ident,
                #repl_ident,
                #replace_all,
            )
        },
        bash2rust_ir::ReplaceAnchor::Prefix => quote! {
            bash2rust_runtime::param_replace_anchored(
                #val_expr,
                #pat_ident,
                #repl_ident,
                #replace_all,
                "prefix",
            )
        },
        bash2rust_ir::ReplaceAnchor::Suffix => quote! {
            bash2rust_runtime::param_replace_anchored(
                #val_expr,
                #pat_ident,
                #repl_ident,
                #replace_all,
                "suffix",
            )
        },
    }
}

fn emit_param_expansion_expr(
    scope: &Scope,
    name: &str,
    op: &ParamExpansionOp,
    line: usize,
) -> TokenStream {
    match op {
        ParamExpansionOp::Indirect => {
            let source_name = &scope.source_name;
            if is_positional_var(name) {
                let pos_expr = emit_positional_str_expr(scope, name);
                return quote! {
                    __shell.get_var_or_env_checked(#pos_expr, #source_name, #line)
                };
            }
            if let Some(binding) = scope.get(name) {
                let ident = &binding.ident;
                match binding.ty {
                    VarType::OwnedString => quote! {
                        __shell.get_var_or_env_checked(#ident.as_str(), #source_name, #line)
                    },
                    VarType::StrSlice => quote! {
                        __shell.get_var_or_env_checked(#ident, #source_name, #line)
                    },
                    VarType::OwnedArray => quote! {
                        __shell.get_indirect_checked(#name, #source_name, #line)
                    },
                }
            } else {
                quote! { __shell.get_indirect_checked(#name, #source_name, #line) }
            }
        }
        ParamExpansionOp::Length => {
            if let Some(arr_name) = name
                .strip_suffix("[@]")
                .or_else(|| name.strip_suffix("[*]"))
            {
                if let Some(binding) = scope.get(arr_name) {
                    let ident = &binding.ident;
                    return quote! {
                        if __shell.is_assoc_array(#arr_name) {
                            __shell.array_len(#arr_name).to_string()
                        } else {
                            #ident.len().to_string()
                        }
                    };
                }
                return quote! { __shell.array_len(#arr_name).to_string() };
            }
            if let Some(binding) = scope.get(name) {
                let ident = &binding.ident;
                quote! { #ident.chars().count().to_string() }
            } else if is_positional_var(name) {
                let expr = emit_positional_string_expr(scope, name);
                quote! { #expr.chars().count().to_string() }
            } else {
                let src = &scope.source_name;
                quote! { __shell.get_var_or_env_checked(#name, #src, #line).chars().count().to_string() }
            }
        }
        ParamExpansionOp::ArrayElement { index } => {
            let idx_expr = emit_word_string_expr(scope, index);
            let idx_arith = emit_arith_eval_i64(scope, &index.raw);
            if let Some(binding) = scope.get(name) {
                let ident = &binding.ident;
                if binding.ty == VarType::OwnedArray {
                    return quote! {
                        {
                            if __shell.is_assoc_array(#name) {
                                let __key = #idx_expr;
                                __shell.get_assoc_elem(#name, &__key).to_owned()
                            } else {
                                let __idx = (#idx_arith).max(0) as usize;
                                #ident.get(__idx).cloned().unwrap_or_default()
                            }
                        }
                    };
                }
            }
            quote! {
                {
                    if __shell.is_assoc_array(#name) {
                        let __key = #idx_expr;
                        __shell.get_assoc_elem(#name, &__key).to_owned()
                    } else {
                        let __idx = (#idx_arith).max(0) as usize;
                        __shell.get_array_elem(#name, __idx).to_owned()
                    }
                }
            }
        }
        ParamExpansionOp::ArrayElemTrim {
            index,
            pattern,
            is_suffix,
            longest,
        } => {
            let elem_expr = emit_param_expansion_expr(
                scope,
                name,
                &ParamExpansionOp::ArrayElement {
                    index: index.clone(),
                },
                line,
            );
            let pat_expr = emit_word_string_expr(scope, pattern);
            quote! {
                {
                    let __val = #elem_expr;
                    let __pat = #pat_expr;
                    bash2rust_runtime::param_trim(__val.as_str(), __pat.as_str(), #is_suffix, #longest)
                }
            }
        }
        ParamExpansionOp::ArrayElemReplace {
            index,
            pattern,
            replacement,
            replace_all,
            anchor,
        } => {
            let elem_expr = emit_param_expansion_expr(
                scope,
                name,
                &ParamExpansionOp::ArrayElement {
                    index: index.clone(),
                },
                line,
            );
            let pat_expr = emit_word_string_expr(scope, pattern);
            let repl_expr = emit_word_string_expr(scope, replacement);
            let call = emit_param_replace_runtime_call(
                quote! { __val.as_str() },
                quote! { __pat.as_str() },
                quote! { __repl.as_str() },
                *replace_all,
                *anchor,
            );
            quote! {
                {
                    let __val = #elem_expr;
                    let __pat = #pat_expr;
                    let __repl = #repl_expr;
                    #call
                }
            }
        }
        ParamExpansionOp::ArrayElemSubstring {
            index,
            offset,
            length,
        } => {
            let elem_expr = emit_param_expansion_expr(
                scope,
                name,
                &ParamExpansionOp::ArrayElement {
                    index: index.clone(),
                },
                line,
            );
            let off_expr = emit_arith_eval_i64(scope, &offset.raw);
            let len_expr = match length {
                Some(l) => {
                    let le = emit_arith_eval_i64(scope, &l.raw);
                    quote! { Some(#le) }
                }
                None => quote! { None::<i64> },
            };
            quote! {
                {
                    let __val = #elem_expr;
                    let __off = #off_expr;
                    let __len = #len_expr;
                    bash2rust_runtime::param_substr(__val.as_str(), __off, __len)
                }
            }
        }
        ParamExpansionOp::ArrayAll | ParamExpansionOp::ArrayAllIfSet => {
            quote! { __shell.get_array(#name).join(" ") }
        }
        ParamExpansionOp::ArrayKeys => {
            quote! { __shell.get_array_keys(#name).join(" ") }
        }
        ParamExpansionOp::ArrayReplace {
            pattern,
            replacement,
            replace_all,
            anchor,
        } => {
            let pat_expr = emit_word_string_expr(scope, pattern);
            let repl_expr = emit_word_string_expr(scope, replacement);
            let call = emit_param_replace_runtime_call(
                quote! { __s },
                quote! { __pat.as_str() },
                quote! { __repl.as_str() },
                *replace_all,
                *anchor,
            );
            quote! {
                {
                    let __pat = #pat_expr;
                    let __repl = #repl_expr;
                    __shell
                        .get_array(#name)
                        .iter()
                        .map(|__s| #call)
                        .collect::<Vec<_>>()
                        .join(" ")
                }
            }
        }
        ParamExpansionOp::ArraySlice { offset, length } => {
            let off_expr = emit_arith_eval_i64(scope, &offset.raw);
            let len_expr = match length {
                Some(l) => {
                    let le = emit_arith_eval_i64(scope, &l.raw);
                    quote! { Some(#le) }
                }
                None => quote! { None::<i64> },
            };
            quote! {
                {
                    let __off_i = #off_expr;
                    let __len_i = #len_expr;
                    let __arr = __shell.get_array(#name);
                    if __off_i < 0 && (__off_i.unsigned_abs() as usize) > __arr.len() {
                        String::new()
                    } else {
                        let __off = if __off_i < 0 {
                            __arr.len().saturating_sub(__off_i.unsigned_abs() as usize)
                        } else {
                            (__off_i as usize).min(__arr.len())
                        };
                        let __end = match __len_i {
                            Some(l) if l <= 0 => __off,
                            Some(l) => __off.saturating_add(l as usize).min(__arr.len()),
                            None => __arr.len(),
                        };
                        __arr[__off..__end].join(" ")
                    }
                }
            }
        }
        ParamExpansionOp::Trim {
            pattern,
            is_suffix,
            longest,
        } => {
            let val_expr = emit_param_target_str_expr(scope, name, line);
            let pat_expr = emit_word_string_expr(scope, pattern);
            quote! {
                {
                    let __val = #val_expr;
                    let __pat = #pat_expr;
                    bash2rust_runtime::param_trim(__val.as_str(), __pat.as_str(), #is_suffix, #longest)
                }
            }
        }
        ParamExpansionOp::Replace {
            pattern,
            replacement,
            replace_all,
            anchor,
        } => {
            let pat_expr = emit_word_string_expr(scope, pattern);
            let repl_expr = emit_word_string_expr(scope, replacement);
            if name == "*" {
                let call = emit_param_replace_runtime_call(
                    quote! { __a },
                    quote! { __pat.as_str() },
                    quote! { __repl.as_str() },
                    *replace_all,
                    *anchor,
                );
                return quote! {
                    {
                        let __pat = #pat_expr;
                        let __repl = #repl_expr;
                        let __mapped: Vec<String> = args
                            .iter()
                            .map(|__a| #call)
                            .collect();
                        let __refs: Vec<&str> = __mapped.iter().map(String::as_str).collect();
                        __shell.join_positional_args(&__refs)
                    }
                };
            }
            let val_expr = emit_param_target_str_expr(scope, name, line);
            let call = emit_param_replace_runtime_call(
                quote! { __val.as_str() },
                quote! { __pat.as_str() },
                quote! { __repl.as_str() },
                *replace_all,
                *anchor,
            );
            quote! {
                {
                    let __val = #val_expr;
                    let __pat = #pat_expr;
                    let __repl = #repl_expr;
                    #call
                }
            }
        }
        ParamExpansionOp::Substring { offset, length } => {
            let val_expr = emit_param_target_str_expr(scope, name, line);
            let off_expr = emit_arith_eval_i64(scope, &offset.raw);
            let len_expr = match length {
                Some(l) => {
                    let le = emit_arith_eval_i64(scope, &l.raw);
                    quote! { Some(#le) }
                }
                None => quote! { None::<i64> },
            };
            quote! {
                {
                    let __val = #val_expr;
                    let __off = #off_expr;
                    let __len = #len_expr;
                    bash2rust_runtime::param_substr(__val.as_str(), __off, __len)
                }
            }
        }
        ParamExpansionOp::CaseModify { mode, pattern } => {
            let val_expr = emit_param_target_str_expr(scope, name, line);
            let pat_expr = match pattern {
                Some(p) => emit_word_string_expr(scope, p),
                None => quote! { String::new() },
            };
            let mode_str = match mode {
                CaseModifyMode::UpperFirst => "upper_first",
                CaseModifyMode::UpperAll => "upper_all",
                CaseModifyMode::LowerFirst => "lower_first",
                CaseModifyMode::LowerAll => "lower_all",
                CaseModifyMode::ToggleFirst => "toggle_first",
                CaseModifyMode::ToggleAll => "toggle_all",
            };
            quote! {
                {
                    let __val = #val_expr;
                    let __pat = #pat_expr;
                    bash2rust_runtime::param_case_modify(__val.as_str(), __pat.as_str(), #mode_str)
                }
            }
        }
        ParamExpansionOp::UseAlt { alt, colon } => {
            let alt_expr = emit_word_string_expr(scope, alt);
            if let Ok(pos_idx) = name.parse::<usize>() {
                if pos_idx >= 1 {
                    let zero_idx = pos_idx - 1;
                    return if *colon {
                        quote! {
                            match args.get(#zero_idx).copied() {
                                Some(__v) if !__v.is_empty() => #alt_expr,
                                _ => String::new(),
                            }
                        }
                    } else {
                        quote! {
                            if args.get(#zero_idx).is_some() {
                                #alt_expr
                            } else {
                                String::new()
                            }
                        }
                    };
                }
            }
            if let Some(binding) = scope.get(name) {
                let ident = &binding.ident;
                if *colon {
                    quote! { if #ident.is_empty() { String::new() } else { #alt_expr } }
                } else {
                    quote! { #alt_expr }
                }
            } else if *colon {
                quote! {
                    match __shell.get_var(#name).map(str::to_owned).or_else(|| std::env::var(#name).ok()) {
                        Some(__v) if !__v.is_empty() => #alt_expr,
                        _ => String::new(),
                    }
                }
            } else {
                quote! {
                    match __shell.get_var(#name).map(str::to_owned).or_else(|| std::env::var(#name).ok()) {
                        Some(_) => #alt_expr,
                        None => String::new(),
                    }
                }
            }
        }
        ParamExpansionOp::AssignDefault { default, colon } => {
            let def_expr = emit_word_string_expr(scope, default);
            if let Some(binding) = scope.get(name) {
                let ident = &binding.ident;
                let lhs_assign = var_assign_lhs(scope, name, ident);
                if *colon && !binding.readonly {
                    let sync_call = emit_local_var_pre_sync(scope, name, quote! { #ident.clone() });
                    quote! {
                        if #ident.is_empty() {
                            #lhs_assign = #def_expr;
                            #sync_call
                        }
                        #ident.clone()
                    }
                } else {
                    quote! { #ident.clone() }
                }
            } else if *colon {
                quote! {
                    match __shell.get_var(#name).map(str::to_owned).or_else(|| std::env::var(#name).ok()) {
                        Some(__v) if !__v.is_empty() => __v,
                        _ => {
                            let __d = #def_expr;
                            __shell.set_var(#name, __d.clone());
                            __d
                        }
                    }
                }
            } else {
                quote! {
                    match __shell.get_var(#name).map(str::to_owned).or_else(|| std::env::var(#name).ok()) {
                        Some(__v) => __v,
                        None => {
                            let __d = #def_expr;
                            __shell.set_var(#name, __d.clone());
                            __d
                        }
                    }
                }
            }
        }
        ParamExpansionOp::UseDefault { default, colon } => {
            let def_expr = emit_word_string_expr(scope, default);
            if let Ok(pos_idx) = name.parse::<usize>() {
                if pos_idx >= 1 {
                    let zero_idx = pos_idx - 1;
                    return if *colon {
                        quote! {
                            match args.get(#zero_idx).copied() {
                                Some(__v) if !__v.is_empty() => __v.to_owned(),
                                _ => #def_expr,
                            }
                        }
                    } else {
                        quote! {
                            match args.get(#zero_idx).copied() {
                                Some(__v) => __v.to_owned(),
                                None => #def_expr,
                            }
                        }
                    };
                }
            }
            if let Some(binding) = scope.get(name) {
                let ident = &binding.ident;
                let val_expr = match binding.ty {
                    VarType::OwnedString => quote! { #ident.clone() },
                    VarType::OwnedArray => quote! { #ident.first().cloned().unwrap_or_default() },
                    VarType::StrSlice => quote! { String::from(#ident) },
                };
                if *colon {
                    quote! {
                        if #ident.is_empty() { #def_expr } else { #val_expr }
                    }
                } else {
                    val_expr
                }
            } else if *colon {
                quote! {
                    match __shell.get_var(#name).map(str::to_owned).or_else(|| std::env::var(#name).ok()) {
                        Some(__v) if !__v.is_empty() => __v,
                        _ => #def_expr,
                    }
                }
            } else {
                quote! {
                    match __shell.get_var(#name).map(str::to_owned).or_else(|| std::env::var(#name).ok()) {
                        Some(__v) => __v,
                        None => #def_expr,
                    }
                }
            }
        }
    }
}

fn try_emit_pure_arith_atom(scope: &Scope, atom: &str) -> Option<TokenStream> {
    let s = atom.trim();
    if s.is_empty() {
        return None;
    }
    if let Ok(n) = s.parse::<i64>() {
        return Some(quote! { #n });
    }
    if s.starts_with('$') {
        return None;
    }
    if !s.is_empty()
        && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        && !s.chars().next().is_some_and(|c| c.is_ascii_digit())
    {
        if let Some(binding) = scope.get(s) {
            let ident = &binding.ident;
            return match binding.ty {
                VarType::OwnedString | VarType::StrSlice => Some(quote! {
                    #ident.trim().parse::<i64>().unwrap_or_else(|_| __shell.eval_arith_no_expand(&#ident))
                }),
                VarType::OwnedArray => None,
            };
        }
    }
    None
}

fn try_emit_pure_arith_i64(scope: &Scope, expr: &str) -> Option<TokenStream> {
    let mut s = expr.trim();
    while s.starts_with('(') && s.ends_with(')') {
        let inner = &s[1..s.len() - 1];
        let mut depth = 0i32;
        let mut balanced = true;
        for ch in inner.chars() {
            match ch {
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth < 0 {
                        balanced = false;
                        break;
                    }
                }
                _ => {}
            }
        }
        if balanced && depth == 0 {
            s = inner.trim();
        } else {
            break;
        }
    }
    if s.is_empty()
        || s.contains(['=', '[', ']', '?', ':', ',', ';', '&', '|', '^', '~', '!'])
        || s.contains("++")
        || s.contains("--")
        || s.contains("<<")
        || s.contains(">>")
    {
        return None;
    }
    if let Some(atom) = try_emit_pure_arith_atom(scope, s) {
        return Some(atom);
    }

    const OPS: &[&str] = &["==", "!=", "<=", ">=", "<", ">", "+", "-", "*", "/", "%"];
    for &op in OPS {
        let mut matches = s.match_indices(op);
        if let (Some((idx, _)), None) = (matches.next(), matches.next()) {
            let lhs_str = s[..idx].trim();
            let rhs_str = s[idx + op.len()..].trim();
            if lhs_str.is_empty() || rhs_str.is_empty() {
                continue;
            }
            let (Some(lhs), Some(rhs)) = (
                try_emit_pure_arith_atom(scope, lhs_str),
                try_emit_pure_arith_atom(scope, rhs_str),
            ) else {
                continue;
            };
            let tokens = match op {
                "+" => quote! { (#lhs).wrapping_add(#rhs) },
                "-" => quote! { (#lhs).wrapping_sub(#rhs) },
                "*" => quote! { (#lhs).wrapping_mul(#rhs) },
                "/" => quote! { (#lhs).checked_div(#rhs).unwrap_or(0) },
                "%" => quote! { (#lhs).checked_rem(#rhs).unwrap_or(0) },
                "==" => quote! { if (#lhs) == (#rhs) { 1i64 } else { 0i64 } },
                "!=" => quote! { if (#lhs) != (#rhs) { 1i64 } else { 0i64 } },
                "<" => quote! { if (#lhs) < (#rhs) { 1i64 } else { 0i64 } },
                "<=" => quote! { if (#lhs) <= (#rhs) { 1i64 } else { 0i64 } },
                ">" => quote! { if (#lhs) > (#rhs) { 1i64 } else { 0i64 } },
                ">=" => quote! { if (#lhs) >= (#rhs) { 1i64 } else { 0i64 } },
                _ => return None,
            };
            return Some(tokens);
        }
    }
    None
}

fn emit_arith_eval_i64(scope: &Scope, expr: &str) -> TokenStream {
    if let Some(pure) = try_emit_pure_arith_i64(scope, expr) {
        return pure;
    }
    let expanded_word = if expr.contains('$') {
        let w = bash2rust_parser::lower::parse_arith_word(expr);
        if w.parts.iter().any(|p| !matches!(p, WordPart::Literal(_))) {
            Some(emit_word_string_expr(scope, &w))
        } else {
            None
        }
    } else {
        None
    };
    let mut pre_sync = Vec::new();
    let mut post_sync = Vec::new();
    let mut arith_idents = HashSet::new();
    let mut has_dollar = false;
    collect_arith_idents(expr, &mut arith_idents, &mut has_dollar);
    for (bash_name, binding) in &scope.vars {
        if has_dollar || arith_idents.contains(bash_name.as_str()) {
            let ident = &binding.ident;
            let lhs_assign = var_assign_lhs(scope, bash_name, ident);
            match binding.ty {
                VarType::OwnedString => {
                    pre_sync.push(emit_local_var_pre_sync(
                        scope,
                        bash_name,
                        quote! { #ident.clone() },
                    ));
                    if !binding.readonly {
                        post_sync.push(quote! {
                            if let Some(__v) = __shell.get_var(#bash_name) {
                                #lhs_assign = __v.to_owned();
                            }
                        });
                    }
                }
                VarType::StrSlice => {
                    pre_sync.push(emit_local_var_pre_sync(scope, bash_name, quote! { #ident }));
                }
                VarType::OwnedArray => {
                    pre_sync.push(emit_local_array_pre_sync(
                        scope,
                        bash_name,
                        quote! { #ident.clone() },
                    ));
                    if !binding.readonly {
                        post_sync.push(quote! {
                            #lhs_assign = __shell.get_array(#bash_name).to_vec();
                        });
                    }
                }
            }
        }
    }
    let eval_call = if let Some(word_expr) = expanded_word {
        quote! {
            let __arith_expr = #word_expr;
            let __res = __shell.eval_arith(&__arith_expr);
        }
    } else {
        quote! {
            let __res = __shell.eval_arith(#expr);
        }
    };
    quote! {
        {
            #(#pre_sync)*
            #eval_call
            #(#post_sync)*
            __res
        }
    }
}

fn word_needs_splitting(word: &Word) -> bool {
    !word.has_quotes
        && word.parts.iter().any(|p| {
            matches!(
                p,
                WordPart::VarRef(_)
                    | WordPart::CommandSubst(_)
                    | WordPart::ArithExpansion(_)
                    | WordPart::ParamExpansion { .. }
            )
        })
}

fn word_needs_globbing(word: &Word) -> bool {
    !word.has_quotes && word.raw.contains(['*', '?', '['])
}

fn is_quoted_all_args(word: &Word) -> bool {
    word.raw == "\"$@\""
        || (word.has_quotes
            && word.parts.len() == 1
            && matches!(&word.parts[0], WordPart::VarRef(name) if name == "@"))
}

fn word_has_dynamic_parts(word: &Word) -> bool {
    !word.parts.is_empty()
        && word
            .parts
            .iter()
            .any(|p| !matches!(p, WordPart::Literal(_)))
}

fn array_expansion_part(word: &Word) -> Option<(&str, &ParamExpansionOp)> {
    if word.parts.len() == 1 {
        if let WordPart::ParamExpansion { name, op } = &word.parts[0] {
            if matches!(
                op,
                ParamExpansionOp::ArrayAll
                    | ParamExpansionOp::ArrayAllIfSet
                    | ParamExpansionOp::ArrayKeys
                    | ParamExpansionOp::ArrayReplace { .. }
                    | ParamExpansionOp::ArraySlice { .. }
            ) {
                if word.has_quotes && word.raw.contains("[*]") {
                    return None;
                }
                return Some((name.as_str(), op));
            }
        }
    }
    None
}

fn word_needs_expansion(word: &Word) -> bool {
    word_needs_splitting(word)
        || word_needs_globbing(word)
        || is_quoted_all_args(word)
        || array_expansion_part(word).is_some()
}

fn emit_shift_stmt(scope: &Scope, args: &[Word]) -> TokenStream {
    let n_expr = if let Some(first) = args.first() {
        let s = emit_word_string_expr(scope, first);
        quote! { (#s).trim().parse::<usize>().unwrap_or(1) }
    } else {
        quote! { 1usize }
    };
    quote! {
        let __shift_n: usize = #n_expr;
        if __shift_n <= args.len() {
            args.drain(0..__shift_n);
            __shell.set_positional_args(&args);
            __shell.set_status(0);
        } else {
            __shell.set_status(1);
        }
    }
}

fn word_literal_str(word: &Word) -> Option<String> {
    if word.parts.is_empty() {
        return Some(unquote_bash_word(&word.raw));
    }
    if word.parts.len() == 1 {
        if let WordPart::Literal(lit) = &word.parts[0] {
            return Some(lit.clone());
        }
    }
    None
}

fn emit_cmd_prog_and_args_setup(
    scope: &Scope,
    effective_name: &Word,
    effective_args: &[Word],
) -> (TokenStream, TokenStream, TokenStream, TokenStream, bool) {
    if is_quoted_all_args(effective_name) {
        let (args_setup, args_slice) = if effective_args.is_empty() {
            (
                quote! {
                    let __full_args: Vec<String> = args.iter().skip(1).map(|s| (*s).to_owned()).collect();
                    let __full_arg_refs: Vec<&str> = __full_args.iter().map(String::as_str).collect();
                },
                quote! { &__full_arg_refs },
            )
        } else {
            let (extra_setup, extra_slice) = emit_command_args_setup(scope, effective_args);
            (
                quote! {
                    #extra_setup
                    let mut __full_args: Vec<String> = args.iter().skip(1).map(|s| (*s).to_owned()).collect();
                    __full_args.extend(#extra_slice.iter().map(|s| (*s).to_owned()));
                    let __full_arg_refs: Vec<&str> = __full_args.iter().map(String::as_str).collect();
                },
                quote! { &__full_arg_refs },
            )
        };
        return (
            quote! { let __prog = args.first().copied().unwrap_or("").to_owned(); },
            quote! { &__prog },
            args_setup,
            args_slice,
            false,
        );
    }

    if word_needs_splitting(effective_name) || word_needs_globbing(effective_name) {
        let mut all_words = Vec::with_capacity(1 + effective_args.len());
        all_words.push(effective_name.clone());
        all_words.extend_from_slice(effective_args);
        let expand_stmts = emit_expanded_word_vec(scope, &all_words, quote! { __cmd_words });
        return (
            quote! {
                #expand_stmts
                let __prog = __cmd_words.first().map(String::as_str).unwrap_or("");
            },
            quote! { __prog },
            quote! {
                let __arg_refs: Vec<&str> = __cmd_words.iter().skip(1).map(String::as_str).collect();
            },
            quote! { &__arg_refs },
            true,
        );
    }

    let (args_setup, args_slice) = emit_command_args_setup(scope, effective_args);
    if let Some(lit) = word_literal_str(effective_name) {
        (quote! {}, quote! { #lit }, args_setup, args_slice, false)
    } else {
        let prog_string = emit_word_string_expr(scope, effective_name);
        (
            quote! { let __prog = #prog_string; },
            quote! { &__prog },
            args_setup,
            args_slice,
            false,
        )
    }
}

fn emit_command_args_setup(scope: &Scope, effective_args: &[Word]) -> (TokenStream, TokenStream) {
    if effective_args.is_empty() {
        return (quote! {}, quote! { &[] });
    }
    if effective_args.iter().any(word_needs_expansion) {
        let expand_stmts = emit_expanded_word_vec(scope, effective_args, quote! { __args });
        (
            quote! {
                #expand_stmts
                let __arg_refs: Vec<&str> = __args.iter().map(String::as_str).collect();
            },
            quote! { &__arg_refs },
        )
    } else {
        let mut bindings = Vec::new();
        let mut refs = Vec::with_capacity(effective_args.len());
        for (idx, w) in effective_args.iter().enumerate() {
            if let Some(lit) = word_literal_str(w) {
                refs.push(quote! { #lit });
            } else {
                let expr = emit_word_string_expr(scope, w);
                let ident = format_ident!("__arg_{idx}");
                bindings.push(quote! { let #ident = #expr; });
                refs.push(quote! { #ident.as_str() });
            }
        }
        (
            quote! {
                #(#bindings)*
                let __arg_refs = [#(#refs),*];
            },
            quote! { &__arg_refs },
        )
    }
}

fn emit_direct_fn_call(
    scope: &Scope,
    fn_ident: &syn::Ident,
    args_setup: &TokenStream,
    args_slice: &TokenStream,
    redirects: &[Redirect],
) -> TokenStream {
    let shell_arg = if scope.in_function {
        quote! { __shell }
    } else {
        quote! { &mut __shell }
    };
    let post_sync = emit_post_call_sync(scope);
    let call_stmt = if scope.unguarded {
        quote! {
            __shell.errexit_suppress += 1;
            let __fn_res = #fn_ident(#shell_arg, #args_slice);
            __shell.errexit_suppress -= 1;
            __fn_res?;
        }
    } else {
        quote! {
            #fn_ident(#shell_arg, #args_slice)?;
        }
    };
    if redirects.is_empty() {
        quote! {
            #args_setup
            #call_stmt
            #post_sync
        }
    } else {
        let (redir_bindings, redir_specs_in) = emit_redirect_specs_with_bindings(scope, redirects);
        let redir_specs_out = redir_specs_in.clone();
        quote! {
            #args_setup
            #(#redir_bindings)*
            let __saved_fn_stdin = __shell.peek_stdin_state();
            __shell.push_stdin_from_redirects(&[#(#redir_specs_in),*])?;
            __shell.push_stdout_capture();
            __shell.push_stderr_capture();
            #call_stmt
            let __captured = __shell.pop_stdout_capture_raw();
            let __captured_err = __shell.pop_stderr_capture_raw();
            __shell.set_stdin_state(__saved_fn_stdin);
            __shell.apply_captured_stdio_redirects(&__captured, &__captured_err, &[#(#redir_specs_out),*])?;
            #post_sync
        }
    }
}

fn emit_expanded_word_vec(scope: &Scope, words: &[Word], vec_ident: TokenStream) -> TokenStream {
    let mut stmts = vec![quote! { let mut #vec_ident: Vec<String> = Vec::new(); }];
    for w in words {
        if is_quoted_all_args(w) {
            stmts.push(quote! {
                #vec_ident.extend(args.iter().map(|s| (*s).to_owned()));
            });
            continue;
        }
        if let Some((arr_name, op)) = array_expansion_part(w) {
            match op {
                ParamExpansionOp::ArrayAll | ParamExpansionOp::ArrayAllIfSet => {
                    stmts.push(quote! {
                        #vec_ident.extend(__shell.get_array(#arr_name).iter().cloned());
                    });
                }
                ParamExpansionOp::ArrayKeys => {
                    stmts.push(quote! {
                        #vec_ident.extend(__shell.get_array_keys(#arr_name));
                    });
                }
                ParamExpansionOp::ArrayReplace {
                    pattern,
                    replacement,
                    replace_all,
                    anchor,
                } => {
                    let pat_expr = emit_word_string_expr(scope, pattern);
                    let repl_expr = emit_word_string_expr(scope, replacement);
                    let call = emit_param_replace_runtime_call(
                        quote! { __s },
                        quote! { __pat.as_str() },
                        quote! { __repl.as_str() },
                        *replace_all,
                        *anchor,
                    );
                    stmts.push(quote! {
                        {
                            let __pat = #pat_expr;
                            let __repl = #repl_expr;
                            #vec_ident.extend(
                                __shell.get_array(#arr_name).iter().map(|__s| #call),
                            );
                        }
                    });
                }
                ParamExpansionOp::ArraySlice { offset, length } => {
                    let off_expr = emit_arith_eval_i64(scope, &offset.raw);
                    let len_expr = match length {
                        Some(l) => {
                            let le = emit_arith_eval_i64(scope, &l.raw);
                            quote! { Some(#le) }
                        }
                        None => quote! { None::<i64> },
                    };
                    stmts.push(quote! {
                        {
                            let __off_i = #off_expr;
                            let __len_i = #len_expr;
                            let __arr = __shell.get_array(#arr_name);
                            if __off_i >= 0 || (__off_i.unsigned_abs() as usize) <= __arr.len() {
                                let __off = if __off_i < 0 {
                                    __arr.len().saturating_sub(__off_i.unsigned_abs() as usize)
                                } else {
                                    (__off_i as usize).min(__arr.len())
                                };
                                let __end = match __len_i {
                                    Some(l) if l <= 0 => __off,
                                    Some(l) => __off.saturating_add(l as usize).min(__arr.len()),
                                    None => __arr.len(),
                                };
                                #vec_ident.extend(__arr[__off..__end].iter().cloned());
                            }
                        }
                    });
                }
                _ => {}
            }
            continue;
        }
        let s_expr = emit_word_string_expr(scope, w);
        if word_needs_splitting(w) {
            stmts.push(quote! {
                let __val = #s_expr;
                for __part in bash2rust_runtime::split_words(&__val, __shell.ifs.as_deref()) {
                    if __shell.noglob {
                        #vec_ident.push(__part);
                    } else {
                        #vec_ident.extend(bash2rust_runtime::expand_glob(&__part));
                    }
                }
            });
        } else if word_needs_globbing(w) {
            stmts.push(quote! {
                let __pat = #s_expr;
                if __shell.noglob {
                    #vec_ident.push(__pat);
                } else {
                    #vec_ident.extend(bash2rust_runtime::expand_glob(&__pat));
                }
            });
        } else {
            stmts.push(quote! {
                #vec_ident.push(#s_expr);
            });
        }
    }
    quote! { #(#stmts)* }
}

fn emit_assoc_key_expr(scope: &Scope, raw: &str) -> TokenStream {
    let trimmed = raw.trim();
    if let Some(inner) = trimmed
        .strip_prefix('\'')
        .and_then(|s| s.strip_suffix('\''))
    {
        return quote! { String::from(#inner) };
    }
    let unq = trimmed
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .unwrap_or(trimmed);
    if let Some(inner) = unq.strip_prefix("${").and_then(|s| s.strip_suffix('}')) {
        if let Some((var, def)) = inner.split_once(":-") {
            let var_expr = emit_param_target_str_expr(scope, var.trim(), 0);
            return quote! {
                {
                    let __v = #var_expr;
                    if __v.is_empty() { String::from(#def) } else { __v }
                }
            };
        }
        return emit_param_target_str_expr(scope, inner.trim(), 0);
    }
    if let Some(var) = unq.strip_prefix('$') {
        return emit_param_target_str_expr(scope, var.trim(), 0);
    }
    quote! { String::from(#unq) }
}

fn unquote_bash_word(raw: &str) -> String {
    if raw.len() >= 2
        && ((raw.starts_with('"') && raw.ends_with('"'))
            || (raw.starts_with('\'') && raw.ends_with('\'')))
    {
        raw[1..raw.len() - 1].to_owned()
    } else {
        raw.to_owned()
    }
}

fn to_snake_ident_base(raw: &str) -> String {
    let lower = raw.to_ascii_lowercase();
    let mut cleaned: String = lower
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.is_empty() || cleaned.starts_with(|c: char| c.is_ascii_digit()) {
        cleaned.insert(0, '_');
    }
    cleaned
}

fn safe_ident(cleaned: &str) -> syn::Ident {
    if let Ok(ident) = syn::parse_str::<syn::Ident>(cleaned) {
        return ident;
    }

    match cleaned {
        "self" | "super" | "crate" | "Self" | "_" => format_ident!("var_{}", cleaned),
        _ => format_ident!("r#{}", cleaned),
    }
}
