//! The services against a scripted transport. What they send was compared with DuckDB's
//! extension: `scripts/aws-tests/api_control.py`.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::cloudformation::{CloudFormation, NewStack, Template};
use super::redshift::{Redshift, RedshiftServerless};
use super::s3::{ObjectVersion, S3, VersionMarker};
use super::s3tables::S3Tables;
use super::{
    Access, ApiError, CallError, Configuration, DirectTransport, HttpRequest, HttpResponse, SendError,
    Transport,
};
use crate::Credentials;

/// Answers with a script and keeps the requests and waits.
#[derive(Default)]
struct Script {
    answers: Mutex<VecDeque<Result<HttpResponse, SendError>>>,
    log: Mutex<Vec<String>>,
}

impl Transport for Script {
    fn send(&self, request: &HttpRequest) -> Result<HttpResponse, SendError> {
        let header = |name: &str| {
            let (_, value) = request.headers.iter().find(|(key, _)| key == name)?;
            Some(format!(" {name}={value}"))
        };
        let mut line = format!("{} {}", request.method, request.url);
        for name in ["amz-sdk-request", "x-amz-target", "x-amz-checksum-crc64nvme"] {
            line += &header(name)
                .filter(|text| !text.ends_with("attempt=1"))
                .unwrap_or_default();
        }
        if !request.body.is_empty() {
            line = format!("{line}\n{}", String::from_utf8_lossy(&request.body));
        }
        assert!(header("authorization").unwrap().contains("Credential=AKID/"));
        self.log.lock().unwrap().push(line);
        self.answers.lock().unwrap().pop_front().unwrap()
    }

    fn sleep(&self, duration: Duration) -> Result<(), SendError> {
        self.log
            .lock()
            .unwrap()
            .push(format!("wait {}", duration.as_millis()));
        Ok(())
    }
}

#[allow(clippy::unnecessary_wraps, reason = "a script is a list of results")]
fn answer(status: u16, body: &str) -> Result<HttpResponse, SendError> {
    Ok(HttpResponse {
        status,
        headers: Vec::new(),
        body: body.as_bytes().to_vec(),
    })
}

fn scripted<const N: usize>(answers: [Result<HttpResponse, SendError>; N]) -> (Arc<Script>, Access) {
    let script = Arc::new(Script {
        answers: Mutex::new(answers.into()),
        log: Mutex::default(),
    });
    let access = Access {
        transport: script.clone(),
        credentials: Credentials {
            access_key: "AKID".into(),
            secret_key: "SECRET".into(),
            session_token: None,
            expires_at: None,
        },
        configuration: Arc::new(Configuration::plain()),
        user_agent: "test".into(),
    };
    (script, access)
}

fn log(script: &Script) -> Vec<String> {
    assert!(script.answers.lock().unwrap().is_empty());
    std::mem::take(&mut script.log.lock().unwrap())
}

fn failure<T: std::fmt::Debug>(result: Result<T, CallError>) -> ApiError {
    match result.unwrap_err() {
        CallError::Failed(error) => error,
        CallError::Interrupted => panic!("interrupted"),
    }
}

#[test]
fn tries_again_only_where_it_can_help() {
    let (script, access) = scripted([
        answer(503, ""),
        Err(SendError::Failed("lost".into())),
        answer(400, "<Response><Error><Code>Throttling</Code></Error></Response>"),
        answer(200, "<ListStacksResponse/>"),
    ]);
    let client = CloudFormation::new(&access, "eu-west-1");
    assert!(client.list_stacks(&[]).unwrap().is_empty());
    let request = |attempt: &str| {
        format!(
            "POST https://cloudformation.eu-west-1.amazonaws.com/{attempt}\nAction=ListStacks&Version=2010-05-15"
        )
    };
    assert_eq!(
        log(&script),
        [
            request(""),
            "wait 0".to_owned(),
            request(" amz-sdk-request=attempt=2; max=11"),
            "wait 50".to_owned(),
            request(" amz-sdk-request=attempt=3; max=11"),
            "wait 100".to_owned(),
            request(" amz-sdk-request=attempt=4; max=11"),
        ]
    );

    let (script, access) = scripted([answer(
        403,
        "<ErrorResponse><Error><Code>AccessDenied</Code><Message>no</Message></Error></ErrorResponse>",
    )]);
    let error = failure(CloudFormation::new(&access, "eu-west-1").list_stacks(&[]));
    assert_eq!(
        (error.name.as_str(), error.message.as_str(), error.status),
        ("AccessDenied", "no", 403)
    );
    assert_eq!(log(&script), [request("")]);
}

#[test]
fn takes_over_the_clock_of_the_server() {
    let refusal = || {
        Ok(HttpResponse {
            status: 403,
            headers: vec![("Date".into(), "Thu, 01 Jan 2032 00:00:00 GMT".into())],
            body: b"<Error><Code>AccessDenied</Code></Error>".to_vec(),
        })
    };
    let (script, access) = scripted([refusal(), answer(200, ""), refusal()]);
    let client = S3::new(&access, "eu-west-1");
    client.delete_bucket("buck").unwrap();
    // Our clock agrees with the server's now, so the refusal has another reason.
    assert_eq!(failure(client.delete_bucket("buck")).status, 403);
    assert_eq!(log(&script).len(), 3);
}

#[test]
fn sends_the_calls_of_cloudformation() {
    let (script, access) = scripted([
        answer(
            200,
            "<R><GetTemplateSummaryResult><Parameters><member><ParameterKey>A</ParameterKey><DefaultValue/></member>\
             <member><ParameterKey>B</ParameterKey><NoEcho>true</NoEcho></member></Parameters>\
             <Capabilities><member>CAPABILITY_IAM</member></Capabilities></GetTemplateSummaryResult></R>",
        ),
        answer(
            200,
            "<R><CreateStackResult><StackId>arn:x</StackId></CreateStackResult></R>",
        ),
        answer(
            200,
            "<R><DescribeStacksResult><Stacks><member><StackName>s</StackName>\
             <CreationTime>2024-01-02T03:04:05.678Z</CreationTime><Tags><member><Key>k</Key><Value>v</Value></member></Tags>\
             </member></Stacks><NextToken>n&amp;1</NextToken></DescribeStacksResult></R>",
        ),
        answer(
            200,
            "<R><DescribeStacksResult><Stacks/></DescribeStacksResult></R>",
        ),
    ]);
    let client = CloudFormation::new(&access, "eu-west-1");
    let summary = client.template_summary(Template::Body("a: b")).unwrap();
    assert_eq!(summary.capabilities, ["CAPABILITY_IAM"]);
    let parameters: Vec<_> = summary
        .parameters
        .iter()
        .map(|parameter| {
            (
                parameter.key.as_str(),
                parameter.default.as_deref(),
                parameter.no_echo,
            )
        })
        .collect();
    assert_eq!(parameters, [("A", Some(""), false), ("B", None, true)]);
    let pair = |key: &str, value: &str| (key.to_owned(), value.to_owned());
    let id = client.create_stack(&NewStack {
        name: "s",
        template: Template::Url("https://x/y"),
        parameters: &[pair("A", "1 2")],
        capabilities: &["CAPABILITY_IAM".to_owned()],
        tags: &[pair("k", "v")],
    });
    assert_eq!(id.unwrap(), "arn:x");
    let stacks = client.describe_stacks().unwrap();
    assert_eq!(stacks.len(), 1);
    assert_eq!(stacks[0].created_at.to_string(), "2024-01-02T03:04:05Z");
    assert_eq!(stacks[0].updated_at, None);
    assert_eq!(stacks[0].tags, [pair("k", "v")]);
    let bodies: Vec<_> = log(&script)
        .iter()
        .map(|request| request.split_once('\n').unwrap().1.to_owned())
        .collect();
    assert_eq!(
        bodies,
        [
            "Action=GetTemplateSummary&TemplateBody=a%3A%20b&Version=2010-05-15",
            "Action=CreateStack&StackName=s&TemplateURL=https%3A%2F%2Fx%2Fy&Parameters.member.1.ParameterKey=A\
             &Parameters.member.1.ParameterValue=1%202&Capabilities.member.1=CAPABILITY_IAM&Tags.member.1.Key=k\
             &Tags.member.1.Value=v&Version=2010-05-15",
            "Action=DescribeStacks&Version=2010-05-15",
            "Action=DescribeStacks&NextToken=n%261&Version=2010-05-15",
        ]
    );
}

#[test]
fn sends_the_calls_of_s3() {
    let (script, access) = scripted([
        answer(
            200,
            "<R><Buckets><Bucket><Name>a</Name></Bucket></Buckets><ContinuationToken>t/1</ContinuationToken></R>",
        ),
        answer(200, "<R/>"),
        answer(200, ""),
        answer(404, "<Error><Code>NoSuchTagSet</Code></Error>"),
        answer(
            200,
            "<R><IsTruncated>true</IsTruncated><NextKeyMarker>k 1</NextKeyMarker>\
             <Version><Key>a</Key><VersionId>null</VersionId></Version></R>",
        ),
        answer(200, "<R><IsTruncated>false</IsTruncated></R>"),
        answer(
            200,
            "<DeleteResult><Error><Key>a</Key><Code>AccessDenied</Code></Error></DeleteResult>",
        ),
        answer(200, "<Error><Code>InvalidRequest</Code></Error>"),
    ]);
    let client = S3::new(&access, "eu-west-1");
    let page = client.list_buckets(Some("eu-west-1"), "").unwrap();
    assert_eq!(page.buckets[0].name.as_deref(), Some("a"));
    assert_eq!(page.buckets[0].region, None);
    client.list_buckets(None, &page.continuation_token).unwrap();
    client.create_bucket("buck").unwrap();
    assert!(client.tags("buck").unwrap().is_none());
    let page = client.list_versions("buck", &VersionMarker::default()).unwrap();
    client.list_versions("buck", &page.next.unwrap()).unwrap();
    let version = ObjectVersion {
        key: "a".into(),
        version: "null".into(),
    };
    let failures = client.delete_versions("buck", &[version]).unwrap();
    assert_eq!(failures[0].code, "AccessDenied");
    // An answer that turned into an error after its status was sent.
    assert_eq!(failure(client.metadata_configuration("buck")).status, 200);

    let host = "https://s3.eu-west-1.amazonaws.com";
    let bucket = "https://buck.s3.eu-west-1.amazonaws.com";
    let lines: Vec<_> = log(&script)
        .iter()
        .map(|request| request.lines().next().unwrap().to_owned())
        .collect();
    assert_eq!(
        lines,
        [
            format!("GET {host}/?bucket-region=eu-west-1&max-buckets=1000"),
            format!("GET {host}/?continuation-token=t%2F1&max-buckets=1000"),
            format!("PUT {bucket}/"),
            format!("GET {bucket}/?tagging"),
            format!("GET {bucket}/?max-keys=1000&versions=versions"),
            format!("GET {bucket}/?key-marker=k%201&max-keys=1000&versions=versions"),
            format!("POST {bucket}/?delete x-amz-checksum-crc64nvme=9cy/hp+JRA8="),
            format!("GET {bucket}/?metadataConfiguration"),
        ]
    );
}

#[test]
fn sends_the_calls_of_s3_tables() {
    let (script, access) = scripted([
        answer(
            200,
            "{\"tables\":[{\"namespace\":[\"n\"],\"name\":\"t\"}],\"continuationToken\":\"c\"}",
        ),
        answer(200, "{\"tables\":[]}"),
        answer(200, "{\"tags\":{\"b\":\"2\",\"a\":\"1\"}}"),
        answer(204, ""),
    ]);
    let client = S3Tables::new(&access, "eu-west-1");
    let arn = "arn:aws:s3tables:eu-west-1:1:bucket/tb";
    let tables = client.list_tables(arn, "n s").unwrap();
    assert_eq!(
        (tables[0].namespace.as_str(), tables[0].name.as_str()),
        ("n", "t")
    );
    assert_eq!(tables[0].created_at.to_string(), "1970-01-01T00:00:00Z");
    assert_eq!(client.tags(arn).unwrap()[0].0, "a");
    client.delete_table(arn, "n", "t/x").unwrap();
    let path = "arn:aws:s3tables:eu-west-1:1:bucket%2Ftb";
    let host = "https://s3tables.eu-west-1.amazonaws.com";
    assert_eq!(
        log(&script),
        [
            format!("GET {host}/tables/{path}?namespace=n%20s"),
            format!("GET {host}/tables/{path}?continuationToken=c&namespace=n%20s"),
            format!("GET {host}/tag/{path}"),
            format!("DELETE {host}/tables/{path}/n/t%2Fx"),
        ]
    );
}

#[test]
fn sends_the_calls_of_redshift() {
    let (script, access) = scripted([
        answer(
            200,
            "<R><DescribeClustersResult><Marker>m</Marker><Clusters><Cluster><ClusterIdentifier>a</ClusterIdentifier>\
             </Cluster></Clusters></DescribeClustersResult></R>",
        ),
        answer(
            200,
            "<R><DescribeClustersResult><Clusters><Cluster><ClusterIdentifier>b</ClusterIdentifier>\
             <Endpoint><Address>h</Address><Port>5439</Port></Endpoint></Cluster></Clusters></DescribeClustersResult></R>",
        ),
        answer(
            200,
            "{\"workgroups\":[{\"workgroupId\":\"w\",\"endpoint\":{\"port\":5439}}]}",
        ),
        answer(200, "{\"dbUser\":\"u\",\"dbPassword\":\"p\"}"),
    ]);
    let cluster = Redshift::new(&access, "eu-west-1")
        .find_cluster(None, |cluster| cluster.identifier == "b")
        .unwrap()
        .unwrap();
    assert_eq!((cluster.address.as_str(), cluster.port), ("h", 5439));
    let serverless = RedshiftServerless::new(&access, "eu-west-1");
    let workgroup = serverless
        .find_workgroup(|workgroup| workgroup.id == "w")
        .unwrap();
    assert_eq!(workgroup.unwrap().port, 5439);
    let credentials = serverless.credentials("w", "db", 900).unwrap();
    assert_eq!(
        (credentials.user.as_str(), credentials.password.as_str()),
        ("u", "p")
    );
    assert!(!format!("{credentials:?}").contains('p'));
    let clusters = "POST https://redshift.eu-west-1.amazonaws.com/\nAction=DescribeClusters";
    let host = "POST https://redshift-serverless.eu-west-1.amazonaws.com/ x-amz-target=RedshiftServerless";
    assert_eq!(
        log(&script),
        [
            format!("{clusters}&Version=2012-12-01"),
            format!("{clusters}&Marker=m&Version=2012-12-01"),
            format!("{host}.ListWorkgroups\n{{}}"),
            format!(
                "{host}.GetCredentials\n{{\"dbName\":\"db\",\"durationSeconds\":900,\"workgroupName\":\"w\"}}"
            ),
        ]
    );
}

/// Answers each request on one connection, and counts the connections.
fn serve(answers: usize) -> (String, std::thread::JoinHandle<usize>) {
    use std::io::{Read as _, Write as _};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let server = std::thread::spawn(move || {
        let mut connections = 0;
        let mut left = answers;
        while left > 0 {
            let (mut stream, _) = listener.accept().unwrap();
            connections += 1;
            let mut buffer = [0; 4096];
            while left > 0 && stream.read(&mut buffer).unwrap() > 0 {
                stream
                    .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok")
                    .unwrap();
                left -= 1;
            }
        }
        connections
    });
    (url, server)
}

fn request(url: &str) -> HttpRequest {
    HttpRequest {
        method: "GET",
        url: url.to_owned(),
        headers: Vec::new(),
        body: Vec::new(),
    }
}

#[test]
fn keeps_its_connection() {
    let (url, server) = serve(3);
    let transport = DirectTransport::new(None);
    for _ in 0..2 {
        assert_eq!(transport.send(&request(&url)).unwrap().body, b"ok");
    }
    // On a thread of an application's own event loop too, where the client also ends.
    let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
    runtime.block_on(async {
        assert_eq!(transport.send(&request(&url)).unwrap().status, 200);
        drop(transport);
    });
    assert_eq!(server.join().unwrap(), 1);
}

#[test]
fn says_why_there_is_no_answer() {
    // A port that nobody listens on any more.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    drop(listener);
    let Err(SendError::Failed(message)) = DirectTransport::new(None).send(&request(&url)) else {
        panic!("connected");
    };
    assert!(
        message.starts_with("curlCode: 7, Could not connect to server"),
        "{message}"
    );

    let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/", silent.local_addr().unwrap());
    let cancelled = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let answer = DirectTransport::new(Some(cancelled)).send(&request(&url));
    assert!(matches!(answer, Err(SendError::Interrupted)));
    let Err(SendError::Failed(message)) = DirectTransport::new(None).send(&request(&url)) else {
        panic!("answered");
    };
    assert_eq!(message, "curlCode: 28, Timeout was reached");
}
