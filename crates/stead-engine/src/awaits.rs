//! Rewrites every `await`, so that the engine knows which Step the code after it belongs to.
//!
//! `await x` becomes `__steadResume(await __steadSuspend(x))`. `stead.js` defines both functions:
//! the first notes what was running and the second restores it. QuickJS has no hook for that. The
//! awaits that a `for await`, an async generator and an `await using` make on their own can't be
//! wrapped, so those are refused.

use oxc_allocator::{Allocator, TakeIn};
use oxc_ast::ast::{
    Argument, Expression, ForOfStatement, Function, Program, VariableDeclaration,
    VariableDeclarationKind,
};
use oxc_ast::builder::AstBuilder;
use oxc_ast_visit::VisitMut;
use oxc_ast_visit::walk_mut::{
    walk_expression, walk_for_of_statement, walk_function, walk_variable_declaration,
};
use oxc_span::Span;
use oxc_syntax::scope::ScopeFlags;

const SUSPEND: &str = "__steadSuspend";
const RESUME: &str = "__steadResume";

/// An await that can't be wrapped, and what makes it.
pub(crate) struct Refused {
    pub(crate) construct: &'static str,
    pub(crate) offset: u32,
}

/// Wraps every `await` in `program`, and returns the ones it can't wrap.
pub(crate) fn wrap_awaits<'a>(program: &mut Program<'a>, allocator: &'a Allocator) -> Vec<Refused> {
    let mut wrapper = Wrapper {
        builder: AstBuilder::from_program(allocator, program),
        refused: Vec::new(),
    };
    wrapper.visit_program(program);
    wrapper.refused
}

struct Wrapper<'a> {
    builder: AstBuilder<'a>,
    refused: Vec<Refused>,
}

impl<'a> Wrapper<'a> {
    fn call(&self, span: Span, function: &'static str, argument: Expression<'a>) -> Expression<'a> {
        Expression::new_call_expression(
            span,
            Expression::new_identifier(span, function, &self.builder),
            None,
            [Argument::from(argument)],
            false,
            &self.builder,
        )
    }

    fn refuse(&mut self, construct: &'static str, span: Span) {
        self.refused.push(Refused {
            construct,
            offset: span.start,
        });
    }
}

impl<'a> VisitMut<'a> for Wrapper<'a> {
    fn visit_expression(&mut self, expr: &mut Expression<'a>) {
        walk_expression(self, expr);
        if let Expression::AwaitExpression(wait) = expr {
            let span = wait.span;
            let awaited = wait.argument.take_in(&self.builder);
            wait.argument = self.call(span, SUSPEND, awaited);
            let wait = expr.take_in(&self.builder);
            *expr = self.call(span, RESUME, wait);
        }
    }

    fn visit_for_of_statement(&mut self, stmt: &mut ForOfStatement<'a>) {
        if stmt.r#await {
            self.refuse("`for await`", stmt.span);
        }
        walk_for_of_statement(self, stmt);
    }

    fn visit_function(&mut self, func: &mut Function<'a>, flags: ScopeFlags) {
        if func.r#async && func.generator {
            self.refuse("async generators", func.span);
        }
        walk_function(self, func, flags);
    }

    fn visit_variable_declaration(&mut self, declaration: &mut VariableDeclaration<'a>) {
        if declaration.kind == VariableDeclarationKind::AwaitUsing {
            self.refuse("`await using`", declaration.span);
        }
        walk_variable_declaration(self, declaration);
    }
}
