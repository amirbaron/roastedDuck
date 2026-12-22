//! Calls of table functions and pragmas: their arguments are folded to constants once the
//! overload is chosen, and placed on its parameters (DuckDB's `PlaceArguments` in
//! `function_binder.cpp`).

use std::collections::BTreeMap;

use roastedduck_common::string_util::{candidates_message, similarity_rating, top_n_strings};
use roastedduck_common::{ByteString, Error, ErrorKind, Result, byte_format};
use roastedduck_function::cast::{CastParameters, ValueCast};
use roastedduck_types::identifier::write_quoted_bytes;
use roastedduck_types::{LogicalType, LogicalTypeId, Value};

use super::{Call, find_parameter};
use crate::expression::Expression;
use crate::function_binder::{FunctionBinder, FunctionSignature, requires_cast, resolve_parameter_type};

/// A call bound to an overload, with the arguments as the function's callbacks receive them.
#[derive(Debug)]
pub(crate) struct ConstantCall {
    /// The index of the overload.
    pub overload: usize,
    /// The values of the parameters that accept a position, then the ones `*args` receives.
    pub parameters: Vec<Value>,
    /// The values of the keyword-only parameters, then the options.
    pub named_parameters: Vec<(ByteString, Value)>,
}

impl FunctionBinder<'_> {
    /// Binds the call of `name` with `children`, of which the ones with a name in `names` were
    /// passed by name and follow the others. `Ok(Err)` is the error if no overload matches.
    pub(crate) fn bind_constant_call<F: FunctionSignature>(
        &self,
        name: &[u8],
        functions: &[F],
        children: &[Expression],
        names: &[ByteString],
    ) -> Result<std::result::Result<ConstantCall, Error>> {
        let types = Self::argument_types(children);
        let call = Call::new(&types, names)
            .ok_or_else(|| Error::internal("a positional argument follows a named one"))?;
        verify_named_arguments_accepted(name, functions, &names[call.positional..])?;
        let selected = Self::select_overload(
            name,
            functions,
            call.types,
            || call.display(name),
            |function| self.named_call_cost(function, call),
        )?;
        let overload = match selected {
            Ok(overload) => overload,
            Err(error) => return Ok(Err(error)),
        };
        let function = &functions[overload];
        let (slots, named) = self.place_named_arguments(function, children, call)?;
        let mut parameters = Vec::with_capacity(slots.len());
        for (index, (child, ty)) in slots.iter().zip(function.arguments()).enumerate() {
            parameters.push(match child {
                Some(child) => self.place_constant(child, ty)?,
                None => function
                    .default(index)
                    .cloned()
                    .ok_or_else(|| Error::internal("a call leaves out a required parameter"))?,
            });
        }
        if let Some(varargs) = function.varargs() {
            for child in children[..call.positional].iter().skip(slots.len()) {
                parameters.push(self.place_constant(child, varargs)?);
            }
        }
        Ok(Ok(ConstantCall {
            overload,
            parameters,
            named_parameters: fill_named_defaults(function, named),
        }))
    }

    /// The argument of each parameter that accepts a position, and the values of the other
    /// named arguments, in the order of the call.
    #[allow(
        clippy::type_complexity,
        reason = "the two groups of arguments PlaceArguments fills"
    )]
    fn place_named_arguments<'e, F: FunctionSignature>(
        &self,
        function: &F,
        children: &'e [Expression],
        call: Call<'_>,
    ) -> Result<(Vec<Option<&'e Expression>>, Vec<(ByteString, Value)>)> {
        let parameters = function.parameters().unwrap_or_default();
        let mut slots: Vec<_> = (0..function.arguments().len())
            .map(|index| children[..call.positional].get(index))
            .collect();
        let mut named = Vec::new();
        for (index, child) in children.iter().enumerate().skip(call.positional) {
            let name = &call.names[index];
            let quoted = write_quoted_bytes(name.as_bytes(), b'"');
            if call.names[call.positional..index]
                .iter()
                .any(|other| other.eq_ignore_ascii_case(name))
            {
                return Err(Error::binder(byte_format!(
                    "Duplicate named argument {quoted} for function {}",
                    function.name()
                )));
            }
            if let Some(slot) = find_parameter(&parameters, name) {
                if slot < call.positional {
                    return Err(Error::binder(byte_format!(
                        "Named argument '{}' cannot be used for parameter '{quoted}' because it has already been \
                         provided as a positional argument in function call to '{}'",
                        child.to_bytes(),
                        function.name()
                    ))
                    .with_location(child.location()));
                }
                slots[slot] = Some(child);
                continue;
            }
            let keyword = function
                .keyword_only()
                .iter()
                .find(|parameter| parameter.name.as_bytes().eq_ignore_ascii_case(name.as_bytes()));
            named.push(match keyword {
                Some(parameter) => (name.clone(), self.place_constant(child, &parameter.ty)?),
                None => self.place_option(function, name, child)?,
            });
        }
        Ok((slots, named))
    }

    /// Folds an argument and casts it to the type of its parameter (DuckDB's
    /// `PlaceArgument`).
    fn place_constant(&self, child: &Expression, ty: &LogicalType) -> Result<Value> {
        if ty.id() == LogicalTypeId::Table {
            // The subquery itself fills the parameter; its slot holds a plain NULL.
            return Ok(Value::default());
        }
        let value = self.context.evaluator.evaluate_scalar(child)?;
        if ty.id() == LogicalTypeId::Pointer || !requires_cast(value.logical_type(), ty) {
            return Ok(value);
        }
        let target = resolve_parameter_type(ty, value.logical_type());
        value
            .cast_with(&self.context.casts, &target, &mut CastParameters::new())
            .map_err(|error| {
                if error.kind() == ErrorKind::Conversion {
                    Error::invalid_input(byte_format!("Failed to cast value: {}", error.raw_message()))
                } else {
                    error
                }
            })
    }

    /// Folds an option and casts it to its type (DuckDB's `PlaceOption`): overload selection
    /// did not check it.
    fn place_option<F: FunctionSignature>(
        &self,
        function: &F,
        name: &ByteString,
        child: &Expression,
    ) -> Result<(ByteString, Value)> {
        let options = function.options();
        let Some((option, ty)) = options
            .iter()
            .find(|(option, _)| option.as_bytes().eq_ignore_ascii_case(name.as_bytes()))
        else {
            // Only the options that resemble the name.
            const SIMILARITY_THRESHOLD: f64 = 0.8;
            let lower = name.as_bytes().to_ascii_lowercase();
            let scores = options
                .iter()
                .map(|(option, _)| (option.clone(), similarity_rating(option, &lower)))
                .filter(|(_, score)| *score >= SIMILARITY_THRESHOLD)
                .collect();
            let similar = top_n_strings(scores, 3, SIMILARITY_THRESHOLD);
            return Err(Error::binder(byte_format!(
                "Invalid named parameter {} for function {}{}",
                write_quoted_bytes(name.as_bytes(), b'"'),
                function.name(),
                candidates_message(&similar, "Did you mean")
            ))
            .with_location(child.location()));
        };
        let value = self.context.evaluator.evaluate_scalar(child)?;
        if !requires_cast(value.logical_type(), ty) {
            return Ok((option.as_str().into(), value));
        }
        let mut parameters = CastParameters::try_cast();
        let converted = value.cast_with(&self.context.casts, ty, &mut parameters)?;
        if let Some(message) = parameters.take_error_message() {
            return Err(Error::invalid_input(byte_format!(
                "Could not cast value {} to named parameter {} of type {ty}: {}",
                value.to_sql_string(),
                write_quoted_bytes(option.as_bytes(), b'"'),
                ByteString::from(message)
            ))
            .with_location(child.location()));
        }
        Ok((option.as_str().into(), converted))
    }
}

/// Refuses a named argument that no overload takes (DuckDB's `VerifyNamedArgumentsAccepted`),
/// which overload selection would only report as "no function matches". The names of options
/// are checked once the overload is chosen.
fn verify_named_arguments_accepted<F: FunctionSignature>(
    function_name: &[u8],
    functions: &[F],
    names: &[ByteString],
) -> Result<()> {
    let accepts = |function: &F, name: &ByteString| {
        !function.options().is_empty()
            || find_parameter(&function.parameters().unwrap_or_default(), name).is_some()
            || function
                .keyword_only()
                .iter()
                .any(|parameter| parameter.name.as_bytes().eq_ignore_ascii_case(name.as_bytes()))
    };
    let Some(name) = names
        .iter()
        .find(|&name| !functions.iter().any(|function| accepts(function, name)))
    else {
        return Ok(());
    };
    // The parameters with a default, in the order of their names.
    let mut candidates = BTreeMap::new();
    for function in functions {
        for (index, parameter) in function.parameters().iter().flatten().enumerate() {
            if let (Some(name), Some(_)) = (parameter.name, function.default(index)) {
                candidates.insert(name, function.arguments()[index].to_bytes());
            }
        }
        for parameter in function
            .keyword_only()
            .iter()
            .filter(|parameter| parameter.default.is_some())
        {
            candidates.insert(parameter.name, parameter.ty.to_bytes());
        }
    }
    let hint = if candidates.is_empty() {
        ByteString::from("Function does not accept any named parameters.")
    } else {
        candidates
            .iter()
            .fold(ByteString::from("Candidates:\n"), |mut list, (name, ty)| {
                list.push_bytes(byte_format!("    {name} {ty}\n"));
                list
            })
    };
    Err(Error::binder(byte_format!(
        "Invalid named parameter {} for function {function_name}\n{hint}",
        write_quoted_bytes(name.as_bytes(), b'"')
    )))
}

/// The keyword-only parameters in the order of the signature, with the defaults of the ones
/// the call leaves out, followed by the options (DuckDB's `FillNamedDefaults`).
fn fill_named_defaults<F: FunctionSignature>(
    function: &F,
    mut named: Vec<(ByteString, Value)>,
) -> Vec<(ByteString, Value)> {
    let mut ordered = Vec::with_capacity(named.len());
    for parameter in function.keyword_only() {
        let passed = named
            .iter()
            .position(|(name, _)| name.as_bytes().eq_ignore_ascii_case(parameter.name.as_bytes()));
        if let Some(index) = passed {
            ordered.push(named.remove(index));
        } else if let Some(default) = &parameter.default {
            ordered.push((parameter.name.into(), default.clone()));
        }
    }
    ordered.append(&mut named);
    ordered
}
