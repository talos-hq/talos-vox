#![feature(rustc_private, default_field_values)]

extern crate rustc_ast;
extern crate rustc_errors;
extern crate rustc_hir;
extern crate rustc_middle;
extern crate rustc_span;

use rustc_ast::LitKind;
use rustc_errors::DiagDecorator;
use rustc_hir::def::{DefKind, Res};
use rustc_hir::def_id::{DefId, LocalDefId};
use rustc_hir::intravisit::{self, FnKind, Visitor};
use rustc_hir::{Arm, BinOpKind, Body, Expr, ExprKind, FnDecl, Pat, PatExprKind, PatKind};
use rustc_lint::{LateContext, LateLintPass, LintContext};
use rustc_middle::hir::nested_filter;
use rustc_middle::ty::{self, TyCtxt};
use rustc_span::{FileName, RemapPathScopeComponents, Span};

dylint_linting::declare_late_lint! {
    /// ### What it does
    ///
    /// Bans hand-rolled boolean parsing of environment values outside
    /// `src/env.rs`: sets of boolean spellings, and
    /// `"0"`/`"1"` truthiness beside an environment read or emptiness check.
    ///
    /// ### Why is this bad?
    ///
    /// Each copy looks correct alone and the defect lives between them:
    /// a parser that only excludes empty and `0` reads `false` as on.
    ///
    /// ### Example
    ///
    /// ```rust,ignore
    /// std::env::var("X").is_ok_and(|v| !v.is_empty() && v != "0")
    /// ```
    ///
    /// Register the key and use the shared parser instead:
    ///
    /// ```rust,ignore
    /// env_flag(EnvKey::X)
    /// ```
    pub BAN_RAW_ENV_FLAG,
    Deny,
    "parse environment booleans through the shared parser in src/env.rs"
}

const ON_SPELLINGS: &[&str] = &["1", "true", "yes", "on"];
const OFF_SPELLINGS: &[&str] = &["0", "false", "no", "off"];
const POLICY_OWNER: &str = "src/env.rs";

impl<'tcx> LateLintPass<'tcx> for BanRawEnvFlag {
    fn check_fn(
        &mut self,
        cx: &LateContext<'tcx>,
        kind: FnKind<'tcx>,
        _: &'tcx FnDecl<'tcx>,
        body: &'tcx Body<'tcx>,
        span: Span,
        _: LocalDefId,
    ) {
        if matches!(kind, FnKind::Closure) || span.from_expansion() {
            return;
        }
        if is_exempt(&normalize_slashes(&source_filename(cx, span))) {
            return;
        }
        let mut scan = Scan {
            cx,
            compared: Vec::new(),
            sets: Vec::new(),
            reads_env: false,
            checks_empty: false,
        };
        scan.visit_body(body);
        scan.report();
    }
}

struct Scan<'a, 'tcx> {
    cx: &'a LateContext<'tcx>,
    compared: Vec<(&'static str, Span)>,
    sets: Vec<Span>,
    reads_env: bool,
    checks_empty: bool,
}

impl Scan<'_, '_> {
    fn report(&self) {
        for span in &self.sets {
            self.emit(*span);
        }
        let spellings: Vec<&str> = self.compared.iter().map(|(spelling, _)| *spelling).collect();
        if let Some((_, span)) = self.compared.first() {
            if has_synonyms(&spellings) {
                self.emit(*span);
                return;
            }
        }
        if self.reads_env || self.checks_empty {
            if let Some((_, span)) = self
                .compared
                .iter()
                .find(|(spelling, _)| matches!(*spelling, "0" | "1"))
            {
                self.emit(*span);
            }
        }
    }

    fn emit(&self, span: Span) {
        self.cx.opt_span_lint(
            BAN_RAW_ENV_FLAG,
            Some(span),
            DiagDecorator(|diag| {
                diag.primary_message(
                    "hand-rolled environment boolean parsing; register the key in `EnvKey` \
                     and use the shared parser in src/env.rs",
                );
            }),
        );
    }

    fn note_compared(&mut self, operand: &Expr<'_>) {
        if let Some(spelling) = spelling_of(self.cx, operand) {
            self.compared.push((spelling, operand.span));
        }
    }

    fn note_call(&mut self, def_id: DefId, receiver: Option<&Expr<'_>>, arguments: &[Expr<'_>]) {
        let path = self.cx.tcx.def_path_str(def_id);
        if path.ends_with("env::var") || path.ends_with("env::var_os") {
            self.reads_env = true;
        } else if path.ends_with("::is_empty") {
            self.checks_empty = true;
        } else if is_comparison_path(&path) {
            if let Some(receiver) = receiver {
                self.note_compared(receiver);
            }
            for argument in arguments {
                self.note_compared(argument);
            }
        }
    }

    fn note_match(&mut self, span: Span, arms: &[Arm<'_>]) {
        let mut literals = Vec::new();
        for arm in arms {
            collect_pattern_strings(arm.pat, &mut literals);
        }
        let literals: Vec<&str> = literals.iter().map(String::as_str).collect();
        if all_spellings(&literals) && has_synonyms(&literals) {
            self.sets.push(span);
        }
    }

    /// `["1", "true"].contains(&value)`. A list that is only iterated over is
    /// test data, not a parser.
    fn note_contains(&mut self, receiver: &Expr<'_>) {
        if let ExprKind::Array(items) = &receiver.kind {
            let spellings: Vec<&str> = items
                .iter()
                .filter_map(|item| spelling_of(self.cx, item))
                .collect();
            if spellings.len() == items.len() && has_synonyms(&spellings) {
                self.sets.push(receiver.span);
            }
        }
    }
}

fn all_spellings(values: &[&str]) -> bool {
    values
        .iter()
        .all(|value| ON_SPELLINGS.contains(value) || OFF_SPELLINGS.contains(value))
}

/// Two different spellings of the same answer. `"true"` beside `"false"` is a
/// two-value format, not a flag parser.
fn has_synonyms(values: &[&str]) -> bool {
    [ON_SPELLINGS, OFF_SPELLINGS].into_iter().any(|group| {
        group
            .iter()
            .filter(|spelling| values.contains(spelling))
            .count()
            >= 2
    })
}

impl<'tcx> Visitor<'tcx> for Scan<'_, 'tcx> {
    type NestedFilter = nested_filter::OnlyBodies;

    fn maybe_tcx(&mut self) -> TyCtxt<'tcx> {
        self.cx.tcx
    }

    fn visit_expr(&mut self, expr: &'tcx Expr<'tcx>) {
        match &expr.kind {
            ExprKind::Binary(op, left, right)
                if matches!(op.node, BinOpKind::Eq | BinOpKind::Ne) =>
            {
                self.note_compared(left);
                self.note_compared(right);
            }
            ExprKind::MethodCall(segment, receiver, arguments, _) => {
                if segment.ident.name.as_str() == "contains" {
                    self.note_contains(receiver);
                }
                let def_id = self
                    .cx
                    .tcx
                    .typeck(expr.hir_id.owner.def_id)
                    .type_dependent_def_id(expr.hir_id);
                if let Some(def_id) = def_id {
                    self.note_call(def_id, Some(receiver), arguments);
                }
            }
            ExprKind::Call(callee, arguments) => {
                if let ExprKind::Path(qpath) = &callee.kind {
                    if let Res::Def(_, def_id) = self.cx.qpath_res(qpath, callee.hir_id) {
                        self.note_call(def_id, None, arguments);
                    }
                }
            }
            ExprKind::Match(_, arms, _) => self.note_match(expr.span.source_callsite(), arms),
            _ => {}
        }
        intravisit::walk_expr(self, expr);
    }
}

fn is_comparison_path(path: &str) -> bool {
    path.ends_with("::eq_ignore_ascii_case") || path.ends_with("::eq") || path.ends_with("::ne")
}

/// The boolean spelling this operand denotes: a literal, a borrow of one, or a
/// constant resolved by value so an alias cannot hide it.
fn spelling_of(cx: &LateContext<'_>, expr: &Expr<'_>) -> Option<&'static str> {
    let value = match &expr.kind {
        ExprKind::AddrOf(_, _, inner) => return spelling_of(cx, inner),
        ExprKind::Lit(literal) => match literal.node {
            LitKind::Str(value, _) => value.as_str().to_owned(),
            _ => return None,
        },
        ExprKind::Path(qpath) => {
            let Res::Def(DefKind::Const { .. }, def_id) = cx.qpath_res(qpath, expr.hir_id) else {
                return None;
            };
            let declared = cx.tcx.type_of(def_id).skip_binder();
            if !matches!(declared.peel_refs().kind(), ty::Str) {
                return None;
            }
            let value = cx.tcx.const_eval_poly(def_id).ok()?;
            let bytes = value.try_get_slice_bytes_for_diagnostics(cx.tcx)?;
            std::str::from_utf8(bytes).ok()?.to_owned()
        }
        _ => return None,
    };
    ON_SPELLINGS
        .iter()
        .chain(OFF_SPELLINGS)
        .copied()
        .find(|known| *known == value)
}

fn collect_pattern_strings(pat: &Pat<'_>, literals: &mut Vec<String>) {
    match &pat.kind {
        PatKind::Or(alternatives) => {
            for alternative in *alternatives {
                collect_pattern_strings(alternative, literals);
            }
        }
        PatKind::Expr(expression) => {
            if let PatExprKind::Lit { lit, .. } = expression.kind {
                if let LitKind::Str(value, _) = lit.node {
                    literals.push(value.as_str().to_owned());
                }
            }
        }
        _ => {}
    }
}

/// Cargo names root-package files relative to the workspace, so another
/// package's `src/env.rs` is not the owner.
fn is_exempt(filename: &str) -> bool {
    filename == POLICY_OWNER
}

fn source_filename(cx: &LateContext<'_>, span: Span) -> String {
    match cx.sess().source_map().span_to_filename(span) {
        FileName::Real(real_filename) => real_filename
            .local_path()
            .map(|path| path.to_string_lossy().into_owned())
            .unwrap_or_else(|| {
                real_filename
                    .path(RemapPathScopeComponents::DIAGNOSTICS)
                    .to_string_lossy()
                    .into_owned()
            }),
        filename => filename
            .display(RemapPathScopeComponents::DIAGNOSTICS)
            .to_string(),
    }
}

fn normalize_slashes(path: &str) -> String {
    path.replace('\\', "/")
}

#[cfg(test)]
mod tests {
    use super::is_exempt;

    #[test]
    fn only_the_root_package_parser_is_exempt() {
        assert!(is_exempt("src/env.rs"));
        assert!(!is_exempt("crates/voxtype-app/src/env.rs"));
        assert!(!is_exempt("src/environment.rs"));
    }

    #[test]
    fn ui() {
        dylint_testing::ui_test(env!("CARGO_PKG_NAME"), "ui");
    }
}
