//! Asking one model: an HTTP service or a program.

use reqwest::header::{AUTHORIZATION, CONTENT_TYPE, HeaderValue};
use reqwest::{Client, StatusCode, Url};
use serde_json::{Map, Value, json};
use std::process::Stdio;
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;

/// Bytes of an answer that are read. One note takes a few hundred; a model
/// that thinks aloud takes more.
const MAX_ANSWER: u64 = 1024 * 1024;
/// Characters of an error message that are repeated.
const MAX_MESSAGE: usize = 300;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// In a command's arguments, stands for the prompt. Without it the prompt
/// goes to standard input.
const PROMPT: &str = "{prompt}";

#[derive(Debug)]
pub(crate) enum AskError {
    /// The model cannot be asked now. Another try later may work.
    Unavailable(String),
    TimedOut,
    /// The model was asked and will not answer this.
    Refused(String),
}

pub(crate) struct Model {
    pub name: String,
    pub local: bool,
    pub timeout: Duration,
    pub backend: Backend,
}

pub(crate) enum Backend {
    Http(HttpModel),
    Command(Vec<String>),
}

impl Model {
    /// Where the prompt goes, for the operator.
    pub fn place(&self) -> String {
        match &self.backend {
            Backend::Http(service) => format!("{} at {}", service.model, service.url),
            Backend::Command(argv) => format!("the program `{}`", argv[0]),
        }
    }

    pub async fn ask(&self, guide: &str, prompt: &str) -> Result<String, AskError> {
        let answer = async {
            match &self.backend {
                Backend::Http(service) => service.ask(guide, prompt).await,
                Backend::Command(argv) => run(argv, &format!("{guide}\n\n{prompt}")).await,
            }
        };
        tokio::time::timeout(self.timeout, answer)
            .await
            .unwrap_or(Err(AskError::TimedOut))
    }
}

/// A service with the OpenAI chat completions API.
pub(crate) struct HttpModel {
    client: Client,
    url: Url,
    model: String,
    key: Option<String>,
    options: Map<String, Value>,
}

fn shared_http_client(nearby: bool) -> Result<Client, String> {
    static NEARBY: OnceLock<Result<Client, String>> = OnceLock::new();
    static REMOTE: OnceLock<Result<Client, String>> = OnceLock::new();
    let slot = if nearby { &NEARBY } else { &REMOTE };
    slot.get_or_init(|| {
        use rustls_platform_verifier::BuilderVerifierExt;
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let tls = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .and_then(|builder| builder.with_platform_verifier())
            .map_err(|error| format!("TLS: {error}"))?
            .with_no_client_auth();
        // A redirect could lead from a local service to a remote one.
        let mut builder = Client::builder()
            .tls_backend_preconfigured(tls)
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(CONNECT_TIMEOUT)
            .pool_max_idle_per_host(2)
            .pool_idle_timeout(Duration::from_secs(30))
            .user_agent(concat!("bella/", env!("CARGO_PKG_VERSION")));
        if nearby {
            builder = builder.no_proxy();
        }
        builder.build().map_err(|error| error.to_string())
    })
    .clone()
}

impl HttpModel {
    /// `url` is the full address of the completions endpoint. `nearby` is a
    /// service on the local network, which is reached without a proxy.
    pub fn new(
        url: Url,
        model: String,
        key: Option<&str>,
        options: &Map<String, Value>,
        nearby: bool,
    ) -> Result<Self, String> {
        if key.is_some_and(|key| HeaderValue::from_str(key).is_err() || key.is_empty()) {
            return Err("the key is empty or contains characters a key cannot have".into());
        }
        Ok(Self {
            client: shared_http_client(nearby)?,
            url,
            model,
            key: key.map(str::to_owned),
            options: options.clone(),
        })
    }

    async fn ask(&self, guide: &str, prompt: &str) -> Result<String, AskError> {
        let mut body = json!({
            "model": self.model,
            "stream": false,
            "messages": [
                {"role": "system", "content": guide},
                {"role": "user", "content": prompt},
            ],
        });
        if let Some(body) = body.as_object_mut() {
            body.extend(self.options.clone());
        }
        let mut request = self
            .client
            .post(self.url.clone())
            .header(CONTENT_TYPE, "application/json")
            .body(body.to_string());
        if let Some(key) = &self.key {
            let mut value = HeaderValue::from_str(&format!("Bearer {key}"))
                .map_err(|_| AskError::Unavailable("the key cannot be sent".into()))?;
            value.set_sensitive(true);
            request = request.header(AUTHORIZATION, value);
        }
        let unavailable =
            |error: reqwest::Error| AskError::Unavailable(chain(&error.without_url()));
        let mut response = request.send().await.map_err(unavailable)?;
        let status = response.status();
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(unavailable)? {
            bytes.extend_from_slice(&chunk);
            if bytes.len() as u64 > MAX_ANSWER {
                return Err(AskError::Refused("the answer is longer than 1 MiB".into()));
            }
        }
        if !status.is_success() {
            let message = self.complaint(status, &bytes);
            return Err(match status {
                StatusCode::BAD_REQUEST
                | StatusCode::PAYLOAD_TOO_LARGE
                | StatusCode::UNPROCESSABLE_ENTITY => AskError::Refused(message),
                _ => AskError::Unavailable(message),
            });
        }
        content(&bytes).ok_or_else(|| {
            AskError::Unavailable("the service did not answer like a chat completions API".into())
        })
    }

    /// What a service says is wrong, without the key it was sent.
    fn complaint(&self, status: StatusCode, body: &[u8]) -> String {
        let text = String::from_utf8_lossy(body);
        let said = serde_json::from_str::<Value>(&text)
            .ok()
            .and_then(|value| {
                let error = value.get("error")?;
                let message = error.get("message").unwrap_or(error);
                message.as_str().map(str::to_owned)
            })
            .unwrap_or_else(|| text.into_owned());
        let said = match &self.key {
            Some(key) => said.replace(key.as_str(), "***"),
            None => said,
        };
        format!("HTTP {}: {}", status.as_u16(), shortened(&said))
    }
}

/// An error with what led to it.
fn chain(error: &dyn std::error::Error) -> String {
    let mut message = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        message.push_str(": ");
        message.push_str(&cause.to_string());
        source = cause.source();
    }
    message
}

/// The text of the first choice.
fn content(body: &[u8]) -> Option<String> {
    let value: Value = serde_json::from_slice(body).ok()?;
    let content = value.pointer("/choices/0/message/content")?;
    match content {
        Value::String(text) => Some(text.clone()),
        Value::Array(parts) => Some(
            parts
                .iter()
                .filter_map(|part| part.get("text")?.as_str())
                .collect(),
        ),
        // Some services send null when a model only thought.
        Value::Null => Some(String::new()),
        _ => None,
    }
}

fn shortened(text: &str) -> String {
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    match line.char_indices().nth(MAX_MESSAGE) {
        Some((end, _)) => format!("{}…", &line[..end]),
        None => line,
    }
}

/// Run a program that turns a prompt into an answer.
async fn run(argv: &[String], prompt: &str) -> Result<String, AskError> {
    let unavailable = |what: &str, error: std::io::Error| {
        AskError::Unavailable(format!("{what} `{}`: {error}", argv[0]))
    };
    // An empty directory: agent programs read instructions and settings
    // from the one they start in.
    let home = tempfile::tempdir().map_err(|error| unavailable("no directory for", error))?;
    let in_arguments = argv.iter().any(|argument| argument.contains(PROMPT));
    let mut command = Command::new(&argv[0]);
    command
        .args(argv[1..].iter().map(|a| a.replace(PROMPT, prompt)))
        .current_dir(home.path())
        .stdin(if in_arguments {
            Stdio::null()
        } else {
            Stdio::piped()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    // Neither this fleet's credentials nor the thread this runs in are the
    // program's business.
    for (name, _) in std::env::vars_os() {
        let name = name.to_string_lossy();
        if name.starts_with("BELLA_") || name.starts_with("T3CODE_") {
            command.env_remove(name.as_ref());
        }
    }
    let mut child = command
        .spawn()
        .map_err(|error| unavailable("cannot start", error))?;
    let (stdin, stdout, stderr) = (child.stdin.take(), child.stdout.take(), child.stderr.take());
    let write = async {
        if let Some(mut stdin) = stdin {
            // A program may stop reading early; its exit code tells.
            let _ = stdin.write_all(prompt.as_bytes()).await;
            let _ = stdin.shutdown().await;
        }
    };
    let ((), answer, complaint) = tokio::join!(write, read(stdout), read(stderr));
    let status = child
        .wait()
        .await
        .map_err(|error| unavailable("lost", error))?;
    if !status.success() {
        let complaint = if complaint.trim().is_empty() {
            answer
        } else {
            complaint
        };
        // The end of a program's complaint says more than its start.
        let tail: Vec<&str> = complaint.lines().rev().take(3).collect();
        let tail: Vec<&str> = tail.into_iter().rev().collect();
        return Err(AskError::Unavailable(format!(
            "`{}` ended with {status}: {}",
            argv[0],
            shortened(&tail.join(" "))
        )));
    }
    Ok(answer)
}

/// Everything a program prints, of which the first part is kept.
async fn read(from: Option<impl AsyncRead + Unpin>) -> String {
    let mut kept = Vec::new();
    if let Some(mut from) = from {
        let _ = (&mut from).take(MAX_ANSWER).read_to_end(&mut kept).await;
        let _ = tokio::io::copy(&mut from, &mut tokio::io::sink()).await;
    }
    String::from_utf8_lossy(&kept).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;
    use tokio::task::JoinHandle;

    /// A service that gives one answer and returns what it was sent.
    async fn service(status: &str, body: &str) -> (Url, JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/v1", listener.local_addr().unwrap());
        let answer = format!(
            "HTTP/1.1 {status}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        );
        let served = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let mut buffer = [0; 4096];
            loop {
                let read = stream.read(&mut buffer).await.unwrap();
                request.extend_from_slice(&buffer[..read]);
                let text = String::from_utf8_lossy(&request).into_owned();
                let whole = text.split_once("\r\n\r\n").is_some_and(|(head, body)| {
                    let length = head
                        .lines()
                        .filter_map(|line| line.split_once(": "))
                        .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                        .and_then(|(_, length)| length.parse().ok())
                        .unwrap_or(0);
                    body.len() >= length
                });
                if whole || read == 0 {
                    stream.write_all(answer.as_bytes()).await.unwrap();
                    return text;
                }
            }
        });
        (Url::parse(&url).unwrap(), served)
    }

    fn http(url: Url, options: Value) -> Model {
        let options = options.as_object().unwrap();
        Model {
            name: "small".into(),
            local: true,
            timeout: Duration::from_secs(30),
            backend: Backend::Http(
                HttpModel::new(url, "m-1".into(), Some("sk-secret"), options, true).unwrap(),
            ),
        }
    }

    #[tokio::test]
    async fn a_service_gets_the_guide_the_prompt_and_the_options() {
        let body = json!({"choices": [{"message": {"role": "assistant", "content": "fine"}}]});
        let (url, served) = service("200 OK", &body.to_string()).await;
        let model = http(url, json!({"temperature": 0}));
        assert_eq!(model.ask("guide", "prompt").await.unwrap(), "fine");
        let request = served.await.unwrap();
        let (head, body) = request.split_once("\r\n\r\n").unwrap();
        assert!(
            head.to_lowercase()
                .contains("authorization: bearer sk-secret")
        );
        let body: Value = serde_json::from_str(body).unwrap();
        assert_eq!(body["model"], "m-1");
        assert_eq!(body["temperature"], 0);
        assert_eq!(body["messages"][0]["content"], "guide");
        assert_eq!(body["messages"][1]["content"], "prompt");
    }

    #[tokio::test]
    async fn failures_are_told_apart_and_never_repeat_the_key() {
        let body = json!({"error": {"message": "key sk-secret is wrong"}}).to_string();
        let ask = async |status: &str, body: &str| {
            let (url, _served) = service(status, body).await;
            http(url, json!({})).ask("g", "p").await.unwrap_err()
        };
        assert!(matches!(
            ask("401 Unauthorized", &body).await,
            AskError::Unavailable(why) if why == "HTTP 401: key *** is wrong"
        ));
        assert!(matches!(
            ask("400 Bad Request", "too long").await,
            AskError::Refused(why) if why == "HTTP 400: too long"
        ));
        // Followed, this could take the prompt somewhere else.
        assert!(matches!(
            ask("302 Found\r\nlocation: http://127.0.0.1:1/", "").await,
            AskError::Unavailable(why) if why.starts_with("HTTP 302")
        ));
        assert!(matches!(
            ask("200 OK", "<html>").await,
            AskError::Unavailable(_)
        ));
    }

    #[cfg(unix)]
    fn program(script: &str, timeout: Duration) -> Model {
        Model {
            name: "program".into(),
            local: false,
            timeout,
            backend: Backend::Command(vec!["/bin/sh".into(), "-c".into(), script.into()]),
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_program_reads_the_prompt_and_prints_the_answer() {
        let long = Duration::from_secs(30);
        let echo = program("cat; ls | wc -l", long);
        let answer = echo.ask("guide", "prompt").await.unwrap();
        assert!(answer.starts_with("guide\n\nprompt"), "{answer}");
        assert!(answer.trim_end().ends_with('0'), "not empty: {answer}");

        let mut argument = program("printf %s \"$1\"", long);
        if let Backend::Command(argv) = &mut argument.backend {
            argv.extend(["sh".to_string(), PROMPT.to_string()]);
        }
        assert_eq!(argument.ask("a", "b").await.unwrap(), "a\n\nb");

        let failing = program("echo starting >&2; echo not logged in >&2; exit 3", long);
        assert!(matches!(
            failing.ask("a", "b").await,
            Err(AskError::Unavailable(why)) if why.contains("not logged in")
        ));
        let slow = program("exec sleep 30", Duration::from_millis(100));
        assert!(matches!(slow.ask("a", "b").await, Err(AskError::TimedOut)));
    }
}
