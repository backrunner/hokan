//! OpenAI Responses transport. ChatGPT OAuth uses the Codex backend and an
//! account id; direct OpenAI and compatible relays use the same wire format
//! without that account header.

use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use crate::ai::client::{
    AiClient, AiClientError, PreparedAuth, SYSTEM_PROMPT, send_and_read, validate_endpoint_url,
};

/// `{endpoint}/responses`, keeping an already-suffixed endpoint as-is.
pub(crate) fn normalize_endpoint(endpoint: &str) -> Result<String, AiClientError> {
    let endpoint = endpoint.trim().trim_end_matches('/');
    let url = if endpoint.ends_with("/responses") {
        endpoint.to_owned()
    } else {
        format!("{endpoint}/responses")
    };
    validate_endpoint_url(&url)?;
    Ok(url)
}

pub(crate) async fn request(
    client: &AiClient,
    auth: &PreparedAuth,
    user_content: &str,
    cancel: &CancellationToken,
) -> Result<Vec<crate::ai::AiCommand>, AiClientError> {
    // ChatGPT's Codex OAuth backend (`chatgpt.com/backend-api/codex/responses`)
    // requires `stream: true` and rejects `max_output_tokens`, whereas the
    // direct OpenAI Responses API accepts non-streaming JSON with a token cap.
    let chatgpt_codex = client.provider_slug() == "openai-oauth";
    let request = ResponsesRequest {
        model: &client.model,
        instructions: SYSTEM_PROMPT,
        input: vec![ResponsesInput {
            role: "user",
            content: vec![ResponsesInputContent {
                kind: "input_text",
                text: user_content,
            }],
        }],
        max_output_tokens: (!chatgpt_codex).then_some(500),
        stream: chatgpt_codex.then_some(true),
        store: false,
    };
    let mut builder = client
        .client
        .post(&client.endpoint)
        .bearer_auth(auth.bearer.as_str())
        .header("originator", "hokan")
        .header(
            reqwest::header::USER_AGENT,
            concat!("hokan/", env!("CARGO_PKG_VERSION")),
        );
    if chatgpt_codex {
        builder = builder.header(reqwest::header::ACCEPT, "text/event-stream");
    }
    if let Some(account_id) = &auth.account_id {
        builder = builder.header("ChatGPT-Account-Id", account_id);
    }
    let body = send_and_read(builder.json(&request), cancel).await?;
    parse_response(&body)
}

/// Concatenates every `output[].content[]` item of type `output_text`, then
/// falls back to the top-level `output_text` convenience field. Supports both
/// plain JSON responses (OpenAI API / relays) and SSE event streams returned
/// by the ChatGPT Codex backend.
fn parse_response(body: &[u8]) -> Result<Vec<crate::ai::AiCommand>, AiClientError> {
    let text = if let Ok(response) = serde_json::from_slice::<ResponsesReply>(body) {
        extract_reply_text(response)
    } else {
        extract_sse_text(body)?
    };
    if text.is_empty() {
        return Err(AiClientError::InvalidResponse);
    }
    crate::ai::parse_ai_commands(&text).map_err(|_| AiClientError::InvalidResponse)
}

fn extract_reply_text(response: ResponsesReply) -> String {
    let mut text = String::new();
    for item in &response.output {
        for content in &item.content {
            if content.kind == "output_text"
                && let Some(part) = &content.text
            {
                text.push_str(part);
            }
        }
    }
    if text.is_empty()
        && let Some(convenience) = response.output_text
    {
        text = convenience;
    }
    text
}

fn extract_sse_text(body: &[u8]) -> Result<String, AiClientError> {
    let raw = std::str::from_utf8(body).map_err(|_| AiClientError::InvalidResponse)?;
    let mut deltas = String::new();
    let mut completed = String::new();
    let mut saw_data = false;
    for line in raw.lines() {
        let Some(data) = line.strip_prefix("data:") else {
            continue;
        };
        let payload = data.trim();
        if payload.is_empty() || payload == "[DONE]" {
            continue;
        }
        saw_data = true;
        let Ok(event) = serde_json::from_str::<ResponsesStreamEvent>(payload) else {
            continue;
        };
        match event.kind.as_str() {
            "response.output_text.delta" => {
                if let Some(delta) = event.delta {
                    deltas.push_str(&delta);
                }
            }
            "response.completed" | "response.done" => {
                if let Some(response) = event.response {
                    let extracted = extract_reply_text(response);
                    if !extracted.is_empty() {
                        completed = extracted;
                    }
                }
            }
            _ => {}
        }
    }
    if !saw_data {
        return Err(AiClientError::InvalidResponse);
    }
    Ok(if !completed.is_empty() {
        completed
    } else {
        deltas
    })
}

#[derive(Serialize)]
struct ResponsesRequest<'a> {
    model: &'a str,
    instructions: &'a str,
    input: Vec<ResponsesInput<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_output_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stream: Option<bool>,
    store: bool,
}

#[derive(Deserialize)]
struct ResponsesStreamEvent {
    #[serde(default, rename = "type")]
    kind: String,
    #[serde(default)]
    delta: Option<String>,
    #[serde(default)]
    response: Option<ResponsesReply>,
}

#[derive(Serialize)]
struct ResponsesInput<'a> {
    role: &'a str,
    content: Vec<ResponsesInputContent<'a>>,
}

#[derive(Serialize)]
struct ResponsesInputContent<'a> {
    #[serde(rename = "type")]
    kind: &'a str,
    text: &'a str,
}

#[derive(Deserialize)]
struct ResponsesReply {
    #[serde(default)]
    output: Vec<ResponsesOutputItem>,
    #[serde(default)]
    output_text: Option<String>,
}

#[derive(Deserialize)]
struct ResponsesOutputItem {
    #[serde(default)]
    content: Vec<ResponsesContentItem>,
}

#[derive(Deserialize)]
struct ResponsesContentItem {
    #[serde(default, rename = "type")]
    kind: String,
    #[serde(default)]
    text: Option<String>,
}

#[cfg(test)]
mod tests {
    use std::{sync::mpsc, time::Duration};

    use super::*;
    use crate::{
        ai::{
            AiContext,
            test_support::{
                FAR_FUTURE, json_reply, request_body, request_path, spawn_mock_server,
                write_oauth_credential,
            },
        },
        config::AiConfig,
        shell::ShellKind,
    };

    fn codex_client(base: &str, credential_path: &std::path::Path, timeout_ms: u64) -> AiClient {
        let config = AiConfig {
            enabled: true,
            provider: "openai-oauth".into(),
            auth: crate::config::AiAuth::OAuth,
            endpoint: base.to_owned(),
            model: "gpt-test".into(),
            api_key_env: String::new(),
            timeout_ms,
            ..AiConfig::default()
        };
        AiClient::new(&config, credential_path).expect("client")
    }

    fn context() -> AiContext {
        AiContext {
            request: "list the current directory".into(),
            os: "test-os",
            architecture: "test-arch",
            shell: ShellKind::Zsh,
            cwd_basename: Some("project".into()),
            project_kinds: vec!["rust"],
        }
    }

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime")
    }

    /// Response body whose two `output_text` parts concatenate into one valid
    /// command envelope.
    fn two_part_reply() -> serde_json::Value {
        serde_json::json!({
            "output": [{
                "type": "message",
                "content": [
                    {"type": "output_text", "text": "{\"commands\":[{\"command\":\"ls\","},
                    {"type": "output_text", "text": "\"explanation\":\"list files\"}]}"}
                ]
            }]
        })
    }

    #[test]
    fn sends_responses_request_and_parses_output_text_parts() {
        let directory = tempfile::tempdir().expect("credential directory");
        let credential_path = directory.path().join("credentials.toml");
        write_oauth_credential(&credential_path, "openai-oauth", "codex-access", FAR_FUTURE);

        let (base, requests, join) =
            spawn_mock_server(1, |_| json_reply("200 OK", two_part_reply()));
        let client = codex_client(&base, &credential_path, 1_000);
        let commands = runtime()
            .block_on(client.request(&context(), &CancellationToken::new()))
            .expect("codex response");
        assert_eq!(commands.len(), 1);
        assert_eq!(commands[0].command, "ls");
        assert_eq!(commands[0].explanation, "list files");

        let request = String::from_utf8(requests.recv().expect("request")).expect("UTF-8");
        assert_eq!(request_path(request.as_bytes()), "/responses");
        assert!(request.contains("authorization: Bearer codex-access"));
        assert!(request.contains("chatgpt-account-id: acct-1"));
        assert!(request.contains("originator: hokan"));
        assert!(request.contains(&format!("user-agent: hokan/{}", env!("CARGO_PKG_VERSION"))));

        let body: serde_json::Value =
            serde_json::from_str(&request_body(request.as_bytes())).expect("request JSON");
        assert_eq!(body["model"], "gpt-test");
        assert_eq!(body["instructions"], SYSTEM_PROMPT);
        assert_eq!(body["input"][0]["role"], "user");
        assert_eq!(body["input"][0]["content"][0]["type"], "input_text");
        assert!(
            body["input"][0]["content"][0]["text"]
                .as_str()
                .expect("prompt text")
                .contains("list the current directory")
        );
        assert!(body.get("max_output_tokens").is_none());
        assert_eq!(body["stream"], true);
        assert_eq!(body["store"], false);
        join.join().expect("server");
    }

    #[test]
    fn accepts_top_level_output_text_convenience_field() {
        let directory = tempfile::tempdir().expect("credential directory");
        let credential_path = directory.path().join("credentials.toml");
        write_oauth_credential(&credential_path, "openai-oauth", "codex-access", FAR_FUTURE);

        let (base, _requests, join) = spawn_mock_server(1, |_| {
            json_reply(
                "200 OK",
                serde_json::json!({
                    "output_text": "{\"commands\":[{\"command\":\"pwd\",\"explanation\":\"print directory\"}]}"
                }),
            )
        });
        let client = codex_client(&base, &credential_path, 1_000);
        let commands = runtime()
            .block_on(client.request(&context(), &CancellationToken::new()))
            .expect("codex response");
        assert_eq!(commands[0].command, "pwd");
        join.join().expect("server");
    }

    #[test]
    fn maps_401_to_unauthorized() {
        let directory = tempfile::tempdir().expect("credential directory");
        let credential_path = directory.path().join("credentials.toml");
        write_oauth_credential(&credential_path, "openai-oauth", "codex-access", FAR_FUTURE);

        let (base, _requests, join) =
            spawn_mock_server(1, |_| json_reply("401 Unauthorized", serde_json::json!({})));
        let client = codex_client(&base, &credential_path, 1_000);
        let error = runtime()
            .block_on(client.request(&context(), &CancellationToken::new()))
            .expect_err("401 must fail");
        assert_eq!(error, AiClientError::Unauthorized);
        join.join().expect("server");
    }

    #[test]
    fn enforces_response_size_limit() {
        let directory = tempfile::tempdir().expect("credential directory");
        let credential_path = directory.path().join("credentials.toml");
        write_oauth_credential(&credential_path, "openai-oauth", "codex-access", FAR_FUTURE);

        let oversized = "x".repeat(crate::ai::client::RESPONSE_MAX_BYTES + 1);
        let (base, _requests, join) = spawn_mock_server(1, move |_| {
            json_reply("200 OK", serde_json::json!({"output_text": oversized}))
        });
        let client = codex_client(&base, &credential_path, 1_000);
        assert_eq!(
            runtime()
                .block_on(client.request(&context(), &CancellationToken::new()))
                .expect_err("oversize body"),
            AiClientError::ResponseTooLarge
        );
        join.join().expect("server");
    }

    #[test]
    fn cancellation_interrupts_slow_response() {
        let directory = tempfile::tempdir().expect("credential directory");
        let credential_path = directory.path().join("credentials.toml");
        write_oauth_credential(&credential_path, "openai-oauth", "codex-access", FAR_FUTURE);

        let cancel = CancellationToken::new();
        let trigger = cancel.clone();
        let (release_sender, release_receiver) = mpsc::channel();
        let (base, _requests, join) = spawn_mock_server(1, move |_| {
            trigger.cancel();
            release_receiver
                .recv_timeout(Duration::from_secs(2))
                .expect("cancelled request must return before response");
            json_reply("200 OK", two_part_reply())
        });
        let client = codex_client(&base, &credential_path, 2_000);
        let error = runtime().block_on(client.request(&context(), &cancel));
        release_sender.send(()).expect("release server");
        assert_eq!(error.expect_err("cancel request"), AiClientError::Cancelled);
        join.join().expect("server");
    }

    #[test]
    fn parses_sse_codex_stream_and_keeps_max_output_tokens_for_openai_api() {
        let sse = concat!(
            "event: response.output_text.delta\n",
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"{\\\"commands\\\":[{\\\"command\\\":\\\"ls\\\",\"}\n\n",
            "event: response.output_text.delta\n",
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"\\\"explanation\\\":\\\"list\\\"}]}\"}\n\n",
            "data: [DONE]\n\n",
        );
        let commands = parse_response(sse.as_bytes()).expect("SSE delta response");
        assert_eq!(commands.len(), 1);
        assert_eq!(commands[0].command, "ls");

        let directory = tempfile::tempdir().expect("credential directory");
        let credential_path = directory.path().join("credentials.toml");
        crate::config::write_credential(
            &credential_path,
            "openai-api",
            &crate::config::ProviderCredential::ApiKey(zeroize::Zeroizing::new(
                "sk-test".to_owned(),
            )),
        )
        .expect("write key");
        let (base, requests, join) =
            spawn_mock_server(1, |_| json_reply("200 OK", two_part_reply()));
        let config = AiConfig {
            enabled: true,
            provider: "openai-api".into(),
            auth: crate::config::AiAuth::ApiKey,
            endpoint: base,
            model: "gpt-5.4".into(),
            api_key_file: Some(credential_path.clone()),
            timeout_ms: 1_000,
            ..AiConfig::default()
        };
        let client = AiClient::new(&config, &credential_path).expect("client");
        runtime()
            .block_on(client.request(&context(), &CancellationToken::new()))
            .expect("openai-api response");
        let request = String::from_utf8(requests.recv().expect("request")).expect("UTF-8");
        let body: serde_json::Value =
            serde_json::from_str(&request_body(request.as_bytes())).expect("JSON");
        assert_eq!(body["max_output_tokens"], 500);
        assert!(body.get("stream").is_none());
        join.join().expect("server");
    }
}
