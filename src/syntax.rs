use oxc_allocator::{Allocator, TakeIn};
use oxc_ast::ast::*;
use oxc_ast_visit::{VisitMut, walk_mut};
use oxc_parser::{ParseOptions, Parser, ParserReturn};
use oxc_span::SourceType;

/// Parses a file. `None` if its syntax is broken, because then nothing in the tree can be trusted.
pub fn parse<'a>(allocator: &'a Allocator, source: &'a str, path: &str) -> Option<ParserReturn<'a>> {
    let (source, source_type) = if is_component(path) {
        let is_jsx = ["lang=\"tsx\"", "lang=\"jsx\""]
            .iter()
            .any(|lang| source.contains(lang));
        let script = allocator.alloc_str(&take_blocks(source, "script").0);
        (script, SourceType::ts().with_jsx(is_jsx))
    } else {
        let source_type = SourceType::from_path(path).unwrap_or_default();
        // Many `.js` files contain JSX.
        let is_jsx = source_type.is_jsx() || source_type.is_javascript();
        (source, source_type.with_jsx(is_jsx))
    };
    let options = ParseOptions {
        build_module_record: true,
        preserve_parens: false,
        ..ParseOptions::default()
    };
    let parsed = Parser::new(allocator, source, source_type)
        .with_options(options)
        .parse();
    (!parsed.fatal_error).then_some(parsed)
}

/// Parses a file and removes its types and empty syntax, so that only a change in the running code is a change.
pub fn parse_runtime<'a>(allocator: &'a Allocator, source: &'a str, path: &str) -> Option<Program<'a>> {
    let mut program = parse(allocator, source, path)?.program;
    EraseTypes { allocator }.visit_program(&mut program);
    Some(program)
}

pub fn is_component(path: &str) -> bool {
    path.ends_with(".vue") || path.ends_with(".svelte")
}

/// The template of a Vue or Svelte component, without spaces.
pub fn markup(source: &str) -> String {
    let (_, source) = take_blocks(source, "script");
    let (_, mut source) = take_blocks(&source, "style");
    source.retain(|c| !c.is_whitespace());
    source
}

/// Splits a component in the content of all `<tag>` blocks and everything else.
fn take_blocks(source: &str, tag: &str) -> (String, String) {
    let (mut inside, mut outside, mut rest) = (String::new(), String::new(), source);
    let (open, close) = (format!("<{tag}"), format!("</{tag}"));
    while let Some((before, after)) = rest.split_once(&open) {
        // An attribute can contain `>`, such as `generic="T extends Item<string>"`.
        let mut quote = None;
        let end = after.find(|c| match quote {
            Some(q) => {
                if c == q {
                    quote = None;
                }
                false
            }
            None => {
                if c == '"' || c == '\'' {
                    quote = Some(c);
                }
                c == '>'
            }
        });
        let Some((attributes, body)) = end.map(|i| after.split_at(i)) else {
            break;
        };
        outside += before;
        if attributes.ends_with('/') {
            rest = &body[1..];
            continue;
        }
        let (content, after) = body[1..].split_once(&close).unwrap_or((&body[1..], ""));
        inside += content;
        inside.push('\n');
        rest = after.split_once('>').map_or("", |(_, after)| after);
    }
    (inside, outside + rest)
}

struct EraseTypes<'a> {
    allocator: &'a Allocator,
}

impl<'a> VisitMut<'a> for EraseTypes<'a> {
    fn visit_statements(&mut self, statements: &mut oxc_allocator::Vec<'a, Statement<'a>>) {
        let is_type = |declaration: &Declaration| match declaration {
            Declaration::TSInterfaceDeclaration(_) | Declaration::TSTypeAliasDeclaration(_) => true,
            Declaration::FunctionDeclaration(function) => function.body.is_none(),
            other => other.declare(),
        };
        statements.retain(|statement| match statement {
            Statement::ExportDeclaration(export) => !is_type(&export.declaration),
            Statement::ExportNamedDeclaration(export) => export.export_kind.is_value(),
            Statement::ExportFromDeclaration(export) => export.export_kind.is_value(),
            Statement::ExportAllDeclaration(export) => export.export_kind.is_value(),
            Statement::EmptyStatement(_) => false,
            _ => !statement.as_declaration().is_some_and(is_type),
        });
        walk_mut::walk_statements(self, statements);
    }

    fn visit_expression(&mut self, expression: &mut Expression<'a>) {
        while let Some(inner) = match expression {
            Expression::TSAsExpression(e) => Some(&mut e.expression),
            Expression::TSSatisfiesExpression(e) => Some(&mut e.expression),
            Expression::TSNonNullExpression(e) => Some(&mut e.expression),
            Expression::TSTypeAssertion(e) => Some(&mut e.expression),
            Expression::TSInstantiationExpression(e) => Some(&mut e.expression),
            _ => None,
        } {
            *expression = inner.take_in(&self.allocator);
        }
        walk_mut::walk_expression(self, expression);
    }

    fn visit_call_expression(&mut self, call: &mut CallExpression<'a>) {
        call.type_arguments = None;
        walk_mut::walk_call_expression(self, call);
    }

    fn visit_new_expression(&mut self, new: &mut NewExpression<'a>) {
        new.type_arguments = None;
        walk_mut::walk_new_expression(self, new);
    }

    fn visit_tagged_template_expression(&mut self, tagged: &mut TaggedTemplateExpression<'a>) {
        tagged.type_arguments = None;
        walk_mut::walk_tagged_template_expression(self, tagged);
    }

    fn visit_jsx_children(&mut self, children: &mut oxc_allocator::Vec<'a, JSXChild<'a>>) {
        // Comments and line breaks between elements.
        children.retain(|child| match child {
            JSXChild::ExpressionContainer(container) => {
                !matches!(container.expression, JSXExpression::EmptyExpression(_))
            }
            JSXChild::Text(text) => !(text.value.contains('\n') && text.value.trim().is_empty()),
            _ => true,
        });
        walk_mut::walk_jsx_children(self, children);
    }

    fn visit_jsx_opening_element(&mut self, element: &mut JSXOpeningElement<'a>) {
        element.type_arguments = None;
        walk_mut::walk_jsx_opening_element(self, element);
    }

    fn visit_function(&mut self, function: &mut Function<'a>, flags: oxc_syntax::scope::ScopeFlags) {
        function.type_parameters = None;
        function.return_type = None;
        function.pife = false;
        function.this_param = None;
        walk_mut::walk_function(self, function, flags);
    }

    fn visit_arrow_function_expression(&mut self, function: &mut ArrowFunctionExpression<'a>) {
        function.type_parameters = None;
        function.return_type = None;
        function.pife = false;
        walk_mut::walk_arrow_function_expression(self, function);
    }

    fn visit_formal_parameter(&mut self, parameter: &mut FormalParameter<'a>) {
        parameter.type_annotation = None;
        parameter.optional = false;
        parameter.accessibility = None;
        parameter.readonly = false;
        parameter.r#override = false;
        walk_mut::walk_formal_parameter(self, parameter);
    }

    fn visit_variable_declarator(&mut self, variable: &mut VariableDeclarator<'a>) {
        variable.type_annotation = None;
        variable.definite = false;
        walk_mut::walk_variable_declarator(self, variable);
    }

    fn visit_formal_parameter_rest(&mut self, parameter: &mut FormalParameterRest<'a>) {
        parameter.type_annotation = None;
        walk_mut::walk_formal_parameter_rest(self, parameter);
    }

    fn visit_catch_parameter(&mut self, parameter: &mut CatchParameter<'a>) {
        parameter.type_annotation = None;
        walk_mut::walk_catch_parameter(self, parameter);
    }

    fn visit_class(&mut self, class: &mut Class<'a>) {
        class.type_parameters = None;
        class.implements.clear();
        class.r#abstract = false;
        if let Some(heritage) = &mut class.heritage {
            heritage.type_arguments = None;
        }
        class.body.body.retain(|element| match element {
            ClassElement::MethodDefinition(method) => method.value.body.is_some(),
            ClassElement::PropertyDefinition(property) => !property.declare && !property.r#type.is_abstract(),
            ClassElement::TSIndexSignature(_) => false,
            _ => true,
        });
        walk_mut::walk_class(self, class);
    }

    fn visit_method_definition(&mut self, method: &mut MethodDefinition<'a>) {
        method.accessibility = None;
        method.r#override = false;
        walk_mut::walk_method_definition(self, method);
    }

    fn visit_property_definition(&mut self, property: &mut PropertyDefinition<'a>) {
        property.type_annotation = None;
        property.accessibility = None;
        property.r#override = false;
        property.readonly = false;
        property.optional = false;
        property.definite = false;
        walk_mut::walk_property_definition(self, property);
    }
}
