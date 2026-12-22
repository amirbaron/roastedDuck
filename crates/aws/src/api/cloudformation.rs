//! The stacks of a region, as `CloudFormation` keeps them.

use super::{Access, CallError, Client, Protocol, Service, Timestamp, error_codes, xml};

pub(super) const SERVICE: Service = Service {
    signing_name: "cloudformation",
    host_label: "cloudformation",
    id: "CloudFormation",
    api_version: "2010-05-15",
    protocol: Protocol::Xml,
    errors: error_codes::CLOUDFORMATION,
};

/// Where the text of a template is.
#[derive(Clone, Copy, Debug)]
pub enum Template<'a> {
    Body(&'a str),
    Url(&'a str),
}

impl<'a> Template<'a> {
    fn parameter(self) -> (String, &'a str) {
        match self {
            Self::Body(body) => ("TemplateBody".to_owned(), body),
            Self::Url(url) => ("TemplateURL".to_owned(), url),
        }
    }
}

/// What a template asks of the one who creates a stack from it.
#[derive(Debug)]
pub struct TemplateSummary {
    pub parameters: Vec<TemplateParameter>,
    pub capabilities: Vec<String>,
    pub description: String,
    /// A JSON object, or empty.
    pub metadata: String,
}

#[derive(Debug)]
pub struct TemplateParameter {
    pub key: String,
    pub default: Option<String>,
    /// Its value is a secret.
    pub no_echo: bool,
}

#[derive(Debug)]
pub struct NewStack<'a> {
    pub name: &'a str,
    pub template: Template<'a>,
    pub parameters: &'a [(String, String)],
    pub capabilities: &'a [String],
    pub tags: &'a [(String, String)],
}

#[derive(Debug)]
pub struct Stack {
    pub name: String,
    pub id: String,
    pub status: String,
    pub status_reason: String,
    pub created_at: Timestamp,
    pub updated_at: Option<Timestamp>,
    pub description: String,
    /// `None` if the answer leaves it out.
    pub termination_protection: Option<bool>,
    pub tags: Vec<(String, String)>,
    pub outputs: Vec<(String, String)>,
}

#[derive(Debug)]
pub struct CloudFormation(Client);

impl CloudFormation {
    pub fn new(access: &Access, region: &str) -> Self {
        Self(Client::new(access, region))
    }

    pub fn template_summary(&self, template: Template<'_>) -> Result<TemplateSummary, CallError> {
        let result = self
            .0
            .send_query(&SERVICE, "GetTemplateSummary", &[template.parameter()])?;
        Ok(TemplateSummary {
            parameters: result
                .items("Parameters", "member")
                .map(|parameter| TemplateParameter {
                    key: parameter.text("ParameterKey").to_owned(),
                    default: parameter.optional_text("DefaultValue").map(str::to_owned),
                    no_echo: parameter.flag("NoEcho"),
                })
                .collect(),
            capabilities: result
                .items("Capabilities", "member")
                .map(|capability| capability.own_text().trim().to_owned())
                .collect(),
            description: result.text("Description").to_owned(),
            metadata: result.text("Metadata").to_owned(),
        })
    }

    /// Starts to create a stack and returns its id.
    pub fn create_stack(&self, stack: &NewStack<'_>) -> Result<String, CallError> {
        let mut parameters = vec![("StackName".to_owned(), stack.name), stack.template.parameter()];
        for (index, (key, value)) in stack.parameters.iter().enumerate() {
            let member = format!("Parameters.member.{}", index + 1);
            parameters.push((format!("{member}.ParameterKey"), key));
            parameters.push((format!("{member}.ParameterValue"), value));
        }
        for (index, capability) in stack.capabilities.iter().enumerate() {
            parameters.push((format!("Capabilities.member.{}", index + 1), capability));
        }
        for (index, (key, value)) in stack.tags.iter().enumerate() {
            let member = format!("Tags.member.{}", index + 1);
            parameters.push((format!("{member}.Key"), key));
            parameters.push((format!("{member}.Value"), value));
        }
        let result = self.0.send_query(&SERVICE, "CreateStack", &parameters)?;
        Ok(result.text("StackId").to_owned())
    }

    /// Starts to delete a stack. One that does not exist is no error.
    pub fn delete_stack(&self, name: &str) -> Result<(), CallError> {
        self.0
            .send_query(&SERVICE, "DeleteStack", &[("StackName".to_owned(), name)])?;
        Ok(())
    }

    /// The stack with a name or an id; the service answers with an error if there is none.
    pub fn describe_stack(&self, name: &str) -> Result<Option<Stack>, CallError> {
        let result = self
            .0
            .send_query(&SERVICE, "DescribeStacks", &[("StackName".to_owned(), name)])?;
        Ok(result.items("Stacks", "member").next().map(stack))
    }

    /// All stacks but the deleted ones.
    pub fn describe_stacks(&self) -> Result<Vec<Stack>, CallError> {
        self.pages("DescribeStacks", &[], |page, stacks| {
            stacks.extend(page.items("Stacks", "member").map(stack));
        })
    }

    /// All stacks, also those deleted lately, without their tags and outputs. An empty filter
    /// takes every status.
    pub fn list_stacks(&self, statuses: &[String]) -> Result<Vec<Stack>, CallError> {
        let filter: Vec<_> = statuses
            .iter()
            .enumerate()
            .map(|(index, status)| (format!("StackStatusFilter.member.{}", index + 1), status.as_str()))
            .collect();
        self.pages("ListStacks", &filter, |page, stacks| {
            stacks.extend(page.items("StackSummaries", "member").map(stack));
        })
    }

    fn pages(
        &self,
        action: &str,
        parameters: &[(String, &str)],
        read: impl Fn(&xml::Element, &mut Vec<Stack>),
    ) -> Result<Vec<Stack>, CallError> {
        let mut stacks = Vec::new();
        let mut token = String::new();
        loop {
            let mut parameters = parameters.to_vec();
            if !token.is_empty() {
                parameters.insert(0, ("NextToken".to_owned(), &token));
            }
            let page = self.0.send_query(&SERVICE, action, &parameters)?;
            read(&page, &mut stacks);
            page.text("NextToken").clone_into(&mut token);
            if token.is_empty() {
                return Ok(stacks);
            }
        }
    }
}

/// Reads a stack or the summary of one.
fn stack(stack: &xml::Element) -> Stack {
    let pairs = |list: &str, key: &str, value: &str| {
        stack
            .items(list, "member")
            .map(|item| (item.text(key).to_owned(), item.text(value).to_owned()))
            .collect()
    };
    let description = stack
        .optional_text("Description")
        .unwrap_or_else(|| stack.text("TemplateDescription"));
    Stack {
        name: stack.text("StackName").to_owned(),
        id: stack.text("StackId").to_owned(),
        status: stack.text("StackStatus").trim().to_owned(),
        status_reason: stack.text("StackStatusReason").to_owned(),
        created_at: Timestamp::parse(stack.text("CreationTime")),
        updated_at: stack.optional_text("LastUpdatedTime").map(Timestamp::parse),
        description: description.to_owned(),
        termination_protection: stack
            .child("EnableTerminationProtection")
            .map(|_| stack.flag("EnableTerminationProtection")),
        tags: pairs("Tags", "Key", "Value"),
        outputs: pairs("Outputs", "OutputKey", "OutputValue"),
    }
}
