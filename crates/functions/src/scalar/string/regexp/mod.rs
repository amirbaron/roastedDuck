//! `regexp_matches`, `regexp_full_match`, `regexp_replace`, `regexp_extract`,
//! `regexp_extract_all`, `regexp_escape` (DuckDB's `regexp.cpp`,
//! `regexp/regexp_extract_all.cpp`, `regexp_escape.cpp`) and `string_split`,
//! `string_split_regex` (`string_split.cpp`).

mod match_range;
pub(crate) mod util;

pub use util::{is_valid, quote_meta};

use std::any::Any;
use std::sync::Arc;

use regex::bytes::{CaptureLocations, Regex};
use roastedduck_common::{Error, Result};
use roastedduck_function::cast::ValueCast;
use roastedduck_function::{
    BindInput, FunctionData, FunctionState, NullHandling, ScalarFunction, ScalarFunctionSet,
};
use roastedduck_types::{DataChunk, ListEntry, LogicalType, LogicalTypeId, Value, Vector};

use crate::scalar::executor::{ScalarOutput, Str, StrOut, addressable, binary, ternary, unary};
use crate::scalar::list::string_lists::StringLists;
use crate::scalar::structs::build_struct;
use util::{RegexOptions, compile, constant_pattern, group_count, parse_options_value};

type BindResult = Result<Option<Arc<dyn FunctionData>>>;

/// What a `regexp_*` bind decided (DuckDB's `RegexpBaseBindData` and subclasses).
#[derive(Debug)]
struct RegexpBindData {
    options: RegexOptions,
    /// The compiled constant pattern, if the pattern argument is constant.
    constant: Option<Regex>,
    /// Why the constant pattern does not compile, which executing the function reports.
    invalid_constant: Option<Error>,
    /// `regexp_replace`'s `g` option.
    global_replace: bool,
    /// `regexp_extract`'s group (`None` for a NULL group: always the empty string).
    group: Option<usize>,
    /// Group names of the STRUCT variants.
    names: Vec<roastedduck_common::ByteString>,
    /// 2.0.1's `k` option of `regexp_extract`: no match returns the input.
    keep_input: bool,
    /// The bounds of the strings `regexp_full_match` can accept.
    match_range: Option<(Vec<u8>, Vec<u8>)>,
}

impl FunctionData for RegexpBindData {
    fn as_any(&self) -> &dyn Any {
        self
    }

    fn init_error(&self) -> Option<&Error> {
        self.invalid_constant.as_ref()
    }

    fn match_range(&self) -> Option<(&[u8], &[u8])> {
        self.match_range
            .as_ref()
            .map(|(min, max)| (min.as_slice(), max.as_slice()))
    }
}

/// Compiles the constant pattern argument, if there is one. An invalid pattern fails while
/// executing, where TRY can catch it.
fn compile_constant(
    pattern: Option<&str>,
    options: RegexOptions,
    full: bool,
) -> (Option<Regex>, Option<Error>) {
    match pattern.map(|pattern| compile(pattern.as_bytes(), options, full)) {
        Some(Ok(regex)) => (Some(regex), None),
        Some(Err(error)) => (None, Some(error)),
        None => (None, None),
    }
}

fn bind_data(state: &FunctionState) -> Result<&RegexpBindData> {
    state
        .bind_data
        .as_ref()
        .and_then(|data| data.as_any().downcast_ref::<RegexpBindData>())
        .ok_or_else(|| Error::internal("regexp function executed without bind data"))
}

/// The bind data and this thread's copy of the constant pattern, if there is one (DuckDB's
/// `RegexLocalState`). Threads sharing one `Regex` contend for its pool of scratch memory.
fn prepare(state: &mut FunctionState) -> Result<(&RegexpBindData, Option<&Regex>)> {
    if state.local.is_none()
        && let Some(regex) = &bind_data(state)?.constant
    {
        state.local = Some(Box::new(regex.clone()));
    }
    let regex = state
        .local
        .as_ref()
        .and_then(|local| local.downcast_ref::<Regex>());
    Ok((bind_data(state)?, regex))
}

/// A pattern compiled once per distinct value, for non-constant pattern columns.
#[derive(Default)]
struct PatternCache {
    last: Option<(Vec<u8>, Regex)>,
}

impl PatternCache {
    fn get(&mut self, pattern: &[u8], options: RegexOptions, full: bool) -> Result<&Regex> {
        let stale = self.last.as_ref().is_none_or(|(cached, _)| cached != pattern);
        if stale {
            self.last = Some((pattern.to_vec(), compile(pattern, options, full)?));
        }
        self.last
            .as_ref()
            .map(|(_, regex)| regex)
            .ok_or_else(|| Error::internal("pattern cache is empty"))
    }
}

fn varchar() -> LogicalType {
    LogicalType::VARCHAR
}

/// The options argument at `index`, if the call has one: 2.0.1 reads it with
/// `GetConstant`, so a non-constant one is a binder error naming the parameter.
fn options_from(
    input: &BindInput<'_>,
    index: usize,
    function: &roastedduck_common::ByteString,
    global: Option<&mut bool>,
    keep: Option<&mut bool>,
) -> Result<RegexOptions> {
    let mut options = RegexOptions::default();
    if input.argument_types.len() > index {
        let value = crate::constant_argument(input, index, "options", &function_name(function), true)?;
        parse_options_value(&value, &mut options, global, keep)?;
    }
    Ok(options)
}

fn function_name(name: &roastedduck_common::ByteString) -> String {
    String::from_utf8_lossy(name.as_ref()).into_owned()
}

// ---------------------------------------------------------------------------------------
// regexp_matches / regexp_full_match
// ---------------------------------------------------------------------------------------

/// DuckDB's `RegexpMatchesBind` (also used by `string_split_regex`); `full` anchors the
/// constant pattern.
fn bind_matches(full: bool) -> impl Fn(&mut ScalarFunction, &BindInput<'_>) -> BindResult {
    move |function, input| {
        let options = options_from(input, 2, &function.name, None, None)?;
        let pattern = constant_pattern(input.constants.get(1));
        let (constant, invalid_constant) = compile_constant(pattern.as_deref(), options, full);
        let match_range = pattern
            .filter(|_| full && constant.is_some())
            .and_then(|pattern| util::parse(pattern.as_bytes(), options).ok())
            .and_then(|pattern| match_range::match_range(&pattern));
        Ok(Some(Arc::new(RegexpBindData {
            options,
            constant,
            invalid_constant,
            global_replace: false,
            group: None,
            names: Vec::new(),
            keep_input: false,
            match_range,
        })))
    }
}

fn matches_kernel(full: bool) -> impl Fn(&DataChunk, &mut FunctionState, &mut Vector) -> Result<()> {
    move |args, state, result| {
        let (data, constant) = prepare(state)?;
        if let Some(regex) = constant {
            let strings = DataChunk::new(vec![args.column(0).clone()], args.len());
            return unary::<Str, bool>(&strings, result, |input, out| {
                *out = regex.is_match(input);
                Ok(true)
            });
        }
        let mut cache = PatternCache::default();
        let options = data.options;
        binary::<Str, Str, bool>(args, result, |input, pattern, out| {
            *out = cache.get(pattern, options, full)?.is_match(input);
            Ok(true)
        })
    }
}

fn matches_set(name: &str, full: bool) -> ScalarFunctionSet {
    let mut set = ScalarFunctionSet::new(name);
    for arguments in [vec![varchar(), varchar()], vec![varchar(), varchar(), varchar()]] {
        let mut function = ScalarFunction::new(name, arguments, LogicalType::BOOLEAN, matches_kernel(full))
            .with_bind(bind_matches(full));
        function.null_handling = NullHandling::Special;
        set.add(function);
    }
    set
}

// ---------------------------------------------------------------------------------------
// regexp_replace
// ---------------------------------------------------------------------------------------

/// `RE2::Replace` (first match) or `RE2::GlobalReplace` into `out`; `captures` is
/// scratch space from `regex.capture_locations()`.
fn replace(
    input: &[u8],
    regex: &Regex,
    replacement: &[u8],
    global: bool,
    captures: &mut CaptureLocations,
    out: &mut Vec<u8>,
) {
    let groups = group_count(regex);
    let needed = util::max_submatch(replacement);
    if needed > groups {
        out.extend_from_slice(input);
        return;
    }
    if !global {
        let Some(whole) = regex.captures_read(captures, input) else {
            out.extend_from_slice(input);
            return;
        };
        let start = out.len();
        out.extend_from_slice(&input[..whole.start()]);
        if !util::rewrite(out, replacement, input, captures, needed + 1) {
            out.truncate(start);
            out.extend_from_slice(input);
            return;
        }
        out.extend_from_slice(&input[whole.end()..]);
        return;
    }
    let mut position = 0;
    let mut last_end = None;
    let mut count = 0;
    let start = out.len();
    while position <= input.len() {
        let Some(whole) = regex.captures_read_at(captures, input, position) else {
            break;
        };
        if position < whole.start() {
            out.extend_from_slice(&input[position..whole.start()]);
        }
        if Some(whole.start()) == last_end && whole.is_empty() {
            // An empty match right after the previous match: copy one character.
            let length = std::str::from_utf8(&input[position..])
                .ok()
                .and_then(|rest| rest.chars().next())
                .map_or(1, char::len_utf8);
            let end = (position + length).min(input.len());
            out.extend_from_slice(&input[position..end]);
            position += length;
            continue;
        }
        util::rewrite(out, replacement, input, captures, needed + 1);
        position = whole.end();
        last_end = Some(position);
        count += 1;
    }
    if count == 0 {
        out.truncate(start);
        out.extend_from_slice(input);
        return;
    }
    if position < input.len() {
        out.extend_from_slice(&input[position..]);
    }
}

/// RE2's `CheckRewriteString`: whether `rewrite` only uses `\\` and `\N` with `N` at most the
/// pattern's capture group count.
fn check_replacement(rewrite: &[u8], regex: &Regex) -> Result<()> {
    let invalid = |reason: &str| {
        Error::invalid_input(format!("Invalid replacement string for regexp_replace: {reason}"))
    };
    let mut max_token = 0;
    let mut bytes = rewrite.iter();
    while let Some(&byte) = bytes.next() {
        if byte != b'\\' {
            continue;
        }
        match bytes.next() {
            Some(b'\\') => {}
            Some(&digit) if digit.is_ascii_digit() => max_token = max_token.max(usize::from(digit - b'0')),
            None => return Err(invalid(r"Rewrite schema error: '\' not allowed at end.")),
            _ => {
                return Err(invalid(
                    r"Rewrite schema error: '\' must be followed by a digit or '\'.",
                ));
            }
        }
    }
    let groups = group_count(regex);
    if max_token > groups {
        return Err(invalid(&format!(
            "Rewrite schema requests {max_token} matches, but the regexp only has {groups} parenthesized subexpressions."
        )));
    }
    Ok(())
}

fn bind_replace(function: &mut ScalarFunction, input: &BindInput<'_>) -> BindResult {
    let mut global_replace = false;
    let options = options_from(input, 3, &function.name, Some(&mut global_replace), None)?;
    let pattern = constant_pattern(input.constants.get(1));
    let (constant, invalid_constant) = compile_constant(pattern.as_deref(), options, false);
    // A valid pattern without byte escapes and a valid replacement cannot throw
    // (`RegexReplaceBind`).
    if let (Some(pattern), Some(regex), Some(Some(replacement))) =
        (&pattern, &constant, input.constants.get(2))
        && !pattern.contains("\\C")
        && !replacement.is_null()
        && replacement
            .as_bytes()
            .is_some_and(|replacement| check_replacement(replacement, regex).is_ok())
    {
        function.errors = roastedduck_function::FunctionErrors::CannotError;
    }
    Ok(Some(Arc::new(RegexpBindData {
        options,
        constant,
        invalid_constant,
        global_replace,
        group: None,
        names: Vec::new(),
        keep_input: false,
        match_range: None,
    })))
}

fn replace_kernel(args: &DataChunk, state: &mut FunctionState, result: &mut Vector) -> Result<()> {
    let (data, constant) = prepare(state)?;
    let global = data.global_replace;
    if let Some(regex) = constant {
        let inputs = DataChunk::new(vec![args.column(0).clone(), args.column(2).clone()], args.len());
        let mut captures = regex.capture_locations();
        return binary::<Str, Str, StrOut>(&inputs, result, |input, replacement, out| {
            check_replacement(replacement, regex)?;
            replace(input, regex, replacement, global, &mut captures, out);
            util::verify_result(out)?;
            Ok(true)
        });
    }
    let mut cache = PatternCache::default();
    let options = data.options;
    ternary::<Str, Str, Str, StrOut>(args, result, |input, pattern, replacement, out| {
        let regex = cache.get(pattern, options, false)?;
        check_replacement(replacement, regex)?;
        let mut captures = regex.capture_locations();
        replace(input, regex, replacement, global, &mut captures, out);
        util::verify_result(out)?;
        Ok(true)
    })
}

fn replace_set() -> ScalarFunctionSet {
    let mut set = ScalarFunctionSet::new("regexp_replace");
    for arguments in [
        vec![varchar(), varchar(), varchar()],
        vec![varchar(), varchar(), varchar(), varchar()],
    ] {
        let mut function = ScalarFunction::new("regexp_replace", arguments, varchar(), replace_kernel)
            .with_bind(bind_replace);
        function.null_handling = NullHandling::Special;
        set.add(function);
    }
    set.fallible()
}

// ---------------------------------------------------------------------------------------
// regexp_extract
// ---------------------------------------------------------------------------------------

/// The text of `group` in the match `captures` holds, if the group took part in it.
fn captured<'a>(input: &'a [u8], captures: &CaptureLocations, group: usize) -> Option<&'a [u8]> {
    captures.get(group).map(|(start, end)| &input[start..end])
}

/// 2.0.1's `ExtractCaptureGroup`: group `N` of the first match; without one (or for a NULL
/// or missing group) the empty string, or the input with the `k` option. `captures` is
/// scratch space from `regex.capture_locations()`: allocating it for every string would make
/// the threads contend for the reference count of the pattern's group table.
fn extract<'a>(
    input: &'a [u8],
    regex: &Regex,
    group: Option<usize>,
    keep_input: bool,
    captures: &mut CaptureLocations,
) -> &'a [u8] {
    let no_match: &'a [u8] = if keep_input { input } else { &[] };
    let Some(group) = group else {
        return no_match;
    };
    if group > group_count(regex) {
        return no_match;
    }
    if group == 0 {
        return regex.find(input).map_or(no_match, |found| found.as_bytes());
    }
    match regex.captures_read(captures, input) {
        Some(_) => captured(input, captures, group).unwrap_or_default(),
        None => no_match,
    }
}

/// DuckDB's `ParseGroupNameList`: the STRUCT fields of the named-group variants.
fn parse_group_names(
    function_name: impl AsRef<[u8]>,
    argument_type: &LogicalType,
    constant: Option<&Option<Value>>,
    regex: Option<&Regex>,
) -> Result<Vec<roastedduck_common::ByteString>> {
    let function_name = function_name.as_ref();
    if argument_type.id() == LogicalTypeId::Unknown {
        return Err(crate::parameter_not_resolved());
    }
    let Some(Some(value)) = constant else {
        return Err(Error::binder(roastedduck_common::byte_format!(
            "The \"name_list\" argument in function \"{function_name}\" must be a constant expression"
        )));
    };
    let children = (value.logical_type().id() == LogicalTypeId::List && !value.is_null())
        .then(|| value.children())
        .flatten();
    let Some(children) = children else {
        return Err(Error::binder("Group specification must be a non-NULL LIST"));
    };
    if children.is_empty() {
        return Err(Error::binder("Group name list must be non-empty"));
    }
    let mut names: Vec<roastedduck_common::ByteString> = Vec::with_capacity(children.len());
    for child in children {
        if child.is_null() {
            return Err(Error::binder(roastedduck_common::byte_format!(
                "NULL group name in {function_name}"
            )));
        }
        let name = crate::values::as_text_bytes(child)?;
        if name.is_empty() {
            return Err(Error::binder(roastedduck_common::byte_format!(
                "Empty group name in {function_name}"
            )));
        }
        if names.iter().any(|existing| existing.eq_ignore_ascii_case(&name)) {
            return Err(Error::binder(roastedduck_common::byte_format!(
                "Duplicate group name '{name}' in {function_name}"
            )));
        }
        names.push(name);
    }
    if let Some(regex) = regex {
        let groups = group_count(regex);
        if groups < names.len() {
            return Err(Error::binder(format!(
                "Not enough capturing groups ({groups}) for provided names ({})",
                names.len()
            )));
        }
    }
    Ok(names)
}

fn struct_type(names: &[roastedduck_common::ByteString]) -> LogicalType {
    LogicalType::struct_type(names.iter().map(|name| (name.clone(), varchar())).collect())
}

/// `Pattern failed to parse: ...`, the binder error of a constant pattern whose group
/// names are checked while binding.
#[allow(clippy::needless_pass_by_value, reason = "used with map_err")]
fn pattern_failed(error: Error) -> Error {
    Error::binder(format!("Pattern failed to parse: {}", error.raw_message()))
}

/// DuckDB 2.0.1's `RegexExtractBind`: the third argument is a group index, a LIST of
/// group names or (new) the options.
fn bind_extract(function: &mut ScalarFunction, input: &BindInput<'_>) -> BindResult {
    let mut keep_input = false;
    let mut options = options_from(input, 3, &function.name, None, Some(&mut keep_input))?;
    // the options overload (string, regex, options): parsed before the pattern is compiled
    if input
        .argument_types
        .get(2)
        .is_some_and(|ty| ty.id() == LogicalTypeId::Varchar)
    {
        let value = crate::constant_argument(input, 2, "options", &function_name(&function.name), true)?;
        parse_options_value(&value, &mut options, None, Some(&mut keep_input))?;
    }
    let pattern = constant_pattern(input.constants.get(1));
    // With a LIST of group names the pattern is checked while binding
    // (`ParseGroupNameList`): parse errors are binder errors.
    let names_list = input
        .argument_types
        .get(2)
        .is_some_and(|ty| ty.id() == LogicalTypeId::List);
    let (constant, invalid_constant) = compile_constant(pattern.as_deref(), options, false);
    if names_list && let Some(error) = invalid_constant {
        return Err(pattern_failed(error));
    }
    let mut group = Some(0);
    let mut names = Vec::new();
    if input.argument_types.len() >= 3 {
        let parameter = match input.argument_types[2].id() {
            LogicalTypeId::List => "name_list",
            LogicalTypeId::Varchar => "options",
            _ => "group",
        };
        let value = crate::constant_argument(input, 2, parameter, &function_name(&function.name), true)?;
        if value.logical_type().id() == LogicalTypeId::Varchar {
            // the options, parsed above
        } else if value.is_null() {
            group = None;
        } else if value.logical_type().id() == LogicalTypeId::List {
            if constant.is_none() {
                return Err(Error::binder(roastedduck_common::byte_format!(
                    "{} with LIST of group names requires a constant pattern",
                    function.name
                )));
            }
            names = parse_group_names(
                &function.name,
                &input.argument_types[2],
                input.constants.get(2),
                constant.as_ref(),
            )?;
            function.return_type = struct_type(&names);
            function.kernel = Arc::new(extract_struct_kernel);
        } else {
            let index = value
                .default_cast_as(&LogicalType::INTEGER)?
                .as_i32()
                .ok_or_else(|| Error::internal("INTEGER cast did not produce an integer"))?;
            if !(0..=9).contains(&index) {
                return Err(Error::invalid_input("Group index must be between 0 and 9!"));
            }
            group = Some(index as usize);
        }
    }
    // A valid UTF-8 pattern without byte escapes cannot return a partial character
    // (`RegexExtractBind`).
    if constant.is_some() && pattern.as_ref().is_some_and(|pattern| !pattern.contains("\\C")) {
        function.errors = roastedduck_function::FunctionErrors::CannotError;
    }
    Ok(Some(Arc::new(RegexpBindData {
        options,
        constant,
        invalid_constant,
        global_replace: false,
        group,
        names,
        keep_input,
        match_range: None,
    })))
}

fn extract_kernel(args: &DataChunk, state: &mut FunctionState, result: &mut Vector) -> Result<()> {
    let (data, constant) = prepare(state)?;
    let (group, keep_input) = (data.group, data.keep_input);
    if let Some(regex) = constant {
        let strings = DataChunk::new(vec![args.column(0).clone()], args.len());
        let mut captures = regex.capture_locations();
        return unary::<Str, StrOut>(&strings, result, |input, out| {
            out.extend_from_slice(extract(input, regex, group, keep_input, &mut captures));
            util::verify_result(out)?;
            Ok(true)
        });
    }
    let mut cache = PatternCache::default();
    let options = data.options;
    let inputs = DataChunk::new(vec![args.column(0).clone(), args.column(1).clone()], args.len());
    binary::<Str, Str, StrOut>(&inputs, result, |input, pattern, out| {
        // 2.0.1 raises the parse error of a non-constant pattern
        let regex = cache.get(pattern, options, false)?;
        let mut captures = regex.capture_locations();
        out.extend_from_slice(extract(input, regex, group, keep_input, &mut captures));
        util::verify_result(out)?;
        Ok(true)
    })
}

/// Builds a VARCHAR vector of `rows` values.
fn varchar_vector(values: &[Option<Vec<u8>>]) -> Result<Vector> {
    let mut vector = Vector::flat(varchar(), values.len().max(1));
    StrOut::write(&mut vector, values.len(), |row, out| {
        Ok(match &values[row] {
            Some(value) => {
                util::verify_result(value)?;
                out.extend_from_slice(value);
                true
            }
            None => false,
        })
    })?;
    Ok(vector)
}

/// `regexp_extract(string, pattern, [names])`: a STRUCT of the named groups (DuckDB's
/// `RegexExtractStructFunction`).
fn extract_struct_kernel(args: &DataChunk, state: &mut FunctionState, result: &mut Vector) -> Result<()> {
    let (data, constant) = prepare(state)?;
    let regex = constant.ok_or_else(|| {
        Error::internal("REGEXP_EXTRACT struct variant executed without constant pattern state")
    })?;
    let count = args.len();
    let strings = addressable(args.column(0), count);
    let constant = strings.is_constant();
    let rows = if constant { 1 } else { count };
    let unified = strings.unified::<roastedduck_types::StringT>();
    let mut fields: Vec<Vec<Option<Vec<u8>>>> = vec![Vec::with_capacity(rows); data.names.len()];
    let mut nulls = Vec::new();
    let mut captures = regex.capture_locations();
    for row in 0..rows {
        let Some(value) = unified.get(row) else {
            nulls.push(row);
            for field in &mut fields {
                field.push(Some(Vec::new()));
            }
            continue;
        };
        let input = strings.string_value(&value);
        let matched = regex.captures_read(&mut captures, input).is_some();
        for (index, field) in fields.iter_mut().enumerate() {
            let text = matched
                .then(|| captured(input, &captures, index + 1))
                .flatten()
                .unwrap_or_default();
            field.push(Some(text.to_vec()));
        }
    }
    let fields = fields
        .iter()
        .map(|field| varchar_vector(field))
        .collect::<Result<Vec<_>>>()?;
    let mut output = build_struct(result.logical_type().clone(), fields, rows, false)?;
    let validity = output.validity_mut();
    for row in nulls {
        validity.set_invalid(row, rows);
    }
    if constant {
        output.make_constant();
    }
    *result = output;
    Ok(())
}

fn extract_set() -> ScalarFunctionSet {
    let names = LogicalType::list(varchar());
    let mut set = ScalarFunctionSet::new("regexp_extract");
    for arguments in [
        vec![varchar(), varchar()],
        vec![varchar(), varchar(), LogicalType::INTEGER],
        vec![varchar(), varchar(), varchar()],
        vec![varchar(), varchar(), LogicalType::INTEGER, varchar()],
        vec![varchar(), varchar(), names.clone()],
        vec![varchar(), varchar(), names.clone(), varchar()],
    ] {
        let mut function = ScalarFunction::new("regexp_extract", arguments, varchar(), extract_kernel)
            .with_bind(bind_extract);
        function.null_handling = NullHandling::Special;
        set.add(function);
    }
    set
}

// ---------------------------------------------------------------------------------------
// regexp_extract_all
// ---------------------------------------------------------------------------------------

/// Every match of `regex` in `input` from DuckDB's `ExtractAll` loop: after an empty
/// advance, the search resumes one character later. Calls `each` with the captures.
fn for_each_match(
    input: &[u8],
    regex: &Regex,
    mut each: impl FnMut(&CaptureLocations) -> Result<()>,
) -> Result<()> {
    let mut start = 0usize;
    let mut captures = regex.capture_locations();
    loop {
        let Some(whole) = regex.captures_read_at(&mut captures, input, start) else {
            return Ok(());
        };
        // 2.0.1's `ExtractAll`: an empty match advances one UTF-8 character past it
        start = whole.end();
        if whole.start() == whole.end() {
            start += util::advance_one_utf8(input, start);
        }
        each(&captures)?;
        if start > input.len() {
            return Ok(());
        }
    }
}

/// Builds a LIST(VARCHAR) vector from per-row lists (`None` = NULL list, NULL items).
fn varchar_lists(lists: &[Option<Vec<Option<Vec<u8>>>>], constant: bool) -> Result<Vector> {
    let rows = lists.len();
    let mut entries = Vec::with_capacity(rows);
    let mut items = Vec::new();
    let mut nulls = Vec::new();
    for (row, list) in lists.iter().enumerate() {
        if let Some(list) = list {
            entries.push(ListEntry::new(items.len(), list.len()));
            items.extend(list.iter().cloned());
        } else {
            entries.push(ListEntry::new(items.len(), 0));
            nulls.push(row);
        }
    }
    let child = varchar_vector(&items)?;
    let mut output = Vector::flat(LogicalType::list(varchar()), rows.max(1));
    output.values_mut::<ListEntry>()[..rows].copy_from_slice(&entries);
    output.set_list_child(child, items.len());
    let validity = output.validity_mut();
    for row in nulls {
        validity.set_invalid(row, rows);
    }
    if constant {
        output.make_constant();
    }
    Ok(output)
}

fn bind_extract_all(function: &mut ScalarFunction, input: &BindInput<'_>) -> BindResult {
    let options = options_from(input, 3, &function.name, None, None)?;
    let pattern = constant_pattern(input.constants.get(1));
    let (constant, invalid_constant) = compile_constant(pattern.as_deref(), options, false);
    Ok(Some(Arc::new(RegexpBindData {
        options,
        constant,
        invalid_constant,
        global_replace: false,
        group: Some(0),
        names: Vec::new(),
        keep_input: false,
        match_range: None,
    })))
}

/// DuckDB's `RegexpExtractAll::Execute`.
fn extract_all_kernel(args: &DataChunk, state: &mut FunctionState, result: &mut Vector) -> Result<()> {
    let (data, constant_regex) = prepare(state)?;
    let count = args.len();
    let columns: Vec<_> = args
        .columns()
        .iter()
        .map(|column| addressable(column, count))
        .collect();
    let constant = columns.iter().all(|column| column.is_constant());
    let rows = if constant { 1 } else { count };
    let strings = columns[0].unified::<roastedduck_types::StringT>();
    let patterns = columns[1].unified::<roastedduck_types::StringT>();
    let groups = columns.get(2).map(|column| column.unified::<i32>());
    let mut cache = PatternCache::default();
    let mut lists = Vec::with_capacity(rows);
    for row in 0..rows {
        let regex = match constant_regex {
            Some(regex) => Some(regex),
            None => match patterns.get(row) {
                Some(pattern) => Some(
                    cache
                        .get(columns[1].string_value(&pattern), data.options, false)
                        .map_err(|error| {
                            if data.invalid_constant.is_some() {
                                return error;
                            }
                            Error::invalid_input(format!(
                                "Pattern failed to parse, error: '{}'",
                                error.raw_message()
                            ))
                        })?,
                ),
                None => None,
            },
        };
        let group = match &groups {
            Some(groups) => groups.get(row),
            None => Some(0),
        };
        let (Some(regex), Some(string), Some(group)) = (regex, strings.get(row), group) else {
            lists.push(None);
            continue;
        };
        let input = columns[0].string_value(&string);
        let mut items = Vec::new();
        if let Ok(group) = usize::try_from(group) {
            let available = group_count(regex);
            for_each_match(input, regex, |captures| {
                if group > available {
                    return Err(Error::invalid_input(format!(
                        "Pattern has {available} groups. Cannot access group {group}"
                    )));
                }
                items.push(captured(input, captures, group).map(<[u8]>::to_vec));
                Ok(())
            })?;
        }
        lists.push(Some(items));
    }
    *result = varchar_lists(&lists, constant)?;
    Ok(())
}

fn bind_extract_all_struct(function: &mut ScalarFunction, input: &BindInput<'_>) -> BindResult {
    let Some(pattern) = constant_pattern(input.constants.get(1)) else {
        return Err(Error::binder(roastedduck_common::byte_format!(
            "{} with LIST requires a constant pattern",
            function.name
        )));
    };
    let options = options_from(input, 3, &function.name, None, None)?;
    let regex = compile(pattern.as_bytes(), options, false).map_err(pattern_failed)?;
    let names = parse_group_names(
        &function.name,
        &input.argument_types[2],
        input.constants.get(2),
        Some(&regex),
    )?;
    function.return_type = LogicalType::list(struct_type(&names));
    Ok(Some(Arc::new(RegexpBindData {
        options,
        constant: Some(regex),
        invalid_constant: None,
        global_replace: false,
        group: None,
        names,
        keep_input: false,
        match_range: None,
    })))
}

/// DuckDB's `RegexpExtractAllStruct::Execute`: a list of STRUCTs of the named groups.
fn extract_all_struct_kernel(args: &DataChunk, state: &mut FunctionState, result: &mut Vector) -> Result<()> {
    let (data, constant) = prepare(state)?;
    let regex = constant
        .ok_or_else(|| Error::internal("regexp_extract_all struct variant without constant pattern"))?;
    let count = args.len();
    let strings = addressable(args.column(0), count);
    let constant = args.columns().iter().all(Vector::is_constant);
    let rows = if constant { 1 } else { count };
    let unified = strings.unified::<roastedduck_types::StringT>();
    let mut fields: Vec<Vec<Option<Vec<u8>>>> = vec![Vec::new(); data.names.len()];
    let mut entries = Vec::with_capacity(rows);
    let mut nulls = Vec::new();
    let mut size = 0;
    for row in 0..rows {
        let Some(value) = unified.get(row) else {
            entries.push(ListEntry::new(size, 0));
            nulls.push(row);
            continue;
        };
        let input = strings.string_value(&value);
        let start = size;
        for_each_match(input, regex, |captures| {
            for (index, field) in fields.iter_mut().enumerate() {
                field.push(captured(input, captures, index + 1).map(<[u8]>::to_vec));
            }
            size += 1;
            Ok(())
        })?;
        entries.push(ListEntry::new(start, size - start));
    }
    let child_type = crate::scalar::nested::list_child_type(result.logical_type())?;
    let field_vectors = fields
        .iter()
        .map(|field| varchar_vector(field))
        .collect::<Result<Vec<_>>>()?;
    let child = build_struct(child_type, field_vectors, size, false)?;
    let mut output = Vector::flat(result.logical_type().clone(), rows.max(1));
    output.values_mut::<ListEntry>()[..rows].copy_from_slice(&entries);
    output.set_list_child(child, size);
    let validity = output.validity_mut();
    for row in nulls {
        validity.set_invalid(row, rows);
    }
    if constant {
        output.make_constant();
    }
    *result = output;
    Ok(())
}

fn extract_all_set() -> ScalarFunctionSet {
    let list = LogicalType::list(varchar());
    let mut set = ScalarFunctionSet::new("regexp_extract_all");
    for arguments in [
        vec![varchar(), varchar()],
        vec![varchar(), varchar(), LogicalType::INTEGER],
        vec![varchar(), varchar(), LogicalType::INTEGER, varchar()],
    ] {
        let mut function =
            ScalarFunction::new("regexp_extract_all", arguments, list.clone(), extract_all_kernel)
                .with_bind(bind_extract_all);
        function.null_handling = NullHandling::Special;
        set.add(function);
    }
    for arguments in [
        vec![varchar(), varchar(), list.clone()],
        vec![varchar(), varchar(), list.clone(), varchar()],
    ] {
        let mut function = ScalarFunction::new(
            "regexp_extract_all",
            arguments,
            list.clone(),
            extract_all_struct_kernel,
        )
        .with_bind(bind_extract_all_struct);
        function.null_handling = NullHandling::Special;
        set.add(function);
    }
    set
}

// ---------------------------------------------------------------------------------------
// regexp_escape, string_split, string_split_regex
// ---------------------------------------------------------------------------------------

fn escape_set() -> ScalarFunctionSet {
    let mut set = ScalarFunctionSet::new("regexp_escape");
    set.add(ScalarFunction::new(
        "regexp_escape",
        vec![varchar()],
        varchar(),
        |args, _, result| {
            unary::<Str, StrOut>(args, result, |input, out| {
                util::quote_meta(input, out);
                Ok(true)
            })
        },
    ));
    set
}

/// DuckDB 2.0.1's `StringSplitter::Split`; `find(start)` returns the offset (in the whole
/// input, so that a regex's anchors see the original context) and size of the next
/// delimiter at or after `start`, and `emit` takes each part. An empty string split by an
/// empty delimiter has no parts.
fn split(
    input: &[u8],
    delimiter: &[u8],
    mut find: impl FnMut(usize) -> Option<(usize, usize)>,
    mut emit: impl FnMut(&[u8]) -> Result<()>,
) -> Result<()> {
    if input.is_empty() && delimiter.is_empty() {
        return Ok(());
    }
    let mut start = 0;
    while start < input.len() {
        let Some((mut position, size)) = find(start) else {
            break;
        };
        if size == 0 && position == start {
            // a zero-length match at the start: move to the next character
            position += 1;
            while position < input.len() && input[position] & 0xc0 == 0x80 {
                position += 1;
            }
            if position == input.len() {
                break;
            }
        }
        emit(&input[start..position])?;
        start = position + size;
    }
    emit(&input[start..])
}

/// Runs a splitter over (string, delimiter) rows (DuckDB's `StringSplitExecutor`), which adds
/// the parts of a string: a NULL string gives NULL, a NULL delimiter the whole string.
fn split_executor(
    args: &DataChunk,
    result: &mut Vector,
    mut split_row: impl FnMut(&[u8], &[u8], &mut StringLists) -> Result<()>,
) -> Result<()> {
    let count = args.len();
    let strings = addressable(args.column(0), count);
    let delimiters = addressable(args.column(1), count);
    let constant = args.columns().iter().all(Vector::is_constant);
    let rows = if constant { 1 } else { count };
    let string_values = strings.unified::<roastedduck_types::StringT>();
    let delimiter_values = delimiters.unified::<roastedduck_types::StringT>();
    let mut lists = StringLists::default();
    for row in 0..rows {
        let Some(string) = string_values.get(row) else {
            lists.push_null_list();
            continue;
        };
        let input = strings.string_value(&string);
        match delimiter_values.get(row) {
            Some(delimiter) => split_row(input, delimiters.string_value(&delimiter), &mut lists)?,
            None => lists.push(input),
        }
        lists.finish_list();
    }
    *result = lists.into_vector(constant);
    Ok(())
}

fn split_set() -> ScalarFunctionSet {
    let mut function = ScalarFunction::new(
        "string_split",
        vec![varchar(), varchar()],
        LogicalType::list(varchar()),
        |args, _, result| {
            split_executor(args, result, |input, delimiter, parts| {
                let find = |start| {
                    if delimiter.is_empty() {
                        return Some((start, 0));
                    }
                    crate::scalar::string::contains::find(&input[start..], delimiter)
                        .map(|position| (start + position, delimiter.len()))
                };
                split(input, delimiter, find, |part| {
                    parts.push(part);
                    Ok(())
                })
            })
        },
    );
    function.null_handling = NullHandling::Special;
    let mut set = ScalarFunctionSet::new("string_split");
    set.add(function);
    set
}

fn regex_split(input: &[u8], delimiter: &[u8], regex: &Regex, parts: &mut StringLists) -> Result<()> {
    let find = |start| {
        regex
            .find_at(input, start)
            .map(|found| (found.start(), found.len()))
    };
    split(input, delimiter, find, |part| {
        // `\C` can split a multi-byte character
        util::verify_result(part)?;
        parts.push(part);
        Ok(())
    })
}

fn split_regex_set() -> ScalarFunctionSet {
    let mut set = ScalarFunctionSet::new("string_split_regex");
    for arguments in [vec![varchar(), varchar()], vec![varchar(), varchar(), varchar()]] {
        let mut function = ScalarFunction::new(
            "string_split_regex",
            arguments,
            LogicalType::list(varchar()),
            |args, state, result| {
                let (data, constant) = prepare(state)?;
                if let Some(regex) = constant {
                    return split_executor(args, result, |input, delimiter, parts| {
                        regex_split(input, delimiter, regex, parts)
                    });
                }
                // 2.0.1 compiles a non-constant delimiter with the call's options.
                let mut cache = PatternCache::default();
                let options = data.options;
                split_executor(args, result, |input, delimiter, parts| {
                    regex_split(input, delimiter, cache.get(delimiter, options, false)?, parts)
                })
            },
        )
        .with_bind(bind_matches(false));
        function.null_handling = NullHandling::Special;
        set.add(function);
    }
    set
}

/// Every regular expression function set with its aliases.
pub fn regexp_functions() -> Vec<(ScalarFunctionSet, &'static [&'static str])> {
    vec![
        (matches_set("regexp_full_match", true).fallible(), &[]),
        (matches_set("regexp_matches", false).fallible(), &[]),
        (replace_set(), &[]),
        (extract_set().fallible(), &[]),
        (extract_all_set().fallible(), &[]),
        (escape_set(), &[]),
        (split_set(), &["str_split", "string_to_array", "split"]),
        (
            split_regex_set().fallible(),
            &["str_split_regex", "regexp_split_to_array"],
        ),
    ]
}
