//! Matching the arguments of a call, by position and by name, with the parameters of an
//! overload (DuckDB's `FunctionOverloads` and `ResolveArguments` in `function_binder.cpp`).

use roastedduck_ast::keyword::write_optionally_quoted_bytes;
use roastedduck_common::{ByteString, Error, Result, byte_format};
use roastedduck_function::function_descriptions::SignatureParameter;
use roastedduck_function::{KeywordParameter, Variadic};
use roastedduck_types::identifier::write_quoted_bytes;
use roastedduck_types::{LogicalType, LogicalTypeId};

mod constant_call;

pub(crate) use constant_call::ConstantCall;

use crate::expression::Expression;
use crate::function_binder::{FunctionBinder, FunctionSignature};

/// `name(parameters) -> type` (DuckDB's `SimpleFunction::ToString`).
pub(crate) fn display_signature(
    name: &[u8],
    arguments: &[LogicalType],
    parameters: Option<&[SignatureParameter]>,
    varargs: Option<(&LogicalType, Variadic)>,
    return_type: &LogicalType,
) -> ByteString {
    let parameters = display_parameters(arguments, parameters, varargs, "args", &[], false);
    byte_format!(
        "{}{parameters} -> {return_type}",
        write_optionally_quoted_bytes(name)
    )
}

/// `name(parameters)` of a table function or pragma.
pub(crate) fn display_constant_signature<F: FunctionSignature>(function: &F) -> ByteString {
    let parameters = display_parameters(
        function.arguments(),
        function.parameters().as_deref(),
        function.varargs().map(|ty| (ty, function.variadic())),
        function.varargs_name(),
        function.keyword_only(),
        !function.options().is_empty(),
    );
    byte_format!("{}{parameters}", write_optionally_quoted_bytes(function.name()))
}

/// The parameters of a signature in parentheses (DuckDB's `FunctionSignature::ToString`). A
/// parameter without a name prints as its type.
fn display_parameters(
    arguments: &[LogicalType],
    parameters: Option<&[SignatureParameter]>,
    varargs: Option<(&LogicalType, Variadic)>,
    varargs_name: &str,
    keyword_only: &[KeywordParameter],
    options: bool,
) -> ByteString {
    let mut parts: Vec<ByteString> = Vec::with_capacity(arguments.len() + 2);
    let mut open_positional_only = false;
    for (index, ty) in arguments.iter().enumerate() {
        let parameter = parameters.and_then(|parameters| parameters.get(index));
        let positional_only = parameter.is_none_or(|parameter| parameter.positional_only);
        // The names before a `/` cannot be used in a call. It is left out if none is shown.
        if open_positional_only && !positional_only {
            parts.push("/".into());
            open_positional_only = false;
        }
        let Some((name, parameter)) = parameter.and_then(|parameter| Some((parameter.name?, parameter)))
        else {
            parts.push(ty.to_bytes());
            continue;
        };
        open_positional_only |= positional_only;
        let name = write_optionally_quoted_bytes(name.as_bytes());
        parts.push(match parameter.default {
            Some(default) => byte_format!("{name} {ty} := {default}"),
            None => byte_format!("{name} {ty}"),
        });
    }
    if open_positional_only {
        parts.push("/".into());
    }
    if let Some((ty, _)) = varargs.filter(|(_, variadic)| variadic.accepts_positional()) {
        parts.push(byte_format!("*{varargs_name} {ty}"));
    } else if !keyword_only.is_empty() {
        parts.push("*".into());
    }
    for parameter in keyword_only {
        let name = write_optionally_quoted_bytes(parameter.name.as_bytes());
        let ty = &parameter.ty;
        parts.push(match &parameter.default {
            Some(default) => {
                let default = default.to_varchar_bytes().unwrap_or_default();
                byte_format!("{name} {ty} := {default}")
            }
            None => byte_format!("{name} {ty}"),
        });
    }
    if let Some((ty, _)) = varargs.filter(|(_, variadic)| variadic.accepts_named()) {
        parts.push(byte_format!("**kwargs {ty}"));
    }
    if options {
        parts.push("**\"options\" ANY".into());
    }
    byte_format!("({})", ByteString::join(&parts, b", "))
}

/// The parameter a call passes as `name`.
fn find_parameter(parameters: &[SignatureParameter], name: &ByteString) -> Option<usize> {
    parameters.iter().position(|parameter| {
        !parameter.positional_only
            && parameter
                .name
                .is_some_and(|parameter| parameter.as_bytes().eq_ignore_ascii_case(name.as_bytes()))
    })
}

/// The arguments of one call, in the order they were written.
#[derive(Clone, Copy)]
struct Call<'a> {
    types: &'a [LogicalType],
    /// Parallel to `types`; empty for an argument passed by position.
    names: &'a [ByteString],
    /// The number of leading arguments passed by position.
    positional: usize,
}

impl<'a> Call<'a> {
    /// `None` if a positional argument follows a named one.
    fn new(types: &'a [LogicalType], names: &'a [ByteString]) -> Option<Self> {
        let positional = names.iter().take_while(|name| name.is_empty()).count();
        names[positional..]
            .iter()
            .all(|name| !name.is_empty())
            .then_some(Self {
                types,
                names,
                positional,
            })
    }

    /// How the call prints in error messages (DuckDB's `Function::CallToString`).
    fn display(&self, name: &[u8]) -> ByteString {
        let parts: Vec<ByteString> = self
            .types
            .iter()
            .zip(self.names)
            .map(|(ty, name)| {
                if name.is_empty() {
                    ty.to_bytes()
                } else {
                    byte_format!("{} := {ty}", write_quoted_bytes(name.as_bytes(), b'"'))
                }
            })
            .collect();
        byte_format!("{name}({})", ByteString::join(&parts, b", "))
    }
}

/// Which argument of a call fills each parameter of an overload.
#[derive(Debug, Default)]
pub(crate) struct Placement {
    /// The argument of each fixed parameter; `None` for one that takes its default.
    fixed: Vec<Option<usize>>,
    /// The argument of each keyword-only parameter; `None` for one that takes its default.
    keywords: Vec<Option<usize>>,
    /// The arguments `*args` receives, followed by the ones `**kwargs` receives.
    variadic: Vec<usize>,
    /// How many of `variadic` were passed by name.
    kwargs: usize,
    /// An argument that names a parameter another argument fills already. Overload selection
    /// accepts it, so that the error can name the parameter.
    conflict: Option<usize>,
}

impl Placement {
    /// Matches `call` with `function`; `None` if it leaves a required parameter without an
    /// argument or passes one the overload does not take.
    fn new<F: FunctionSignature>(function: &F, call: Call<'_>) -> Option<Self> {
        let count = function.arguments().len();
        let variadic = function.varargs().map(|_| function.variadic());
        let keyword_only = function.keyword_only();
        let takes_options = !function.options().is_empty();
        if call.types.len() > count && variadic.is_none() && keyword_only.is_empty() && !takes_options {
            return None;
        }
        if call.positional > count && !variadic.is_some_and(Variadic::accepts_positional) {
            return None;
        }
        let mut placement = Self {
            fixed: (0..count)
                .map(|index| (index < call.positional).then_some(index))
                .collect(),
            keywords: vec![None; keyword_only.len()],
            variadic: (count..call.positional).collect(),
            ..Self::default()
        };
        if call.positional < call.types.len() {
            let parameters = function.parameters().unwrap_or_default();
            for (argument, name) in call.names.iter().enumerate().skip(call.positional) {
                let keyword = keyword_only
                    .iter()
                    .position(|parameter| parameter.name.as_bytes().eq_ignore_ascii_case(name.as_bytes()));
                if let Some(keyword) = keyword {
                    placement.keywords[keyword] = Some(argument);
                    continue;
                }
                match find_parameter(&parameters, name) {
                    Some(slot) if placement.fixed[slot].is_some() => {
                        placement.conflict.get_or_insert(argument);
                    }
                    Some(slot) => placement.fixed[slot] = Some(argument),
                    None if variadic.is_some_and(Variadic::accepts_named) => {
                        let repeated = placement.variadic[placement.variadic.len() - placement.kwargs..]
                            .iter()
                            .any(|&other| call.names[other].as_bytes().eq_ignore_ascii_case(name.as_bytes()));
                        if repeated {
                            placement.conflict.get_or_insert(argument);
                        }
                        placement.variadic.push(argument);
                        placement.kwargs += 1;
                    }
                    // An option takes no part in overload selection.
                    None if takes_options => {}
                    None => return None,
                }
            }
        }
        let filled = placement
            .fixed
            .iter()
            .enumerate()
            .all(|(index, argument)| argument.is_some() || function.default(index).is_some())
            && placement
                .keywords
                .iter()
                .zip(keyword_only)
                .all(|(argument, parameter)| argument.is_some() || parameter.default.is_some());
        filled.then_some(placement)
    }

    /// The error of a call that passes one parameter twice.
    fn conflict_error(&self, function: &[u8], call: Call<'_>, children: &[Expression]) -> Option<Error> {
        let argument = self.conflict?;
        let name = write_quoted_bytes(call.names[argument].as_bytes(), b'"');
        let function = write_quoted_bytes(function, b'"');
        let child = &children[argument];
        let repeated = call.names[call.positional..argument].iter().any(|other| {
            other
                .as_bytes()
                .eq_ignore_ascii_case(call.names[argument].as_bytes())
        });
        let error = if repeated {
            byte_format!("Duplicate named argument {name} in function call to {function}")
        } else {
            byte_format!(
                "Named argument '{}' cannot be used for parameter {name} because it has already been provided as a \
                 positional argument in function call to {function}",
                child.to_bytes()
            )
        };
        Some(Error::binder(error).with_location(child.location()))
    }

    /// The arguments in the order of the signature, with the defaults of the parameters the
    /// call leaves out, and the names of the ones `**kwargs` receives, which come last.
    pub(crate) fn arrange<F: FunctionSignature>(
        self,
        function: &F,
        children: Vec<Expression>,
        names: &[ByteString],
    ) -> Result<(Vec<Expression>, Vec<ByteString>)> {
        let kwargs = self.variadic[self.variadic.len() - self.kwargs..]
            .iter()
            .map(|&argument| names[argument].clone())
            .collect();
        let in_order = self
            .fixed
            .iter()
            .copied()
            .chain(self.variadic.iter().copied().map(Some));
        if in_order.eq((0..children.len()).map(Some)) {
            return Ok((children, kwargs));
        }
        let parameters = function.parameters();
        let mut children: Vec<_> = children.into_iter().map(Some).collect();
        let mut arranged = Vec::with_capacity(self.fixed.len() + self.variadic.len());
        for (index, argument) in self.fixed.into_iter().enumerate() {
            arranged.push(match argument {
                Some(argument) => children[argument].take(),
                None => function.default(index).map(|value| {
                    let name = parameters
                        .as_ref()
                        .and_then(|parameters| parameters.get(index)?.name);
                    Expression::constant(value.clone()).with_alias(name.unwrap_or_default())
                }),
            });
        }
        arranged.extend(
            self.variadic
                .into_iter()
                .map(|argument| children[argument].take()),
        );
        let arranged: Option<Vec<Expression>> = arranged.into_iter().collect();
        Ok((
            arranged.ok_or_else(|| Error::internal("an argument of a call was placed twice"))?,
            kwargs,
        ))
    }
}

impl FunctionBinder<'_> {
    /// The cost of a call that passes arguments by name.
    fn named_call_cost<F: FunctionSignature>(&self, function: &F, call: Call<'_>) -> Option<u64> {
        let placement = Placement::new(function, call)?;
        let mut cost = 0u64;
        let mut has_parameter = false;
        let fixed = placement
            .fixed
            .iter()
            .zip(function.arguments())
            .filter_map(|(argument, target)| Some(((*argument)?, target)));
        let keywords = placement
            .keywords
            .iter()
            .zip(function.keyword_only())
            .filter_map(|(argument, parameter)| Some(((*argument)?, &parameter.ty)));
        let variadic = placement
            .variadic
            .iter()
            .filter_map(|&argument| Some((argument, function.varargs()?)));
        for (argument, target) in fixed.chain(variadic).chain(keywords) {
            let ty = &call.types[argument];
            if argument < call.positional && ty.id() == LogicalTypeId::Unknown {
                has_parameter = true;
                continue;
            }
            cost += u64::try_from(self.implicit_cast_cost(ty, target)).ok()?;
        }
        Some(if has_parameter { 0 } else { cost })
    }

    /// Selects the overload of a call and places its arguments (DuckDB's
    /// `BindFunctionFromArguments`). `names` is parallel to `children`, empty for an argument
    /// passed by position. `Ok(Err)` is a soft error.
    pub(crate) fn resolve_call<F: FunctionSignature>(
        &self,
        name: &[u8],
        functions: &[F],
        children: &[Expression],
        names: &mut [ByteString],
    ) -> Result<std::result::Result<(usize, Placement), Error>> {
        let types = Self::argument_types(children);
        let captures_aliases = functions.iter().any(FunctionSignature::captures_argument_aliases);
        let mut failure = None;
        if let Some(call) = Call::new(&types, names) {
            match self.select_call(name, functions, call, children)? {
                Err(error) if captures_aliases => failure = Some(error),
                selected => return Ok(selected),
            }
        }
        if captures_aliases {
            // `struct_pack(a, b)` names the arguments after their expressions.
            for (name, child) in names.iter_mut().zip(children) {
                if name.is_empty() {
                    name.clone_from(&child.alias);
                }
            }
            if let Some(call) = Call::new(&types, names) {
                let selected = self.select_call(name, functions, call, children)?;
                if selected.is_ok() || failure.is_none() {
                    return Ok(selected);
                }
            }
        }
        if let Some(failure) = failure {
            return Ok(Err(failure));
        }
        let first_named = names.iter().position(|name| !name.is_empty()).unwrap_or(0);
        let misplaced = names[first_named..]
            .iter()
            .position(|name| name.is_empty())
            .map(|offset| &children[first_named + offset])
            .ok_or_else(|| Error::internal("a call without a misplaced argument"))?;
        // `ThrowPositionalAfterNamed`; the caller underlines the call.
        Ok(Err(Error::binder(byte_format!(
            "Positional argument '{}' cannot follow named arguments in function call.",
            misplaced.to_bytes()
        ))))
    }

    fn select_call<F: FunctionSignature>(
        &self,
        name: &[u8],
        functions: &[F],
        call: Call<'_>,
        children: &[Expression],
    ) -> Result<std::result::Result<(usize, Placement), Error>> {
        let selected = Self::select_overload(
            name,
            functions,
            call.types,
            || call.display(name),
            |function| {
                if call.positional < call.types.len() {
                    return self.named_call_cost(function, call);
                }
                let surplus = call.positional > function.arguments().len();
                if surplus && function.varargs().is_some() && !function.variadic().accepts_positional() {
                    return None;
                }
                self.function_cost(function, call.types)
            },
        )?;
        let index = match selected {
            Ok(index) => index,
            Err(error) => return Ok(Err(error)),
        };
        let placement = Placement::new(&functions[index], call)
            .ok_or_else(|| Error::internal("a selected overload does not take its call"))?;
        match placement.conflict_error(functions[index].name(), call, children) {
            Some(error) => Err(error),
            None => Ok(Ok((index, placement))),
        }
    }
}
