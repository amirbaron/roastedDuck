//! The functions on stacks of `CloudFormation`.

use std::collections::BTreeSet;
use std::sync::LazyLock;

use roastedduck_aws::api::Access;
use roastedduck_aws::api::cloudformation::{CloudFormation, NewStack, Stack, Template, TemplateSummary};
use roastedduck_common::{Error, Result};
use roastedduck_function::{
    FunctionState, ScalarFunction, ScalarFunctionSet, TableFunction, TableFunctionSet,
};
use roastedduck_types::{DataChunk, LogicalType, Value, Vector};

use super::arguments::{Named, entries, map, map_type, null_text, one_region, optional, regions, set};
use super::client::{self, call_error};
use super::identity::{self, DEFAULT_REGIONS};
use crate::action_function::{Action, Rows, action_function};

const VARCHAR: LogicalType = LogicalType::VARCHAR;
const BOOLEAN: LogicalType = LogicalType::BOOLEAN;

/// Signs in with the only secret there is: these functions have no parameter to name one.
fn access() -> Result<Access> {
    let context = client::context()?;
    let credentials = identity::credentials(&identity::find(&context, "")?, "CloudFormation")?;
    client::access(&context, credentials)
}

fn failed(action: &'static str) -> impl FnOnce(roastedduck_aws::api::CallError) -> Error {
    move |error| {
        call_error(error, |error| {
            format!(
                "CloudFormation {action} failed: {} - {}",
                error.name, error.message
            )
        })
    }
}

/// Marks what this process created.
fn session() -> Result<&'static str> {
    static SESSION: LazyLock<Result<String>> = LazyLock::new(super::random_digits);
    SESSION.as_deref().map_err(Clone::clone)
}

pub(super) fn session_id_function() -> ScalarFunctionSet {
    fn session_id(_: &DataChunk, _: &mut FunctionState, output: &mut Vector) -> Result<()> {
        *output = Vector::constant(&Value::varchar(session()?))?;
        Ok(())
    }
    let mut set = ScalarFunctionSet::new("duckdb_aws_session_id");
    set.add(ScalarFunction::new(
        "duckdb_aws_session_id",
        Vec::new(),
        VARCHAR,
        session_id,
    ));
    set
}

/// The service takes 128 characters for a stack's ARN. This is what the parts around the name
/// leave of them in the region with the longest name.
const LONGEST_NAME: usize = 34;
/// What random digits and a dash leave of that.
const LONGEST_PREFIX: usize = LONGEST_NAME - 13;

struct NewStackArguments {
    template: String,
    name: String,
    region: String,
    parameters: Vec<(String, String)>,
    tags: Vec<(String, String)>,
    dry_run: bool,
}

impl NewStackArguments {
    fn template(&self) -> Template<'_> {
        if self.is_url() {
            Template::Url(&self.template)
        } else {
            Template::Body(&self.template)
        }
    }

    fn is_url(&self) -> bool {
        self.template.starts_with("http://") || self.template.starts_with("https://")
    }

    fn create(&self) -> Result<Rows> {
        if self.region.is_empty() {
            return Err(Error::invalid_input(
                "cloudformation_create_stack: region is required - set the region:= named parameter",
            ));
        }
        let service = CloudFormation::new(&access()?, &self.region);
        let summary = service
            .template_summary(self.template())
            .map_err(failed("GetTemplateSummary"))?;
        let own_name = name_in_metadata(&summary.metadata);
        let name = self.stack_name(&own_name)?;
        let mut parameters = self.check_parameters(&summary)?;
        let tags = self.all_tags(&own_name)?;
        let handle = if self.dry_run {
            Value::null(map_type())
        } else {
            let id = service
                .create_stack(&NewStack {
                    name: &name,
                    template: self.template(),
                    parameters: &self.parameters,
                    capabilities: &summary.capabilities,
                    tags: &tags,
                })
                .map_err(failed("CreateStack"))?;
            map([("stack_name", &name), ("stack_id", &id), ("region", &self.region)])
        };
        parameters.splice(0..0, self.parameters.iter().cloned());
        let capabilities = summary.capabilities.iter().map(Value::varchar).collect();
        Ok(vec![vec![
            handle,
            Value::varchar(name),
            Value::varchar(&self.region),
            map(parameters),
            map(tags),
            Value::list(VARCHAR, capabilities),
            optional(&summary.description),
        ]])
    }

    /// The given name, or one that begins like the template's name.
    fn stack_name(&self, own_name: &str) -> Result<String> {
        if !self.name.is_empty() {
            if self.name.len() > LONGEST_NAME {
                return Err(Error::invalid_input(format!(
                    "cloudformation_create_stack: explicit name '{}' is {} chars; max {LONGEST_NAME} (resulting CFN stack ARN length is bounded to 128 chars)",
                    self.name,
                    self.name.len()
                )));
            }
            return Ok(self.name.clone());
        }
        let mut prefix = if !own_name.is_empty() {
            as_name(own_name)
        } else if self.is_url() {
            as_name(file_stem(&self.template))
        } else {
            String::new()
        };
        if prefix.is_empty() {
            prefix.push_str("duckdb-aws");
        }
        prefix.truncate(LONGEST_PREFIX);
        Ok(format!("{prefix}-{}", super::random_digits()?))
    }

    /// Checks the given parameters against the template, and returns the defaults of the others
    /// that are no secrets.
    fn check_parameters(&self, summary: &TemplateSummary) -> Result<Vec<(String, String)>> {
        let is_given = |key: &str| self.parameters.iter().any(|(given, _)| given == key);
        for (given, _) in &self.parameters {
            if !summary.parameters.iter().any(|declared| declared.key == *given) {
                return Err(Error::invalid_input(format!(
                    "cloudformation_create_stack: template_parameters['{given}'] is not a parameter declared by the template"
                )));
            }
        }
        let missing: BTreeSet<_> = summary
            .parameters
            .iter()
            .filter(|declared| declared.default.is_none() && !is_given(&declared.key))
            .map(|declared| declared.key.as_str())
            .collect();
        if !missing.is_empty() {
            let missing: Vec<_> = missing.into_iter().collect();
            return Err(Error::invalid_input(format!(
                "cloudformation_create_stack: the template requires parameter(s) {}, which have no default and were not supplied in template_parameters",
                missing.join(", ")
            )));
        }
        let defaults = summary
            .parameters
            .iter()
            .filter(|declared| !declared.no_echo && !is_given(&declared.key));
        Ok(defaults
            .filter_map(|declared| Some((declared.key.clone(), declared.default.clone()?)))
            .collect())
    }

    /// Where the stack comes from, and the given tags.
    fn all_tags(&self, own_name: &str) -> Result<Vec<(String, String)>> {
        let version = crate::Database::library_version();
        let mut tags = Vec::new();
        set(&mut tags, "created-by", "duckdb-aws");
        set(&mut tags, "created-by-version", version);
        set(&mut tags, "duckdb-version", version);
        set(&mut tags, "duckdb-session-id", session()?);
        if !own_name.is_empty() {
            set(&mut tags, "stack-name", own_name);
        }
        for (key, value) in &self.tags {
            set(&mut tags, key, value);
        }
        Ok(tags)
    }
}

/// `StackName` in the metadata of a template.
fn name_in_metadata(metadata: &str) -> String {
    let metadata: serde_json::Value = serde_json::from_str(metadata).unwrap_or_default();
    metadata["StackName"].as_str().unwrap_or_default().to_owned()
}

/// The text with a dash for everything that a stack's name cannot have.
fn as_name(text: &str) -> String {
    let as_name = |byte: u8| {
        if byte.is_ascii_alphanumeric() {
            char::from(byte)
        } else {
            '-'
        }
    };
    text.bytes().map(as_name).collect()
}

/// The last part of a URL's path without its extension.
fn file_stem(url: &str) -> &str {
    let file = url.rsplit('/').next().unwrap_or_default();
    let file = file.split('?').next().unwrap_or_default();
    match file.rfind('.') {
        Some(dot) if dot > 0 => &file[..dot],
        _ => file,
    }
}

fn create_stack() -> TableFunction {
    let mut function = action_function(
        "cloudformation_create_stack",
        vec![VARCHAR],
        || {
            vec![
                ("handle", map_type()),
                ("stack_name", VARCHAR),
                ("region", VARCHAR),
                ("parameters", map_type()),
                ("tags", map_type()),
                ("capabilities", LogicalType::list(VARCHAR)),
                ("description", VARCHAR),
            ]
        },
        |input| {
            if input.inputs[0].is_null() {
                return Err(Error::invalid_input(
                    "cloudformation_create_stack: the template argument must not be NULL",
                ));
            }
            let named = Named(input);
            let arguments = NewStackArguments {
                template: input.inputs[0].to_varchar()?,
                name: named.text("name")?,
                region: named.text("region")?,
                parameters: named.entries("template_parameters")?,
                tags: named.entries("tags")?,
                dry_run: named.flag("dry_run") == Some(true),
            };
            Ok(Action(Box::new(move || arguments.create())))
        },
    );
    function.named_parameters = vec![
        ("name".into(), VARCHAR),
        ("region".into(), VARCHAR),
        ("template_parameters".into(), map_type()),
        ("tags".into(), map_type()),
        ("dry_run".into(), BOOLEAN),
    ];
    function
}

/// What a function returned to find a stack by.
struct Handle {
    name: String,
    id: String,
    region: String,
}

impl Handle {
    fn read(handle: &Value, function: &str) -> Result<Self> {
        let entries = entries(handle)?;
        let get = |name: &str| {
            let mut entries = entries.iter().rev();
            let entry = entries.find(|(key, _)| key.eq_ignore_ascii_case(name));
            entry.map(|(_, value)| value.clone()).unwrap_or_default()
        };
        let handle = Self {
            name: get("stack_name"),
            id: get("stack_id"),
            region: get("region"),
        };
        if handle.reference().is_empty() {
            return Err(Error::invalid_input(format!(
                "{function}: handle must contain 'stack_id' or 'stack_name'"
            )));
        }
        if handle.region.is_empty() {
            return Err(Error::invalid_input(format!(
                "{function}: handle is missing 'region'"
            )));
        }
        Ok(handle)
    }

    /// A name can be used again once a stack is deleted, an id cannot.
    fn reference(&self) -> &str {
        if self.id.is_empty() { &self.name } else { &self.id }
    }
}

/// The columns about a stack that all listings share.
fn stack_columns() -> Vec<(&'static str, LogicalType)> {
    [
        "region",
        "stack_name",
        "stack_id",
        "status",
        "status_reason",
        "creation_time",
        "last_updated_time",
        "description",
    ]
    .map(|name| (name, VARCHAR))
    .to_vec()
}

fn stack_row(region: &str, stack: &Stack) -> Vec<Value> {
    vec![
        Value::varchar(region),
        Value::varchar(&stack.name),
        Value::varchar(&stack.id),
        Value::varchar(&stack.status),
        optional(&stack.status_reason),
        Value::varchar(stack.created_at.to_string()),
        stack
            .updated_at
            .map_or_else(null_text, |time| Value::varchar(time.to_string())),
        optional(&stack.description),
    ]
}

fn described_columns() -> Vec<(&'static str, LogicalType)> {
    let mut columns = stack_columns();
    columns.extend([("tags", map_type()), ("outputs", map_type())]);
    columns
}

fn described_row(region: &str, stack: &Stack) -> Vec<Value> {
    let mut row = stack_row(region, stack);
    let pairs = |pairs: &[(String, String)]| map(pairs.iter().map(|(key, value)| (key, value)));
    row.extend([pairs(&stack.tags), pairs(&stack.outputs)]);
    row
}

fn describe_stack() -> TableFunction {
    action_function(
        "cloudformation_describe_stack",
        vec![map_type()],
        described_columns,
        |input| {
            let handle = Handle::read(&input.inputs[0], "cloudformation_describe_stack")?;
            Ok(Action(Box::new(move || {
                let stack = CloudFormation::new(&access()?, &handle.region)
                    .describe_stack(handle.reference())
                    .map_err(failed("DescribeStacks"))?
                    .ok_or_else(|| {
                        let reference = handle.reference();
                        Error::new(
                            roastedduck_common::ErrorKind::Io,
                            format!("CloudFormation DescribeStacks returned no stack for '{reference}'"),
                        )
                    })?;
                Ok(vec![described_row(&handle.region, &stack)])
            })))
        },
    )
}

fn delete_stack() -> TableFunction {
    let mut function = action_function(
        "cloudformation_delete_stack",
        vec![map_type()],
        || {
            vec![
                ("handle", map_type()),
                ("stack_name", VARCHAR),
                ("stack_id", VARCHAR),
                ("region", VARCHAR),
                ("exists", BOOLEAN),
                ("status", VARCHAR),
                ("termination_protection", BOOLEAN),
            ]
        },
        |input| {
            let given = input.inputs[0].clone();
            let handle = Handle::read(&given, "cloudformation_delete_stack")?;
            let dry_run = Named(input).flag("dry_run") == Some(true);
            Ok(Action(Box::new(move || {
                let service = CloudFormation::new(&access()?, &handle.region);
                let (exists, stack) = find_before_deletion(&service, &handle, dry_run)?;
                let returned = if dry_run {
                    Value::null(map_type())
                } else {
                    service
                        .delete_stack(handle.reference())
                        .map_err(failed("DeleteStack"))?;
                    given.clone()
                };
                let protection = stack.as_ref().and_then(|stack| stack.termination_protection);
                let flag = |flag: Option<bool>| flag.map_or_else(|| Value::null(BOOLEAN), Value::boolean);
                Ok(vec![vec![
                    returned,
                    optional(&handle.name),
                    optional(&handle.id),
                    Value::varchar(&handle.region),
                    flag(exists),
                    stack.map_or_else(null_text, |stack| Value::varchar(stack.status)),
                    flag(protection),
                ]])
            })))
        },
    );
    function.named_parameters = vec![("dry_run".into(), BOOLEAN)];
    function
}

/// Whether the stack to delete exists, if the service tells. A failure only matters if nothing
/// is deleted: otherwise the deletion fails with the error that counts.
fn find_before_deletion(
    service: &CloudFormation,
    handle: &Handle,
    dry_run: bool,
) -> Result<(Option<bool>, Option<Stack>)> {
    use roastedduck_aws::api::CallError;
    match service.describe_stack(handle.reference()) {
        Ok(stack) => Ok((Some(stack.is_some()), stack)),
        // The service's answer for a stack it does not know.
        Err(CallError::Failed(error)) if error.name == "ValidationError" => Ok((Some(false), None)),
        Err(CallError::Failed(_)) if !dry_run => Ok((None, None)),
        Err(error) => Err(failed("DescribeStacks")(error)),
    }
}

fn list_stacks() -> TableFunction {
    let mut function = action_function(
        "cloudformation_list_stacks",
        vec![VARCHAR],
        stack_columns,
        |input| {
            let region = one_region(&input.inputs[0], "cloudformation_list_stacks")?;
            let statuses = Named(input).texts("status_filter")?;
            // The service checks the names, which may be newer than this function.
            if statuses.iter().any(String::is_empty) {
                return Err(Error::invalid_input(
                    "cloudformation_list_stacks: unknown stack status '' in status_filter",
                ));
            }
            Ok(Action(Box::new(move || {
                let stacks = CloudFormation::new(&access()?, &region)
                    .list_stacks(&statuses)
                    .map_err(failed("ListStacks"))?;
                Ok(stacks.iter().map(|stack| stack_row(&region, stack)).collect())
            })))
        },
    );
    function.named_parameters = vec![("status_filter".into(), LogicalType::list(VARCHAR))];
    function
}

/// All stacks with their tags and outputs: of one region, of some, or of all that are open to
/// every account.
fn describe_stacks() -> TableFunctionSet {
    const NAME: &str = "cloudformation_describe_stacks";
    let columns = || {
        let mut columns = described_columns();
        columns.push(("error", VARCHAR));
        columns
    };
    let list = |access: &Access, region: &str| -> Result<Rows> {
        let stacks = CloudFormation::new(access, region)
            .describe_stacks()
            .map_err(failed("DescribeStacks"))?;
        let row = |stack| {
            let mut row = described_row(region, stack);
            row.push(null_text());
            row
        };
        Ok(stacks.iter().map(row).collect())
    };
    let mut set = TableFunctionSet::new(NAME);
    for arguments in [Vec::new(), vec![VARCHAR], vec![LogicalType::list(VARCHAR)]] {
        set.add(action_function(NAME, arguments, columns, move |input| {
            let regions = match input.inputs {
                [] => DEFAULT_REGIONS.map(str::to_owned).to_vec(),
                [region] if *region.logical_type() == VARCHAR => {
                    let region = one_region(region, NAME)?;
                    return Ok(Action(Box::new(move || list(&access()?, &region))));
                }
                [list, ..] => regions(list, NAME)?,
            };
            Ok(Action(Box::new(move || {
                let access = access()?;
                client::sweep(
                    &regions,
                    move |region| list(&access, region),
                    |region, error| {
                        let mut row = vec![Value::varchar(region)];
                        row.extend(std::iter::repeat_n(null_text(), stack_columns().len() - 1));
                        row.extend([Value::null(map_type()), Value::null(map_type())]);
                        row.push(client::error_text(error));
                        row
                    },
                )
            })))
        }));
    }
    set
}

pub(super) fn functions() -> Vec<TableFunctionSet> {
    let mut functions: Vec<_> = [create_stack(), describe_stack(), delete_stack(), list_stacks()]
        .into_iter()
        .map(super::single)
        .collect();
    functions.push(describe_stacks());
    functions
}

#[cfg(test)]
mod tests {
    use super::{as_name, file_stem, name_in_metadata};

    #[test]
    fn names_stacks_after_their_templates() {
        assert_eq!(file_stem("https://host/path/quack.x.yaml?v=1"), "quack.x");
        assert_eq!(file_stem("https://host/.yaml"), ".yaml");
        assert_eq!(file_stem("https://host/"), "");
        assert_eq!(as_name("a_b.ü"), "a-b---");
        assert_eq!(name_in_metadata("{\"StackName\":\"x\"}"), "x");
        for metadata in ["", "{", "[]", "{\"StackName\":5}"] {
            assert_eq!(name_in_metadata(metadata), "");
        }
    }
}
