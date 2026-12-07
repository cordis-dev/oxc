use std::ops::Deref;

use oxc_ast::AstKind;
use oxc_diagnostics::OxcDiagnostic;
use oxc_macros::declare_oxc_lint;
use oxc_semantic::AstNodes;
use oxc_span::{GetSpan, Span};
use oxc_syntax::operator::AssignmentOperator;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    AstNode,
    ast_util::is_function_node,
    context::LintContext,
    rule::{DefaultRuleConfig, Rule},
};

/// Variant to control which decision points are counted.
/// In the "classic" variant (the default), switch statements do not
/// add a decision point for the entire switch.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
enum ComplexityVariant {
    #[default]
    Classic,
    Modified,
}

/// The perceived complexity rule. It reports a warning if a function’s
/// complexity (i.e. number of independent paths) exceeds the allowed maximum.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
pub struct ComplexityConfig {
    /// Maximum allowed perceived complexity.
    #[serde(alias = "maximum")]
    max: usize,
    /// Variant to control which decision points are counted.
    variant: ComplexityVariant,
}

impl Default for ComplexityConfig {
    fn default() -> Self {
        Self { max: 0, variant: ComplexityVariant::Classic }
    }
}

/// The perceived complexity rule. It reports a warning if a function’s
/// complexity (i.e. number of independent paths) exceeds the allowed maximum.
#[derive(Debug, Default, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(transparent)]
pub struct Complexity(Box<ComplexityConfig>);

impl Deref for Complexity {
    type Target = ComplexityConfig;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

/// Creates a diagnostic message for excessive complexity.
fn complexity_diagnostic(name: &str, complexity: usize, max: usize, span: Span) -> OxcDiagnostic {
    OxcDiagnostic::warn(format!(
        "{name} has a complexity of {complexity}. Maximum allowed is {max}."
    ))
    .with_help("Consider refactoring your code to reduce its complexity.")
    .with_label(span)
}

declare_oxc_lint!(
    /// ### What it does
    ///
    /// Enforces a maximum perceived complexity allowed in a program.
    ///
    /// ### Why is this bad?
    ///
    /// High perceived complexity makes code harder to understand, maintain, and test.
    ///
    /// ### Examples
    ///
    /// For example, with the default `{ "max": 0 }` option:
    /// ```js
    /// function foo(a) {
    ///     if (a) {            // +1
    ///         while(b) {      // +1
    ///             do {       // +1
    ///                 // ...
    ///             } while(c);
    ///         }
    ///     }
    /// }
    /// // Base complexity is 0; this function has complexity 3.
    /// ```
    ///
    /// ### Options
    ///
    /// #### max
    ///
    /// `{ type: number, default: 0 }`
    ///
    /// Maximum allowed perceived complexity.
    Complexity,
    eslint,
    pedantic,
    config = ComplexityConfig,
    version = "1.37.0",
);

impl Complexity {
    fn check<'a>(&self, node: &AstNode<'a>, ctx: &LintContext<'a>) {
        let nodes = ctx.semantic().nodes();
        let complexity = compute_complexity(node, nodes, self.variant);
        if self.max == 0 || complexity > self.max {
            let name = get_function_name(node);
            ctx.diagnostic(complexity_diagnostic(&name, complexity, self.max, node.span()));
        }
    }
}

impl Rule for Complexity {
    fn run<'a>(&self, node: &AstNode<'a>, ctx: &LintContext<'a>) {
        // Only process function-like nodes. Kept as a top-level `match` so the
        // linter codegen can derive `NODE_TYPES` and skip dispatch on other nodes.
        match node.kind() {
            AstKind::Function(_) if is_function_node(node) => self.check(node, ctx),
            AstKind::ArrowFunctionExpression(_) => self.check(node, ctx),
            _ => {}
        }
    }

    fn from_configuration(value: Value) -> Result<Self, serde_json::Error> {
        // The configuration can be either a number or an object with a "max" property.
        let config = value.get(0);
        if let Some(max) = config.and_then(Value::as_u64).and_then(|max| usize::try_from(max).ok())
        {
            return Ok(Self(Box::new(ComplexityConfig {
                max,
                variant: ComplexityVariant::Classic,
            })));
        }

        serde_json::from_value::<DefaultRuleConfig<Self>>(value).map(DefaultRuleConfig::into_inner)
    }
}

/// Computes the perceived complexity for a given function node.
fn compute_complexity<'a>(
    function_node: &AstNode<'a>,
    nodes: &'a AstNodes<'a>,
    variant: ComplexityVariant,
) -> usize {
    let mut complexity = 0; // initial path
    let function_id = function_node.id();
    // Node ids are assigned in visit (pre-order) order, so the function's descendants are the
    // contiguous run of nodes right after it. The run ends at the first node whose parent comes
    // before the function. Scanning only that run keeps the work proportional to the function's
    // own size, instead of scanning the whole file once per function.
    for node in nodes
        .iter()
        .skip(function_id.index() + 1)
        .take_while(|node| nodes.parent_id(node.id()) >= function_id)
    {
        // Count the node only if the first encountered function ancestor is `function_node`.
        if is_in_function(function_node, node, nodes) {
            // Add complexity for decision points
            if is_decision_point(node, variant) {
                complexity += 1;
            }

            // Check for recursive calls
            if let AstKind::CallExpression(_) = node.kind()
                && is_recursive_call(function_node, node)
            {
                complexity += 1;
            }

            // Special handling for if statements with else branches
            if let AstKind::IfStatement(if_stmt) = node.kind()
                && let Some(alternate) = &if_stmt.alternate
            {
                // Check if this is an "else if" construction
                let is_else_if = matches!(alternate, oxc_ast::ast::Statement::IfStatement(_));

                if !is_else_if {
                    complexity += 1;
                }
            }

            // Special handling for switch statements with default cases
            if let AstKind::SwitchStatement(switch_stmt) = node.kind()
                && switch_stmt.cases.iter().any(|case| case.test.is_none())
            {
                complexity += 1;
            }

            // Special handling for logical expressions
            if let AstKind::LogicalExpression(_) = node.kind()
                && !has_logical_expression_parent(node, nodes)
            {
                let operator_sequences = count_logical_operator_sequences(node);
                complexity += operator_sequences;
            }
        }
    }
    complexity
}

/// Checks if the node has a logical expression as its parent
fn has_logical_expression_parent<'a>(node: &AstNode<'a>, nodes: &'a AstNodes<'a>) -> bool {
    let parent_id = nodes.parent_id(node.id());
    if parent_id == node.id() {
        false
    } else {
        let parent = nodes.get_node(parent_id);
        matches!(parent.kind(), AstKind::LogicalExpression(_))
    }
}

fn count_logical_operator_sequences(node: &AstNode<'_>) -> usize {
    use oxc_syntax::operator::LogicalOperator;

    fn count_sequences(
        expr: &oxc_ast::ast::LogicalExpression,
        current_op: Option<LogicalOperator>,
        count: &mut usize,
    ) {
        if current_op.is_none() || current_op != Some(expr.operator) {
            *count += 1;
        }

        if let oxc_ast::ast::Expression::LogicalExpression(left_expr) = &expr.left {
            count_sequences(left_expr, Some(expr.operator), count);
        }

        if let oxc_ast::ast::Expression::LogicalExpression(right_expr) = &expr.right {
            count_sequences(right_expr, Some(expr.operator), count);
        }
    }

    let mut sequence_count = 0;

    if let AstKind::LogicalExpression(expr) = node.kind() {
        count_sequences(expr, None, &mut sequence_count);
    }

    sequence_count
}

/// Returns true if the given `node` is directly inside the specified function.
/// That is, among its ancestors, the first function node encountered must be `function_node`.
fn is_in_function<'a>(
    function_node: &AstNode<'a>,
    node: &AstNode<'a>,
    nodes: &AstNodes<'a>,
) -> bool {
    for ancestor in nodes.ancestors(node.id()) {
        if is_function_node(ancestor) {
            return ancestor.id() == function_node.id();
        }
    }
    false
}

fn is_decision_point(node: &AstNode, _variant: ComplexityVariant) -> bool {
    match node.kind() {
        AstKind::IfStatement(_)
        | AstKind::ForStatement(_)
        | AstKind::ForInStatement(_)
        | AstKind::ForOfStatement(_)
        | AstKind::WhileStatement(_)
        | AstKind::DoWhileStatement(_)
        | AstKind::ConditionalExpression(_)
        | AstKind::CatchClause(_)
        | AstKind::SwitchStatement(_) => true,
        AstKind::AssignmentExpression(assign_expr) => {
            // If the assignment operator has short-circuiting behavior,
            // count it as a decision point.
            is_logical_assignment_operator(assign_expr.operator)
        }
        _ => false,
    }
}

/// Returns true if the given assignment operator is one of the logical assignment operators.
fn is_logical_assignment_operator(op: AssignmentOperator) -> bool {
    matches!(
        op,
        AssignmentOperator::LogicalAnd
            | AssignmentOperator::LogicalOr
            | AssignmentOperator::LogicalNullish
    )
}

/// Attempts to get a name for a function node. If no name is available,
/// returns a default string.
fn get_function_name(node: &AstNode) -> String {
    match node.kind() {
        AstKind::Function(func) => {
            // Assume that function nodes provide an optional name.
            if let Some(name) = func.name() {
                name.to_string()
            } else {
                "anonymous function".to_string()
            }
        }
        _ => "function".to_string(),
    }
}

/// Returns true if the call expression is a recursive call to the current function.
fn is_recursive_call<'a>(function_node: &AstNode<'a>, call_node: &AstNode<'a>) -> bool {
    if let AstKind::CallExpression(call_expr) = call_node.kind()
        && let oxc_ast::ast::Expression::Identifier(callee_ident) = &call_expr.callee
    {
        let function_name = get_function_name(function_node);
        return function_name != "anonymous function"
            && function_name != "function"
            && function_name == callee_ident.name.as_str();
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use oxc_allocator::Allocator;
    use oxc_parser::Source;
    use oxc_semantic::SemanticBuilder;
    use oxc_span::SourceType;

    #[test]
    fn test_compute_complexity_directly() {
        // Test cases with expected complexity values
        let test_cases = vec![
            ("function basic() { return true; }", 0),
            ("function letAssign() { let r = 0.07; }", 0),
            ("function optChainingOnMemberExpr(obj) { return obj?.prop; }", 0),
            ("function optionalChaininOnCallExpr(func) { return func?.(); }", 0),
            ("function oneIf(a) { if (a) { return true; } return false; }", 1),
            ("function oneIfElse(a) { if (a) { return true; } else { return false; } }", 2),
            (
                "function oneIfElseIf(a, b) { if (a) { return 1; } else if (b) { return 2; } return 0; }",
                2,
            ),
            ("function ternary(val) { return val ? 'yes' : 'no'; }", 1),
            ("function nullishCoalescing(val) { return val ?? 'default'; }", 1),
            ("function nullishAssign(obj) { obj.val ??= 'default'; return obj; }", 1),
            ("function tryCatch() { try { return true; } catch(e) { return false; } }", 1),
            ("function defaultAssignment(b) { const [ c = '' ] = b; }", 0),
            ("function defaultParameterValue(b = '') { }", 0),
            (
                "function switchWithCases(val) { switch(val) { case 1: return 'one'; case 2: return 'two'; } }",
                1,
            ),
            (
                "function switchWithDefault(val) { switch(val) { case 1: return 'one'; case 2: return 'two'; default: return 'other'; } }",
                2,
            ),
            ("function logicalAssignment(obj) { obj.val ||= 'default'; return obj; }", 1),
            ("function sameLogicalAndSequence(a, b, c){ if(a && b && c) {}}", 2), // +1 for if; +1 for all &&
            ("function sameLogicalOrSequence(a, b, c){ if(a || b || c) {}}", 2), // +1 for if; +1 for all ||
            (
                "function twoRepeatingLogicalSequences(a, b, c, d, e){ if(a && b && c || d || e) {}}",
                3,
            ), // +1 for if; +1 for all &&; +1 for all ||
            ("function twoMixedLogicalSequences(a, b, c, d, e){ if(a && b || c && d) {}}", 4), // +1 for if; +1 for &&; +1 for ||; +1 for && (new)
            ("function recursionSample(n) { return n * recursionSample(n - 1); }", 1),
            (
                "function multipleRecursions(n) { return multipleRecursions(n - 1) + multipleRecursions(n - 2); }",
                2,
            ),
            ("function noRecursion(n) { return a(n - 1) + b(n - 2); }", 0),
        ];

        for (js, expected) in &test_cases {
            let complexity = get_test_complexity(js, ComplexityVariant::Classic);
            assert_eq!(complexity, *expected, "Classic variant failed for: {js}");
        }
    }

    #[test]
    fn test_from_configuration() {
        let from_number = Complexity::from_configuration(serde_json::json!([5])).unwrap();
        assert_eq!(from_number.max, 5);
        assert_eq!(from_number.variant, ComplexityVariant::Classic);

        let from_max = Complexity::from_configuration(serde_json::json!([{ "max": 7 }])).unwrap();
        assert_eq!(from_max.max, 7);
        assert_eq!(from_max.variant, ComplexityVariant::Classic);

        let from_maximum =
            Complexity::from_configuration(serde_json::json!([{ "maximum": 9 }])).unwrap();
        assert_eq!(from_maximum.max, 9);
        assert_eq!(from_maximum.variant, ComplexityVariant::Classic);

        let from_variant =
            Complexity::from_configuration(serde_json::json!([{ "variant": "modified" }])).unwrap();
        assert_eq!(from_variant.max, 0);
        assert_eq!(from_variant.variant, ComplexityVariant::Modified);
    }

    // Helper function to prepare AST and call compute_complexity
    fn get_test_complexity(js: &str, variant: ComplexityVariant) -> usize {
        let allocator = Allocator::default();
        let source_type = SourceType::default();

        // Parse the source code
        let ret = Source::from_str(js, source_type, &allocator).parse();
        let program = ret.program;

        // Build semantic model
        let semantic_builder = SemanticBuilder::new().with_build_nodes(true);
        let semantic = semantic_builder.build(&program);
        let nodes = semantic.semantic.nodes();

        // Find the first function node in the program
        let function_node = nodes
            .iter()
            .find(|node| is_function_node(node))
            .expect("No function node found in test code");

        // Call the function we're testing
        compute_complexity(function_node, nodes, variant)
    }
}
