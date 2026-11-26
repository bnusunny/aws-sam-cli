//! Library side of `sam logs` and `sam traces` (upstream `samcli/lib/observability`,
//! `samcli/commands/logs/{logs_context,puller_factory}.py`,
//! `samcli/commands/traces/traces_puller_factory.py`, `samcli/lib/utils/cloudformation.py`).
//!
//! Entry points: [`logs::run`] and [`xray::run_traces`], writing through a [`Sink`].
//! Pullers run one after the other in the order upstream creates them (upstream runs them
//! concurrently on threads, so its interleaving is not defined); [`tail`] polls them all
//! in turn once a second.

pub mod logs;
pub mod pyfmt;
pub mod time;
pub mod xray;

use aws_sdk_cloudwatchlogs::error::{DisplayErrorContext, ProvideErrorMetadata, SdkError};

/// Where the observability output goes: `click.echo` text (with ANSI styling; the sink
/// strips it when stdout is not a terminal) and `LOG.warning` messages.
pub trait Sink {
    /// `click.echo(text, nl=False)`.
    fn echo(&mut self, text: &str);
    /// `LOG.warning(msg)`.
    fn warn(&mut self, msg: &str);
}

/// An AWS call failure, as botocore reports it.
#[derive(Debug, Clone)]
pub enum ObsError {
    /// botocore `ClientError` of `operation`.
    Service {
        operation: &'static str,
        code: String,
        message: String,
    },
    /// Anything else (`BotoCoreError`): connection, credentials, parsing.
    Client(String),
    /// A samcli `UserException` raised by the library (`NoPullerGeneratedException`).
    User(String),
}

impl ObsError {
    /// `str(ClientError)` / `str(BotoCoreError)`.
    pub fn botocore_text(&self) -> String {
        match self {
            ObsError::Service {
                operation,
                code,
                message,
            } => format!(
                "An error occurred ({code}) when calling the {operation} operation: {message}"
            ),
            ObsError::Client(m) | ObsError::User(m) => m.clone(),
        }
    }

    /// botocore raised a modelled exception class (`client.exceptions.<Code>`), not a
    /// bare `ClientError`: samcli's handlers look exception types up exactly, so upstream
    /// lets it escape as an unexpected error.
    pub fn is_modeled(&self) -> bool {
        let ObsError::Service {
            operation, code, ..
        } = self
        else {
            return false;
        };
        let codes: &[&str] = match *operation {
            "FilterLogEvents" | "DescribeLogStreams" => &[
                "AccessDeniedException",
                "ConflictException",
                "DataAlreadyAcceptedException",
                "InternalServerException",
                "InternalStreamingException",
                "InvalidOperationException",
                "InvalidParameterException",
                "InvalidSequenceTokenException",
                "LimitExceededException",
                "MalformedQueryException",
                "OperationAbortedException",
                "ResourceAlreadyExistsException",
                "ResourceNotFoundException",
                "ServiceQuotaExceededException",
                "ServiceUnavailableException",
                "SessionStreamingException",
                "SessionTimeoutException",
                "ThrottlingException",
                "TooManyTagsException",
                "UnrecognizedClientException",
                "ValidationException",
            ],
            "GetTraceSummaries" | "BatchGetTraces" | "GetServiceGraph" => &[
                "InvalidPolicyRevisionIdException",
                "InvalidRequestException",
                "LockoutPreventionException",
                "MalformedPolicyDocumentException",
                "PolicyCountLimitExceededException",
                "PolicySizeLimitExceededException",
                "ResourceNotFoundException",
                "RuleLimitExceededException",
                "ThrottledException",
                "TooManyTagsException",
            ],
            "ListStackResources" => &["StackNotFoundException", "InvalidOperationException"],
            "GetStage" => &[
                "AccessDeniedException",
                "BadRequestException",
                "ConflictException",
                "NotFoundException",
                "TooManyRequestsException",
            ],
            "DescribeStateMachine" => &[
                "InvalidArn",
                "StateMachineDoesNotExist",
                "KmsAccessDeniedException",
                "KmsInvalidStateException",
                "KmsThrottlingException",
                "ValidationException",
            ],
            _ => &[],
        };
        codes.contains(&code.as_str())
    }

    pub fn code(&self) -> Option<&str> {
        match self {
            ObsError::Service { code, .. } => Some(code),
            _ => None,
        }
    }
}

pub(crate) fn sdk_err<E, R>(operation: &'static str) -> impl FnOnce(SdkError<E, R>) -> ObsError
where
    E: ProvideErrorMetadata + std::error::Error + Send + Sync + 'static,
    R: std::fmt::Debug + Send + Sync + 'static,
{
    move |e| match &e {
        SdkError::ServiceError(_) => ObsError::Service {
            operation,
            code: e.code().unwrap_or("Unknown").to_owned(),
            message: e.message().unwrap_or_default().to_owned(),
        },
        _ => ObsError::Client(DisplayErrorContext(&e).to_string()),
    }
}

/// The SDK clients `sam logs` / `sam traces` use, from one shared config.
#[derive(Clone)]
pub struct Clients {
    pub logs: aws_sdk_cloudwatchlogs::Client,
    pub xray: aws_sdk_xray::Client,
    pub cloudformation: aws_sdk_cloudformation::Client,
    pub lambda: aws_sdk_lambda::Client,
    pub apigatewayv2: aws_sdk_apigatewayv2::Client,
    pub sfn: aws_sdk_sfn::Client,
}

impl Clients {
    pub fn from_config(cfg: &aws_config::SdkConfig) -> Self {
        Clients {
            logs: aws_sdk_cloudwatchlogs::Client::new(cfg),
            xray: aws_sdk_xray::Client::new(cfg),
            cloudformation: aws_sdk_cloudformation::Client::new(cfg),
            lambda: aws_sdk_lambda::Client::new(cfg),
            apigatewayv2: aws_sdk_apigatewayv2::Client::new(cfg),
            sfn: aws_sdk_sfn::Client::new(cfg),
        }
    }
}

/// `--output`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Output {
    Text,
    Json,
}

/// Milliseconds since the epoch, now.
pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or_default()
}

/// The tailing cursor every upstream puller keeps (`latest_event_time`, `had_data`).
#[derive(Debug, Clone, Default)]
pub struct PullState {
    pub latest: i64,
    pub had_data: bool,
}

/// One of upstream's `ObservabilityPuller`s.
#[derive(Debug, Clone)]
pub enum Puller {
    Cw(logs::CwPuller),
    Trace(xray::TracePuller),
    Graph(xray::GraphPuller),
}

impl Puller {
    pub async fn load_time_period(
        &mut self,
        c: &Clients,
        start_ms: Option<i64>,
        end_ms: Option<i64>,
        sink: &mut dyn Sink,
    ) -> Result<(), ObsError> {
        match self {
            Puller::Cw(p) => p.load_time_period(c, start_ms, end_ms, sink).await,
            Puller::Trace(p) => p.load_time_period(c, start_ms, end_ms, sink).await,
            Puller::Graph(p) => p.load_time_period(c, start_ms, end_ms, sink).await,
        }
    }

    fn state(&mut self) -> &mut PullState {
        match self {
            Puller::Cw(p) => &mut p.state,
            Puller::Trace(p) => &mut p.state,
            Puller::Graph(p) => &mut p.state,
        }
    }
}

/// `max_retries` of every upstream puller.
const MAX_RETRIES: u32 = 1000;

/// `ObservabilityCombinedPuller.tail` over the pullers' `tail` loops: each polls from its
/// cursor (CloudWatch: no end time; X-Ray: until now) and stops after `MAX_RETRIES`
/// polls in a row without data; throttling grows the poll interval (1s, 2s, 4s, 16s, ...).
/// Runs until every puller stops or the future is dropped (Ctrl+C in the command).
pub async fn tail(
    c: &Clients,
    pullers: &mut [Puller],
    start_ms: Option<i64>,
    sink: &mut dyn Sink,
) -> Result<(), ObsError> {
    struct Loop {
        counter: u32,
        poll: u64,
        next: std::time::Instant,
    }
    let now = std::time::Instant::now();
    let mut loops: Vec<Loop> = pullers
        .iter_mut()
        .map(|p| {
            if let Some(s) = start_ms {
                p.state().latest = s;
            }
            Loop {
                counter: MAX_RETRIES,
                poll: 1,
                next: now,
            }
        })
        .collect();
    loop {
        let Some(i) = (0..pullers.len())
            .filter(|&i| loops[i].counter > 0)
            .min_by_key(|&i| loops[i].next)
        else {
            return Ok(());
        };
        let wait = loops[i]
            .next
            .saturating_duration_since(std::time::Instant::now());
        if !wait.is_zero() {
            tokio::time::sleep(wait).await;
        }
        let p = &mut pullers[i];
        let l = &mut loops[i];
        l.counter -= 1;
        let from = Some(p.state().latest);
        let until = match p {
            Puller::Cw(_) => None,
            _ => Some(now_ms()),
        };
        if let Err(e) = p.load_time_period(c, from, until, sink).await {
            let throttled = match p {
                Puller::Cw(_) => e.code() == Some("ThrottlingException"),
                _ => matches!(e.code(), Some("ThrottlingException" | "ThrottledException")),
            };
            if !throttled {
                return Err(e);
            }
            l.poll = if l.poll == 1 { 2 } else { l.poll * l.poll };
            match p {
                Puller::Cw(cw) => sink.warn(&format!(
                    "Throttled by CloudWatch Logs API, consider pulling logs for certain resources. Next poll for resource {} in {} seconds",
                    cw.group, l.poll
                )),
                _ => sink.warn(&format!(
                    "Throttled by XRay API. Next poll in {} seconds",
                    l.poll
                )),
            }
        }
        let st = p.state();
        if st.had_data {
            l.counter = MAX_RETRIES;
            st.latest += 1;
            st.had_data = false;
        }
        l.next = std::time::Instant::now() + std::time::Duration::from_secs(l.poll);
    }
}
