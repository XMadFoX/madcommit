use std::fmt;
use std::io::Write;
use std::process::ExitCode;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use git2::Repository;

mod auth;
mod config;
mod endpoint;
mod git;
mod logging;
mod template;

use clap::Parser;
use config::{AuthAction, Cli, Command, OutputFormat};

use auth::{
    build_chat_client, classify_genai_error, cmd_login, cmd_logout, cmd_status, obtain_api_key,
    recover_invalid_key, user_message_for_api_failure, ApiFailure, HttpKeyValidator, KeyringStore,
    StdPrompter,
};
use endpoint::normalize_endpoint;
use futures::StreamExt;
use genai::chat::{ChatMessage, ChatOptions, ChatRequest, ChatStreamEvent, StopReason, Usage};

#[tokio::main]
async fn main() -> ExitCode {
    let _logger = logging::init();
    log::debug!("Version: {}", env!("CARGO_PKG_VERSION"));
    match run().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("{err}");
            ExitCode::FAILURE
        }
    }
}

async fn run() -> Result<(), Box<dyn std::error::Error>> {
    let started = Instant::now();
    let cli = Cli::parse();
    let loaded_config = config::load_config(&cli)?;
    let app_config = loaded_config.app_config;
    let endpoint = normalize_endpoint(&app_config.endpoint)?;
    let store = KeyringStore;
    let prompter = StdPrompter;
    let validator = HttpKeyValidator::new()?;

    if let Some(Command::Auth { action }) = cli.command {
        match action {
            AuthAction::Login => cmd_login(&store, &prompter, &validator, &endpoint).await?,
            AuthAction::Status => cmd_status(&store, &endpoint)?,
            AuthAction::Logout => cmd_logout(&store, &endpoint)?,
        }
        return Ok(());
    }

    // Same repository, worktree and index that the `git commit` child will resolve.
    let repo = Repository::open_from_env()?;

    let history = git::get_commit_history(&repo)?;
    log::debug!("history: {history:?}");
    let diff_string = git::get_pretty_diff(&repo, 3)?;

    let template = template::load_template(&loaded_config.template_source, &repo)?;

    let mut messages = vec![
        ChatMessage::system(template),
        ChatMessage::system(format!(
            "Here's summary of last commits for context:\n{}",
            history.join("\n")
        )),
        ChatMessage::user(&diff_string),
    ];

    if let Some(message) = cli.message {
        messages.push(ChatMessage::user(message));
    }

    log::debug!("Prepared {} chat messages", messages.len());
    let chat_req = ChatRequest::new(messages);
    let prepared = started.elapsed();

    log::debug!("Using model {} at {}", app_config.model, endpoint);

    let commit_msg = generate_commit_message(
        &store,
        &prompter,
        &validator,
        &endpoint,
        &app_config.model,
        chat_req,
    )
    .await?;
    let total = started.elapsed();
    log::debug!("Received commit message ({} bytes)", commit_msg.len());
    log::debug!(
        "Timing: prepare={prepared:.1?} generate={:.1?} total={total:.1?}",
        total - prepared
    );
    match app_config.output_format {
        OutputFormat::Plain => writeln!(std::io::stdout(), "{}", commit_msg.trim_end())?,
        OutputFormat::GitInteractiveCommit => {
            git::commit_with_editor(&repo, &commit_msg)?;
        }
    }

    Ok(())
}

async fn generate_commit_message(
    store: &KeyringStore,
    prompter: &StdPrompter,
    validator: &HttpKeyValidator,
    endpoint: &str,
    model: &str,
    chat_req: ChatRequest,
) -> Result<String, Box<dyn std::error::Error>> {
    let auth_started = Instant::now();
    let mut creds = obtain_api_key(store, prompter, validator, endpoint).await?;
    log::debug!("Obtained API key in {:.1?}", auth_started.elapsed());
    let mut retried = false;

    loop {
        let client = build_chat_client(creds.endpoint.clone(), creds.key.clone())?;
        match stream_chat(&client, model, chat_req.clone()).await {
            Ok((text, stats)) => {
                stats.log();
                if text.is_empty() {
                    return Err("The API returned no text response".into());
                }
                return Ok(text);
            }
            Err(err) => {
                let failure = classify_genai_error(&err);
                log::debug!("API call failed: {failure:?}");
                if failure == ApiFailure::InvalidKey && !retried {
                    creds = recover_invalid_key(&creds, store, prompter, validator).await?;
                    retried = true;
                    continue;
                }
                return Err(user_message_for_api_failure(&failure).into());
            }
        }
    }
}

/// Timings are measured from just before the request is issued.
struct StreamStats {
    /// First SSE frame received.
    ttfb: Option<Duration>,
    /// First text or reasoning token received.
    ttft: Option<Duration>,
    /// Stream fully consumed.
    total: Duration,
    usage: Option<Usage>,
    stop_reason: Option<StopReason>,
}

impl StreamStats {
    fn log(&self) {
        if !log::log_enabled!(log::Level::Debug) {
            return;
        }
        let decode = self.ttft.map(|ttft| self.total - ttft);
        log::debug!(
            "API timing: ttfb={:.1} ttft={:.1} decode={:.1} total={:.1?}",
            Opt(self.ttfb),
            Opt(self.ttft),
            Opt(decode),
            self.total
        );

        let usage = self.usage.as_ref();
        let completion = usage.and_then(|u| u.completion_tokens);
        let speed = completion
            .zip(decode)
            .filter(|(_, decode)| !decode.is_zero())
            .map(|(tokens, decode)| f64::from(tokens) / decode.as_secs_f64());
        log::debug!(
            "API usage: prompt={} cached={} completion={} reasoning={} total={} speed={:.1}tok/s stop={}",
            Opt(usage.and_then(|u| u.prompt_tokens)),
            Opt(usage
                .and_then(|u| u.prompt_tokens_details.as_ref())
                .and_then(|d| d.cached_tokens)),
            Opt(completion),
            Opt(usage
                .and_then(|u| u.completion_tokens_details.as_ref())
                .and_then(|d| d.reasoning_tokens)),
            Opt(usage.and_then(|u| u.total_tokens)),
            Opt(speed),
            Opt(self.stop_reason.as_ref()),
        );
    }
}

/// Debug-formats the value (forwarding precision) or prints `n/a`.
struct Opt<T>(Option<T>);

impl<T: fmt::Debug> fmt::Display for Opt<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.0 {
            Some(value) => fmt::Debug::fmt(value, f),
            None => f.write_str("n/a"),
        }
    }
}

async fn stream_chat(
    client: &genai::Client,
    model: &str,
    chat_req: ChatRequest,
) -> Result<(String, StreamStats), genai::Error> {
    let first_frame = Arc::new(OnceLock::new());
    let options = ChatOptions::default()
        .with_capture_usage(true)
        .with_raw_frame_fn({
            let first_frame = Arc::clone(&first_frame);
            move |_, _| {
                first_frame.get_or_init(Instant::now);
            }
        });

    let started = Instant::now();
    let mut stream = client
        .exec_chat_stream(model, chat_req, Some(&options))
        .await?
        .stream;
    let mut text = String::new();
    let mut first_token = None;
    let mut end = None;
    while let Some(event) = stream.next().await {
        match event? {
            ChatStreamEvent::Chunk(chunk) if !chunk.content.is_empty() => {
                first_token.get_or_insert_with(Instant::now);
                text.push_str(&chunk.content);
            }
            ChatStreamEvent::ReasoningChunk(chunk) if !chunk.content.is_empty() => {
                first_token.get_or_insert_with(Instant::now);
            }
            ChatStreamEvent::End(stream_end) => end = Some(stream_end),
            _ => {}
        }
    }
    let total = started.elapsed();

    let (usage, stop_reason) = end.map_or((None, None), |end| {
        (end.captured_usage, end.captured_stop_reason)
    });
    let stats = StreamStats {
        ttfb: first_frame.get().map(|at| at.duration_since(started)),
        ttft: first_token.map(|at: Instant| at.duration_since(started)),
        total,
        usage,
        stop_reason,
    };
    Ok((text, stats))
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn mock_chat(response: wiremock::ResponseTemplate) -> wiremock::MockServer {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/chat/completions"))
            .respond_with(response)
            .mount(&server)
            .await;
        server
    }

    fn chat_client(server: &wiremock::MockServer) -> genai::Client {
        let endpoint = normalize_endpoint(&server.uri()).unwrap();
        build_chat_client(endpoint, "secret-key".into()).unwrap()
    }

    fn request() -> ChatRequest {
        ChatRequest::new(vec![ChatMessage::user("diff")])
    }

    #[tokio::test]
    async fn stream_chat_collects_text_usage_and_timings() {
        let chunk = |delta: &str, finish: &str| {
            format!(
                r#"data: {{"id":"1","object":"chat.completion.chunk","created":0,"model":"m","choices":[{{"index":0,"delta":{delta},"finish_reason":{finish}}}]}}"#
            )
        };
        let body = [
            chunk(r#"{"role":"assistant","content":"feat: "}"#, "null"),
            chunk(r#"{"content":"add stats"}"#, r#""stop""#),
            r#"data: {"id":"1","object":"chat.completion.chunk","created":0,"model":"m","choices":[],"usage":{"prompt_tokens":12,"completion_tokens":3,"total_tokens":15}}"#.to_string(),
            "data: [DONE]".to_string(),
        ]
        .join("\n\n")
            + "\n\n";
        let server =
            mock_chat(wiremock::ResponseTemplate::new(200).set_body_raw(body, "text/event-stream"))
                .await;

        let (text, stats) = stream_chat(&chat_client(&server), "m", request())
            .await
            .unwrap();

        assert_eq!(text, "feat: add stats");
        let usage = stats.usage.expect("usage captured");
        assert_eq!(usage.prompt_tokens, Some(12));
        assert_eq!(usage.completion_tokens, Some(3));
        assert!(matches!(stats.stop_reason, Some(StopReason::Completed(_))));
        let ttfb = stats.ttfb.expect("first frame timed");
        let ttft = stats.ttft.expect("first token timed");
        assert!(ttfb <= ttft && ttft <= stats.total);
    }

    #[tokio::test]
    async fn stream_chat_unauthorized_is_invalid_key() {
        let server = mock_chat(
            wiremock::ResponseTemplate::new(401)
                .set_body_string(r#"{"error":{"message":"bad key","code":"invalid_api_key"}}"#),
        )
        .await;

        let Err(err) = stream_chat(&chat_client(&server), "m", request()).await else {
            panic!("expected an error");
        };
        assert_eq!(classify_genai_error(&err), ApiFailure::InvalidKey);
    }

    #[tokio::test]
    async fn stream_chat_connection_refused_is_network() {
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let endpoint = normalize_endpoint(&format!("http://127.0.0.1:{port}")).unwrap();
        let client = build_chat_client(endpoint, "secret-key".into()).unwrap();

        let Err(err) = stream_chat(&client, "m", request()).await else {
            panic!("expected an error");
        };
        assert_eq!(classify_genai_error(&err), ApiFailure::Network, "{err:?}");
    }
}
